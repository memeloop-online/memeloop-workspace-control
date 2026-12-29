use super::{
    StoragePressure, StorageTelemetry, StorageTelemetryCoverage, WorkspaceRuntimeStatus,
    ssh_endpoint_health::SshEndpointHealth,
};
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum Code {
    ContainerRestarting,
    MemoryHigh,
    SshTimeout,
    HomeInodesExhausted,
    TemporaryInodesExhausted,
    HomeFull,
    TemporaryFull,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    ViewEvents,
    InspectProcesses,
    Retry,
    ReviewStorage,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct Finding {
    code: Code,
    action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent: Option<f64>,
}

fn storage(code: Code, sample: &StorageTelemetry) -> Option<Finding> {
    match (sample.coverage, sample.pressure) {
        (StorageTelemetryCoverage::Exact, Some(StoragePressure::Critical)) => Some(Finding {
            code,
            action: Action::ReviewStorage,
            percent: sample.used_percent,
        }),
        _ => None,
    }
}

fn exhausted_inodes(code: Code, sample: &StorageTelemetry) -> Option<Finding> {
    (matches!(sample.coverage, StorageTelemetryCoverage::Exact)
        && sample.available_inodes == Some(0))
    .then_some(Finding {
        code,
        action: Action::ReviewStorage,
        percent: None,
    })
}

// These are independent observations in display order, not inferred causes.
impl WorkspaceRuntimeStatus {
    pub(super) fn diagnose(mut self) -> Self {
        let restarting = self
            .pods
            .iter()
            .flat_map(|pod| &pod.containers)
            .any(|c| c.state == "waiting" && c.reason.as_deref() == Some("CrashLoopBackOff"));
        let memory = self
            .metrics
            .iter()
            .filter(|m| m.container == "workspace")
            .filter_map(|m| m.memory_used_percent)
            .filter(|v| *v >= 95.0)
            .max_by(f64::total_cmp);
        self.diagnostics = [
            restarting.then_some(Finding {
                code: Code::ContainerRestarting,
                action: Action::ViewEvents,
                percent: None,
            }),
            memory.map(|percent| Finding {
                code: Code::MemoryHigh,
                action: Action::InspectProcesses,
                percent: Some(percent),
            }),
            (self.ssh_endpoint_health == SshEndpointHealth::Unavailable).then_some(Finding {
                code: Code::SshTimeout,
                action: Action::Retry,
                percent: None,
            }),
            exhausted_inodes(Code::HomeInodesExhausted, &self.persistent_storage),
            exhausted_inodes(Code::TemporaryInodesExhausted, &self.temporary_storage),
            storage(Code::HomeFull, &self.persistent_storage),
            storage(Code::TemporaryFull, &self.temporary_storage),
        ]
        .into_iter()
        .flatten()
        .collect();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::runtime::{PodMetric, StorageBacking, storage_metrics::StorageMetricsCache};

    #[test]
    fn simultaneous_observations_ignore_auxiliary_containers_and_stale_storage() {
        let mut disk = StorageMetricsCache::new(false).snapshot().telemetry(
            None,
            1024,
            StorageBacking::PersistentVolume,
            0,
        );
        disk.coverage = StorageTelemetryCoverage::Exact;
        disk.pressure = Some(StoragePressure::Critical);
        disk.used_percent = Some(96.0);
        let mut stale = disk.clone();
        stale.coverage = StorageTelemetryCoverage::Stale;
        let metric = |name: &str, percent| PodMetric {
            pod: "workspace-0".into(),
            container: name.into(),
            cpu: None,
            memory: None,
            memory_limit: None,
            memory_used_percent: percent,
            observed_at: None,
        };
        let mut status = WorkspaceRuntimeStatus {
            process_inspection_supported: true,
            diagnostics: vec![],
            allocated: Default::default(),
            persistent_storage: disk,
            temporary_storage: stale,
            metrics_available: true,
            node_name: None,
            ssh_endpoint_health: SshEndpointHealth::Unavailable,
            pods: vec![],
            metrics: vec![metric("workspace", Some(95.0)), metric("ttyd", Some(100.0))],
        }
        .diagnose();
        assert_eq!(
            serde_json::to_value(&status.diagnostics).unwrap(),
            serde_json::json!([
                {"code":"memory_high","action":"inspect_processes","percent":95.0},
                {"code":"ssh_timeout","action":"retry"},
                {"code":"home_full","action":"review_storage","percent":96.0}
            ])
        );
        status.metrics[0].memory_used_percent = None;
        status.ssh_endpoint_health = SshEndpointHealth::Unknown;
        status.persistent_storage.pressure = Some(StoragePressure::Normal);
        status.persistent_storage.used_percent = Some(5.0);
        status.persistent_storage.available_inodes = Some(0);
        status.temporary_storage.available_inodes = Some(0);
        status = status.diagnose();
        assert_eq!(
            serde_json::to_value(&status.diagnostics).unwrap(),
            serde_json::json!([{"code":"home_inodes_exhausted","action":"review_storage"}])
        );
        status.temporary_storage.coverage = StorageTelemetryCoverage::Exact;
        status.persistent_storage.available_inodes = Some(1);
        status = status.diagnose();
        assert_eq!(
            serde_json::to_value(&status.diagnostics).unwrap(),
            serde_json::json!([
                {"code":"temporary_inodes_exhausted","action":"review_storage"},
                {"code":"temporary_full","action":"review_storage","percent":96.0}
            ])
        );
        status.temporary_storage.coverage = StorageTelemetryCoverage::Stale;
        status.persistent_storage.coverage = StorageTelemetryCoverage::Unavailable;
        assert!(status.diagnose().diagnostics.is_empty());
    }
}
