use sqlx::{PgConnection, SqliteConnection};
use uuid::Uuid;

use crate::{
    crypto::EnvelopeCipher,
    injections::InjectionItem,
    templates::WorkspaceTemplateDocument,
    workspace_runtime::{WorkspaceRuntimeIdentity, workspace_short_id_for},
    workspaces::{Workspace, WorkspaceState},
};

use super::CreateWorkspace;
use crate::storage::{StorageError, WorkspaceInjectionRefs, WorkspacePlacementChoice};

pub(super) struct WorkspaceCreation<'a> {
    pub(super) command: &'a CreateWorkspace,
    pub(super) placement: WorkspacePlacementChoice<'a>,
    pub(super) injection_refs: &'a WorkspaceInjectionRefs,
    pub(super) inline: Option<(&'a EnvelopeCipher, &'a [InjectionItem])>,
    pub(super) admitted_template_yaml: Option<&'a str>,
    pub(super) cpu_overcommit_ratio: u16,
    pub(super) allow_cluster_access: bool,
    pub(super) actor_user_id: Uuid,
    pub(super) now: i64,
}

pub(super) async fn create_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    creation: &WorkspaceCreation<'_>,
) -> Result<Workspace, StorageError> {
    let command = creation.command;
    let mut snapshot = crate::storage::template_store::resolve_template_sqlite(
        connection,
        installation_id,
        command.template_id,
        command.organization_id,
        creation.allow_cluster_access,
    )
    .await?;
    verify_admitted_template(creation, &snapshot)?;
    let (node_pool, _) = crate::storage::node_pool_store::select_node_pool_sqlite(
        connection,
        installation_id,
        &snapshot.spec.placement,
        creation.placement,
    )
    .await?;
    let yaml = apply_creation_overrides(creation, &mut snapshot)?;
    let workspace = build_workspace(
        command,
        snapshot,
        node_pool,
        creation.placement.node_name,
        creation.now,
    )?;
    crate::storage::workspace_admission::admit_sqlite(connection, installation_id, &workspace)
        .await?;
    insert_sqlite(connection, installation_id, &workspace, &yaml, creation.now).await?;
    insert_injections_sqlite(connection, installation_id, &workspace, creation).await?;
    enqueue_and_audit_sqlite(connection, installation_id, &workspace, creation).await?;
    Ok(workspace)
}

pub(super) async fn create_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    creation: &WorkspaceCreation<'_>,
) -> Result<Workspace, StorageError> {
    let command = creation.command;
    let mut snapshot = crate::storage::template_store::resolve_template_postgres(
        connection,
        installation_id,
        command.template_id,
        command.organization_id,
        creation.allow_cluster_access,
    )
    .await?;
    verify_admitted_template(creation, &snapshot)?;
    let (node_pool, _) = crate::storage::node_pool_store::select_node_pool_postgres(
        connection,
        installation_id,
        &snapshot.spec.placement,
        creation.placement,
    )
    .await?;
    let yaml = apply_creation_overrides(creation, &mut snapshot)?;
    let workspace = build_workspace(
        command,
        snapshot,
        node_pool,
        creation.placement.node_name,
        creation.now,
    )?;
    crate::storage::workspace_admission::admit_postgres(connection, installation_id, &workspace)
        .await?;
    insert_postgres(connection, installation_id, &workspace, &yaml, creation.now).await?;
    insert_injections_postgres(connection, installation_id, &workspace, creation).await?;
    enqueue_and_audit_postgres(connection, installation_id, &workspace, creation).await?;
    Ok(workspace)
}

fn apply_creation_overrides(
    creation: &WorkspaceCreation<'_>,
    snapshot: &mut crate::storage::template_store::ResolvedTemplateSnapshot,
) -> Result<String, StorageError> {
    let command = creation.command;
    if let Some(resources) = command.resources {
        snapshot.spec.resources = resources;
    }
    if let Some(temporary_storage_gib) = command.temporary_storage_gib {
        snapshot.spec.storage_policy.temporary_storage_gib = temporary_storage_gib;
    }
    snapshot.spec.storage_policy.use_longhorn = command.use_longhorn;
    snapshot.spec.buildkit_on_start = None;
    snapshot.spec.automatic_excluded_hosts = creation.placement.manual_only_nodes.to_vec();
    snapshot.spec.cpu_overcommit_ratio = Some(
        snapshot
            .spec
            .cpu_overcommit_ratio
            .unwrap_or(creation.cpu_overcommit_ratio),
    );
    snapshot
        .spec
        .validate()
        .map_err(|_| StorageError::InvalidWorkspace)?;
    let mut document = WorkspaceTemplateDocument::parse(&snapshot.yaml)
        .map_err(|_| StorageError::InvalidTemplate)?;
    document.spec = snapshot.spec.clone();
    document
        .to_yaml()
        .map_err(|_| StorageError::InvalidWorkspace)
}

