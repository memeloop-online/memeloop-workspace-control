use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::core::v1::{NodeSelector, NodeSelectorRequirement};

use sqlx::{PgConnection, Row, SqliteConnection};
use uuid::Uuid;

use crate::templates::{WorkspacePlacement, WorkspaceTemplateDocument};
use crate::workspaces::{ResolvedPlacement, Workspace, WorkspaceState};

use super::{
    Database, StorageError, WorkspacePlacementChoice,
    node_pool_store::pool_hosts,
    workspace_store::{decode_postgres, decode_sqlite, select_workspace_sql},
};

#[derive(Clone, Copy)]
pub struct WorkspacePlacementUpdate<'a> {
    pub node_pool: Option<&'a str>,
    pub node_name: Option<&'a str>,
    pub expected_generation: u64,
    pub actor_user_id: Uuid,
    pub now: i64,
    pub storage_affinities: &'a [NodeSelector],
}

impl Database {
    pub async fn update_stopped_workspace_placement(
        &self,
        workspace_id: Uuid,
        update: WorkspacePlacementUpdate<'_>,
    ) -> Result<Workspace, StorageError> {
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
                    .await?
                    .ok_or(StorageError::WorkspaceNotFound)?;
                let snapshot_yaml: String = row.try_get("template_snapshot_yaml")?;
                let mut workspace = decode_sqlite(row, installation_id)?;
                update_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    &snapshot_yaml,
                    &update,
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
                    .await?
                    .ok_or(StorageError::WorkspaceNotFound)?;
                let snapshot_yaml: String = row.try_get("template_snapshot_yaml")?;
                let mut workspace = decode_postgres(row, installation_id)?;
                update_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    &mut workspace,
                    &snapshot_yaml,
                    &update,
                )
                .await?;
                transaction.commit().await?;
                Ok(workspace)
            }
        }
    }
}

async fn update_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    update: &WorkspacePlacementUpdate<'_>,
) -> Result<(), StorageError> {
    super::workspace_storage_shrink::guard_sqlite(connection, installation_id, workspace.id)
        .await?;
    ensure_stopped_at_generation(workspace, update.expected_generation)?;
    let placement = current_placement_sqlite(connection, installation_id, workspace).await?;
    let choice = WorkspacePlacementChoice {
        node_pool: update.node_pool,
        node_name: update.node_name,
        manual_only_nodes: &workspace.template.automatic_excluded_hosts,
    };
    let (selected, pool_placement) = super::node_pool_store::select_node_pool_sqlite(
        connection,
        installation_id,
        &placement,
        choice,
    )
    .await?;
    ensure_storage_can_follow(&pool_placement, choice, update.storage_affinities)?;
    let snapshot_yaml = apply_placement(workspace, snapshot_yaml, placement, selected, update)?;
    let affected = sqlx::query("UPDATE workspaces SET node_pool = ?1, node_name = ?2, template_snapshot_yaml = ?3, generation = ?4, updated_at = ?5 WHERE installation_id = ?6 AND id = ?7 AND state = 'stopped' AND generation = ?8")
        .bind(&workspace.node_pool)
        .bind(workspace.node_name.as_deref())
        .bind(snapshot_yaml)
        .bind(as_i64(workspace.generation)?)
        .bind(update.now)
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(as_i64(update.expected_generation)?)
        .execute(&mut *connection)
        .await?
        .rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspacePlacementUpdateConflict);
    }
    record_side_effects_sqlite(
        connection,
        installation_id,
        workspace,
        update.actor_user_id,
        update.now,
    )
    .await
}

