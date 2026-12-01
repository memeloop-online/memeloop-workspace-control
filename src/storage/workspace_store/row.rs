use sqlx::{Row, postgres::PgRow, sqlite::SqliteRow};
use uuid::Uuid;

use crate::{
    config::InstallationId,
    storage::StorageError,
    templates::WorkspaceTemplateDocument,
    workspace_runtime::WorkspaceRuntimeIdentity,
    workspaces::{Workspace, WorkspaceHomeVolumeBinding, WorkspaceState},
};

pub(crate) const WORKSPACE_COLUMNS: &str = "id, short_id, organization_id, owner_id, name, \
    template_id, template_snapshot_yaml, node_pool, node_name, state, \
    generation, created_at, updated_at, home_pvc_namespace, home_pvc_name, home_pvc_uid, home_pvc_capacity_gib, scratch_volume_binding_json";

pub(crate) fn select_workspace_sql(installation: &str, id: &str) -> String {
    format!(
        "SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE installation_id = {installation} AND id = {id}"
    )
}

pub(crate) fn select_workspace_by_short_id_sql(installation: &str, short_id: &str) -> String {
    format!(
        "SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE installation_id = {installation} AND short_id = {short_id}"
    )
}

pub(crate) fn select_workspace_by_route_key_sql(installation: &str, route_key: &str) -> String {
    format!(
        "SELECT {WORKSPACE_COLUMNS} FROM workspaces WHERE installation_id = {installation} \
         AND length({route_key}) = length({installation}) + 17 \
         AND {route_key} = {installation} || '-' || short_id \
         AND short_id = substr({route_key}, length({installation}) + 2)"
    )
}

pub(crate) fn decode_sqlite(
    row: SqliteRow,
    installation_id: &InstallationId,
) -> Result<Workspace, StorageError> {
    decode_workspace(&row, installation_id)
}

pub(crate) fn decode_postgres(
    row: PgRow,
    installation_id: &InstallationId,
) -> Result<Workspace, StorageError> {
    decode_workspace(&row, installation_id)
}

fn decode_workspace<R: Row>(
    row: &R,
    installation_id: &InstallationId,
) -> Result<Workspace, StorageError>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: for<'decode> sqlx::Decode<'decode, R::Database> + sqlx::Type<R::Database>,
    i64: for<'decode> sqlx::Decode<'decode, R::Database> + sqlx::Type<R::Database>,
{
    let state: String = row.try_get("state")?;
    let template_id: Option<String> = row.try_get("template_id")?;
    let yaml: String = row.try_get("template_snapshot_yaml")?;
    let document =
        WorkspaceTemplateDocument::parse(&yaml).map_err(|_| StorageError::InvalidWorkspace)?;
    let home_volume_binding = match (
        row.try_get::<Option<String>, _>("home_pvc_namespace")?,
        row.try_get::<Option<String>, _>("home_pvc_name")?,
        row.try_get::<Option<String>, _>("home_pvc_uid")?,
        row.try_get::<Option<i64>, _>("home_pvc_capacity_gib")?,
    ) {
        (None, None, None, None) => None,
        (Some(namespace), Some(claim_name), Some(claim_uid), Some(capacity)) => {
            let binding = WorkspaceHomeVolumeBinding {
                namespace,
                claim_name,
                claim_uid,
                capacity_gib: u64::try_from(capacity)
                    .map_err(|_| StorageError::InvalidWorkspace)?,
            };
            if !binding.is_valid() || binding.capacity_gib != document.spec.resources.disk_gib {
                return Err(StorageError::InvalidWorkspace);
            }
            Some(binding)
        }
        _ => return Err(StorageError::InvalidWorkspace),
    };
    let id = Uuid::parse_str(&row.try_get::<String, _>("id")?)?;
    let short_id: String = row.try_get("short_id")?;
    let runtime = WorkspaceRuntimeIdentity;
    runtime
        .validate_for_workspace(installation_id, id, &short_id)
        .map_err(|_| StorageError::InvalidWorkspace)?;
    Ok(Workspace {
        id,
        short_id,
        organization_id: Uuid::parse_str(&row.try_get::<String, _>("organization_id")?)?,
        owner_id: Uuid::parse_str(&row.try_get::<String, _>("owner_id")?)?,
        name: row.try_get("name")?,
        template_id: template_id.map(|id| Uuid::parse_str(&id)).transpose()?,
        node_pool: row.try_get("node_pool")?,
        node_name: row.try_get("node_name")?,
        runtime,
        home_volume_binding,
        scratch_volume_binding: row
            .try_get::<Option<String>, _>("scratch_volume_binding_json")?
            .map(|json| serde_json::from_str(&json))
            .transpose()?,
        template: document.spec,
        state: WorkspaceState::from_database(&state)
            .ok_or(StorageError::UnknownWorkspaceState(state))?,
        generation: u64::try_from(row.try_get::<i64, _>("generation")?)
            .map_err(|_| StorageError::InvalidWorkspace)?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
