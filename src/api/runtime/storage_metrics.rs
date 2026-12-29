use std::{collections::BTreeMap, sync::Arc, time::Duration};

use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use reqwest::{Client, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{sync::watch, time::MissedTickBehavior};
use utoipa::ToSchema;

use crate::{
    observability::{Observability, UpstreamKind},
    workspace_runtime::WORKSPACE_NAMESPACE,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const STALE_AFTER_SECONDS: i64 = 5 * 60;
const METRICS: [&str; 5] = [
    "kubelet_volume_stats_used_bytes",
    "kubelet_volume_stats_capacity_bytes",
    "kubelet_volume_stats_available_bytes",
    "kubelet_volume_stats_inodes",
    "kubelet_volume_stats_inodes_free",
];
const WARNING_PERCENT: f64 = 80.0;
const CRITICAL_PERCENT: f64 = 90.0;

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageTelemetryCoverage {
    Exact,
    Stale,
    Unavailable,
    Disabled,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StoragePressure {
    Normal,
    Warning,
    Critical,
}

/// The storage implementation behind one product-level storage allocation.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageBacking {
    PersistentVolume,
    EphemeralVolume,
    Unknown,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct StorageTelemetry {
    pub(super) configured_bytes: u64,
    pub(super) used_bytes: Option<u64>,
    pub(super) capacity_bytes: Option<u64>,
    pub(super) available_bytes: Option<u64>,
    pub(super) available_inodes: Option<u64>,
    pub(super) observed_at: Option<i64>,
    pub(super) used_percent: Option<f64>,
    pub(super) pressure: Option<StoragePressure>,
    pub(super) coverage: StorageTelemetryCoverage,
    pub(super) backing: StorageBacking,
}

impl StorageTelemetry {
    fn unavailable(
        configured_bytes: u64,
        coverage: StorageTelemetryCoverage,
        backing: StorageBacking,
    ) -> Self {
        Self {
            configured_bytes,
            used_bytes: None,
            capacity_bytes: None,
            available_bytes: None,
            available_inodes: None,
            observed_at: None,
            used_percent: None,
            pressure: None,
            coverage,
            backing,
        }
    }
}

#[derive(Clone)]
pub(in crate::api) struct StorageMetricsCache(watch::Sender<Arc<StorageMetricBatch>>);

impl StorageMetricsCache {
    pub(in crate::api) fn new(enabled: bool) -> Self {
        Self(
            watch::channel(Arc::new(StorageMetricBatch {
                enabled,
                volumes: BTreeMap::new(),
            }))
            .0,
        )
    }

    pub(super) fn snapshot(&self) -> Arc<StorageMetricBatch> {
        self.0.borrow().clone()
    }

    pub(in crate::api) async fn collect(
        self,
        base_url: Url,
        observability: Observability,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let client = match Client::builder()
            .timeout(QUERY_TIMEOUT)
            .redirect(Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "Could not initialize the Prometheus storage collector");
                return;
            }
        };
        let url = query_url(base_url);
        let mut tick = tokio::time::interval(REFRESH_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let refresh = async {
            loop {
                tick.tick().await;
                match fetch(&client, &url, &observability).await {
                    Ok(volumes) => {
                        self.0.send_replace(Arc::new(StorageMetricBatch {
                            enabled: true,
                            volumes,
                        }));
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Prometheus PVC telemetry could not be refreshed")
                    }
                }
            }
        };
        tokio::select! {
            _ = shutdown.wait_for(|shutdown| *shutdown) => {}
            _ = refresh => {}
        }
    }
}

pub(super) struct StorageMetricBatch {
    enabled: bool,
    volumes: VolumeMetrics,
}

impl StorageMetricBatch {
    pub(super) fn telemetry(
        &self,
        identity: Option<&StorageIdentity>,
        configured_bytes: u64,
        backing: StorageBacking,
        now: i64,
    ) -> StorageTelemetry {
        if !self.enabled {
            return StorageTelemetry::unavailable(
                configured_bytes,
                StorageTelemetryCoverage::Disabled,
                backing,
            );
        }
        let Some((identity, [Some(used), Some(capacity), Some(available)], inodes)) = identity
            .and_then(|identity| {
                self.volumes
                    .get(&identity.key)
                    .map(|samples| (identity, samples.bytes, samples.inodes.as_ref()))
            })
        else {
            return StorageTelemetry::unavailable(
                configured_bytes,
                StorageTelemetryCoverage::Unavailable,
                backing,
            );
        };
        let observed_at = used
            .observed_at
            .min(capacity.observed_at)
            .min(available.observed_at);
        if identity
            .created_at
            .is_some_and(|created_at| observed_at <= created_at)
        {
            return StorageTelemetry::unavailable(
                configured_bytes,
                StorageTelemetryCoverage::Unavailable,
                backing,
            );
        }
        let used_percent = (capacity.value != 0)
            .then(|| (used.value as f64 / capacity.value as f64 * 100.0).clamp(0.0, 100.0));
        StorageTelemetry {
            configured_bytes,
            coverage: if now.saturating_sub(observed_at) > STALE_AFTER_SECONDS {
                StorageTelemetryCoverage::Stale
            } else {
                StorageTelemetryCoverage::Exact
            },
            used_bytes: Some(used.value),
            capacity_bytes: Some(capacity.value),
            available_bytes: Some(available.value),
            available_inodes: inodes.and_then(|sample| sample.available(identity, now)),
            observed_at: Some(observed_at),
            used_percent,
            pressure: used_percent.map(storage_pressure),
            backing,
        }
    }

    #[cfg(test)]
    pub(super) fn with_usage(samples: &[(&str, u64)]) -> Self {
        let sample = |value| {
            Some(Sample {
                value,
                observed_at: 1_000,
            })
        };
        Self {
            enabled: true,
            volumes: samples
                .iter()
                .map(|(name, used)| {
                    (
                        (WORKSPACE_NAMESPACE.to_owned(), (*name).to_owned()),
                        VolumeSamples {
                            bytes: [sample(*used), sample(100), sample(100 - *used)],
                            inodes: None,
                        },
                    )
                })
                .collect(),
        }
    }
}

fn storage_pressure(used_percent: f64) -> StoragePressure {
    if used_percent >= CRITICAL_PERCENT {
        StoragePressure::Critical
    } else if used_percent >= WARNING_PERCENT {
        StoragePressure::Warning
    } else {
        StoragePressure::Normal
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    value: u64,
    observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StorageIdentity {
    key: (String, String),
    created_at: Option<i64>,
}

impl StorageIdentity {
    pub(super) fn from_claim(claim: &PersistentVolumeClaim) -> Option<Self> {
        Some(Self {
            key: (
                claim.metadata.namespace.clone()?,
                claim.metadata.name.clone()?,
            ),
            created_at: claim
                .metadata
                .creation_timestamp
                .as_ref()
                .map(|time| time.0.as_second()),
        })
    }
}

type VolumeMetrics = BTreeMap<(String, String), VolumeSamples>;

#[derive(Default)]
struct VolumeSamples {
    bytes: [Option<Sample>; 3],
    inodes: Option<InodeObservation>,
}

impl VolumeSamples {
    fn record_inode(
        &mut self,
        index: usize,
        source: &BTreeMap<String, String>,
        timestamp: f64,
        value: &str,
    ) {
        if let Some(old) = &self.inodes {
            if timestamp < old.timestamp {
                return;
            }
            if timestamp > old.timestamp {
                self.inodes = None;
            }
        }
        let scrape = self.inodes.get_or_insert_with(|| InodeObservation {
            timestamp,
            source: source.clone(),
            counts: [None; 2],
            invalid: false,
        });
        let slot = &mut scrape.counts[index];
        let count = value
            .parse::<f64>()
            .ok()
            .filter(|v| (0.0..u64::MAX as f64).contains(v) && v.fract() == 0.0)
            .map(|v| v as u64);
        scrape.invalid |=
            source != &scrape.source || count.is_none() || (slot.is_some() && *slot != count);
        *slot = count;
    }
}

// Keep the newest scrape as a unit, including incomplete or invalid scrapes.
// A later free=0 must never inherit an older positive total.
struct InodeObservation {
    timestamp: f64,
    source: BTreeMap<String, String>,
    counts: [Option<u64>; 2],
    invalid: bool,
}

impl InodeObservation {
    fn available(&self, identity: &StorageIdentity, now: i64) -> Option<u64> {
        let [Some(total), Some(free)] = self.counts else {
            return None;
        };
        let age = now as f64 - self.timestamp;
        // Drivers without inode accounting may report zero for both gauges.
        (!self.invalid
            && total > 0
            && free <= total
            && (0.0..=STALE_AFTER_SECONDS as f64).contains(&age)
            && identity
                .created_at
                .is_none_or(|created| self.timestamp.floor() > created as f64))
        .then_some(free)
    }
}

#[derive(Debug, Error)]
enum StorageMetricError {
    #[error("Prometheus request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Prometheus returned HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("Prometheus response exceeds the configured size limit")]
    ResponseTooLarge,
    #[error("Prometheus response is invalid")]
    InvalidResponse,
}

fn query_url(mut url: Url) -> Url {
    let path = format!("{}/api/v1/query", url.path().trim_end_matches('/'));
    url.set_path(&path);
    // Range vectors report actual sample timestamps, unlike instant vectors.
    let query = format!(
        r#"{{__name__=~"{}",namespace="{WORKSPACE_NAMESPACE}"}}[2m]"#,
        METRICS.join("|")
    );
    url.query_pairs_mut().append_pair("query", &query);
    url
}

async fn fetch(
    client: &Client,
    url: &Url,
    observability: &Observability,
) -> Result<VolumeMetrics, StorageMetricError> {
    let request = observability.begin_upstream(UpstreamKind::Prometheus);
    let mut response = client.get(url.clone()).send().await?;
    if !response.status().is_success() {
        return Err(StorageMetricError::Http(response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(StorageMetricError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let parsed = parse_response(&body)?;
    request.success();
    Ok(parsed)
}

#[derive(Deserialize)]
struct QueryResponse {
    status: String,
    data: QueryData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueryData {
    result_type: String,
    result: Vec<QuerySamples>,
}

#[derive(Deserialize)]
struct QuerySamples {
    metric: QueryLabels,
    values: Vec<(f64, String)>,
}

#[derive(Deserialize)]
struct QueryLabels {
    #[serde(rename = "__name__")]
    name: String,
    namespace: String,
    persistentvolumeclaim: String,
    // Compare every remaining scrape label, including job, instance and replica.
    #[serde(flatten)]
    source: BTreeMap<String, String>,
}

fn parse_response(body: &[u8]) -> Result<VolumeMetrics, StorageMetricError> {
    let response: QueryResponse =
        serde_json::from_slice(body).map_err(|_| StorageMetricError::InvalidResponse)?;
    if response.status != "success" || response.data.result_type != "matrix" {
        return Err(StorageMetricError::InvalidResponse);
    }
    let mut volumes = VolumeMetrics::new();
    for item in response.data.result {
        let labels = item.metric;
        let Some(metric) = METRICS.iter().position(|name| *name == labels.name) else {
            continue;
        };
        if labels.namespace != WORKSPACE_NAMESPACE {
            continue;
        }
        let samples = volumes
            .entry((labels.namespace, labels.persistentvolumeclaim))
            .or_default();
        let Some(observation) = samples.bytes.get_mut(metric) else {
            let index = metric - samples.bytes.len();
            for (timestamp, value) in item.values.into_iter().rev() {
                samples.record_inode(index, &labels.source, timestamp, &value);
            }
            continue;
        };
        for (timestamp, value) in item.values {
            let Some(value) = value
                .parse::<f64>()
                .ok()
                .filter(|value| (0.0..=u64::MAX as f64).contains(value))
            else {
                continue;
            };
            if (0.0..=i64::MAX as f64).contains(&timestamp) {
                let observed_at = timestamp.floor() as i64;
                if observation.is_none_or(|old| observed_at >= old.observed_at) {
                    *observation = Some(Sample {
                        value: value.round() as u64,
                        observed_at,
                    });
                }
            }
        }
    }
    Ok(volumes)
}

#[cfg(test)]
mod tests;
