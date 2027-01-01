use serde_json::{Value, json};
use sqlx::{Postgres, Row, Sqlite, Transaction};
use uuid::Uuid;

use super::{
    Database, StorageError, workspace_events, workspace_storage_growth, workspace_storage_shrink,
    workspace_store::{decode_postgres, decode_sqlite, select_workspace_sql},
};
use crate::{
    templates::WorkspaceTemplateDocument,
    workspaces::{Workspace, WorkspaceState},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(super) enum StoppedUpdate<'a> {
    Cpu(u16),
    Home { disk_gib: u64, claim_uid: &'a str },
    Scratch(u64),
}

impl StoppedUpdate<'_> {
    fn conflict(self) -> StorageError {
        match self {
            Self::Cpu(_) => StorageError::WorkspaceCpuOvercommitUpdateConflict,
            Self::Home { .. } => StorageError::WorkspaceHomePvcUpdateConflict,
            Self::Scratch(_) => StorageError::WorkspaceTemporaryStorageUpdateConflict,
        }
    }

    fn as_i64(self, value: u64) -> Result<i64, StorageError> {
        i64::try_from(value).map_err(|_| match self {
            Self::Cpu(_) => StorageError::InvalidWorkspace,
            Self::Home { .. } => StorageError::InvalidWorkspaceHomePvc,
            Self::Scratch(_) => StorageError::InvalidWorkspaceTemporaryStorage,
        })
    }

    fn apply(
        self,
        workspace: &mut Workspace,
        yaml: &str,
        expected_generation: u64,
        now: i64,
    ) -> Result<Applied, StorageError> {
        if workspace.state != WorkspaceState::Stopped || workspace.generation != expected_generation
        {
            return Err(self.conflict());
        }
        match self {
            Self::Home { .. } if workspace.home_volume_binding.is_some() => {
                return Err(self.conflict());
            }
            Self::Scratch(gib)
                if workspace.template.storage_policy.temporary_storage_gib == 0
                    || workspace
                        .scratch_volume_binding
                        .as_ref()
                        .is_some_and(|b| b.capacity_gib != gib) =>
            {
                return Err(self.conflict());
            }
            _ => {}
        }

        let mut snapshot =
            WorkspaceTemplateDocument::parse(yaml).map_err(|_| StorageError::InvalidWorkspace)?;
        let generation = workspace
            .generation
            .checked_add(1)
            .ok_or(StorageError::InvalidWorkspace)?;
        let template = &mut snapshot.spec;
        let (reason, metadata) = match self {
            Self::Cpu(ratio) => {
                let previous = template.cpu_overcommit_ratio;
                template.cpu_overcommit_ratio = Some(ratio);
                (
                    "cpu_overcommit_updated",
                    json!({
                        "previous_cpu_overcommit_ratio": previous,
                        "cpu_overcommit_ratio": ratio,
                        "generation": generation,
                    }),
                )
            }
            Self::Home {
                disk_gib,
                claim_uid,
            } => {
                let previous = template.resources.disk_gib;
                template.resources.disk_gib = disk_gib;
                (
                    "home_capacity_corrected",
                    json!({
                        "claim_uid": claim_uid,
                        "claim_name": format!("workspace-data-w-{}-0", workspace.short_id),
                        "previous_disk_gib": previous,
                        "disk_gib": disk_gib,
                        "generation": generation,
                    }),
                )
            }
            Self::Scratch(gib) => {
                let previous = template.storage_policy.temporary_storage_gib;
                template.storage_policy.temporary_storage_gib = gib;
                (
                    "temporary_storage_updated",
                    json!({
                        "previous_temporary_storage_gib": previous,
                        "temporary_storage_gib": gib,
                        "generation": generation,
                    }),
                )
            }
        };
        let yaml = snapshot
            .to_yaml()
            .map_err(|_| StorageError::InvalidWorkspace)?;
        workspace.template = snapshot.spec;
        workspace.generation = generation;
        workspace.updated_at = now;
        Ok(Applied {
            yaml,
            reason,
            metadata,
        })
    }
}

struct Applied {
    yaml: String,
    reason: &'static str,
    metadata: Value,
}

