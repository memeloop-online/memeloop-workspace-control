use uuid::Uuid;

use super::{Database, StorageError, workspace_stopped_update::StoppedUpdate};
use crate::workspaces::{MAX_VOLUME_GIB, Workspace};

impl Database {
    pub async fn update_stopped_workspace_temporary_storage(
        &self,
        workspace_id: Uuid,
        temporary_storage_gib: u64,
        expected_generation: u64,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Workspace, StorageError> {
        if !(1..=MAX_VOLUME_GIB).contains(&temporary_storage_gib) {
            return Err(StorageError::InvalidWorkspaceTemporaryStorage);
        }
        self.update_stopped_workspace(
            workspace_id,
            StoppedUpdate::Scratch(temporary_storage_gib),
            expected_generation,
            actor_user_id,
            now,
        )
        .await
    }
}
