use sqlx::{PgConnection, Row, SqliteConnection};
use uuid::Uuid;

use crate::{
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::{Workspace, WorkspaceAction, WorkspaceObservation, WorkspaceState},
};

use super::{
    Database, StorageError,
    workspace_store::{decode_postgres, decode_sqlite, select_workspace_sql},
};

#[cfg(test)]
mod tests;

impl Database {
    pub async fn request_workspace_action(
        &self,
        workspace_id: Uuid,
        action: WorkspaceAction,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Workspace, StorageError> {
        self.transition_workspace(
            workspace_id,
            None,
            StoredTransition::Action(action),
            actor_user_id,
            now,
        )
        .await?
        .ok_or(StorageError::WorkspaceNotFound)
    }

    /// Ignore an observation if a newer action superseded its Kubernetes snapshot.
    pub async fn record_workspace_observation(
        &self,
        workspace_id: Uuid,
        expected_generation: u64,
        observation: WorkspaceObservation,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Option<Workspace>, StorageError> {
        self.transition_workspace(
            workspace_id,
            Some(expected_generation),
            StoredTransition::Observation(observation),
            actor_user_id,
            now,
        )
        .await
    }

    pub async fn mark_workspace_failed_if_generation(
        &self,
        workspace_id: Uuid,
        expected_generation: u64,
        now: i64,
    ) -> Result<bool, StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let Some(row) = sqlx::query(&select_workspace_sql("?1", "?2"))
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_optional(&mut *transaction)
                    .await?
                else {
                    return Ok(false);
                };
                let mut workspace = decode_sqlite(row, installation_id)?;
                if workspace.generation != expected_generation
                    || workspace
                        .state
                        .observe(WorkspaceObservation::Failed)
                        .is_err()
                {
                    return Ok(false);
                }
                let actor_user_id = workspace.owner_id;
                apply_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    StoredTransition::Observation(WorkspaceObservation::Failed),
                    None,
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
                Ok(true)
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let Some(row) =
                    sqlx::query(&format!("{} FOR UPDATE", select_workspace_sql("$1", "$2")))
                        .bind(installation_id.as_str())
                        .bind(workspace_id.to_string())
                        .fetch_optional(&mut *transaction)
                        .await?
                else {
                    return Ok(false);
                };
                let mut workspace = decode_postgres(row, installation_id)?;
                if workspace.generation != expected_generation
                    || workspace
                        .state
                        .observe(WorkspaceObservation::Failed)
                        .is_err()
                {
                    return Ok(false);
                }
                let actor_user_id = workspace.owner_id;
                apply_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    StoredTransition::Observation(WorkspaceObservation::Failed),
                    None,
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
                Ok(true)
            }
        }
    }

    async fn transition_workspace(
        &self,
        workspace_id: Uuid,
        expected_generation: Option<u64>,
        transition: StoredTransition,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<Option<Workspace>, StorageError> {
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
                let Some(row) = row else {
                    return if expected_generation.is_some() {
                        Ok(None)
                    } else {
                        Err(StorageError::WorkspaceNotFound)
                    };
                };
                let start_yaml = transition
                    .is_start()
                    .then(|| row.try_get::<String, _>("template_snapshot_yaml"))
                    .transpose()?;
                let mut workspace = decode_sqlite(row, installation_id)?;
                if expected_generation.is_some_and(|expected| workspace.generation != expected) {
                    return Ok(None);
                }
                apply_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    transition,
                    start_yaml.as_deref(),
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
                Ok(Some(workspace))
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
                let Some(row) = row else {
                    return if expected_generation.is_some() {
                        Ok(None)
                    } else {
                        Err(StorageError::WorkspaceNotFound)
                    };
                };
                let start_yaml = transition
                    .is_start()
                    .then(|| row.try_get::<String, _>("template_snapshot_yaml"))
                    .transpose()?;
                let mut workspace = decode_postgres(row, installation_id)?;
                if expected_generation.is_some_and(|expected| workspace.generation != expected) {
                    return Ok(None);
                }
                apply_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    transition,
                    start_yaml.as_deref(),
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
                Ok(Some(workspace))
            }
        }
    }
}

#[derive(Clone, Copy)]
enum StoredTransition {
    Action(WorkspaceAction),
    Observation(WorkspaceObservation),
}

impl StoredTransition {
    fn next_state(self, state: WorkspaceState) -> Result<WorkspaceState, StorageError> {
        match self {
            Self::Action(action) => Ok(state.request(action)?),
            Self::Observation(observation) => Ok(state.observe(observation)?),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Action(action) => action.as_str(),
            Self::Observation(observation) => observation.as_str(),
        }
    }

    fn enqueues_reconcile(self) -> bool {
        matches!(self, Self::Action(_))
    }

    fn is_start(self) -> bool {
        matches!(self, Self::Action(WorkspaceAction::Start))
    }