enum Tx {
    Sqlite(Transaction<'static, Sqlite>),
    Postgres(Transaction<'static, Postgres>),
}

impl Database {
    async fn begin_stopped_update(
        &self,
        id: &str,
        update: StoppedUpdate<'_>,
    ) -> Result<(Tx, Workspace, String), StorageError> {
        let installation = self.installation_id();
        let scope = installation.as_str();
        let changes_capacity = !matches!(update, StoppedUpdate::Cpu(_));
        let select = select_workspace_sql("$1", "$2");
        match self {
            Self::Sqlite { pool, .. } => {
                let mut tx = pool.begin().await?;
                let row = sqlx::query(&select)
                    .bind(scope)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(StorageError::WorkspaceNotFound)?;
                let yaml: String = row.try_get("template_snapshot_yaml")?;
                let workspace = decode_sqlite(row, installation)?;
                workspace_storage_shrink::guard_sqlite(&mut tx, scope, workspace.id).await?;
                if changes_capacity {
                    workspace_storage_growth::guard_sqlite(&mut tx, scope, workspace.id).await?;
                }
                Ok((Tx::Sqlite(tx), workspace, yaml))
            }
            Self::Postgres { pool, .. } => {
                let mut tx = pool.begin().await?;
                let row = sqlx::query(&format!("{select} FOR UPDATE"))
                    .bind(scope)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(StorageError::WorkspaceNotFound)?;
                let yaml: String = row.try_get("template_snapshot_yaml")?;
                let workspace = decode_postgres(row, installation)?;
                workspace_storage_shrink::guard_postgres(&mut tx, scope, workspace.id).await?;
                if changes_capacity {
                    workspace_storage_growth::guard_postgres(&mut tx, scope, workspace.id).await?;
                }
                Ok((Tx::Postgres(tx), workspace, yaml))
            }
        }
    }

    pub(super) async fn update_stopped_workspace(
        &self,
        workspace_id: Uuid,
        update: StoppedUpdate<'_>,
        expected_generation: u64,
        actor: Uuid,
        now: i64,
    ) -> Result<Workspace, StorageError> {
        let scope = self.installation_id().as_str();
        let id = workspace_id.to_string();
        let (mut tx, mut workspace, yaml) = self.begin_stopped_update(&id, update).await?;

        // Both SQLx drivers accept numbered $N parameters. Infer the driver at execute time.
        macro_rules! execute {
            ($query:expr) => {
                match &mut tx {
                    Tx::Sqlite(tx) => $query.execute(&mut **tx).await?.rows_affected(),
                    Tx::Postgres(tx) => $query.execute(&mut **tx).await?.rows_affected(),
                }
            };
        }

        let applied = update.apply(&mut workspace, &yaml, expected_generation, now)?;
        let affected = execute!({
            let query = match update {
                StoppedUpdate::Cpu(_) => sqlx::query(
                    "UPDATE workspaces SET template_snapshot_yaml = $1, generation = $2, updated_at = $3 \
                     WHERE installation_id = $4 AND id = $5 AND state = 'stopped' AND generation = $6",
                ),
                StoppedUpdate::Home { disk_gib, .. } => sqlx::query(
                    "UPDATE workspaces SET disk_gib = $1, template_snapshot_yaml = $2, generation = $3, updated_at = $4 \
                     WHERE installation_id = $5 AND id = $6 AND state = 'stopped' AND home_pvc_name IS NULL AND generation = $7",
                ).bind(update.as_i64(disk_gib)?),
                StoppedUpdate::Scratch(gib) => sqlx::query(
                    "UPDATE workspaces SET temporary_storage_gib = $1, template_snapshot_yaml = $2, generation = $3, updated_at = $4 \
                     WHERE installation_id = $5 AND id = $6 AND state = 'stopped' AND generation = $7",
                ).bind(update.as_i64(gib)?),
            };
            query
                .bind(applied.yaml)
                .bind(update.as_i64(workspace.generation)?)
                .bind(now)
                .bind(scope)
                .bind(&id)
                .bind(update.as_i64(expected_generation)?)
        });
        if affected != 1 {
            return Err(update.conflict());
        }

        let reason = applied.reason;
        execute!(sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1, $2, 'reconcile_workspace', $3, $4, 'pending', $5, NULL, NULL, 0, $5, $5)")
            .bind(Uuid::now_v7().to_string())
            .bind(scope)
            .bind(&id)
            .bind(json!({"generation": workspace.generation, "reason": reason}).to_string())
            .bind(now));
        execute!(sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
            .bind(Uuid::now_v7().to_string())
            .bind(scope)
            .bind(actor.to_string())
            .bind(workspace.organization_id.to_string())
            .bind(&id)
            .bind(format!("workspace.{reason}"))
            .bind(applied.metadata.to_string())
            .bind(now));

        let cpu = matches!(update, StoppedUpdate::Cpu(_));
        match tx {
            Tx::Sqlite(mut tx) => {
                if cpu {
                    workspace_events::insert_sqlite(&mut tx, scope, &workspace, Some(reason), now)
                        .await?;
                }
                tx.commit().await?;
            }
            Tx::Postgres(mut tx) => {
                if cpu {
                    workspace_events::insert_postgres(
                        &mut tx,
                        scope,
                        &workspace,
                        Some(reason),
                        now,
                    )
                    .await?;
                }
                tx.commit().await?;
            }
        }
        Ok(workspace)
    }
}
