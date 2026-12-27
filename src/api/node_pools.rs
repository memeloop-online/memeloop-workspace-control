use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{kubernetes::WorkspaceStorageCapacity, storage::AvailableNodePool};

use super::{ApiError, AppState, auth::principal};

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct CapacityQuery {
    organization_id: Uuid,
    template_id: Uuid,
    /// Longhorn does not use the default local volume's capacity.
    use_longhorn: Option<bool>,
}

/// Advisory bytes for a single new default volume. Missing entries are unknown.
#[utoipa::path(
    get,
    path = "/api/v1/workspace-storage-capacities",
    params(CapacityQuery),
    responses(
        (status = 200, body = [WorkspaceStorageCapacity]),
        (status = 400, body = super::ErrorEnvelope),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 422, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn storage_capacities(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<CapacityQuery>,
) -> Result<Json<Vec<WorkspaceStorageCapacity>>, ApiError> {
    let actor = principal(&state, &headers).await?;
    let template = super::workspaces::creation_template(
        &state,
        &actor,
        query.organization_id,
        query.template_id,
        actor.user_id,
    )
    .await?;
    state.check_workspace_cluster_access(template.template.cluster_access)?;
    let (Some(client), Some(source), false) = (
        &state.kubernetes_client,
        &state.capacity_source,
        query.use_longhorn.unwrap_or(false),
    ) else {
        return Ok(Json(Vec::new()));
    };
    let mut pools = state
        .database
        .list_available_node_pools(&state.manual_only_workspace_nodes)
        .await?;
    let allowed = &template.template.placement.allowed_node_pools;
    pools.retain(|pool| allowed.contains(&pool.name));
    Ok(Json(
        source.available(client, pools).await.unwrap_or_default(),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/node-pools",
    responses(
        (status = 200, body = [AvailableNodePool]),
        (status = 401, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn list_available(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<AvailableNodePool>>, ApiError> {
    principal(&state, &headers).await?;
    Ok(Json(
        state
            .database
            .list_available_node_pools(&state.manual_only_workspace_nodes)
            .await?,
    ))
}
