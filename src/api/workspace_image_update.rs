use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    ApiError, AppState,
    auth::principal,
    idempotency::{
        IDEMPOTENCY_TTL_SECONDS, hash, idempotency_key, replay_response, unix_timestamp,
    },
    workspace_response::complete_workspace_response,
};
use crate::storage::{IdempotencyDecision, WorkspaceImageUpdate};

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateWorkspaceImageRequest {
    pub image: String,
    pub expected_generation: u64,
    /// Update a ready workspace and schedule its normal restart without stopping it first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart: bool,
    /// Verified login UID for this pinned image. Null clears it.
    #[serde(
        default,
        deserialize_with = "deserialize_codex_daemon_uid",
        skip_serializing_if = "Option::is_none"
    )]
    pub codex_daemon_uid: Option<Option<u32>>,
}

fn deserialize_codex_daemon_uid<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u32>>, D::Error> {
    Option::<u32>::deserialize(deserializer).map(Some)
}

#[utoipa::path(
    put,
    path = "/api/v1/workspaces/{workspace_id}/image",
    request_body = UpdateWorkspaceImageRequest,
    params(
        ("workspace_id" = Uuid, Path),
        ("Idempotency-Key" = String, Header, description = "Unique key for this request")
    ),
    responses(
        (status = 200, description = "Workspace image updated; restart scheduled if requested", body = super::workspaces::WorkspaceResponse),
        (status = 400, body = super::ErrorEnvelope),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 409, body = super::ErrorEnvelope),
        (status = 422, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<UpdateWorkspaceImageRequest>,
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
    let request_hash = hash(&serde_json::json!({
        "workspace_id": workspace_id,
        "request": &request,
    }))?;
    let scope = format!("{}:workspace-image-update", actor.user_id);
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
    let workspace = match state
        .database
        .update_workspace_image(
            workspace_id,
            WorkspaceImageUpdate {
                image: &request.image,
                expected_generation: request.expected_generation,
                restart: request.restart,
                codex_daemon_uid: request.codex_daemon_uid,
            },
            actor.user_id,
            now,
        )
        .await
    {
        Ok(workspace) => workspace,
        Err(error) => {
            state
                .database
                .abandon_idempotency(&scope, key, &request_hash)
                .await?;
            return Err(error.into());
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
