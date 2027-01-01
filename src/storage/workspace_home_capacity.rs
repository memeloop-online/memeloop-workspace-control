use uuid::Uuid;

use super::{Database, StorageError, workspace_stopped_update::StoppedUpdate};
use crate::workspaces::{MAX_VOLUME_GIB, Workspace};

impl Database {
    pub async fn correct_stopped_workspace_home_capacity(
        &self,
        workspace_id: Uuid,
        disk_gib: u64,
        expected_generation: u64,
        actor_user_id: Uuid,
        now: i64,
        claim_uid: &str,
    ) -> Result<Workspace, StorageError> {
        if !(1..=MAX_VOLUME_GIB).contains(&disk_gib) {
            return Err(StorageError::InvalidWorkspaceHomePvc);
        }
        self.update_stopped_workspace(
            workspace_id,
            StoppedUpdate::Home {
                disk_gib,
                claim_uid,
            },
            expected_generation,
            actor_user_id,
            now,
        )
        .await
    }
}
