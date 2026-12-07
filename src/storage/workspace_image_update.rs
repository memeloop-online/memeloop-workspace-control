use sqlx::{PgConnection, Row, SqliteConnection};
use uuid::Uuid;

use crate::{
    templates::WorkspaceTemplateDocument,
    workspaces::{Workspace, WorkspaceState},
};

use super::{
    Database, StorageError,
    image_policy_store::IMAGE_CONTRACT_VERSION,
    workspace_store::{decode_postgres, decode_sqlite, select_workspace_sql},
};

#[derive(Clone, Copy)]
pub struct WorkspaceImageUpdate<'a> {
    pub image: &'a str,
    pub expected_generation: u64,
    pub restart: bool,
    pub codex_daemon_uid: Option<Option<u32>>,
}

impl Database {
    /// Updates a stopped workspace's image settings or applies them on explicit restart.
    pub async fn update_workspace_image(
        &self,
        workspace_id: Uuid,
        settings: WorkspaceImageUpdate<'_>,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Workspace, StorageError> {
        validate_pinned_image(settings.image)?;
        let update = ImageUpdate {
            settings,
            actor_user_id,
            now,
        };
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let row = sqlx::query(&select_workspace_sql("?1", "?2"))
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_optional(&mut *transaction)
                    .await?;
                let row = row.ok_or(StorageError::WorkspaceNotFound)?;
                let snapshot_yaml: String = row.try_get("template_snapshot_yaml")?;
                let mut workspace = decode_sqlite(row, installation_id)?;
                update_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    &snapshot_yaml,
                    update,
                )
                .await?;
                transaction.commit().await?;
                Ok(workspace)
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let row = sqlx::query(&format!("{} FOR UPDATE", select_workspace_sql("$1", "$2")))
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_optional(&mut *transaction)
                    .await?;
                let row = row.ok_or(StorageError::WorkspaceNotFound)?;
                let snapshot_yaml: String = row.try_get("template_snapshot_yaml")?;
                let mut workspace = decode_postgres(row, installation_id)?;
                update_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    &snapshot_yaml,
                    update,
                )
                .await?;
                transaction.commit().await?;
                Ok(workspace)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ImageUpdate<'a> {
    settings: WorkspaceImageUpdate<'a>,
    actor_user_id: Uuid,
    now: i64,
}

impl ImageUpdate<'_> {
    fn required_state(self) -> WorkspaceState {
        if self.settings.restart {
            WorkspaceState::Ready
        } else {
            WorkspaceState::Stopped
        }
    }

    fn check_current(self, workspace: &Workspace) -> Result<(), StorageError> {
        (workspace.state == self.required_state()
            && workspace.generation == self.settings.expected_generation)
            .then_some(())
            .ok_or(StorageError::WorkspaceImageUpdateConflict)
    }

    fn enqueues_reconcile(self, workspace: &Workspace) -> bool {
        self.settings.restart || workspace.template.image != self.settings.image
    }
}

async fn update_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    update: ImageUpdate<'_>,
) -> Result<(), StorageError> {
    super::workspace_storage_shrink::guard_sqlite(connection, installation_id, workspace.id)
        .await?;
    update.check_current(workspace)?;
    if update.settings.restart {
        super::workspace_storage_growth::guard_sqlite(connection, installation_id, workspace.id)
            .await?;
    }
    ensure_image_allowed_sqlite(connection, installation_id, update.settings.image).await?;
    let reconcile = update.enqueues_reconcile(workspace);
    let snapshot_yaml = apply_image(workspace, snapshot_yaml, update)?;
    let affected = sqlx::query("UPDATE workspaces SET image = ?1, template_snapshot_yaml = ?2, generation = ?3, updated_at = ?4, state = ?5 WHERE installation_id = ?6 AND id = ?7 AND state = ?8 AND generation = ?9")
        .bind(update.settings.image)
        .bind(snapshot_yaml)
        .bind(as_i64(workspace.generation)?)
        .bind(update.now)
        .bind(workspace.state.as_str())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(update.required_state().as_str())
        .bind(as_i64(update.settings.expected_generation)?)
        .execute(&mut *connection)
        .await?
        .rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspaceImageUpdateConflict);
    }
    record_side_effects_sqlite(connection, installation_id, workspace, update, reconcile).await
}

async fn update_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    update: ImageUpdate<'_>,
) -> Result<(), StorageError> {
    super::workspace_storage_shrink::guard_postgres(connection, installation_id, workspace.id)
        .await?;
    update.check_current(workspace)?;
    if update.settings.restart {
        super::workspace_storage_growth::guard_postgres(connection, installation_id, workspace.id)
            .await?;
    }
    ensure_image_allowed_postgres(connection, installation_id, update.settings.image).await?;
    let reconcile = update.enqueues_reconcile(workspace);
    let snapshot_yaml = apply_image(workspace, snapshot_yaml, update)?;
    let affected = sqlx::query("UPDATE workspaces SET image = $1, template_snapshot_yaml = $2, generation = $3, updated_at = $4, state = $5 WHERE installation_id = $6 AND id = $7 AND state = $8 AND generation = $9")
        .bind(update.settings.image)
        .bind(snapshot_yaml)
        .bind(as_i64(workspace.generation)?)
        .bind(update.now)
        .bind(workspace.state.as_str())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(update.required_state().as_str())
        .bind(as_i64(update.settings.expected_generation)?)
        .execute(&mut *connection)
        .await?
        .rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspaceImageUpdateConflict);
    }
    record_side_effects_postgres(connection, installation_id, workspace, update, reconcile).await
}