async fn update_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    update: &WorkspacePlacementUpdate<'_>,
) -> Result<(), StorageError> {
    super::workspace_storage_shrink::guard_postgres(connection, installation_id, workspace.id)
        .await?;
    ensure_stopped_at_generation(workspace, update.expected_generation)?;
    let placement = current_placement_postgres(connection, installation_id, workspace).await?;
    let choice = WorkspacePlacementChoice {
        node_pool: update.node_pool,
        node_name: update.node_name,
        manual_only_nodes: &workspace.template.automatic_excluded_hosts,
    };
    let (selected, pool_placement) = super::node_pool_store::select_node_pool_postgres(
        connection,
        installation_id,
        &placement,
        choice,
    )
    .await?;
    ensure_storage_can_follow(&pool_placement, choice, update.storage_affinities)?;
    let snapshot_yaml = apply_placement(workspace, snapshot_yaml, placement, selected, update)?;
    let affected = sqlx::query("UPDATE workspaces SET node_pool = $1, node_name = $2, template_snapshot_yaml = $3, generation = $4, updated_at = $5 WHERE installation_id = $6 AND id = $7 AND state = 'stopped' AND generation = $8")
        .bind(&workspace.node_pool)
        .bind(workspace.node_name.as_deref())
        .bind(snapshot_yaml)
        .bind(as_i64(workspace.generation)?)
        .bind(update.now)
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(as_i64(update.expected_generation)?)
        .execute(&mut *connection)
        .await?
        .rows_affected();
    if affected != 1 {
        return Err(StorageError::WorkspacePlacementUpdateConflict);
    }
    record_side_effects_postgres(
        connection,
        installation_id,
        workspace,
        update.actor_user_id,
        update.now,
    )
    .await
}

pub(super) async fn current_placement_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
) -> Result<WorkspacePlacement, StorageError> {
    let template_id = workspace
        .template_id
        .ok_or(StorageError::TemplateNotFound)?;
    Ok(super::template_store::resolve_template_sqlite(
        connection,
        installation_id,
        template_id,
        workspace.organization_id,
        true,
    )
    .await?
    .spec
    .placement)
}

pub(super) async fn current_placement_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    workspace: &Workspace,
) -> Result<WorkspacePlacement, StorageError> {
    let template_id = workspace
        .template_id
        .ok_or(StorageError::TemplateNotFound)?;
    Ok(super::template_store::resolve_template_postgres(
        connection,
        installation_id,
        template_id,
        workspace.organization_id,
        true,
    )
    .await?
    .spec
    .placement)
}

fn ensure_stopped_at_generation(
    workspace: &Workspace,
    expected_generation: u64,
) -> Result<(), StorageError> {
    (workspace.state == WorkspaceState::Stopped && workspace.generation == expected_generation)
        .then_some(())
        .ok_or(StorageError::WorkspacePlacementUpdateConflict)
}

fn ensure_storage_can_follow(
    placement: &ResolvedPlacement,
    choice: WorkspacePlacementChoice<'_>,
    storage_affinities: &[NodeSelector],
) -> Result<(), StorageError> {
    let can_mount = |host: &str| {
        storage_affinities.iter().all(|affinity| {
            affinity_nodes(affinity, &placement.selector, Some(host))
                .is_none_or(|allowed| allowed.contains(host))
        })
    };
    let automatically_eligible =
        |host: &str| !choice.manual_only_nodes.iter().any(|node| node == host) && can_mount(host);
    let compatible = if let Some(host) = choice.node_name {
        can_mount(host)
    } else if let Some(hosts) = pool_hosts(placement) {
        hosts.into_iter().any(automatically_eligible)
    } else {
        // A bound volume can supply the candidate list even for an open pool.
        // If none does, leave the unknown hosts to Kubernetes.
        storage_affinities
            .iter()
            .find_map(|affinity| affinity_nodes(affinity, &placement.selector, None))
            .is_none_or(|hosts| hosts.iter().any(|host| automatically_eligible(host)))
    };
    compatible
        .then_some(())
        .ok_or(StorageError::WorkspaceStoragePlacementConflict)
}

// A volume can use any of its terms. Rule out terms contradicted by a
// known label; Kubernetes evaluates the remaining labels.
fn affinity_nodes(
    affinity: &NodeSelector,
    selector: &BTreeMap<String, String>,
    node_name: Option<&str>,
) -> Option<BTreeSet<String>> {
    let mut allowed = BTreeSet::new();
    for term in &affinity.node_selector_terms {
        let expressions = term.match_expressions.iter().flatten();
        let fields = term.match_fields.iter().flatten();
        if expressions.clone().chain(fields.clone()).next().is_none()
            || expressions.clone().any(|item| {
                let mut value = selector.get(&item.key).map(String::as_str);
                if item.key == "kubernetes.io/hostname" {
                    value = node_name.or(value);
                }
                value.is_some_and(|value| !matches_exact_label(item, value))
            })
        {
            continue;
        }
        let mut hosts = None;
        for item in expressions
            .filter(|item| {
                item.operator == "In"
                    && matches!(
                        item.key.as_str(),
                        "kubernetes.io/hostname" | "topology.topolvm.io/node"
                    )
            })
            .chain(fields.filter(|item| item.operator == "In" && item.key == "metadata.name"))
        {
            intersect_nodes(
                &mut hosts,
                Some(item.values.iter().flatten().cloned().collect()),
            );
        }
        allowed.extend(hosts?);
    }
    Some(allowed)
}

