use super::*;

impl StorageShrinkOperation {
    fn recovery_job(&mut self, rollback: bool, now: i64) -> serde_json::Value {
        let mut payload = serde_json::json!({"operation_id": self.id});
        self.updated_at = now;
        if self.recovery_paused {
            self.recovery_paused = false;
            // Cleanup and rollback need the failure that triggered them.
            if !matches!(
                self.phase,
                StorageShrinkPhase::Queued | StorageShrinkPhase::RollingBack
            ) {
                self.error = None;
            }
        } else if !rollback {
            self.error = None;
            if self.reset_delta {
                payload["reset_delta"] = true.into();
            }
        } else if self.phase == StorageShrinkPhase::Queued {
            payload["manual_rollback"] = true.into();
        } else {
            self.phase = StorageShrinkPhase::RollingBack;
        }
        self.reset_delta = false;
        payload
    }

    fn authorize_recovery(
        &self,
        access: StorageMaintenanceAccess,
        rollback: bool,
    ) -> Result<(), StorageError> {
        if !access.allows_retry(self) {
            return Err(StorageError::WorkspaceStorageMaintenanceForbidden);
        }
        // The destination may already contain new writes after cutover.
        if !self.move_paused() || rollback && (self.switched || self.recovery_paused) {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        Ok(())
    }

    pub(crate) fn can_pause_move(&self) -> bool {
        self.request.move_to.is_some()
            && self.phase.active()
            && !matches!(
                self.phase,
                StorageShrinkPhase::RollingBack | StorageShrinkPhase::Reclaiming
            )
    }

    pub(crate) fn move_paused(&self) -> bool {
        self.recovery_paused || self.can_pause_move() && self.error.is_some()
    }

    pub(super) fn preflight_cleanup_update(
        &self,
        next: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> bool {
        self.phase == StorageShrinkPhase::Queued
            && matches!(
                next.phase,
                StorageShrinkPhase::Queued | StorageShrinkPhase::Failed
            )
            && self.error == next.error
            && matches!(update, ShrinkWorkspaceUpdate::None)
    }

    pub(super) fn manual_rollback_job(&self, payload: Option<&str>) -> Result<bool, StorageError> {
        let Some(payload) = payload else {
            return Ok(false);
        };
        let job: serde_json::Value = serde_json::from_str(payload)?;
        Ok(job["operation_id"] == self.id.to_string() && job["manual_rollback"] == true)
    }
}

// Serialize with normal worker saves on the workspace, and always use its newest
// durable operation, never a worker's potentially half-updated copy.
macro_rules! locked_operation {
    ($begin:expr, $installation:expr, $decode:ident, $suffix:expr, $workspace_id:expr, $operation_id:expr, $stale:expr) => {{
        let (mut transaction, workspace, yaml) =
            storage_backend!($begin, $installation, $decode, $suffix, $workspace_id);
        let Some(row) = sqlx::query("SELECT id, active, operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind($installation.as_str()).bind($workspace_id.to_string())
            .fetch_optional(&mut *transaction).await? else { return $stale };
        let operation: StorageShrinkOperation = serde_json::from_str(row.try_get("operation_json")?)?;
        if row.try_get::<i64, _>("active")? != 1
            || row.try_get::<&str, _>("id")? != $operation_id.to_string()
            || operation.id != $operation_id
            || operation.workspace_id != $workspace_id
            || !operation.phase.active()
        {
            return $stale;
        }
        (transaction, workspace, yaml, operation)
    }};
}

macro_rules! record_move {
    ($transaction:expr, $installation:expr, $operation:expr) => {{
        sqlx::query("UPDATE workspace_storage_shrinks SET operation_json = $1, updated_at = $2 WHERE installation_id = $3 AND id = $4 AND active = 1")
            .bind(serde_json::to_string(&$operation)?).bind($operation.updated_at)
            .bind($installation.as_str()).bind($operation.id.to_string())
            .execute(&mut *$transaction).await?;
    }};
}

impl Database {
    pub(crate) async fn reject_storage_shrink(
        &self,
        workspace_id: Uuid,
        operation_id: Uuid,
        reason: &str,
        reset_delta: bool,
        now: i64,
    ) -> Result<(), StorageError> {
        macro_rules! reject {
            ($begin:expr, $installation:ident, $decode:ident, $suffix:expr) => {{
                let (mut tx, workspace, _, mut current) = locked_operation!(
                    $begin,
                    $installation,
                    $decode,
                    $suffix,
                    workspace_id,
                    operation_id,
                    Ok(())
                );
                // Only the locked checkpoint can establish that preflight is still untouched.
                match current.phase {
                    StorageShrinkPhase::Queued
                        if current.request.move_to.is_none()
                            && current.helper_pod_uids.is_empty()
                            && current.scratch_layout_token.is_none() =>
                    {
                        current.phase = StorageShrinkPhase::Failed;
                    }
                    StorageShrinkPhase::Reclaiming => current.phase = StorageShrinkPhase::Completed,
                    _ => {
                        current.recovery_paused = !current.can_pause_move();
                        current.reset_delta = reset_delta;
                    }
                }
                current.error = Some(reason.to_owned());
                current.updated_at = now;
                record_storage_shrink!(tx, $installation, workspace, current, false);
                tx.commit().await?;
                Ok(())
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => reject!(
                pool.begin_with("BEGIN IMMEDIATE").await?,
                installation_id,
                decode_sqlite,
                ""
            ),
            Self::Postgres {
                pool,
                installation_id,
            } => reject!(
                pool.begin().await?,
                installation_id,
                decode_postgres,
                " FOR UPDATE"
            ),
        }
    }

    pub(crate) async fn pause_storage_move(
        &self,
        operation: &StorageShrinkOperation,
        error: String,
        reset_delta: bool,
        now: i64,
    ) -> Result<(), StorageError> {
        macro_rules! pause {
            ($begin:expr, $installation:expr, $decode:ident, $suffix:expr) => {{
                let (mut transaction, _, _, mut current) = locked_operation!(
                    $begin,
                    $installation,
                    $decode,
                    $suffix,
                    operation.workspace_id,
                    operation.id,
                    Err(StorageError::WorkspaceStorageShrinkConflict)
                );
                if !current.can_pause_move()
                    || current.phase != operation.phase
                    || current.switched != operation.switched
                {
                    return Err(StorageError::WorkspaceStorageShrinkConflict);
                }
                // A queued manual cleanup may itself fail and report a new error.
                current.error = Some(error);
                current.reset_delta = reset_delta;
                current.updated_at = now;
                record_move!(transaction, $installation, current);
                transaction.commit().await?;
                Ok(())
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                pause!(
                    pool.begin_with("BEGIN IMMEDIATE").await?,
                    installation_id,
                    decode_sqlite,
                    ""
                )
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                pause!(
                    pool.begin().await?,
                    installation_id,
                    decode_postgres,
                    " FOR UPDATE"
                )
            }
        }
    }

    pub(crate) async fn recover_storage_move(
        &self,
        workspace_id: Uuid,
        operation_id: Uuid,
        actor_user_id: Uuid,
        access: StorageMaintenanceAccess,
        rollback: bool,
        now: i64,
    ) -> Result<StorageShrinkOperation, StorageError> {
        let action = if rollback {
            "workspace.storage_move_rollback_requested"
        } else {
            "workspace.storage_move_continued"
        };
        macro_rules! recover {
            ($begin:expr, $installation:expr, $decode:ident, $suffix:expr, $update_workspace:ident) => {{
                let (mut transaction, mut workspace, yaml, previous) =
                    locked_operation!($begin, $installation, $decode, $suffix, workspace_id, operation_id, Err(StorageError::WorkspaceStorageShrinkConflict));
                previous.authorize_recovery(access, rollback)?;
                let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE installation_id = $1 AND workspace_id = $2 AND status IN ('pending', 'running')")
                    .bind($installation.as_str()).bind(workspace_id.to_string()).fetch_one(&mut *transaction).await?;
                if jobs != 0 {
                    return Err(StorageError::WorkspaceStorageShrinkConflict);
                }
                let mut operation = previous.clone();
                let payload = operation.recovery_job(rollback, now);
                if rollback && operation.phase == StorageShrinkPhase::RollingBack {
                    let update = if !operation.resume && workspace.state == WorkspaceState::Stopped {
                        ShrinkWorkspaceUpdate::Stopped
                    } else {
                        ShrinkWorkspaceUpdate::Stopping
                    };
                    operation = operation.prepare_save(&workspace, &previous, update)?;
                    $update_workspace(&mut transaction, $installation, &mut workspace, &yaml, &operation, update).await?;
                }
                record_move!(transaction, $installation, operation);
                sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'workspace_storage_shrink',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)")
                    .bind(Uuid::now_v7().to_string()).bind($installation.as_str()).bind(workspace_id.to_string())
                    .bind(payload.to_string()).bind(now).execute(&mut *transaction).await?;
                let metadata = serde_json::json!({"operation_id": operation_id, "phase": previous.phase, "prior_error": previous.error});
                sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                    .bind(Uuid::now_v7().to_string()).bind($installation.as_str()).bind(actor_user_id.to_string())
                    .bind(workspace.organization_id.to_string()).bind(workspace_id.to_string())
                    .bind(action).bind(metadata.to_string()).bind(now).execute(&mut *transaction).await?;
                transaction.commit().await?;
                Ok(operation)
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => recover!(
                pool.begin_with("BEGIN IMMEDIATE").await?,
                installation_id,
                decode_sqlite,
                "",
                update_sqlite_workspace
            ),
            Self::Postgres {
                pool,
                installation_id,
            } => recover!(
                pool.begin().await?,
                installation_id,
                decode_postgres,
                " FOR UPDATE",
                update_postgres_workspace
            ),
        }
    }
}
