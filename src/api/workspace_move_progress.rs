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
        // Only the snapshot copy and a full offline copy emit archive records.
        // Cutover runs a separate delta transfer; don't show old archive bytes then.
        if operation.request.move_to.is_none()
            || operation.move_paused()
            || operation.move_seed_complete
            || !matches!(
                operation.phase,
                StorageShrinkPhase::Queued | StorageShrinkPhase::Copying
            )
        {
            return None;
        }
        let id = operation.id;
        let importer = format!("move-{}-import", id.simple());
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
                let progress = parse_progress(&logs, id, unix_timestamp().ok()?)?;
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
                && sample.progress.is_none_or(|previous| {
                    observed.stage >= previous.stage
                        && observed.archive_bytes >= previous.archive_bytes
                        && (observed.stage, observed.archive_bytes)
                            != (previous.stage, previous.archive_bytes)
                })
            {
                sample.progress = Some(observed);
            }
        });
        progress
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

fn parse_progress(logs: &str, id: Uuid, observed_at: i64) -> Option<StorageMoveProgress> {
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
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            parse_progress(&logs, id, 100),
            Some(StorageMoveProgress {
                stage: StorageMoveProgressStage::Temporary,
                archive_bytes: 34,
                observed_at: 100,
            })
        );
        assert_eq!(parse_progress(&logs, Uuid::now_v7(), 100), None);
    }
}
