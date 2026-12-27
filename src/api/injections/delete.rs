use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use uuid::Uuid;

use crate::{
    api::{
        ApiError, AppState,
        auth::principal,
        idempotency::{hash, idempotency_key, reserve, unix_timestamp},
    },
    auth::Permission,
    injections::InjectionScope,
    storage::{IdempotencyCompletion, StorageError},
};

use super::{authorize, parse_scope};

#[utoipa::path(
    delete,
    path = "/api/v1/injections/{scope}/{scope_id}/{key}",
    params(
        ("scope" = String, Path),
        ("scope_id" = Uuid, Path),
        ("key" = String, Path),
        ("Idempotency-Key" = String, Header)
    ),
    responses(
        (status = 204, description = "Injection deleted; deleting a missing key is successful"),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 403, body = crate::api::ErrorEnvelope),
        (status = 409, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((scope, scope_id, key)): Path<(String, Uuid, String)>,
) -> Result<Response, ApiError> {
    delete_keys(&state, &headers, &scope, scope_id, DeleteKeys::Single(key)).await
}

pub(super) enum DeleteKeys {
    Single(String),
    Batch(Vec<String>),
}

pub(super) async fn delete_keys(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
    scope_id: Uuid,
    request: DeleteKeys,
) -> Result<Response, ApiError> {
    let actor = principal(state, headers).await?;
    let scope_ref = parse_scope(scope, scope_id)?;
    authorize(state, &actor, scope_ref, true, false).await?;
    let allow_locked = scope_ref.scope == InjectionScope::Organization
        && actor.allows(Permission::ManageLockedInjections, scope_ref.scope_id);
    let key = idempotency_key(headers)?;
    let user_id = actor.user_id;
    let scope = scope_ref.scope.as_str();
    let (keys, request_hash, idempotency_scope) = match &request {
        DeleteKeys::Single(injection_key) => (
            std::slice::from_ref(injection_key),
            hash(&(scope_ref, injection_key))?,
            format!("{user_id}:delete-injection:{scope}:{scope_id}:{injection_key}"),
        ),
        DeleteKeys::Batch(keys) => (
            keys.as_slice(),
            hash(&(scope_ref, keys))?,
            format!("{user_id}:batch-delete-injections:{scope}:{scope_id}"),
        ),
    };
    let now = unix_timestamp()?;
    if let Some(response) = reserve(state, &idempotency_scope, key, &request_hash, now).await? {
        return Ok(response);
    }
    if let Err(error) = state
        .database
        .delete_injections_and_enqueue_reconciles(
            scope_ref,
            keys,
            allow_locked,
            user_id,
            now,
            IdempotencyCompletion {
                scope: &idempotency_scope,
                key,
                request_hash: &request_hash,
                status_code: StatusCode::NO_CONTENT.as_u16(),
                response_json: "",
            },
        )
        .await
    {
        super::abandon(state, &idempotency_scope, key, &request_hash).await?;
        return Err(match error {
            StorageError::InvalidInjectionLock => ApiError::Forbidden,
            error => error.into(),
        });
    }
    super::no_content_response()
}

pub(in crate::api) async fn abandon(
    state: &AppState,
    scope: &str,
    key: &str,
    request_hash: &str,
) -> Result<(), ApiError> {
    state
        .database
        .abandon_idempotency(scope, key, request_hash)
        .await?;
    Ok(())
}

pub(in crate::api) fn no_content_response() -> Result<Response, ApiError> {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(axum::body::Body::empty())
        .map_err(|_| ApiError::BadRequest("response could not be built"))
}