fn matches_exact_label(requirement: &NodeSelectorRequirement, value: &str) -> bool {
    let values = requirement.values.as_deref().unwrap_or_default();
    match requirement.operator.as_str() {
        "In" => values.iter().any(|candidate| candidate == value),
        "NotIn" => values.iter().all(|candidate| candidate != value),
        "DoesNotExist" => false,
        "Gt" | "Lt" => value
            .parse::<i64>()
            .ok()
            .zip(values.first().and_then(|bound| bound.parse::<i64>().ok()))
            .is_some_and(|(value, bound)| {
                if requirement.operator == "Gt" {
                    value > bound
                } else {
                    value < bound
                }
            }),
        _ => true,
    }
}

fn intersect_nodes(left: &mut Option<BTreeSet<String>>, right: Option<BTreeSet<String>>) {
    if let Some(right) = right {
        match left {
            Some(left) => left.retain(|host| right.contains(host)),
            None => *left = Some(right),
        }
    }
}

fn apply_placement(
    workspace: &mut Workspace,
    snapshot_yaml: &str,
    placement: WorkspacePlacement,
    node_pool: String,
    update: &WorkspacePlacementUpdate<'_>,
) -> Result<String, StorageError> {
    let mut snapshot = WorkspaceTemplateDocument::parse(snapshot_yaml)
        .map_err(|_| StorageError::InvalidWorkspace)?;
    snapshot.spec.placement = placement.clone();
    let snapshot_yaml = snapshot
        .to_yaml()
        .map_err(|_| StorageError::InvalidWorkspace)?;
    workspace.template.placement = placement;
    workspace.node_pool = node_pool;
    workspace.node_name = update.node_name.map(str::to_owned);
    workspace.generation = workspace
        .generation
        .checked_add(1)
        .ok_or(StorageError::InvalidWorkspace)?;
    workspace.updated_at = update.now;
    Ok(snapshot_yaml)
}

async fn record_side_effects_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    workspace: &Workspace,
    actor_user_id: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES (?1, ?2, 'reconcile_workspace', ?3, ?4, 'pending', ?5, NULL, NULL, 0, ?5, ?5)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"generation": workspace.generation, "reason": "placement_updated"}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'workspace.placement_updated', ?6, ?7)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(actor_user_id.to_string())
        .bind(workspace.organization_id.to_string())
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"node_pool": workspace.node_pool, "node_name": workspace.node_name, "generation": workspace.generation}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    super::workspace_events::insert_placement_updated_sqlite(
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
    actor_user_id: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, lease_owner, lease_expires_at, attempts, created_at, updated_at) VALUES ($1, $2, 'reconcile_workspace', $3, $4, 'pending', $5, NULL, NULL, 0, $5, $5)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"generation": workspace.generation, "reason": "placement_updated"}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, 'workspace.placement_updated', $6, $7)")
        .bind(Uuid::now_v7().to_string())
        .bind(installation_id)
        .bind(actor_user_id.to_string())
        .bind(workspace.organization_id.to_string())
        .bind(workspace.id.to_string())
        .bind(serde_json::json!({"node_pool": workspace.node_pool, "node_name": workspace.node_name, "generation": workspace.generation}).to_string())
        .bind(now)
        .execute(&mut *connection)
        .await?;
    super::workspace_events::insert_placement_updated_postgres(
        connection,
        installation_id,
        workspace,
        now,
    )
    .await
}

fn as_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::InvalidWorkspace)
}

#[cfg(test)]
mod tests;