fn build_workspace(
    command: &CreateWorkspace,
    snapshot: crate::storage::template_store::ResolvedTemplateSnapshot,
    node_pool: String,
    node_name: Option<&str>,
    now: i64,
) -> Result<Workspace, StorageError> {
    let id = Uuid::now_v7();
    // UUIDv7 starts with a timestamp, so its leading characters are identical for
    // workspaces created close together. Use the random tail for the human-facing
    // identifier to keep concurrent, bulk creation safe.
    let short_id = workspace_short_id_for(id);
    let runtime =
        WorkspaceRuntimeIdentity::new(id, &short_id).map_err(|_| StorageError::InvalidWorkspace)?;
    Ok(Workspace {
        id,
        short_id,
        organization_id: command.organization_id,
        owner_id: command.owner_id,
        name: command.name.trim().to_owned(),
        template_id: Some(command.template_id),
        node_pool,
        node_name: node_name.map(str::to_owned),
        runtime,
        home_volume_binding: None,
        scratch_volume_binding: None,
        template: snapshot.spec,
        state: WorkspaceState::Provisioning,
        generation: 1,
        created_at: now,
        updated_at: now,
    })
}

fn verify_admitted_template(
    creation: &WorkspaceCreation<'_>,
    snapshot: &crate::storage::template_store::ResolvedTemplateSnapshot,
) -> Result<(), StorageError> {
    if creation
        .admitted_template_yaml
        .is_some_and(|expected| expected != snapshot.yaml)
    {
        return Err(StorageError::TemplateNotFound);
    }
    if creation.admitted_template_yaml.is_some()
        && snapshot
            .spec
            .cpu_overcommit_ratio
            .is_some_and(|ratio| ratio != creation.cpu_overcommit_ratio)
    {
        return Err(StorageError::InvalidWorkspace);
    }
    Ok(())
}

async fn insert_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    yaml: &str,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspaces (id, installation_id, short_id, organization_id, owner_id, name, template_id, image, access_mode, state, cpu_millis, memory_mib, gpu_count, disk_gib, temporary_storage_gib, node_pool, node_name, generation, created_at, updated_at, deleted_at, template_snapshot_yaml) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,1,?18,?18,NULL,?19)")
        .bind(workspace.id.to_string()).bind(installation_id).bind(&workspace.short_id).bind(workspace.organization_id.to_string()).bind(workspace.owner_id.to_string()).bind(&workspace.name).bind(workspace.template_id.map(|id| id.to_string())).bind(&workspace.template.image).bind(workspace.template.access_mode.as_str()).bind(workspace.state.as_str()).bind(as_i64(workspace.template.resources.cpu_millis)?).bind(as_i64(workspace.template.resources.memory_mib)?).bind(i64::from(workspace.template.resources.gpu_count)).bind(as_i64(workspace.template.resources.disk_gib)?).bind(as_i64(workspace.template.storage_policy.temporary_storage_gib)?).bind(&workspace.node_pool).bind(workspace.node_name.as_deref()).bind(now).bind(yaml).execute(&mut *connection).await?;
    Ok(())
}

async fn insert_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
    yaml: &str,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspaces (id, installation_id, short_id, organization_id, owner_id, name, template_id, image, access_mode, state, cpu_millis, memory_mib, gpu_count, disk_gib, temporary_storage_gib, node_pool, node_name, generation, created_at, updated_at, deleted_at, template_snapshot_yaml) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,1,$18,$18,NULL,$19)")
        .bind(workspace.id.to_string()).bind(installation_id).bind(&workspace.short_id).bind(workspace.organization_id.to_string()).bind(workspace.owner_id.to_string()).bind(&workspace.name).bind(workspace.template_id.map(|id| id.to_string())).bind(&workspace.template.image).bind(workspace.template.access_mode.as_str()).bind(workspace.state.as_str()).bind(as_i64(workspace.template.resources.cpu_millis)?).bind(as_i64(workspace.template.resources.memory_mib)?).bind(i64::from(workspace.template.resources.gpu_count)).bind(as_i64(workspace.template.resources.disk_gib)?).bind(as_i64(workspace.template.storage_policy.temporary_storage_gib)?).bind(&workspace.node_pool).bind(workspace.node_name.as_deref()).bind(now).bind(yaml).execute(&mut *connection).await?;
    Ok(())
}

