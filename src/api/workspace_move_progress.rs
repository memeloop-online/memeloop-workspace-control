use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use k8s_openapi::api::core::v1::Pod;
use kube::{Api, Client, ResourceExt, api::LogParams};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::idempotency::unix_timestamp;
use crate::storage::{
    StorageMoveProgress, StorageMoveProgressStage, StorageShrinkOperation, StorageShrinkPhase,
};

const OBSERVE_EVERY: Duration = Duration::from_secs(30);
const KEEP_OBSERVATIONS: Duration = Duration::from_secs(300);

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceStorageMoveStatus {
    phase: StorageShrinkPhase,
    paused: bool,
    target_node: String,
    progress: Option<StorageMoveProgress>,
}

#[derive(Clone, Default)]
pub(super) struct MoveProgressCache(Arc<Mutex<HashMap<Uuid, Sample>>>);

struct Sample {
    uid: String,
    requested: Instant,
    progress: Option<StorageMoveProgress>,
}

impl MoveProgressCache {
    pub(super) fn workspace_status(
        &self,
        client: Option<&Client>,
        namespace: &str,
        operation: &StorageShrinkOperation,
    ) -> Option<WorkspaceStorageMoveStatus> {
        let target_node = operation.request.move_to.as_ref()?.node_name.clone();
        if operation.phase == StorageShrinkPhase::Reclaimed {
            return None;
        }
        Some(WorkspaceStorageMoveStatus {
            phase: operation.phase,
            paused: operation.move_paused(),
            target_node,
            progress: client.and_then(|client| self.observe(client, namespace, operation)),
        })
    }

    pub(super) fn observe(
        &self,
        client: &Client,
        namespace: &str,
        operation: &StorageShrinkOperation,
    ) -> Option<StorageMoveProgress> {
        if operation.request.move_to.is_none()
            || operation.move_paused()
            || !matches!(
                operation.phase,
                StorageShrinkPhase::Queued | StorageShrinkPhase::Copying
            )
        {
            return None;
        }
        let id = operation.id;
        // The online seed and the cutover switch both stream delta importer
        // records; only a snapshot seed or a full offline copy emits archive
        // records. Seed helpers are deleted before cutover; the recorded UID
        // and the transfer marker keep their records out of the later stage.
        let delta = format!("move-{}-delta-home-import", id.simple());
        let (importer, transfer) = if operation.helper_pod_uids.contains_key(&delta) {
            let transfer = delta_transfer(operation.phase, operation.move_seed_complete)?;
            (delta, transfer)
        } else if operation.move_seed_complete {
            return None;
        } else {
            (
                format!("move-{}-import", id.simple()),
                ObservedTransfer::Archive,
            )
        };
        let uid = operation.helper_pod_uids.get(&importer)?.clone();
        let now = Instant::now();
        let mut samples = self.0.lock().ok()?;
        samples.retain(|_, sample| now.duration_since(sample.requested) < KEEP_OBSERVATIONS);
        let progress = if let Some(sample) = samples.get(&id).filter(|sample| sample.uid == uid) {
            if now.duration_since(sample.requested) < OBSERVE_EVERY {
                return sample.progress;
            }
            sample.progress
        } else {
            None
        };
        samples.insert(
            id,
            Sample {
                uid: uid.clone(),
                requested: now,
                progress,
            },
        );
        drop(samples);

        let cache = self.clone();
        let pods = Api::<Pod>::namespaced(client.clone(), namespace);
        tokio::spawn(async move {
            let read = async {
                let logs = pods
                    .logs(
                        &importer,
                        &LogParams {
                            container: Some("migrate".into()),
                            tail_lines: Some(8),
                            limit_bytes: Some(4096),
                            ..Default::default()
                        },
                    )
                    .await
                    .ok()?;
                let progress = parse_progress(&logs, id, transfer, unix_timestamp().ok()?)?;
                // Log requests accept only a name. Verify the recorded UID after
                // the read, so a replacement between reads cannot publish a sample.
                let pod = pods.get_metadata_opt(&importer).await.ok()??;
                (pod.uid().as_deref() == Some(uid.as_str())).then_some(progress)
            };
            let Ok(Some(observed)) = tokio::time::timeout(Duration::from_secs(3), read).await
            else {
                return;
            };
            if let Ok(mut samples) = cache.0.lock()
                && let Some(sample) = samples.get_mut(&id)
                && sample.uid == uid
                && sample.requested == now
                && sample
                    .progress
                    .is_none_or(|previous| advanced(previous, observed))
            {
                sample.progress = Some(observed);
            }
        });
        progress
    }
}

