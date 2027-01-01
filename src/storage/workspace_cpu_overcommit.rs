use uuid::Uuid;

use super::{Database, StorageError, workspace_stopped_update::StoppedUpdate};
use crate::workspaces::Workspace;

impl Database {
    pub async fn update_stopped_workspace_cpu_overcommit(
        &self,
        workspace_id: Uuid,
        cpu_overcommit_ratio: u16,
        expected_generation: u64,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Workspace, StorageError> {
        if cpu_overcommit_ratio == 0 {
            return Err(StorageError::InvalidCpuOvercommitRatio);
        }
        self.update_stopped_workspace(
            workspace_id,
            StoppedUpdate::Cpu(cpu_overcommit_ratio),
            expected_generation,
            actor_user_id,
            now,
        )
        .await
    }
}