async fn insert_injections_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    creation: &WorkspaceCreation<'_>,
) -> Result<(), StorageError> {
    crate::storage::workspace_injection_refs::insert_sqlite(
        connection,
        installation_id,
        workspace.id,
        creation.injection_refs,
        creation.now,
    )
    .await?;
    if let Some((cipher, items)) = creation.inline {
        for item in items {
            crate::storage::injection_store::insert_initial_workspace_injection_sqlite(
                connection,
                cipher,
                installation_id,
                workspace.id,
                item,
                creation.actor_user_id,
                creation.now,
            )
            .await?;
        }
    }
    Ok(())
}

async fn insert_injections_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
    creation: &WorkspaceCreation<'_>,
) -> Result<(), StorageError> {
    crate::storage::workspace_injection_refs::insert_postgres(
        connection,
        installation_id,
        workspace.id,
        creation.injection_refs,
        creation.now,
    )
    .await?;
    if let Some((cipher, items)) = creation.inline {
        for item in items {
            crate::storage::injection_store::insert_initial_workspace_injection_postgres(
                connection,
                cipher,
                installation_id,
                workspace.id,
                item,
                creation.actor_user_id,
                creation.now,
            )
            .await?;
        }
    }
    Ok(())
}

async fn enqueue_and_audit_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    creation: &WorkspaceCreation<'_>,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES (?1,?2,'reconcile_workspace',?3,?4,'pending',?5,NULL,NULL,0,?5,?5)").bind(Uuid::now_v7().to_string()).bind(installation_id).bind(workspace.id.to_string()).bind(serde_json::json!({"generation": workspace.generation}).to_string()).bind(creation.now).execute(&mut *connection).await?;
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1,?2,?3,?4,?5,'workspace.create',?6,?7)").bind(Uuid::now_v7().to_string()).bind(installation_id).bind(creation.actor_user_id.to_string()).bind(workspace.organization_id.to_string()).bind(workspace.id.to_string()).bind(serde_json::json!({"name": workspace.name, "image": workspace.template.image, "template_id": workspace.template_id, "node_pool": workspace.node_pool, "node_name": workspace.node_name, "resources": workspace.template.resources, "temporary_storage_gib": workspace.template.storage_policy.temporary_storage_gib}).to_string()).bind(creation.now).execute(&mut *connection).await?;
    crate::storage::workspace_events::insert_sqlite(
        connection,
        installation_id,
        workspace,
        None,
        creation.now,
    )
    .await
}

async fn enqueue_and_audit_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
    creation: &WorkspaceCreation<'_>,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1,$2,'reconcile_workspace',$3,$4,'pending',$5,NULL,NULL,0,$5,$5)").bind(Uuid::now_v7().to_string()).bind(installation_id).bind(workspace.id.to_string()).bind(serde_json::json!({"generation": workspace.generation}).to_string()).bind(creation.now).execute(&mut *connection).await?;
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1,$2,$3,$4,$5,'workspace.create',$6,$7)").bind(Uuid::now_v7().to_string()).bind(installation_id).bind(creation.actor_user_id.to_string()).bind(workspace.organization_id.to_string()).bind(workspace.id.to_string()).bind(serde_json::json!({"name": workspace.name, "image": workspace.template.image, "template_id": workspace.template_id, "node_pool": workspace.node_pool, "node_name": workspace.node_name, "resources": workspace.template.resources, "temporary_storage_gib": workspace.template.storage_policy.temporary_storage_gib}).to_string()).bind(creation.now).execute(&mut *connection).await?;
    crate::storage::workspace_events::insert_postgres(
        connection,
        installation_id,
        workspace,
        None,
        creation.now,
    )
    .await
}

fn as_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::InvalidWorkspace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ids_use_the_uuid_random_tail_instead_of_the_shared_timestamp_prefix() {
        let first = Uuid::parse_str("01990f5d-6e80-7000-8000-000000000001").unwrap();
        let second = Uuid::parse_str("01990f5d-6e80-7000-8000-000000000002").unwrap();

        assert_eq!(workspace_short_id_for(first), "8000000000000001");
        assert_eq!(workspace_short_id_for(second), "8000000000000002");
    }
}