async fn ensure_image_allowed_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    image: &str,
) -> Result<(), StorageError> {
    let allowed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_policies WHERE installation_id = ?1 AND image = ?2 AND enabled = 1 AND contract_version = ?3")
        .bind(installation_id)
        .bind(image)
        .bind(i64::from(IMAGE_CONTRACT_VERSION))
        .fetch_one(&mut *connection)
        .await?;
    (allowed == 1)
        .then_some(())
        .ok_or(StorageError::ImageNotAllowed)
}

async fn ensure_image_allowed_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    image: &str,
) -> Result<(), StorageError> {
    let allowed = sqlx::query_scalar::<_, String>("SELECT image FROM image_policies WHERE installation_id = $1 AND image = $2 AND enabled = 1 AND contract_version = $3 FOR SHARE")
        .bind(installation_id)
        .bind(image)
        .bind(i64::from(IMAGE_CONTRACT_VERSION))
        .fetch_optional(&mut *connection)
        .await?;
    allowed.ok_or(StorageError::ImageNotAllowed).map(|_| ())
}

fn apply_image(
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    update: ImageUpdate<'_>,
) -> Result<String, StorageError> {
    let mut snapshot = WorkspaceTemplateDocument::parse(snapshot_yaml)
        .map_err(|_| StorageError::InvalidWorkspace)?;
    let new_image = update.settings.image;
    let same_digest = snapshot
        .spec
        .image
        .rsplit_once("@sha256:")
        .map(|(_, digest)| digest)
        == new_image.rsplit_once("@sha256:").map(|(_, digest)| digest);
    snapshot.spec.codex_daemon_uid = update.settings.codex_daemon_uid.unwrap_or({
        if same_digest {
            snapshot.spec.codex_daemon_uid
        } else {
            None
        }
    });
    snapshot.spec.image = new_image.to_owned();
    workspace.template.image = snapshot.spec.image.clone();
    workspace.template.codex_daemon_uid = snapshot.spec.codex_daemon_uid;
    if update.settings.restart {
        workspace.state = WorkspaceState::Restarting;
    }
    workspace.generation = workspace
        .generation
        .checked_add(1)
        .ok_or(StorageError::InvalidWorkspace)?;
    workspace.updated_at = update.now;
    snapshot
        .to_yaml()
        .map_err(|_| StorageError::InvalidTemplate)
}

async fn record_side_effects_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    update: ImageUpdate<'_>,
    reconcile: bool,
) -> Result<(), StorageError> {
    let now = update.now;
    if reconcile {
        sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES (?1, ?2, 'reconcile_workspace', ?3, ?4, 'pending', ?5, NULL, NULL, 0, ?5, ?5)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"generation": workspace.generation, "reason": "image_updated"}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    }
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'workspace.image_updated', ?6, ?7)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(update.actor_user_id.to_string())
        .bind(workspace.organization_id.to_string())
        .bind(workspace.id.to_string())
        .bind(image_audit_metadata(workspace))
        .bind(now)
        .execute(&mut *connection)
        .await?;
    super::workspace_events::insert_image_updated_sqlite(
        connection,
        installation_id,
        workspace,
        now,
    )
    .await
}

async fn record_side_effects_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
    update: ImageUpdate<'_>,
    reconcile: bool,
) -> Result<(), StorageError> {
    let now = update.now;
    if reconcile {
        sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1, $2, 'reconcile_workspace', $3, $4, 'pending', $5, NULL, NULL, 0, $5, $5)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"generation": workspace.generation, "reason": "image_updated"}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    }
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, 'workspace.image_updated', $6, $7)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(update.actor_user_id.to_string())
        .bind(workspace.organization_id.to_string())
        .bind(workspace.id.to_string())
        .bind(image_audit_metadata(workspace))
        .bind(now)
        .execute(&mut *connection)
        .await?;
    super::workspace_events::insert_image_updated_postgres(
        connection,
        installation_id,
        workspace,
        now,
    )
    .await
}

fn image_audit_metadata(workspace: &Workspace) -> String {
    serde_json::json!({
        "image": workspace.template.image,
        "codex_daemon_uid": workspace.template.codex_daemon_uid,
        "generation": workspace.generation,
        "restart": workspace.state == WorkspaceState::Restarting,
    })
    .to_string()
}

fn validate_pinned_image(image: &str) -> Result<(), StorageError> {
    if image.is_empty()
        || image != image.trim()
        || image.len() > 512
        || image.chars().any(char::is_whitespace)
    {
        return Err(StorageError::InvalidWorkspaceImageUpdate);
    }
    let Some((repository, digest)) = image.split_once("@sha256:") else {
        return Err(StorageError::InvalidWorkspaceImageUpdate);
    };
    if repository.is_empty()
        || repository.contains('@')
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(StorageError::InvalidWorkspaceImageUpdate);
    }
    Ok(())
}

fn as_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::InvalidWorkspace)
}

#[cfg(test)]
mod tests;