fn advanced(previous: StorageMoveProgress, next: StorageMoveProgress) -> bool {
    next.stage >= previous.stage
        && next.archive_bytes >= previous.archive_bytes
        && (next.stage > previous.stage
            || next.archive_bytes > previous.archive_bytes
            || next.transferred_bytes > previous.transferred_bytes
            || next.scanned_entries > previous.scanned_entries)
}

fn delta_transfer(phase: StorageShrinkPhase, seeded: bool) -> Option<ObservedTransfer> {
    match phase {
        StorageShrinkPhase::Queued if !seeded => Some(ObservedTransfer::Seed),
        StorageShrinkPhase::Copying => Some(ObservedTransfer::Switch),
        _ => None,
    }
}

/// Which live transfer a helper Pod's log belongs to. A seed helper is
/// deleted before cutover, so its records must not surface as switch progress.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ObservedTransfer {
    Archive,
    Seed,
    Switch,
}

impl ObservedTransfer {
    fn delta_marker(self) -> Option<&'static str> {
        match self {
            Self::Archive => None,
            Self::Seed => Some("seed"),
            Self::Switch => Some("switch"),
        }
    }
}

fn parse_progress(
    logs: &str,
    id: Uuid,
    transfer: ObservedTransfer,
    observed_at: i64,
) -> Option<StorageMoveProgress> {
    match transfer.delta_marker() {
        None => parse_archive_progress(logs, id, observed_at),
        Some(marker) => parse_delta_progress(logs, id, marker, observed_at),
    }
}

#[derive(Deserialize)]
struct TransferRecord<'a> {
    event: &'a str,
    operation_id: Uuid,
    role: &'a str,
    stage: &'a str,
    archive_bytes: u64,
}

fn parse_archive_progress(logs: &str, id: Uuid, observed_at: i64) -> Option<StorageMoveProgress> {
    logs.lines().rev().find_map(|line| {
        let record = serde_json::from_str::<TransferRecord<'_>>(line).ok()?;
        if record.event != "storage_move_progress"
            || record.operation_id != id
            || record.role != "import"
        {
            return None;
        }
        let stage = match record.stage {
            "home-archive" | "home-sockets" => StorageMoveProgressStage::Home,
            "temporary-archive" | "temporary-sockets" => StorageMoveProgressStage::Temporary,
            "close" | "home-verify" | "temporary-verify" | "complete" => {
                StorageMoveProgressStage::Verifying
            }
            _ => return None,
        };
        Some(StorageMoveProgress {
            stage,
            archive_bytes: record.archive_bytes,
            observed_at,
            transferred_bytes: None,
            bytes_per_second: None,
            scanned_entries: None,
            elapsed_ms: None,
        })
    })
}

#[derive(Deserialize)]
struct DeltaRecord<'a> {
    event: &'a str,
    operation_id: Uuid,
    role: &'a str,
    volume: &'a str,
    transfer: &'a str,
    stage: &'a str,
    #[serde(default)]
    elapsed_ms: Option<u64>,
    #[serde(default)]
    transferred_bytes: Option<u64>,
    #[serde(default)]
    bytes_per_second: Option<u64>,
    #[serde(default)]
    scanned_entries: Option<u64>,
}

