use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use k8s_openapi::api::core::v1::{
    Node, NodeSelector, PersistentVolume, PersistentVolumeClaim, Pod,
};
use kube::Api;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    storage::{IdempotencyDecision, StorageError, WorkspacePlacementUpdate},
    workspace_runtime::WorkspaceRuntimeNames,
    workspaces::{Workspace, WorkspaceHomeVolumeBinding, WorkspaceState},
};

use super::{
    ApiError, AppState,
    auth::principal,
    idempotency::{
        IDEMPOTENCY_TTL_SECONDS, hash, idempotency_key, replay_response, unix_timestamp,
    },
    workspace_response::complete_workspace_response,
};

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateWorkspacePlacementRequest {
    /// Required when Ready. The new pool must include the running Pod's node.
    pub node_pool: Option<String>,
    /// When Ready, omit to preserve the existing choice or repeat it unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    pub expected_generation: u64,
}

/// Change placement while stopped, or rebind a Ready workspace without rolling
/// its Pod. The next workload rollout will use the new pool's scheduling rules.
#[utoipa::path(
    put,
    path = "/api/v1/workspaces/{workspace_id}/placement",
    request_body = UpdateWorkspacePlacementRequest,
    params(
        ("workspace_id" = Uuid, Path),
        ("Idempotency-Key" = String, Header)
    ),
    responses(
        (status = 200, body = super::workspaces::WorkspaceResponse),
        (status = 400, body = super::ErrorEnvelope),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 409, body = super::ErrorEnvelope),
        (status = 422, body = super::ErrorEnvelope),
        (status = 503, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<UpdateWorkspacePlacementRequest>,
) -> Result<Response, ApiError> {
    let actor = principal(&state, &headers).await?;
    let existing = state.database.get_workspace(workspace_id).await?;
    if !actor.may_manage_system()
        || actor.has_template_restriction()
        || !actor.may_access_workspace_template(existing.template_id)
    {
        return Err(ApiError::Forbidden);
    }
    let key = idempotency_key(&headers)?;
    let request_hash = hash(&(workspace_id, &request))?;
    let scope = format!("{}:workspace-placement-update", actor.user_id);
    let now = unix_timestamp()?;
    match state
        .database
        .begin_idempotency(
            &scope,
            key,
            &request_hash,
            now,
            now + IDEMPOTENCY_TTL_SECONDS,
        )
        .await?
    {
        IdempotencyDecision::Replay(replay) => return replay_response(replay),
        IdempotencyDecision::Conflict => return Err(ApiError::IdempotencyConflict),
        IdempotencyDecision::InProgress => return Err(ApiError::IdempotencyInProgress),
        IdempotencyDecision::Reserved => {}
    }
    let result = async {
        if existing.generation != request.expected_generation {
            return Err(ApiError::Storage(
                StorageError::WorkspacePlacementUpdateConflict,
            ));
        }
        let (labels, node_name, storage_affinities) = match existing.state {
            WorkspaceState::Stopped => (
                None,
                request.node_name.as_deref(),
                bound_storage_affinities(&state, &existing).await?,
            ),
            WorkspaceState::Ready
                if request.node_pool.is_some()
                    && (request.node_name.is_none() || request.node_name == existing.node_name) =>
            {
                // Both claims are already mounted on this node. No volume is moving.
                (
                    Some(running_node_labels(&state, &existing).await?),
                    existing.node_name.as_deref(),
                    Vec::new(),
                )
            }
            _ => return Err(StorageError::WorkspacePlacementUpdateConflict.into()),
        };
        Ok(state
            .database
            .update_workspace_placement(
                workspace_id,
                WorkspacePlacementUpdate {
                    node_pool: request.node_pool.as_deref(),
                    node_name,
                    expected_generation: request.expected_generation,
                    actor_user_id: actor.user_id,
                    now,
                    storage_affinities: &storage_affinities,
                },
                labels.as_ref(),
            )
            .await?)
    }
    .await;
    let workspace = match result {
        Ok(workspace) => workspace,
        Err(error) => {
            state
                .database
                .abandon_idempotency(&scope, key, &request_hash)
                .await?;
            return Err(error);
        }
    };
    complete_workspace_response(
        &state,
        &scope,
        key,
        &request_hash,
        StatusCode::OK,
        workspace,
        true,
    )
    .await
}

async fn running_node_labels(
    state: &AppState,
    workspace: &Workspace,
) -> Result<BTreeMap<String, String>, ApiError> {
    let client = state
        .kubernetes_client
        .clone()
        .ok_or(ApiError::KubernetesUnavailable)?;
    let names = WorkspaceRuntimeNames::for_workspace(
        &state.config.installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .map_err(|_| StorageError::InvalidWorkspace)?;
    let pod = Api::<Pod>::namespaced(client.clone(), &names.namespace)
        .get_opt(&names.resources.pod_ordinal_zero())
        .await
        .map_err(ApiError::Kubernetes)?
        .filter(|pod| {
            crate::kubernetes::KubernetesCoordinator::owned_workspace_pod_ready(
                pod,
                &state.config.installation_id,
                workspace.id,
            )
        })
        .ok_or(StorageError::WorkspacePlacementUpdateConflict)?;
    let node = pod
        .spec
        .and_then(|spec| spec.node_name)
        .ok_or(StorageError::WorkspacePlacementUpdateConflict)?;
    Ok(Api::<Node>::all(client)
        .get_opt(&node)
        .await
        .map_err(ApiError::Kubernetes)?
        .and_then(|node| node.metadata.labels)
        .ok_or(StorageError::WorkspacePlacementUpdateConflict)?)
}

async fn bound_storage_affinities(
    state: &AppState,
    workspace: &Workspace,
) -> Result<Vec<NodeSelector>, ApiError> {
    let Some(client) = state.kubernetes_client.clone() else {
        return Ok(Vec::new());
    };
    let names = WorkspaceRuntimeNames::for_workspace(
        &state.config.installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .map_err(|_| StorageError::InvalidWorkspace)?;
    let claims = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &names.namespace);
    let volumes = Api::<PersistentVolume>::all(client);
    let (home, scratch) = tokio::try_join!(
        claim_affinity(
            &claims,
            &volumes,
            names.resources.data_pvc_ordinal_zero(),
            workspace.home_volume_binding.as_ref(),
        ),
        claim_affinity(
            &claims,
            &volumes,
            names.resources.scratch_pvc(),
            workspace.scratch_volume_binding.as_ref(),
        )
    )?;
    Ok([home, scratch].into_iter().flatten().collect())
}

async fn claim_affinity(
    claims: &Api<PersistentVolumeClaim>,
    volumes: &Api<PersistentVolume>,
    default_name: String,
    binding: Option<&WorkspaceHomeVolumeBinding>,
) -> Result<Option<NodeSelector>, ApiError> {
    let name = binding.map_or(default_name.as_str(), |binding| binding.claim_name.as_str());
    let Some(claim) = claims.get_opt(name).await.map_err(ApiError::Kubernetes)? else {
        return Ok(None);
    };
    if binding
        .is_some_and(|binding| claim.metadata.uid.as_deref() != Some(binding.claim_uid.as_str()))
    {
        return Err(StorageError::WorkspaceStoragePlacementConflict.into());
    }
    let Some(volume_name) = claim.spec.and_then(|spec| spec.volume_name) else {
        return Ok(None);
    };
    let volume = volumes
        .get(&volume_name)
        .await
        .map_err(ApiError::Kubernetes)?;
    Ok(volume
        .spec
        .and_then(|spec| spec.node_affinity)
        .and_then(|affinity| affinity.required))
}
