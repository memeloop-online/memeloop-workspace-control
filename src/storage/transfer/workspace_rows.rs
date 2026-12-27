use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    config::InstallationId,
    kubernetes::storage_growth::GrowthVolume,
    storage::{StorageError, workspace_storage_growth::StorageGrowth},
    workspace_runtime::{WorkspaceRuntimeIdentity, WorkspaceRuntimeNames, workspace_short_id_for},
    workspaces::Workspace,
};

// Home expansion charges the target before CSI applies it. The job may still
// be leased after the template is updated or the reservation is released.
pub(super) fn reserved_disk(
    installation: &InstallationId,
    workspace: &Workspace,
    payload: Option<&str>,
) -> Result<u64, StorageError> {
    let current = workspace.template.resources.disk_gib;
    let Some(payload) = payload else {
        return Ok(current);
    };
    let growth: StorageGrowth = serde_json::from_str(payload)?;
    if growth.rejection.is_some() {
        return Ok(current);
    }
    let runtime =
        WorkspaceRuntimeNames::for_workspace(installation, &workspace.runtime, &workspace.short_id)
            .map_err(|_| StorageError::InvalidWorkspace)?;
    let (_, name, binding) = growth.volume.target(&runtime.resources, workspace);
    let size = growth.volume.capacity(workspace);
    let is_home = matches!(growth.volume, GrowthVolume::Home);
    if growth.requested_gib <= growth.previous_gib
        || (size != growth.previous_gib && size != growth.requested_gib)
        || name != growth.claim.name
        || binding.is_some_and(|b| b.claim_uid != growth.claim.uid)
        || (!is_home
            && (crate::kubernetes::shared_home_scratch_claim(workspace)
                || name == GrowthVolume::Home.target(&runtime.resources, workspace).1))
    {
        return Err(StorageError::InvalidWorkspace);
    }
    Ok(if is_home {
        growth.requested_gib
    } else {
        current
    })
}

// This is the complete current `workspaces` column set, matching the export query.
// PostgreSQL's json_populate_recordset ignores unknown JSON members, so accepting a subset
// here would make an untrusted snapshot differ from the data that is actually imported.
const WORKSPACE_COLUMNS: &[&str] = &[
    "id",
    "installation_id",
    "short_id",
    "organization_id",
    "owner_id",
    "name",
    "template_id",
    "image",
    "access_mode",
    "state",
    "cpu_millis",
    "memory_mib",
    "gpu_count",
    "disk_gib",
    "temporary_storage_gib",
    "node_pool",
    "node_name",
    "generation",
    "created_at",
    "updated_at",
    "deleted_at",
    "template_snapshot_yaml",
    "home_pvc_name",
    "home_pvc_namespace",
    "home_pvc_uid",
    "home_pvc_capacity_gib",
    "scratch_volume_binding_json",
];

pub(super) fn validate(
    rows: &[Value],
    installation_id: &InstallationId,
) -> Result<(), StorageError> {
    for row in rows {
        let object = row.as_object().ok_or(StorageError::InvalidWorkspace)?;
        validate_columns(object)?;
        let id = Uuid::parse_str(&required_string(object, "id")?)
            .map_err(|_| StorageError::InvalidWorkspace)?;
        let short_id = required_string(object, "short_id")?;
        if short_id != workspace_short_id_for(id) {
            return Err(StorageError::InvalidWorkspace);
        }
        WorkspaceRuntimeIdentity
            .validate_for_workspace(installation_id, id, &short_id)
            .map_err(|_| StorageError::InvalidWorkspace)?;
    }
    Ok(())
}

fn validate_columns(object: &Map<String, Value>) -> Result<(), StorageError> {
    if object.len() != WORKSPACE_COLUMNS.len()
        || WORKSPACE_COLUMNS
            .iter()
            .any(|column| !object.contains_key(*column))
    {
        return Err(StorageError::InvalidWorkspace);
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, StorageError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(StorageError::InvalidWorkspace)
}