fn parse_delta_progress(
    logs: &str,
    id: Uuid,
    transfer: &str,
    observed_at: i64,
) -> Option<StorageMoveProgress> {
    logs.lines().rev().find_map(|line| {
        let record = serde_json::from_str::<DeltaRecord<'_>>(line).ok()?;
        if record.event != "storage_delta_progress"
            || record.operation_id != id
            || record.role != "import"
            || record.volume != "home"
            || record.transfer != transfer
        {
            return None;
        }
        let stage = match record.stage {
            "connect" => StorageMoveProgressStage::DeltaConnect,
            "hardlinks" => StorageMoveProgressStage::DeltaHardlinks,
            "rsync" => StorageMoveProgressStage::DeltaRsync,
            "sync" => StorageMoveProgressStage::DeltaSync,
            "proof" | "completed" => StorageMoveProgressStage::DeltaProof,
            _ => return None,
        };
        Some(StorageMoveProgress {
            stage,
            // A live delta streams the rsync protocol, not an archive.
            archive_bytes: 0,
            observed_at,
            transferred_bytes: record.transferred_bytes,
            bytes_per_second: record.bytes_per_second,
            scanned_entries: record.scanned_entries,
            elapsed_ms: record.elapsed_ms,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_delta_is_not_a_seed_and_repeated_samples_are_not_progress() {
        assert!(
            delta_transfer(StorageShrinkPhase::Copying, false) == Some(ObservedTransfer::Switch)
        );
        assert!(delta_transfer(StorageShrinkPhase::Queued, true).is_none());
        let mut sample = StorageMoveProgress {
            stage: StorageMoveProgressStage::Home,
            archive_bytes: 42,
            observed_at: 1,
            transferred_bytes: None,
            bytes_per_second: None,
            scanned_entries: None,
            elapsed_ms: None,
        };
        let first = sample;
        sample.observed_at = 2;
        assert!(!advanced(first, sample));
        sample.archive_bytes = 41;
        assert!(!advanced(first, sample));
        sample.archive_bytes = 43;
        assert!(advanced(first, sample));
    }

    #[test]
    fn shows_latest_importer_record_for_this_move() {
        let id = Uuid::now_v7();
        let logs = format!(
            "{{\"event\":\"storage_move_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"stage\":\"home-archive\",\"archive_bytes\":12}}\n\
             {{\"event\":\"storage_move_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"stage\":\"temporary-archive\",\"archive_bytes\":34}}\n\
             {{\"event\":\"storage_move_progress\",\"operation_id\":\"{id}\",\"role\":\"export\",\"stage\":\"close\",\"archive_bytes\":60}}\n\
             {{\"role\":\"import\",\"stage\":\"temporary-archive\",\"reason\":\"invalid-value\"}}"
        );
        assert_eq!(
            parse_progress(&logs, id, ObservedTransfer::Archive, 100),
            Some(StorageMoveProgress {
                stage: StorageMoveProgressStage::Temporary,
                archive_bytes: 34,
                observed_at: 100,
                transferred_bytes: None,
                bytes_per_second: None,
                scanned_entries: None,
                elapsed_ms: None,
            })
        );
        assert_eq!(
            parse_progress(&logs, Uuid::now_v7(), ObservedTransfer::Archive, 100),
            None
        );
    }

    #[test]
    fn shows_latest_delta_record_only_for_the_live_transfer() {
        let id = Uuid::now_v7();
        let logs = format!(
            "{{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"seed\",\"stage\":\"connect\",\"elapsed_ms\":4}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"seed\",\"stage\":\"hardlinks\",\"elapsed_ms\":40,\"scanned_entries\":128}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"export\",\"volume\":\"home\",\"transfer\":\"seed\",\"stage\":\"rsync\",\"elapsed_ms\":50,\"transferred_bytes\":2048,\"bytes_per_second\":41}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"temporary\",\"transfer\":\"seed\",\"stage\":\"rsync\",\"elapsed_ms\":55,\"transferred_bytes\":99,\"bytes_per_second\":2}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"switch\",\"stage\":\"rsync\",\"elapsed_ms\":7,\"transferred_bytes\":2048,\"bytes_per_second\":292}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"switch\",\"stage\":\"completed\",\"elapsed_ms\":9}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"stage\":\"rsync\",\"elapsed_ms\":1}}"
        );
        assert_eq!(
            parse_progress(&logs, id, ObservedTransfer::Seed, 100),
            Some(StorageMoveProgress {
                stage: StorageMoveProgressStage::DeltaHardlinks,
                archive_bytes: 0,
                observed_at: 100,
                transferred_bytes: None,
                bytes_per_second: None,
                scanned_entries: Some(128),
                elapsed_ms: Some(40),
            })
        );
        assert_eq!(
            parse_progress(&logs, id, ObservedTransfer::Switch, 100),
            Some(StorageMoveProgress {
                stage: StorageMoveProgressStage::DeltaProof,
                archive_bytes: 0,
                observed_at: 100,
                transferred_bytes: None,
                bytes_per_second: None,
                scanned_entries: None,
                elapsed_ms: Some(9),
            })
        );
        assert_eq!(
            parse_progress(&logs, Uuid::now_v7(), ObservedTransfer::Switch, 100),
            None
        );
    }

    #[test]
    fn delta_transfer_carries_bytes_rate_and_scan_counts() {
        let id = Uuid::now_v7();
        let logs = format!(
            "{{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"switch\",\"stage\":\"rsync\",\"elapsed_ms\":10,\"transferred_bytes\":1024,\"bytes_per_second\":102}}\n\
             {{\"event\":\"storage_delta_progress\",\"operation_id\":\"{id}\",\"role\":\"import\",\"volume\":\"home\",\"transfer\":\"switch\",\"stage\":\"rsync\",\"elapsed_ms\":20,\"transferred_bytes\":2048,\"bytes_per_second\":102}}"
        );
        assert_eq!(
            parse_progress(&logs, id, ObservedTransfer::Switch, 100),
            Some(StorageMoveProgress {
                stage: StorageMoveProgressStage::DeltaRsync,
                archive_bytes: 0,
                observed_at: 100,
                transferred_bytes: Some(2048),
                bytes_per_second: Some(102),
                scanned_entries: None,
                elapsed_ms: Some(20),
            })
        );
    }
}