    fn confirms_deletion(self) -> bool {
        matches!(self, Self::Observation(WorkspaceObservation::Deleted))
    }
}

// Only the Start action supplies YAML. A Start from Failed is recovery, not
// the normal stopped-to-starting transition that consumes a pending choice.
fn buildkit_start_snapshot(
    state: WorkspaceState,
    template: &mut WorkspaceTemplateSpec,
    start_yaml: Option<&str>,
) -> Result<Option<String>, StorageError> {
    let (WorkspaceState::Stopped, Some(yaml), Some(enabled)) =
        (state, start_yaml, template.buildkit_on_start)
    else {
        return Ok(None);
    };
    let mut snapshot =
        WorkspaceTemplateDocument::parse(yaml).map_err(|_| StorageError::InvalidWorkspace)?;
    snapshot.spec.buildkit = enabled;
    snapshot.spec.buildkit_on_start = None;
    let yaml = snapshot
        .to_yaml()
        .map_err(|_| StorageError::InvalidWorkspace)?;
    *template = snapshot.spec;
    Ok(Some(yaml))
}

async fn apply_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    transition: StoredTransition,
    start_yaml: Option<&str>,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    if matches!(transition, StoredTransition::Action(_)) {
        super::workspace_storage_shrink::guard_sqlite(connection, installation_id, workspace.id)
            .await?;
    }
    let prior_state = workspace.state;
    let prior_generation = workspace.generation;
    let snapshot = buildkit_start_snapshot(prior_state, &mut workspace.template, start_yaml)?;
    workspace.state = transition.next_state(prior_state)?;
    if transition.enqueues_reconcile() {
        workspace.generation = workspace
            .generation
            .checked_add(1)
            .ok_or(StorageError::InvalidWorkspace)?;
    }
    workspace.updated_at = now;
    let affected = sqlx::query("UPDATE workspaces SET state = ?1, generation = ?2, updated_at = ?3, template_snapshot_yaml = COALESCE(?4, template_snapshot_yaml) WHERE installation_id = ?5 AND id = ?6 AND state = ?7 AND generation = ?8")
        .bind(workspace.state.as_str()).bind(as_i64(workspace.generation)?).bind(now).bind(snapshot)
        .bind(installation_id).bind(workspace.id.to_string()).bind(prior_state.as_str())
        .bind(as_i64(prior_generation)?)
        .execute(&mut *connection).await?.rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspaceNotFound);
    }
    job_and_audit_sqlite(
        connection,
        installation_id,
        workspace,
        transition,
        actor,
        now,
    )
    .await?;
    if transition.confirms_deletion() {
        scrub_deleted_sqlite(connection, installation_id, workspace, now).await?;
    }
    Ok(())
}

async fn apply_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    transition: StoredTransition,
    start_yaml: Option<&str>,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    if matches!(transition, StoredTransition::Action(_)) {
        super::workspace_storage_shrink::guard_postgres(connection, installation_id, workspace.id)
            .await?;
    }
    let prior_state = workspace.state;
    let prior_generation = workspace.generation;
    let snapshot = buildkit_start_snapshot(prior_state, &mut workspace.template, start_yaml)?;
    workspace.state = transition.next_state(prior_state)?;
    if transition.enqueues_reconcile() {
        workspace.generation = workspace
            .generation
            .checked_add(1)
            .ok_or(StorageError::InvalidWorkspace)?;
    }
    workspace.updated_at = now;
    let affected = sqlx::query("UPDATE workspaces SET state = $1, generation = $2, updated_at = $3, template_snapshot_yaml = COALESCE($4, template_snapshot_yaml) WHERE installation_id = $5 AND id = $6 AND state = $7 AND generation = $8")
        .bind(workspace.state.as_str()).bind(as_i64(workspace.generation)?).bind(now).bind(snapshot)
        .bind(installation_id).bind(workspace.id.to_string()).bind(prior_state.as_str())
        .bind(as_i64(prior_generation)?)
        .execute(&mut *connection).await?.rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspaceNotFound);
    }
    job_and_audit_postgres(
        connection,
        installation_id,
        workspace,
        transition,
        actor,
        now,
    )
    .await?;
    if transition.confirms_deletion() {
        scrub_deleted_postgres(connection, installation_id, workspace, now).await?;
    }
    Ok(())
}

