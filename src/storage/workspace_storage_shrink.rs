use std::{collections::BTreeMap, net::IpAddr};

use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder, Row, Sqlite};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    Database, StorageError,
    node_pool_store::{
        WorkspacePlacementChoice, select_node_pool_postgres, select_node_pool_sqlite,
    },
    workspace_placement_update::{current_placement_postgres, current_placement_sqlite},
    workspace_settings::{admit_postgres, admit_sqlite},
    workspace_store::{decode_postgres, decode_sqlite, select_workspace_sql},
};
use crate::{
    templates::{WorkspacePlacement, WorkspaceTemplateDocument},
    workspace_runtime::WorkspaceResourceNames,
    workspaces::{MAX_VOLUME_GIB, Workspace, WorkspaceHomeVolumeBinding, WorkspaceState},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StorageMoveRequest {
    pub node_pool: String,
    pub node_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_project: Option<LocalProjectTarget>,
}

/// Operator-prepared, exclusively handed off to the file migration helpers.
/// `home_gib` is the shared capacity; both bindings refer to this one PVC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalProjectTarget {
    pub source_home_uid: String,
    /// Omit or send null only to discard absent scratch on a stopped, separate-Home workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_temporary_uid: Option<String>,
    /// Start with an empty temporary directory. Never discard Home or remove a source claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discard_temporary: bool,
    pub claim_name: String,
    pub claim_uid: String,
    pub pv_name: String,
    pub pv_uid: String,
    pub path: String,
}

impl LocalProjectTarget {
    fn valid(&self) -> bool {
        // storage_delta.py canonicalizes claim UUIDs before emitting its proof.
        let valid_uid = |uid: &str| Uuid::parse_str(uid).is_ok_and(|id| id.to_string() == uid);
        let valid_temporary = match self.source_temporary_uid.as_deref() {
            Some(uid) => {
                valid_uid(uid)
                    && self.claim_uid != uid
                    && (self.source_home_uid != uid || self.discard_temporary)
            }
            None => self.discard_temporary,
        };
        valid_uid(&self.source_home_uid)
            && valid_uid(&self.claim_uid)
            && valid_temporary
            && !self.pv_uid.trim().is_empty()
            && self.claim_uid != self.source_home_uid
            && [&self.claim_name, &self.pv_name].iter().all(|name| {
                !name.is_empty()
                    && name.split('.').all(|part| {
                        !part.is_empty()
                            && !part.starts_with('-')
                            && !part.ends_with('-')
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    })
            })
            && self
                .path
                .strip_prefix('/')
                .is_some_and(|path| path.split('/').all(|part| !matches!(part, "" | "." | "..")))
    }
}

impl StorageMoveRequest {
    fn choice(&self) -> WorkspacePlacementChoice<'_> {
        WorkspacePlacementChoice {
            node_pool: Some(&self.node_pool),
            node_name: Some(&self.node_name),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StorageShrinkRequest {
    /// Target Home capacity. With a node move, omission preserves the source PVC capacity.
    pub home_gib: Option<u64>,
    /// Target temporary storage capacity. With a node move, omission preserves the source PVC capacity.
    pub temporary_storage_gib: Option<u64>,
    pub expected_generation: u64,
    #[serde(default)]
    pub reclaim_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to: Option<StorageMoveRequest>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upgrade_scratch_runtime: bool,
}

impl StorageShrinkRequest {
    pub(crate) fn discard_temporary(&self) -> bool {
        self.local_project()
            .is_some_and(|target| target.discard_temporary)
    }

    pub(crate) fn shared_source(&self) -> bool {
        self.local_project().is_some_and(|target| {
            target.discard_temporary
                && target.source_temporary_uid.as_ref() == Some(&target.source_home_uid)
        })
    }

    pub(crate) fn missing_temporary_source(&self) -> bool {
        self.local_project()
            .is_some_and(|target| target.source_temporary_uid.is_none())
    }

    pub(crate) fn local_project(&self) -> Option<&LocalProjectTarget> {
        self.move_to.as_ref()?.local_project.as_ref()
    }

    pub fn validate(&self, workspace: &Workspace) -> Result<(), StorageError> {
        if self.upgrade_scratch_runtime {
            if workspace.template.storage_policy.temporary_storage_gib == 0 {
                return Err(StorageError::WorkspaceStorageShrinkConflict);
            }
            if self.move_to.is_some()
                || self.home_gib.is_some()
                || self.temporary_storage_gib.is_some()
                || self.reclaim_source
                || self.managed_scratch_runtime(workspace).is_none()
            {
                return Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade);
            }
            return if workspace.generation == self.expected_generation
                && matches!(
                    workspace.state,
                    WorkspaceState::Ready | WorkspaceState::Stopped
                ) {
                Ok(())
            } else {
                Err(StorageError::WorkspaceStorageShrinkConflict)
            };
        }
        // Ordinary copies treat each PVC root as an independent volume. Only
        // a shared-source project move exports home/ without splitting the PVC.
        if crate::kubernetes::shared_home_scratch_claim(workspace) != self.shared_source()
            || self.missing_temporary_source()
                && (workspace.state != WorkspaceState::Stopped
                    || workspace.scratch_volume_binding.is_some())
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.move_to.is_some() {
            if self.reclaim_source
                || self.local_project().is_some_and(|target| {
                    !target.valid()
                        || self.home_gib.is_none()
                        || self.temporary_storage_gib.is_some()
                })
                || [self.home_gib, self.temporary_storage_gib]
                    .into_iter()
                    .flatten()
                    .any(|target| !(1..=MAX_VOLUME_GIB).contains(&target))
            {
                return Err(StorageError::InvalidWorkspaceStorageMove);
            }
        } else {
            self.validate_shrink_sizes(workspace)?;
        }
        if workspace.generation != self.expected_generation
            || !matches!(
                workspace.state,
                WorkspaceState::Ready | WorkspaceState::Stopped
            )
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        Ok(())
    }

    pub(crate) fn managed_scratch_runtime(&self, workspace: &Workspace) -> Option<&'static str> {
        match (
            self.upgrade_scratch_runtime,
            workspace.template.runtime_class_name.as_deref(),
        ) {
            (true, None) => Some("mwc-native"),
            (true, Some("gvisor")) => Some("mwc-runsc"),
            _ => None,
        }
    }