async fn scrub_deleted_sqlite(
    connection: &mut SqliteConnection,
    installation: &str,
    workspace: &Workspace,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspace_tombstones (installation_id, workspace_id, organization_id, deleted_at) VALUES (?1, ?2, ?3, ?4)").bind(installation).bind(workspace.id.to_string()).bind(workspace.organization_id.to_string()).bind(now).execute(&mut *connection).await?;
    sqlx::query("DELETE FROM injection_items WHERE installation_id = ?1 AND scope = 'workspace' AND scope_id = ?2").bind(installation).bind(workspace.id.to_string()).execute(&mut *connection).await?;
    sqlx::query(
        "DELETE FROM workspace_ssh_identities WHERE installation_id = ?1 AND workspace_id = ?2",
    )
    .bind(installation)
    .bind(workspace.id.to_string())
    .execute(&mut *connection)
    .await?;
    sqlx::query("DELETE FROM web_shell_tickets WHERE installation_id = ?1 AND workspace_id = ?2")
        .bind(installation)
        .bind(workspace.id.to_string())
        .execute(&mut *connection)
        .await?;
    sqlx::query("UPDATE audit_log SET actor_user_id = NULL, metadata_json = '{}' WHERE installation_id = ?1 AND workspace_id = ?2").bind(installation).bind(workspace.id.to_string()).execute(&mut *connection).await?;
    sqlx::query(
        "DELETE FROM workspaces WHERE installation_id = ?1 AND id = ?2 AND state = 'deleted'",
    )
    .bind(installation)
    .bind(workspace.id.to_string())
    .execute(connection)
    .await?;
    Ok(())
}

async fn scrub_deleted_postgres(
    connection: &mut PgConnection,
    installation: &str,
    workspace: &Workspace,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspace_tombstones (installation_id, workspace_id, organization_id, deleted_at) VALUES ($1, $2, $3, $4)").bind(installation).bind(workspace.id.to_string()).bind(workspace.organization_id.to_string()).bind(now).execute(&mut *connection).await?;
    sqlx::query("DELETE FROM injection_items WHERE installation_id = $1 AND scope = 'workspace' AND scope_id = $2").bind(installation).bind(workspace.id.to_string()).execute(&mut *connection).await?;
    sqlx::query(
        "DELETE FROM workspace_ssh_identities WHERE installation_id = $1 AND workspace_id = $2",
    )
    .bind(installation)
    .bind(workspace.id.to_string())
    .execute(&mut *connection)
    .await?;
    sqlx::query("DELETE FROM web_shell_tickets WHERE installation_id = $1 AND workspace_id = $2")
        .bind(installation)
        .bind(workspace.id.to_string())
        .execute(&mut *connection)
        .await?;
    sqlx::query("UPDATE audit_log SET actor_user_id = NULL, metadata_json = '{}' WHERE installation_id = $1 AND workspace_id = $2").bind(installation).bind(workspace.id.to_string()).execute(&mut *connection).await?;
    sqlx::query(
        "DELETE FROM workspaces WHERE installation_id = $1 AND id = $2 AND state = 'deleted'",
    )
    .bind(installation)
    .bind(workspace.id.to_string())
    .execute(connection)
    .await?;
    Ok(())
}

async fn job_and_audit_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    transition: StoredTransition,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    if transition.enqueues_reconcile() {
        sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES (?1, ?2, 'reconcile_workspace', ?3, ?4, 'pending', ?5, NULL, NULL, 0, ?5, ?5)")
            .bind(Uuid::now_v7().to_string()).bind(installation_id).bind(workspace.id.to_string())
            .bind(serde_json::json!({"generation": workspace.generation, "action": transition.as_str()}).to_string())
            .bind(now).execute(&mut *connection).await?;
    }
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7)")
        .bind(Uuid::now_v7().to_string()).bind(installation_id).bind(actor.to_string())
        .bind(workspace.organization_id.to_string()).bind(workspace.id.to_string())
        .bind(format!("workspace.{}", transition.as_str())).bind(now).execute(&mut *connection).await?;
    super::workspace_events::insert_sqlite(
        connection,
        installation_id,
        workspace,
        Some(transition.as_str()),
        now,
    )
    .await?;
    Ok(())
}

async fn job_and_audit_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
    transition: StoredTransition,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    if transition.enqueues_reconcile() {
        sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1, $2, 'reconcile_workspace', $3, $4, 'pending', $5, NULL, NULL, 0, $5, $5)")
            .bind(Uuid::now_v7().to_string()).bind(installation_id).bind(workspace.id.to_string())
            .bind(serde_json::json!({"generation": workspace.generation, "action": transition.as_str()}).to_string())
            .bind(now).execute(&mut *connection).await?;
    }
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, $6, '{}', $7)")
        .bind(Uuid::now_v7().to_string()).bind(installation_id).bind(actor.to_string())
        .bind(workspace.organization_id.to_string()).bind(workspace.id.to_string())
        .bind(format!("workspace.{}", transition.as_str())).bind(now).execute(&mut *connection).await?;
    super::workspace_events::insert_postgres(
        connection,
        installation_id,
        workspace,
        Some(transition.as_str()),
        now,
    )
    .await?;
    Ok(())
}

fn as_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::InvalidWorkspace)
}