    fn audit_action(&self) -> &'static str {
        if self.upgrade_scratch_runtime {
            "workspace.scratch_runtime_upgrade_requested"
        } else {
            "workspace.storage_shrink_requested"
        }
    }

    fn validate_shrink_sizes(&self, workspace: &Workspace) -> Result<(), StorageError> {
        let home = workspace
            .home_volume_binding
            .as_ref()
            .map_or(workspace.template.resources.disk_gib, |binding| {
                binding.capacity_gib
            });
        let temporary = workspace.template.storage_policy.temporary_storage_gib;
        if self.home_gib.is_none() && self.temporary_storage_gib.is_none()
            || self
                .home_gib
                .is_some_and(|target| target >= home || !(1..=MAX_VOLUME_GIB).contains(&target))
            || self.temporary_storage_gib.is_some_and(|target| {
                target >= temporary || !(1..=MAX_VOLUME_GIB).contains(&target)
            })
        {
            return Err(StorageError::InvalidWorkspaceStorageShrink);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StorageShrinkPhase {
    Queued,
    Stopping,
    Measuring,
    Copying,
    Verifying,
    Switching,
    Resuming,
    RollingBack,
    Completed,
    Failed,
    Reclaiming,
    Reclaimed,
}

impl StorageShrinkPhase {
    pub fn active(self) -> bool {
        !matches!(self, Self::Completed | Self::Failed | Self::Reclaimed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageMoveProgressStage {
    Home,
    Temporary,
    Verifying,
    DeltaConnect,
    DeltaHardlinks,
    DeltaRsync,
    DeltaSync,
    DeltaProof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(crate) struct StorageMoveProgress {
    pub stage: StorageMoveProgressStage,
    /// Compressed archive payload of an offline copy; zero for a live delta transfer.
    pub archive_bytes: u64,
    pub observed_at: i64,
    /// Net bytes the delta importer received. Omitted until the transfer reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred_bytes: Option<u64>,
    /// Average receive rate of the running delta stage, when measurable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_per_second: Option<u64>,
    /// Destination entries verified during the delta hard-link scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_entries: Option<u64>,
    /// Helper-reported runtime of the transfer attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StorageShrinkVolume {
    pub target_gib: Option<u64>,
    pub source: Option<WorkspaceHomeVolumeBinding>,
    pub destination: Option<WorkspaceHomeVolumeBinding>,
    pub used_bytes: Option<u64>,
    pub used_inodes: Option<u64>,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub source_volume: Option<StorageVolumeIdentity>,
    pub destination_volume: Option<StorageVolumeIdentity>,
}

impl StorageShrinkVolume {
    fn new(target_gib: Option<u64>) -> Self {
        Self {
            target_gib,
            source: None,
            destination: None,
            used_bytes: None,
            used_inodes: None,
            verified: false,
            digest: None,
            source_volume: None,
            destination_volume: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StorageVolumeIdentity {
    pub pv_name: String,
    pub pv_uid: String,
    pub csi_driver: String,
    pub csi_volume_handle: String,
    pub storage_class_name: String,
    pub longhorn_namespace: Option<String>,
    pub longhorn_volume_uid: Option<String>,
}

// A retained local PV has no CSI handle and must never enter CSI cleanup.
// The matching PVC identity is already pinned by both source bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocalProjectSource {
    pub pv_name: String,
    pub pv_uid: String,
    pub path: String,
    pub node: String,
    pub fs_type: Option<String>,
    pub storage_class: Option<String>,
}

// Only the Secret reference is durable. Never store its data in the public API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BlockTransfer {
    pub name: String,
    pub uid: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StorageShrinkOperation {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub phase: StorageShrinkPhase,
    pub error: Option<String>,
    /// Whether the operation is waiting for an explicit recovery request.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// A paused recovery must continue its existing step, not start another rollback.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub recovery_only: Option<bool>,
    pub home: StorageShrinkVolume,
    pub temporary: StorageShrinkVolume,
    pub resume: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub actor_user_id: Uuid,
    pub request: StorageShrinkRequest,
    pub original_home_gib: u64,
    pub original_temporary_storage_gib: u64,
    pub switched: bool,
    pub sources_retained: bool,
    pub reclaimable: bool,
    pub helper_pod_uids: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) move_progress: Option<StorageMoveProgress>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_placement: Option<WorkspacePlacement>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub move_node_selector: BTreeMap<String, String>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) move_source_node_ip: Option<IpAddr>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) block_transfer: Option<BlockTransfer>,
    /// Available only to storage operators during external block copying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) block_transfer_challenge: Option<Uuid>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) move_seeds: BTreeMap<String, WorkspaceHomeVolumeBinding>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) move_seed_complete: bool,
    // A paused worker may still need to unmount failed helpers before copying.
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reset_delta: bool,
    // Cleanup and rollback normally carry an error while still running.
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recovery_paused: bool,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_source: Option<LocalProjectSource>,
    /// Inclusive numeric ID ceiling actually tested on both project subpaths.
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_idmap_max: Option<u32>,
    // Scheduling marker only; external authorization has its own expiry.
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) move_cutover_deadline: Option<i64>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scratch_layout_token: Option<String>,
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) scratch_layout_restored: bool,
    // Generation fence shared by node moves and offline runtime upgrades.
    #[schema(ignore)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_generation: Option<u64>,
}

#[derive(Clone, Copy)]
pub(crate) struct StorageMaintenanceAccess {
    pub shrink: bool,
    pub move_node: bool,
}

impl StorageMaintenanceAccess {
    pub(crate) fn allows(self, operation: &StorageShrinkOperation) -> bool {
        if operation.request.move_to.is_some() || operation.request.upgrade_scratch_runtime {
            self.move_node
        } else {
            self.shrink
        }
    }

    pub(crate) fn allows_retry(self, operation: &StorageShrinkOperation) -> bool {
        self.allows(operation)
            || self.shrink
                && operation.switched
                && operation.request.move_to.is_some()
                && !operation.request.upgrade_scratch_runtime
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ShrinkWorkspaceUpdate {
    None,
    Stopping,
    Stopped,
    Switch,
    Resume,
    Rollback,
}

macro_rules! storage_backend {
    ($begin:expr, $installation:expr, $decode:ident, $suffix:expr, $workspace_id:expr) => {{
        let mut transaction = $begin;
        let select = format!("{}{}", select_workspace_sql("$1", "$2"), $suffix);
        let row = sqlx::query(&select)
            .bind($installation.as_str())
            .bind($workspace_id.to_string())
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(StorageError::WorkspaceNotFound)?;
        let yaml: String = row.try_get("template_snapshot_yaml")?;
        let workspace = $decode(row, $installation)?;
        (transaction, workspace, yaml)
    }};
}

macro_rules! record_storage_shrink {
    ($transaction:ident, $installation:ident, $workspace:ident, $recorded:ident, $switching:expr) => {{
        let json = serde_json::to_string(&$recorded)?;
        sqlx::query("UPDATE workspace_storage_shrinks SET operation_json = $1, active = $2, updated_at = $3 WHERE installation_id = $4 AND id = $5")
            .bind(&json).bind(i64::from($recorded.phase.active())).bind($recorded.updated_at).bind($installation.as_str()).bind($recorded.id.to_string()).execute(&mut *$transaction).await?;
        if $switching || !$recorded.phase.active() {
            let action = storage_audit_action(&$recorded, $switching);
            let now = $recorded.updated_at;
            sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(Uuid::now_v7().to_string()).bind($installation.as_str()).bind($recorded.actor_user_id.to_string()).bind($workspace.organization_id.to_string()).bind($workspace.id.to_string())
                .bind(action).bind(serde_json::to_string(&$recorded.public_status())?).bind(now).execute(&mut *$transaction).await?;
        }
    }};
}

macro_rules! save_storage_shrink_backend {
    ($name:ident, $update_workspace:ident, $backend:ty, $decode:ident, $suffix:expr, $current_placement:ident, $select_pool:ident, $admit:ident) => {
        async fn $name(
            pool: &sqlx::Pool<$backend>,
            installation: &crate::config::InstallationId,
            operation: &StorageShrinkOperation,
            update: ShrinkWorkspaceUpdate,
        ) -> Result<(), StorageError> {
            let (mut transaction, mut workspace, yaml) = storage_backend!(pool.begin().await?, installation, $decode, $suffix, operation.workspace_id);
            let previous: String = sqlx::query_scalar("SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND id = $2 AND workspace_id = $3 AND active = 1")
                .bind(installation.as_str()).bind(operation.id.to_string()).bind(workspace.id.to_string()).fetch_optional(&mut *transaction).await?.ok_or(StorageError::WorkspaceStorageShrinkConflict)?;
            let previous: StorageShrinkOperation = serde_json::from_str(&previous)?;
            if previous.move_paused() {
                // Only the explicitly requested preflight cleanup can still record
                // captured volume identities and then finish a paused Queued move.
                if previous.recovery_paused || !previous.preflight_cleanup_update(operation, update) {
                    return Err(StorageError::WorkspaceStorageShrinkConflict);
                }
                let payload: Option<String> = sqlx::query_scalar("SELECT payload_json FROM jobs WHERE installation_id = $1 AND workspace_id = $2 AND kind = 'workspace_storage_shrink' AND status = 'running'")
                    .bind(installation.as_str()).bind(workspace.id.to_string()).fetch_optional(&mut *transaction).await?;
                if !previous.manual_rollback_job(payload.as_deref())? {
                    return Err(StorageError::WorkspaceStorageShrinkConflict);
                }
            }
            let target = operation.move_cutover_target(update);
            let mut recorded = operation.prepare_save(&workspace, &previous, update)?;
            if let Some(target) = target {
                let placement = $current_placement(&mut transaction, installation.as_str(), &workspace).await?;
                let (_, selected) = $select_pool(&mut transaction, installation.as_str(), &placement, target.choice()).await?;
                recorded.record_move_placement(&mut workspace, target, placement, selected.selector)?;
            }
            if !matches!(update, ShrinkWorkspaceUpdate::None) {
                $update_workspace(&mut transaction, installation, &mut workspace, &yaml, &recorded, update).await?;
            }
            if (operation.request.upgrade_scratch_runtime
                || (operation.request.move_to.is_some() && operation.resume && !recorded.phase.active()))
                && matches!(update, ShrinkWorkspaceUpdate::Rollback) {
                sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'reconcile_workspace',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)")
                    .bind(Uuid::now_v7().to_string()).bind(installation.as_str()).bind(workspace.id.to_string()).bind(serde_json::json!({"generation": workspace.generation + 1}).to_string()).bind(operation.updated_at).execute(&mut *transaction).await?;
            }
            record_storage_shrink!(transaction, installation, workspace, recorded, target.is_some());
            if target.is_some()
                && let Some(transfer) = &previous.block_transfer
                && super::migration::unix_timestamp()? >= transfer.expires_at
            {
                return Err(StorageError::WorkspaceStorageShrinkConflict);
            }
            transaction.commit().await?;
            Ok(())
        }

        async fn $update_workspace(
            transaction: &mut sqlx::Transaction<'_, $backend>,
            installation: &crate::config::InstallationId,
            workspace: &mut Workspace,
            yaml: &str,
            operation: &StorageShrinkOperation,
            update: ShrinkWorkspaceUpdate,
        ) -> Result<(), StorageError> {
            let document = operation.apply_workspace_update(workspace, yaml, update)?;
            if operation.move_cutover_target(update).is_some()
                && document.spec.resources.disk_gib > workspace.template.resources.disk_gib
            {
                workspace.template.resources.disk_gib = document.spec.resources.disk_gib;
                $admit(transaction, installation.as_str(), workspace).await?;
            }
            let snapshot = serde_yaml_ng::to_string(&document).map_err(|_| StorageError::InvalidWorkspace)?;
            let scratch = workspace.scratch_volume_binding.as_ref().map(serde_json::to_string).transpose()?;
            let affected = if operation.request.upgrade_scratch_runtime {
                sqlx::query("UPDATE workspaces SET state = $1, scratch_volume_binding_json = $2, template_snapshot_yaml = $3, generation = generation + 1, updated_at = $4 WHERE installation_id = $5 AND id = $6 AND generation = $7")
                    .bind(workspace.state.as_str()).bind(scratch).bind(snapshot).bind(operation.updated_at).bind(installation.as_str()).bind(workspace.id.to_string()).bind(workspace.generation as i64)
                    .execute(&mut **transaction).await?.rows_affected()
            } else {
                let home = workspace.home_volume_binding.as_ref();
                sqlx::query("UPDATE workspaces SET state = $1, home_pvc_namespace = $2, home_pvc_name = $3, home_pvc_uid = $4, home_pvc_capacity_gib = $5, scratch_volume_binding_json = $6, disk_gib = $7, temporary_storage_gib = $8, template_snapshot_yaml = $9, generation = generation + 1, updated_at = $10, node_pool = $11, node_name = $12 WHERE installation_id = $13 AND id = $14 AND generation = $15")
                    .bind(workspace.state.as_str()).bind(home.map(|binding| binding.namespace.as_str())).bind(home.map(|binding| binding.claim_name.as_str())).bind(home.map(|binding| binding.claim_uid.as_str())).bind(home.map(|binding| binding.capacity_gib as i64))
                    .bind(scratch).bind(document.spec.resources.disk_gib as i64).bind(document.spec.storage_policy.temporary_storage_gib as i64)
                    .bind(snapshot).bind(operation.updated_at).bind(&workspace.node_pool).bind(workspace.node_name.as_deref())
                    .bind(installation.as_str()).bind(workspace.id.to_string()).bind(workspace.generation as i64)
                    .execute(&mut **transaction).await?.rows_affected()
            };
            if affected != 1 { return Err(StorageError::WorkspaceStorageShrinkConflict); }
            Ok(())
        }
    };
}

impl Database {
    pub async fn list_storage_shrinks(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<StorageShrinkOperation>, StorageError> {
        let query = "SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at, id";
        let rows: Vec<String> = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_all(pool)
                    .await?
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_all(pool)
                    .await?
            }
        };
        rows.into_iter()
            .map(|json| serde_json::from_str(&json).map_err(StorageError::from))
            .collect()
    }

    pub(crate) async fn save_storage_shrink_cleanup_identity(
        &self,
        operation: &StorageShrinkOperation,
    ) -> Result<(), StorageError> {
        macro_rules! save_cleanup {
            ($pool:expr, $installation:expr, $decode:ident, $suffix:expr) => {{
                let (mut transaction, workspace, _) = storage_backend!($pool.begin().await?, $installation, $decode, $suffix, operation.workspace_id);
                if workspace.state != WorkspaceState::Deleting || operation.phase.active() {
                    return Err(StorageError::WorkspaceStorageShrinkConflict);
                }
                let json: String = sqlx::query_scalar("SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND id = $3 AND active = 0")
                    .bind($installation.as_str()).bind(workspace.id.to_string()).bind(operation.id.to_string())
                    .fetch_optional(&mut *transaction).await?.ok_or(StorageError::WorkspaceStorageShrinkConflict)?;
                let mut current: StorageShrinkOperation = serde_json::from_str(&json)?;
                for (role, existing, captured) in [("home", &mut current.home, &operation.home), ("temporary", &mut current.temporary, &operation.temporary)] {
                    if existing.source != captured.source || existing.destination.is_some() && existing.destination != captured.destination {
                        return Err(StorageError::WorkspaceStorageShrinkConflict);
                    }
                    if existing.destination.is_none()
                        && let Some(binding) = captured.destination.as_ref()
                    {
                        if !binding.is_valid() || binding.namespace != workspace.runtime.namespace()
                            || binding.claim_name != format!("shrink-{}-{role}", operation.id.simple())
                            || Some(binding.capacity_gib) != existing.target_gib
                        { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                        existing.destination = Some(binding.clone());
                    }
                    if existing.source_volume.is_none() { existing.source_volume = captured.source_volume.clone(); }
                    if existing.destination_volume.is_none() { existing.destination_volume = captured.destination_volume.clone(); }
                }
                sqlx::query("UPDATE workspace_storage_shrinks SET operation_json = $1 WHERE installation_id = $2 AND workspace_id = $3 AND id = $4 AND active = 0")
                    .bind(serde_json::to_string(&current)?).bind($installation.as_str()).bind(workspace.id.to_string()).bind(operation.id.to_string())
                    .execute(&mut *transaction).await?;
                transaction.commit().await?;
                Ok(())
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => save_cleanup!(pool, installation_id, decode_sqlite, ""),
            Self::Postgres {
                pool,
                installation_id,
            } => save_cleanup!(pool, installation_id, decode_postgres, " FOR UPDATE"),
        }
    }

    pub(crate) async fn confirm_storage_shrink(
        &self,
        workspace_id: Uuid,
        operation_id: Uuid,
        actor_user_id: Uuid,
        access: StorageMaintenanceAccess,
        now: i64,
    ) -> Result<StorageShrinkOperation, StorageError> {
        macro_rules! confirm {
            ($pool:expr, $installation:expr, $decode:ident, $suffix:expr) => {{
                let (mut transaction, workspace, _) = storage_backend!($pool.begin().await?, $installation, $decode, $suffix, workspace_id);
                let json: String = sqlx::query_scalar("SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at DESC, id DESC LIMIT 1")
                    .bind($installation.as_str()).bind(workspace_id.to_string()).fetch_optional(&mut *transaction).await?.ok_or(StorageError::WorkspaceStorageShrinkConflict)?;
                let mut operation: StorageShrinkOperation = serde_json::from_str(&json)?;
                if operation.id != operation_id { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                if !access.allows(&operation) { return Err(StorageError::WorkspaceStorageMaintenanceForbidden); }
                if matches!(operation.phase, StorageShrinkPhase::Reclaiming | StorageShrinkPhase::Reclaimed) { return Ok(operation); }
                if operation.phase != StorageShrinkPhase::Completed || !operation.reclaimable
                    || !matches!(workspace.state, WorkspaceState::Ready | WorkspaceState::Stopped)
                { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1")
                    .bind($installation.as_str()).bind(workspace_id.to_string()).fetch_one(&mut *transaction).await?;
                if active != 0 { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                operation.phase = StorageShrinkPhase::Reclaiming;
                operation.updated_at = now;
                operation.error = None;
                sqlx::query("UPDATE workspace_storage_shrinks SET active = 1, operation_json = $1, updated_at = $2 WHERE installation_id = $3 AND id = $4")
                    .bind(serde_json::to_string(&operation)?).bind(now).bind($installation.as_str()).bind(operation.id.to_string()).execute(&mut *transaction).await?;
                sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'workspace_storage_shrink',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)")
                    .bind(Uuid::now_v7().to_string()).bind($installation.as_str()).bind(workspace_id.to_string()).bind(serde_json::json!({"operation_id": operation.id}).to_string()).bind(now).execute(&mut *transaction).await?;
                sqlx::query("UPDATE workspaces SET generation = generation + 1, updated_at = $1 WHERE installation_id = $2 AND id = $3")
                    .bind(now).bind($installation.as_str()).bind(workspace_id.to_string()).execute(&mut *transaction).await?;
                sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,'workspace.storage_shrink_confirmed',$6,$7)")
                    .bind(Uuid::now_v7().to_string()).bind($installation.as_str()).bind(actor_user_id.to_string()).bind(workspace.organization_id.to_string()).bind(workspace_id.to_string()).bind(serde_json::json!({"operation_id": operation.id}).to_string()).bind(now).execute(&mut *transaction).await?;
                transaction.commit().await?;
                Ok(operation)
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => confirm!(pool, installation_id, decode_sqlite, ""),
            Self::Postgres {
                pool,
                installation_id,
            } => confirm!(pool, installation_id, decode_postgres, " FOR UPDATE"),
        }
    }

    pub(crate) async fn retry_storage_shrink_resume(
        &self,
        workspace_id: Uuid,
        operation_id: Uuid,
        actor_user_id: Uuid,
        access: StorageMaintenanceAccess,
        now: i64,
    ) -> Result<StorageShrinkOperation, StorageError> {
        macro_rules! retry {
            ($pool:expr, $installation:expr, $backend:ty, $decode:ident, $suffix:expr, $current_placement:ident, $select_pool:ident) => {{
                async fn retry_backend(
                    pool: &sqlx::Pool<$backend>,
                    installation: &crate::config::InstallationId,
                    workspace_id: Uuid,
                    operation_id: Uuid,
                    actor_user_id: Uuid,
                    access: StorageMaintenanceAccess,
                    now: i64,
                ) -> Result<StorageShrinkOperation, StorageError> {
                let mut transaction = pool.begin().await?;
                if $suffix.is_empty() {
                    sqlx::query("UPDATE workspaces SET generation = generation WHERE installation_id = $1 AND id = $2")
                        .bind(installation.as_str()).bind(workspace_id.to_string()).execute(&mut *transaction).await?;
                }
                let select = format!("{}{}", select_workspace_sql("$1", "$2"), $suffix);
                let row = sqlx::query(&select)
                    .bind(installation.as_str()).bind(workspace_id.to_string())
                    .fetch_optional(&mut *transaction).await?.ok_or(StorageError::WorkspaceNotFound)?;
                let workspace = $decode(row, installation)?;
                let row = sqlx::query("SELECT id, operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at DESC, id DESC LIMIT 1")
                    .bind(installation.as_str()).bind(workspace_id.to_string())
                    .fetch_optional(&mut *transaction).await?.ok_or(StorageError::WorkspaceStorageShrinkConflict)?;
                let stored_id: String = row.try_get("id")?;
                let json: String = row.try_get("operation_json")?;
                let mut operation: StorageShrinkOperation = serde_json::from_str(&json)?;
                validate_retry_operation(&stored_id, operation_id, &operation, &workspace)?;
                if !access.allows_retry(&operation) { return Err(StorageError::WorkspaceStorageMaintenanceForbidden); }
                if let Some(target) = operation.request.move_to.as_ref() {
                    let placement = $current_placement(&mut transaction, installation.as_str(), &workspace).await?;
                    let (_, selected) = $select_pool(&mut transaction, installation.as_str(), &placement, target.choice()).await?;
                    if workspace.node_pool != target.node_pool
                        || workspace.node_name.as_deref() != Some(target.node_name.as_str())
                        || selected.selector != operation.move_node_selector
                        || workspace.home_volume_binding != operation.home.destination
                        || workspace.scratch_volume_binding != operation.temporary.destination
                    { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                    validate_move_pair(&operation)?;
                    if operation.home.target_gib != Some(workspace.template.resources.disk_gib)
                        || workspace.template.storage_policy.temporary_storage_gib
                            != operation.temporary.target_gib.unwrap_or(operation.original_temporary_storage_gib)
                    { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                } else {
                    validate_retry_volume(&operation.home, operation.request.home_gib, workspace.home_volume_binding.as_ref(), workspace.template.resources.disk_gib, operation.original_home_gib, workspace.runtime.namespace())?;
                    validate_retry_volume(&operation.temporary, operation.request.temporary_storage_gib, workspace.scratch_volume_binding.as_ref(), workspace.template.storage_policy.temporary_storage_gib, operation.original_temporary_storage_gib, workspace.runtime.namespace())?;
                }
                let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1")
                    .bind(installation.as_str()).bind(workspace_id.to_string()).fetch_one(&mut *transaction).await?;
                let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE installation_id = $1 AND workspace_id = $2 AND status IN ('pending', 'running')")
                    .bind(installation.as_str()).bind(workspace_id.to_string()).fetch_one(&mut *transaction).await?;
                validate_retry_idle(active, jobs)?;
                let prior_error = operation.error.take();
                operation.phase = StorageShrinkPhase::Resuming;
                operation.updated_at = now;
                let updated = sqlx::query("UPDATE workspace_storage_shrinks SET active = 1, operation_json = $1, updated_at = $2 WHERE installation_id = $3 AND workspace_id = $4 AND id = $5 AND active = 0")
                    .bind(serde_json::to_string(&operation)?).bind(now).bind(installation.as_str()).bind(workspace_id.to_string()).bind(operation.id.to_string()).execute(&mut *transaction).await?;
                if updated.rows_affected() != 1 { return Err(StorageError::WorkspaceStorageShrinkConflict); }
                sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'workspace_storage_shrink',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)")
                    .bind(Uuid::now_v7().to_string()).bind(installation.as_str()).bind(workspace_id.to_string()).bind(serde_json::json!({"operation_id": operation.id}).to_string()).bind(now).execute(&mut *transaction).await?;
                sqlx::query("UPDATE workspaces SET generation = generation + 1, updated_at = $1 WHERE installation_id = $2 AND id = $3")
                    .bind(now).bind(installation.as_str()).bind(workspace_id.to_string()).execute(&mut *transaction).await?;
                sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,'workspace.storage_shrink_resume_retried',$6,$7)")
                    .bind(Uuid::now_v7().to_string()).bind(installation.as_str()).bind(actor_user_id.to_string()).bind(workspace.organization_id.to_string()).bind(workspace_id.to_string()).bind(serde_json::json!({"operation_id": operation.id, "prior_error": prior_error}).to_string()).bind(now).execute(&mut *transaction).await?;
                transaction.commit().await?;
                Ok(operation)
                }
                retry_backend($pool, $installation, workspace_id, operation_id, actor_user_id, access, now).await
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => retry!(
                pool,
                installation_id,
                sqlx::Sqlite,
                decode_sqlite,
                "",
                current_placement_sqlite,
                select_node_pool_sqlite
            ),
            Self::Postgres {
                pool,
                installation_id,
            } => retry!(
                pool,
                installation_id,
                sqlx::Postgres,
                decode_postgres,
                " FOR UPDATE",
                current_placement_postgres,
                select_node_pool_postgres
            ),
        }
    }

    pub async fn latest_storage_shrink(
        &self,
        workspace_id: Uuid,
    ) -> Result<Option<StorageShrinkOperation>, StorageError> {
        let query = "SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at DESC, id DESC LIMIT 1";
        let json: Option<String> = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_optional(pool)
                    .await?
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_optional(pool)
                    .await?
            }
        };
        json.map(|value| serde_json::from_str(&value).map_err(StorageError::from))
            .transpose()
    }

    pub(crate) async fn recent_storage_operations(
        &self,
        workspace_ids: &[Uuid],
        since: i64,
    ) -> Result<Vec<StorageShrinkOperation>, StorageError> {
        if workspace_ids.is_empty() {
            return Ok(Vec::new());
        }
        macro_rules! read {
            ($db:ty, $pool:expr, $installation:expr) => {{
                let mut query = QueryBuilder::<$db>::new(
                    "SELECT operation_json FROM (SELECT operation_json, \
                     ROW_NUMBER() OVER (PARTITION BY workspace_id ORDER BY active DESC, created_at DESC, id DESC) AS latest \
                     FROM workspace_storage_shrinks WHERE installation_id = ",
                );
                query.push_bind($installation.as_str());
                query.push(" AND (active = 1 OR updated_at >= ").push_bind(since);
                query.push(") AND workspace_id IN (");
                let mut ids = query.separated(", ");
                for workspace_id in workspace_ids {
                    ids.push_bind(workspace_id.to_string());
                }
                ids.push_unseparated(")) AS maintenance WHERE latest = 1");
                query.build_query_scalar::<String>().fetch_all($pool).await?
            }};
        }
        let rows = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => read!(Sqlite, pool, installation_id),
            Self::Postgres {
                pool,
                installation_id,
            } => read!(Postgres, pool, installation_id),
        };
        rows.iter()
            .map(|row| serde_json::from_str(row).map_err(StorageError::from))
            .collect()
    }

    pub async fn storage_shrink_active(&self, workspace_id: Uuid) -> Result<bool, StorageError> {
        let query = "SELECT COUNT(*) FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1";
        let count: i64 = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_one(pool)
                    .await?
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .bind(workspace_id.to_string())
                    .fetch_one(pool)
                    .await?
            }
        };
        Ok(count != 0)
    }

    pub async fn ensure_storage_not_shrinking(
        &self,
        workspace_id: Uuid,
    ) -> Result<(), StorageError> {
        if self.storage_shrink_active(workspace_id).await? {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        Ok(())
    }

    pub async fn enqueue_storage_shrink(
        &self,
        workspace_id: Uuid,
        request: StorageShrinkRequest,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<StorageShrinkOperation, StorageError> {
        macro_rules! enqueue {
            ($name:ident, $backend:ty, $decode:ident, $suffix:expr, $growth_guard:ident, $current_placement:ident, $select_pool:ident, $admit:ident) => {
                async fn $name(
                    pool: &sqlx::Pool<$backend>,
                    installation: &crate::config::InstallationId,
                    placeholder: StorageShrinkOperation,
                ) -> Result<StorageShrinkOperation, StorageError> {
                    let workspace_id = placeholder.workspace_id;
                    let actor_user_id = placeholder.actor_user_id;
                    let now = placeholder.created_at;
                    let (mut transaction, workspace, _) = storage_backend!(pool.begin().await?, installation, $decode, $suffix, workspace_id);
                    super::workspace_storage_growth::$growth_guard(&mut transaction, installation.as_str(), workspace_id).await?;
                    let active: Option<String> = sqlx::query_scalar("SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1")
                        .bind(installation.as_str()).bind(workspace_id.to_string()).fetch_optional(&mut *transaction).await?;
                    if let Some(active) = active {
                        return replay_active_shrink(&active, &placeholder);
                    }
                    let previous: Option<String> = sqlx::query_scalar("SELECT operation_json FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 ORDER BY created_at DESC, id DESC LIMIT 1")
                        .bind(installation.as_str()).bind(workspace_id.to_string()).fetch_optional(&mut *transaction).await?;
                    ensure_shrink_sources_confirmed(previous.as_deref())?;
                    placeholder.request.validate(&workspace)?;
                    let mut operation = placeholder;
                    if let Some(target) = operation.request.move_to.as_ref() {
                        let placement = $current_placement(&mut transaction, installation.as_str(), &workspace).await?;
                        let (_, selected) = $select_pool(&mut transaction, installation.as_str(), &placement, target.choice()).await?;
                        operation.move_placement = Some(placement);
                        operation.move_node_selector = selected.selector;
                        if let Some(home_gib) = operation.request.home_gib
                            && home_gib > workspace.template.resources.disk_gib
                        {
                            let mut proposed = workspace.clone();
                            proposed.template.resources.disk_gib = home_gib;
                            $admit(&mut transaction, installation.as_str(), &proposed).await?;
                        }
                    }
                    let organization_id = workspace.organization_id;
                    operation.record_source_workspace(workspace);
                    sqlx::query("INSERT INTO workspace_storage_shrinks (id, installation_id, workspace_id, operation_json, active, created_at, updated_at) VALUES ($1,$2,$3,$4,1,$5,$5)")
                        .bind(operation.id.to_string()).bind(installation.as_str()).bind(workspace_id.to_string()).bind(serde_json::to_string(&operation)?).bind(now).execute(&mut *transaction).await?;
                    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'workspace_storage_shrink',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)")
                        .bind(Uuid::now_v7().to_string()).bind(installation.as_str()).bind(workspace_id.to_string()).bind(serde_json::json!({"operation_id": operation.id}).to_string()).bind(now).execute(&mut *transaction).await?;
                    sqlx::query("UPDATE workspaces SET generation = generation + 1, updated_at = $1 WHERE installation_id = $2 AND id = $3")
                        .bind(now).bind(installation.as_str()).bind(workspace_id.to_string()).execute(&mut *transaction).await?;
                    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                        .bind(Uuid::now_v7().to_string()).bind(installation.as_str()).bind(actor_user_id.to_string()).bind(organization_id.to_string()).bind(workspace_id.to_string()).bind(operation.request.audit_action()).bind(serde_json::to_string(&operation.request)?).bind(now).execute(&mut *transaction).await?;
                    transaction.commit().await?;
                    Ok(operation)
                }
            };
        }
        enqueue!(
            enqueue_sqlite,
            sqlx::Sqlite,
            decode_sqlite,
            "",
            guard_sqlite,
            current_placement_sqlite,
            select_node_pool_sqlite,
            admit_sqlite
        );
        enqueue!(
            enqueue_postgres,
            sqlx::Postgres,
            decode_postgres,
            " FOR UPDATE",
            guard_postgres,
            current_placement_postgres,
            select_node_pool_postgres,
            admit_postgres
        );
        let placeholder = StorageShrinkOperation::new(workspace_id, request, actor_user_id, now);
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => enqueue_sqlite(pool, installation_id, placeholder).await,
            Self::Postgres {
                pool,
                installation_id,
            } => enqueue_postgres(pool, installation_id, placeholder).await,
        }
    }

    pub(crate) async fn save_storage_shrink(
        &self,
        operation: &StorageShrinkOperation,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<(), StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => save_sqlite(pool, installation_id, operation, update).await,
            Self::Postgres {
                pool,
                installation_id,
            } => save_postgres(pool, installation_id, operation, update).await,
        }
    }
}

save_storage_shrink_backend!(
    save_sqlite,
    update_sqlite_workspace,
    sqlx::Sqlite,
    decode_sqlite,
    "",
    current_placement_sqlite,
    select_node_pool_sqlite,
    admit_sqlite
);
save_storage_shrink_backend!(
    save_postgres,
    update_postgres_workspace,
    sqlx::Postgres,
    decode_postgres,
    " FOR UPDATE",
    current_placement_postgres,
    select_node_pool_postgres,
    admit_postgres
);

mod recovery;

impl StorageShrinkOperation {
    pub(crate) fn enable_scratch_layout_reuse(&mut self) -> Result<(), StorageError> {
        if self.scratch_layout_token.is_none() {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| StorageError::RandomSource)?;
            self.scratch_layout_token = Some(
                uuid::Builder::from_random_bytes(bytes)
                    .into_uuid()
                    .simple()
                    .to_string(),
            );
        }
        Ok(())
    }

    fn record_source_workspace(&mut self, workspace: Workspace) {
        self.resume = workspace.state == WorkspaceState::Ready;
        self.original_home_gib = workspace.template.resources.disk_gib;
        self.original_temporary_storage_gib =
            workspace.template.storage_policy.temporary_storage_gib;
        self.home.source = workspace.home_volume_binding;
        self.temporary.source = workspace.scratch_volume_binding;
        if self.request.move_to.is_some() || self.request.upgrade_scratch_runtime {
            self.move_generation = Some(workspace.generation + 1);
        }
        if self.request.upgrade_scratch_runtime {
            self.temporary.target_gib = self
                .temporary
                .source
                .as_ref()
                .map(|binding| binding.capacity_gib);
        }
    }

    fn move_cutover_target(&self, update: ShrinkWorkspaceUpdate) -> Option<&StorageMoveRequest> {
        self.request
            .move_to
            .as_ref()
            .filter(|_| matches!(update, ShrinkWorkspaceUpdate::Switch))
    }

    pub(crate) fn has_project_seed_clones(&self) -> bool {
        self.copy_roles()
            .iter()
            .all(|role| self.move_seeds.contains_key(*role))
    }

    pub(crate) fn uses_project_seed(&self) -> bool {
        self.request.local_project().is_some() && self.resume && self.move_seed_complete
    }

    pub(crate) fn source_bindings(&self) -> impl Iterator<Item = &WorkspaceHomeVolumeBinding> {
        self.home.source.iter().chain(
            self.temporary
                .source
                .iter()
                .filter(|binding| Some(*binding) != self.home.source.as_ref()),
        )
    }

    fn source_scratch_binding(&self, workspace: &Workspace) -> Option<&WorkspaceHomeVolumeBinding> {
        // The journal pins both roles, but a zero-scratch workspace mounts
        // temporary/ implicitly. Persisting Home as a 0 GiB binding is invalid.
        if workspace.template.storage_policy.temporary_storage_gib == 0
            && self.request.shared_source()
        {
            None
        } else {
            self.temporary.source.as_ref()
        }
    }

    pub(crate) fn copy_roles(&self) -> &'static [&'static str] {
        if self.request.discard_temporary() {
            &["home"]
        } else {
            &["home", "temporary"]
        }
    }

    fn project_ready_to_stop(&self) -> bool {
        self.request.local_project().is_none()
            || (self.project_idmap_max.is_some()
                && (!self.resume || self.has_project_seed_clones()))
    }

    fn absent_scratch_matches_source(&self) -> bool {
        !self.resume
            && self.original_temporary_storage_gib > 0
            && self.temporary.source.is_none()
            && self.temporary.source_volume.is_none()
    }

    fn validate_project_update(
        &self,
        previous: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<(), StorageError> {
        if previous.local_source.is_some() && previous.local_source != self.local_source
            || self.local_source.is_some()
                && (self.resume
                    || !self.request.shared_source()
                    || !self.sources_retained
                    || self.reclaimable
                    || self.home.source_volume.is_some()
                    || self.temporary.source_volume.is_some())
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.project_idmap_max != previous.project_idmap_max
            && !(previous.project_idmap_max.is_none()
                && self.request.local_project().is_some()
                && previous.phase == StorageShrinkPhase::Queued
                && self.phase == StorageShrinkPhase::Queued
                && self.project_idmap_max.is_some_and(|max| max >= 65535)
                && matches!(update, ShrinkWorkspaceUpdate::None))
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if (previous.request.local_project().is_some() || self.request.local_project().is_some())
            && (previous.request != self.request
                || self.block_transfer.is_some()
                || !self.home.preserves_recorded_volumes(&previous.home)
                || !self
                    .temporary
                    .preserves_recorded_volumes(&previous.temporary))
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.request.missing_temporary_source() {
            // Discarding absent scratch never authorizes removing Home. Only
            // confirm_storage_shrink can put the persisted move into Reclaiming.
            use StorageShrinkPhase::{Reclaimed, Reclaiming};
            if !self.absent_scratch_matches_source()
                || matches!(update, ShrinkWorkspaceUpdate::Resume)
                || previous.phase != Reclaiming
                    && (!self.sources_retained || matches!(self.phase, Reclaiming | Reclaimed))
            {
                return Err(StorageError::WorkspaceStorageShrinkConflict);
            }
        }
        Ok(())
    }

    fn prepare_save(
        &self,
        workspace: &Workspace,
        previous: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<Self, StorageError> {
        self.validate_project_update(previous, update)?;
        let mut recorded = self.clone();
        if self.block_transfer_challenge != previous.block_transfer_challenge {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.block_transfer != previous.block_transfer
            && !(previous.block_transfer.is_none()
                && previous.phase == StorageShrinkPhase::Queued
                && previous.home.source_volume.is_none()
                && previous.home.destination.is_none()
                && previous.resume
                && previous.request.move_to.is_some()
                && self.phase == StorageShrinkPhase::Queued
                && self.home.destination.is_none()
                && matches!(update, ShrinkWorkspaceUpdate::None))
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.request.upgrade_scratch_runtime || previous.request.upgrade_scratch_runtime {
            return self.prepare_scratch_runtime_upgrade(workspace, previous, update);
        }
        if self.request.move_to.is_none() {
            return Ok(recorded);
        }
        // Publish the challenge in the transaction that records the stopped
        // workspace. A retry can only read that challenge, never replace it.
        if self.block_transfer.is_some()
            && self.phase == StorageShrinkPhase::Copying
            && previous.phase != StorageShrinkPhase::Copying
        {
            if previous.phase != StorageShrinkPhase::Stopping
                || !matches!(update, ShrinkWorkspaceUpdate::Stopped)
                || !previous.move_seed_complete
                || previous.block_transfer_challenge.is_some()
            {
                return Err(StorageError::WorkspaceStorageShrinkConflict);
            }
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| StorageError::RandomSource)?;
            recorded.block_transfer_challenge =
                Some(uuid::Builder::from_random_bytes(bytes).into_uuid());
        }
        let switching_move = self.move_cutover_target(update).is_some();
        let freezing = previous.phase == StorageShrinkPhase::Queued
            && self.phase == StorageShrinkPhase::Stopping
            && matches!(update, ShrinkWorkspaceUpdate::Stopping);
        if freezing && !previous.project_ready_to_stop() {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if self.request != previous.request
            || self.move_placement != previous.move_placement
            || self.move_node_selector != previous.move_node_selector
            || self.resume != previous.resume
            || (freezing
                && previous.resume
                && (!previous.move_seed_complete || self.move_cutover_deadline.is_none()))
            || (self.move_cutover_deadline != previous.move_cutover_deadline
                && (previous.move_cutover_deadline.is_some()
                    || !previous.move_seed_complete
                    || !freezing
                    || !previous.resume))
            || self.switched != (previous.switched || switching_move)
            || previous.switched && matches!(update, ShrinkWorkspaceUpdate::Rollback)
            || !previous.switched && previous.move_generation != Some(workspace.generation)
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        if switching_move {
            validate_move_switch(workspace, previous, self)?;
            recorded.move_generation = None;
        } else {
            recorded.move_generation = previous.move_generation.map(|generation| {
                generation + u64::from(!matches!(update, ShrinkWorkspaceUpdate::None))
            });
        }
        Ok(recorded)
    }

    fn prepare_scratch_runtime_upgrade(
        &self,
        workspace: &Workspace,
        previous: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<Self, StorageError> {
        let conflict = StorageError::WorkspaceStorageShrinkConflict;
        let switching = matches!(update, ShrinkWorkspaceUpdate::Switch);
        if self.request != previous.request
            || !self.scratch_layout_transition_allowed(previous, update)
            || previous.move_generation != Some(workspace.generation)
            || self.home != previous.home
            || self.home.source != workspace.home_volume_binding
            || !self
                .temporary
                .preserves_recorded_volumes(&previous.temporary)
            || self.switched != (previous.switched || switching)
            || previous.switched
                && (self.temporary != previous.temporary
                    || workspace.scratch_volume_binding != previous.temporary.destination)
            || self.resume != previous.resume
            || !self.sources_retained
            || self.reclaimable
        {
            return Err(conflict);
        }
        self.validate_scratch_runtime_workspace_update(workspace, previous, update)?;
        let mut recorded = self.clone();
        recorded.move_generation = previous
            .move_generation
            .filter(|_| self.phase.active())
            .map(|generation| {
                generation + u64::from(!matches!(update, ShrinkWorkspaceUpdate::None))
            });
        Ok(recorded)
    }

    fn validate_scratch_runtime_workspace_update(
        &self,
        workspace: &Workspace,
        previous: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<(), StorageError> {
        use StorageShrinkPhase as Phase;
        let reusing_scratch = self.scratch_layout_token.is_some();
        let state = workspace.state;
        let initially = if self.resume {
            WorkspaceState::Ready
        } else {
            WorkspaceState::Stopped
        };
        let resuming = if self.resume {
            Phase::Resuming
        } else {
            Phase::Completed
        };
        match (update, previous.phase, self.phase) {
            (ShrinkWorkspaceUpdate::None, Phase::Queued, Phase::Queued | Phase::Failed)
                if state == initially => {}
            (
                ShrinkWorkspaceUpdate::None,
                _,
                Phase::Measuring | Phase::Copying | Phase::Verifying | Phase::Switching,
            ) if !reusing_scratch && !self.switched && state == WorkspaceState::Stopped => {}
            (ShrinkWorkspaceUpdate::None, Phase::Queued | Phase::Measuring, Phase::Measuring)
                if reusing_scratch && !self.switched && state == WorkspaceState::Stopped => {}
            (ShrinkWorkspaceUpdate::None, Phase::Measuring, Phase::Switching)
                if reusing_scratch && !self.switched && state == WorkspaceState::Stopped =>
            {
                validate_scratch_runtime_reuse(workspace, self)?;
            }
            (ShrinkWorkspaceUpdate::None, _, Phase::RollingBack | Phase::Failed)
                if !self.resume && !self.switched && state == WorkspaceState::Stopped => {}
            (ShrinkWorkspaceUpdate::None, Phase::RollingBack, Phase::RollingBack)
                if !self.switched && state == WorkspaceState::Stopping => {}
            (ShrinkWorkspaceUpdate::None, Phase::Resuming, Phase::Completed)
                if self.switched && state == WorkspaceState::Ready => {}
            (ShrinkWorkspaceUpdate::Stopping, Phase::Queued, Phase::Stopping)
                if self.resume
                    && state == WorkspaceState::Ready
                    && self.temporary.source_volume.is_some() =>
            {
                let source = self
                    .temporary
                    .source
                    .as_ref()
                    .ok_or(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)?;
                if source.capacity_gib != workspace.template.storage_policy.temporary_storage_gib {
                    return Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade);
                }
            }
            (ShrinkWorkspaceUpdate::Stopped, Phase::Stopping, Phase::Measuring)
                if self.resume && state == WorkspaceState::Stopping => {}
            (ShrinkWorkspaceUpdate::Switch, Phase::Switching, phase)
                if phase == resuming
                    && !previous.switched
                    && state == WorkspaceState::Stopped
                    && self.temporary == previous.temporary =>
            {
                if reusing_scratch {
                    validate_scratch_runtime_reuse(workspace, self)?;
                } else {
                    validate_scratch_runtime_replacement(workspace, self)?;
                }
            }
            (ShrinkWorkspaceUpdate::Resume, Phase::Resuming, Phase::Resuming)
                if self.switched && self.resume && state == WorkspaceState::Stopped => {}
            (ShrinkWorkspaceUpdate::Stopping, prior, Phase::RollingBack)
                if self.resume
                    && prior != Phase::Queued
                    && matches!(
                        state,
                        WorkspaceState::Stopping
                            | WorkspaceState::Stopped
                            | WorkspaceState::Starting
                    ) => {}
            (ShrinkWorkspaceUpdate::Rollback, Phase::RollingBack, Phase::Failed)
                if self.resume && !self.switched && state == WorkspaceState::Stopping => {}
            (ShrinkWorkspaceUpdate::Stopped, Phase::RollingBack, Phase::Failed)
                if self.resume && self.switched && state == WorkspaceState::Stopping => {}
            _ => return Err(StorageError::WorkspaceStorageShrinkConflict),
        }
        Ok(())
    }

    fn scratch_layout_transition_allowed(
        &self,
        previous: &Self,
        update: ShrinkWorkspaceUpdate,
    ) -> bool {
        use StorageShrinkPhase as Phase;
        if self.scratch_layout_token != previous.scratch_layout_token
            && !(previous.scratch_layout_token.is_none()
                && self.scratch_layout_token.is_some()
                && previous.phase == Phase::Queued
                && matches!(
                    self.phase,
                    Phase::Queued | Phase::Stopping | Phase::Measuring
                )
                && self.temporary.source.is_some()
                && self.temporary.source_volume.is_some())
        {
            return false;
        }
        if self.scratch_layout_restored != previous.scratch_layout_restored {
            return self.scratch_layout_restored
                && self.scratch_layout_token.is_some()
                && !previous.switched
                && previous.phase == Phase::RollingBack
                && self.phase == Phase::RollingBack
                && matches!(update, ShrinkWorkspaceUpdate::None);
        }
        self.phase != Phase::Failed
            || self.switched
            || self.scratch_layout_token.is_none()
            || self.scratch_layout_restored
    }

    fn record_move_placement(
        &mut self,
        workspace: &mut Workspace,
        target: &StorageMoveRequest,
        placement: WorkspacePlacement,
        selected: BTreeMap<String, String>,
    ) -> Result<(), StorageError> {
        if selected != self.move_node_selector {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        workspace.node_pool.clone_from(&target.node_pool);
        workspace.node_name = Some(target.node_name.clone());
        self.move_placement = Some(placement);
        Ok(())
    }

    fn apply_workspace_update(
        &self,
        workspace: &mut Workspace,
        yaml: &str,
        update: ShrinkWorkspaceUpdate,
    ) -> Result<WorkspaceTemplateDocument, StorageError> {
        let mut document: WorkspaceTemplateDocument =
            serde_yaml_ng::from_str(yaml).map_err(|_| StorageError::InvalidWorkspace)?;
        if self.request.upgrade_scratch_runtime {
            match update {
                ShrinkWorkspaceUpdate::Switch => {
                    let runtime_class = self
                        .request
                        .managed_scratch_runtime(workspace)
                        .ok_or(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)?;
                    document.spec.runtime_class_name = Some(runtime_class.to_owned());
                    workspace
                        .scratch_volume_binding
                        .clone_from(&self.temporary.destination);
                    return Ok(document);
                }
                ShrinkWorkspaceUpdate::Rollback => {
                    // Stopping already recorded the original temporary claim. Start it
                    // normally with the unchanged runtime and claim bindings.
                    workspace.state = WorkspaceState::Starting;
                    return Ok(document);
                }
                _ => {}
            }
        }
        apply_shrink_workspace_update(workspace, &mut document, self, update)?;
        if self.move_cutover_target(update).is_some() {
            // Keep the workspace snapshot and update its placement from the selected template.
            document.spec.placement = self
                .move_placement
                .clone()
                .ok_or(StorageError::InvalidWorkspaceStorageMove)?;
        }
        Ok(document)
    }

    pub(crate) fn public_status(self) -> Self {
        let mut status = self.status_for_storage_reader(false);
        status.paused = None;
        status.recovery_only = None;
        status
    }

    pub(crate) fn status_for_storage_reader(mut self, operator: bool) -> Self {
        // `operator` grants external transfer details, not general status access.
        self.paused = Some(self.move_paused());
        self.recovery_only = self.recovery_paused.then_some(true);
        if !operator && let Some(target) = &mut self.request.move_to {
            target.local_project = None;
        }
        if !operator || self.phase != StorageShrinkPhase::Copying || self.block_transfer.is_none() {
            self.block_transfer_challenge = None;
        }
        self.move_placement = None;
        self.move_node_selector.clear();
        self.move_source_node_ip = None;
        self.local_source = None;
        self.block_transfer = None;
        self.move_seeds.clear();
        self.move_seed_complete = false;
        self.reset_delta = false;
        self.recovery_paused = false;
        self.move_cutover_deadline = None;
        self.scratch_layout_token = None;
        self.scratch_layout_restored = false;
        self.move_generation = None;
        self
    }

    pub(crate) fn new(
        workspace_id: Uuid,
        request: StorageShrinkRequest,
        actor_user_id: Uuid,
        now: i64,
    ) -> Self {
        Self {
            id: Uuid::now_v7(),
            workspace_id,
            phase: StorageShrinkPhase::Queued,
            error: None,
            home: StorageShrinkVolume::new(request.home_gib),
            temporary: StorageShrinkVolume::new(request.temporary_storage_gib),
            resume: false,
            created_at: now,
            updated_at: now,
            actor_user_id,
            request,
            original_home_gib: 0,
            original_temporary_storage_gib: 0,
            switched: false,
            sources_retained: true,
            reclaimable: false,
            helper_pod_uids: Default::default(),
            move_progress: None,
            move_placement: None,
            move_node_selector: Default::default(),
            move_source_node_ip: None,
            block_transfer: None,
            block_transfer_challenge: None,
            move_seeds: BTreeMap::new(),
            move_seed_complete: false,
            reset_delta: false,
            paused: None,
            recovery_only: None,
            recovery_paused: false,
            local_source: None,
            project_idmap_max: None,
            move_cutover_deadline: None,
            scratch_layout_token: None,
            scratch_layout_restored: false,
            move_generation: None,
        }
    }
}

impl StorageShrinkVolume {
    fn preserves_recorded_volumes(&self, previous: &Self) -> bool {
        (previous.source.is_none() || previous.source == self.source)
            && (previous.destination.is_none() || previous.destination == self.destination)
            && (previous.source_volume.is_none() || previous.source_volume == self.source_volume)
            && (previous.destination_volume.is_none()
                || previous.destination_volume == self.destination_volume)
    }
}

fn replay_active_shrink(
    active_json: &str,
    requested: &StorageShrinkOperation,
) -> Result<StorageShrinkOperation, StorageError> {
    let active: StorageShrinkOperation = serde_json::from_str(active_json)?;
    if active.request != requested.request || active.actor_user_id != requested.actor_user_id {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(active)
}

fn ensure_shrink_sources_confirmed(previous_json: Option<&str>) -> Result<(), StorageError> {
    if let Some(previous_json) = previous_json {
        let previous: StorageShrinkOperation = serde_json::from_str(previous_json)?;
        if previous.reclaimable {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
    }
    Ok(())
}

fn apply_shrink_workspace_update(
    workspace: &mut Workspace,
    document: &mut WorkspaceTemplateDocument,
    operation: &StorageShrinkOperation,
    update: ShrinkWorkspaceUpdate,
) -> Result<(), StorageError> {
    match update {
        ShrinkWorkspaceUpdate::Stopping => {
            workspace.state = WorkspaceState::Stopping;
            if !operation.switched {
                workspace.scratch_volume_binding =
                    operation.source_scratch_binding(workspace).cloned();
            }
        }
        ShrinkWorkspaceUpdate::Stopped => workspace.state = WorkspaceState::Stopped,
        ShrinkWorkspaceUpdate::Switch | ShrinkWorkspaceUpdate::Rollback => {
            let switching = matches!(update, ShrinkWorkspaceUpdate::Switch);
            let moving = operation.request.move_to.is_some();
            if switching
                && !moving
                && (operation.home.target_gib.is_some() && !operation.home.verified
                    || operation.temporary.target_gib.is_some() && !operation.temporary.verified)
            {
                return Err(StorageError::InvalidWorkspaceStorageShrink);
            }
            if switching && !moving {
                validate_verified_destination(&operation.home)?;
                validate_verified_destination(&operation.temporary)?;
            }
            workspace.home_volume_binding = if switching {
                operation
                    .home
                    .destination
                    .clone()
                    .or(operation.home.source.clone())
            } else {
                operation.home.source.clone()
            };
            workspace.scratch_volume_binding = if switching {
                operation
                    .temporary
                    .destination
                    .clone()
                    .or(operation.temporary.source.clone())
            } else {
                operation.source_scratch_binding(workspace).cloned()
            };
            if moving && switching {
                document.spec.resources.disk_gib = operation
                    .home
                    .target_gib
                    .ok_or(StorageError::InvalidWorkspaceStorageMove)?;
                if let Some(target) = operation.temporary.target_gib {
                    document.spec.storage_policy.temporary_storage_gib = target;
                }
            } else if !moving {
                document.spec.resources.disk_gib = if switching {
                    operation
                        .home
                        .target_gib
                        .unwrap_or(operation.original_home_gib)
                } else {
                    operation.original_home_gib
                };
                document.spec.storage_policy.temporary_storage_gib = if switching {
                    operation
                        .temporary
                        .target_gib
                        .unwrap_or(operation.original_temporary_storage_gib)
                } else {
                    operation.original_temporary_storage_gib
                };
            }
            workspace.state = if moving && !switching && operation.resume {
                WorkspaceState::Starting
            } else {
                WorkspaceState::Stopped
            };
        }
        ShrinkWorkspaceUpdate::Resume => workspace.state = WorkspaceState::Starting,
        ShrinkWorkspaceUpdate::None => unreachable!(),
    }
    Ok(())
}

fn validate_move_switch(
    workspace: &Workspace,
    previous: &StorageShrinkOperation,
    operation: &StorageShrinkOperation,
) -> Result<(), StorageError> {
    let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", workspace.short_id));
    let effective_home = match workspace.home_volume_binding.as_ref() {
        Some(current) => operation.home.source.as_ref() == Some(current),
        None => operation
            .home
            .source
            .as_ref()
            .is_some_and(|source| source.claim_name == names.data_pvc_ordinal_zero()),
    };
    if workspace.state != WorkspaceState::Stopped
        || previous.phase != StorageShrinkPhase::Switching
        || operation.phase != StorageShrinkPhase::Resuming
        || previous.home != operation.home
        || previous.temporary != operation.temporary
        || !effective_home
        // Stopping pins a separate scratch claim, never an implicit subdirectory.
        || workspace.scratch_volume_binding.as_ref() != operation.source_scratch_binding(workspace)
        || !operation.sources_retained
    {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    validate_move_pair(operation)
}

fn scratch_runtime_source_matches(
    workspace: &Workspace,
    source: &WorkspaceHomeVolumeBinding,
) -> bool {
    workspace.scratch_volume_binding.as_ref().map_or_else(
        || {
            let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", workspace.short_id));
            source.claim_name == names.scratch_pvc()
        },
        |binding| source == binding,
    )
}

fn validate_scratch_runtime_replacement(
    workspace: &Workspace,
    operation: &StorageShrinkOperation,
) -> Result<(), StorageError> {
    let volume = &operation.temporary;
    let invalid = StorageError::InvalidWorkspaceScratchRuntimeUpgrade;
    let Some(source) = volume.source.as_ref() else {
        return if workspace.scratch_volume_binding.is_none()
            && *volume == StorageShrinkVolume::new(None)
        {
            Ok(())
        } else {
            Err(invalid)
        };
    };
    if !scratch_runtime_source_matches(workspace, source)
        || volume.target_gib != Some(source.capacity_gib)
        || !volume.destination.as_ref().is_some_and(|destination| {
            destination.claim_name == format!("shrink-{}-temporary", operation.id.simple())
                && source.claim_name != destination.claim_name
        })
        || !verified_storage_replacement(volume, source.capacity_gib)
        || !volume
            .source_volume
            .as_ref()
            .zip(volume.destination_volume.as_ref())
            .is_some_and(|(source, destination)| {
                source.csi_driver == "topolvm.io"
                    && destination.csi_driver == "topolvm.io"
                    && source.pv_name != destination.pv_name
            })
    {
        return Err(invalid);
    }
    Ok(())
}

fn validate_scratch_runtime_reuse(
    workspace: &Workspace,
    operation: &StorageShrinkOperation,
) -> Result<(), StorageError> {
    let volume = &operation.temporary;
    let invalid = StorageError::InvalidWorkspaceScratchRuntimeUpgrade;
    let source = volume
        .source
        .as_ref()
        .ok_or(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)?;
    if !scratch_runtime_source_matches(workspace, source)
        || !source.is_valid()
        || volume.target_gib != Some(source.capacity_gib)
        || volume.destination.as_ref() != Some(source)
        || !volume.verified
        || !volume.source_volume.as_ref().is_some_and(|identity| {
            identity.csi_driver == "topolvm.io"
                && volume.destination_volume.as_ref() == Some(identity)
        })
    {
        return Err(invalid);
    }
    Ok(())
}

impl StorageShrinkOperation {
    pub(crate) fn validate_project_bindings(&self) -> Result<(), StorageError> {
        let invalid = || StorageError::InvalidWorkspaceStorageMove;
        let target = self.request.local_project().ok_or_else(invalid)?;
        let size = self.request.home_gib.ok_or_else(invalid)?;
        let binding = self.home.destination.as_ref().ok_or_else(invalid)?;
        if !target.valid()
            || !binding.is_valid()
            || binding.claim_name != target.claim_name
            || binding.claim_uid != target.claim_uid
            || binding.capacity_gib != size
            || self.temporary.destination.as_ref() != Some(binding)
            || self.request.temporary_storage_gib.is_some()
            || self.request.reclaim_source
            || self.block_transfer.is_some()
        {
            return Err(invalid());
        }
        let mut pvs = std::collections::BTreeSet::new();
        let mut handles = std::collections::BTreeSet::new();
        let shared = self.request.shared_source();
        if shared
            && (self.home.source != self.temporary.source
                || self.home.source_volume != self.temporary.source_volume)
        {
            return Err(invalid());
        }
        if let Some(local) = &self.local_source {
            let same_node = self
                .request
                .move_to
                .as_ref()
                .is_some_and(|m| m.node_name == local.node);
            let source = std::path::Path::new(&local.path);
            let destination = std::path::Path::new(&target.path);
            if !shared
                || self.resume
                || self.home.source_volume.is_some()
                || local.pv_uid.is_empty()
                || local.pv_uid == target.pv_uid
                || local.pv_name == target.pv_name
                || same_node && (source.starts_with(destination) || destination.starts_with(source))
            {
                return Err(invalid());
            }
        }
        for (volume, uid) in [
            (&self.home, Some(&target.source_home_uid)),
            (&self.temporary, target.source_temporary_uid.as_ref()),
        ] {
            if volume.destination_volume.is_some() || volume.target_gib != Some(size) {
                return Err(invalid());
            }
            let Some(uid) = uid else {
                if !self.absent_scratch_matches_source() {
                    return Err(invalid());
                }
                continue;
            };
            let source = volume.source.as_ref().ok_or_else(invalid)?;
            if !source.is_valid()
                || source.claim_uid != *uid
                || source.namespace != binding.namespace
                || source.claim_name == binding.claim_name
            {
                return Err(invalid());
            }
            if self.local_source.is_some() {
                continue;
            }
            let pv = volume.source_volume.as_ref().ok_or_else(invalid)?;
            if pv.csi_driver != "topolvm.io"
                || pv.pv_uid.is_empty()
                || pv.csi_volume_handle.is_empty()
                || pv.pv_uid == target.pv_uid
                || pv.pv_name == target.pv_name
                || !shared && (!pvs.insert(&pv.pv_uid) || !handles.insert(&pv.csi_volume_handle))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

fn validate_move_pair(operation: &StorageShrinkOperation) -> Result<(), StorageError> {
    let invalid = || StorageError::InvalidWorkspaceStorageMove;
    if operation.request.local_project().is_some() {
        operation.validate_project_bindings()?;
        if operation.project_idmap_max.is_none() {
            return Err(invalid());
        }
        let missing_proof = |v: &StorageShrinkVolume| {
            !v.verified
                || v.digest
                    .as_ref()
                    .is_none_or(|d| d.len() != 64 || !d.bytes().all(|b| b.is_ascii_hexdigit()))
        };
        if missing_proof(&operation.home)
            || (!operation.request.discard_temporary() && missing_proof(&operation.temporary))
        {
            return Err(invalid());
        }
        return Ok(());
    }
    let mut claim_uids = std::collections::BTreeSet::new();
    let mut pv_uids = std::collections::BTreeSet::new();
    let mut handles = std::collections::BTreeSet::new();
    for (role, volume, requested_gib) in [
        ("home", &operation.home, operation.request.home_gib),
        (
            "temporary",
            &operation.temporary,
            operation.request.temporary_storage_gib,
        ),
    ] {
        if role == "temporary"
            && requested_gib.is_none()
            && volume.source.is_none()
            && volume.target_gib.is_none()
            && volume.destination.is_none()
        {
            continue;
        }
        let source = volume.source.as_ref().ok_or_else(invalid)?;
        let destination = volume.destination.as_ref().ok_or_else(invalid)?;
        let source_pv = volume.source_volume.as_ref().ok_or_else(invalid)?;
        let destination_pv = volume.destination_volume.as_ref().ok_or_else(invalid)?;
        if !source.is_valid()
            || !destination.is_valid()
            || Some(requested_gib.unwrap_or(source.capacity_gib)) != volume.target_gib
            || Some(destination.capacity_gib) != volume.target_gib
            || destination.claim_name != format!("shrink-{}-{role}", operation.id.simple())
            || source_pv.storage_class_name != destination_pv.storage_class_name
            || !volume.verified
            || volume.digest.as_deref().is_none_or(str::is_empty)
            || !claim_uids.insert(&source.claim_uid)
            || !claim_uids.insert(&destination.claim_uid)
        {
            return Err(invalid());
        }
        for identity in [source_pv, destination_pv] {
            if identity.csi_driver != "topolvm.io"
                || !pv_uids.insert(&identity.pv_uid)
                || !handles.insert(&identity.csi_volume_handle)
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn validate_retry_idle(active_operations: i64, active_jobs: i64) -> Result<(), StorageError> {
    if active_operations != 0 || active_jobs != 0 {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(())
}

fn storage_audit_action(operation: &StorageShrinkOperation, switching_move: bool) -> &'static str {
    if switching_move {
        return "workspace.storage_move_switched";
    }
    if operation.request.upgrade_scratch_runtime {
        return if operation.phase == StorageShrinkPhase::Completed {
            "workspace.scratch_runtime_upgrade_completed"
        } else {
            "workspace.scratch_runtime_upgrade_failed"
        };
    }
    match operation.phase {
        StorageShrinkPhase::Completed => "workspace.storage_shrink_completed",
        StorageShrinkPhase::Reclaimed => "workspace.storage_shrink_reclaimed",
        _ => "workspace.storage_shrink_failed",
    }
}

fn validate_retry_operation(
    stored_id: &str,
    operation_id: Uuid,
    operation: &StorageShrinkOperation,
    workspace: &Workspace,
) -> Result<(), StorageError> {
    if stored_id != operation_id.to_string()
        || operation.id != operation_id
        || operation.workspace_id != workspace.id
        || operation.phase != StorageShrinkPhase::Failed
        || !operation.switched
        || !operation.sources_retained
        || operation.reclaimable
        || operation.request.reclaim_source
        || !operation.resume
        || !(workspace.state == WorkspaceState::Ready
            || operation.request.move_to.is_some() && workspace.state == WorkspaceState::Stopped)
        || operation.request.move_to.is_none()
            && operation.request.home_gib.is_none()
            && operation.request.temporary_storage_gib.is_none()
    {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(())
}

fn validate_retry_volume(
    volume: &StorageShrinkVolume,
    requested_target: Option<u64>,
    current: Option<&WorkspaceHomeVolumeBinding>,
    current_gib: u64,
    original_gib: u64,
    namespace: &str,
) -> Result<(), StorageError> {
    if volume.target_gib != requested_target {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    let Some(target) = requested_target else {
        if volume.source.as_ref() != current
            || volume.destination.is_some()
            || current_gib != original_gib
        {
            return Err(StorageError::WorkspaceStorageShrinkConflict);
        }
        return Ok(());
    };
    validate_verified_destination(volume)
        .map_err(|_| StorageError::WorkspaceStorageShrinkConflict)?;
    let identity_recorded = |identity: &StorageVolumeIdentity| {
        [
            &identity.pv_name,
            &identity.pv_uid,
            &identity.csi_driver,
            &identity.csi_volume_handle,
            &identity.storage_class_name,
        ]
        .iter()
        .all(|value| !value.trim().is_empty())
    };
    let valid = volume.destination.as_ref() == current
        && current_gib == target
        && volume.source.as_ref().is_some_and(|source| {
            source.namespace == namespace
                && source.capacity_gib == original_gib
                && volume.destination.as_ref().is_some_and(|destination| {
                    destination.namespace == namespace
                        && source.claim_name != destination.claim_name
                })
        })
        && volume.source_volume.as_ref().is_some_and(|source| {
            identity_recorded(source)
                && volume
                    .destination_volume
                    .as_ref()
                    .is_some_and(|destination| {
                        identity_recorded(destination) && source.pv_name != destination.pv_name
                    })
        });
    if !valid {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(())
}

fn validate_verified_destination(volume: &StorageShrinkVolume) -> Result<(), StorageError> {
    let Some(target) = volume.target_gib else {
        return Ok(());
    };
    if volume
        .source
        .as_ref()
        .is_none_or(|source| source.capacity_gib <= target)
        || !verified_storage_replacement(volume, target)
        || !volume
            .source_volume
            .as_ref()
            .zip(volume.destination_volume.as_ref())
            .is_some_and(|(source, destination)| {
                source.csi_driver == destination.csi_driver
                    && source.storage_class_name == destination.storage_class_name
            })
    {
        return Err(StorageError::InvalidWorkspaceStorageShrink);
    }
    Ok(())
}

fn verified_storage_replacement(volume: &StorageShrinkVolume, target: u64) -> bool {
    volume.verified
        && volume
            .source
            .as_ref()
            .is_some_and(WorkspaceHomeVolumeBinding::is_valid)
        && volume.destination.as_ref().is_some_and(|destination| {
            destination.is_valid()
                && destination.capacity_gib == target
                && volume
                    .source
                    .as_ref()
                    .is_some_and(|source| source.claim_uid != destination.claim_uid)
        })
        && target
            .checked_mul(1 << 30)
            .is_some_and(|bytes| volume.used_bytes.is_some_and(|used| bytes > used))
        && volume.used_inodes.is_some()
        && volume
            .destination_volume
            .as_ref()
            .is_some_and(|destination| {
                volume.source_volume.as_ref().is_some_and(|source| {
                    source.pv_uid != destination.pv_uid
                        && source.csi_volume_handle != destination.csi_volume_handle
                })
            })
}

pub(super) async fn guard_sqlite(
    connection: &mut sqlx::SqliteConnection,
    installation: &str,
    workspace_id: Uuid,
) -> Result<(), StorageError> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1")
        .bind(installation).bind(workspace_id.to_string()).fetch_one(connection).await?;
    if count != 0 {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(())
}

pub(super) async fn guard_postgres(
    connection: &mut sqlx::PgConnection,
    installation: &str,
    workspace_id: Uuid,
) -> Result<(), StorageError> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_storage_shrinks WHERE installation_id = $1 AND workspace_id = $2 AND active = 1")
        .bind(installation).bind(workspace_id.to_string()).fetch_one(connection).await?;
    if count != 0 {
        return Err(StorageError::WorkspaceStorageShrinkConflict);
    }
    Ok(())
}

#[cfg(test)]
#[path = "workspace_storage_shrink/tests.rs"]
mod tests;
