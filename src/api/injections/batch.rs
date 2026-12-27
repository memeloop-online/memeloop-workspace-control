use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    api::{ApiError, AppState},
    injections::validate_injection_key,
};

use super::deletion::{DeleteKeys, delete_keys};

const MAX_BATCH_KEYS: usize = 100;

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub(in crate::api) struct BatchDeleteRequest {
    pub keys: Vec<String>,
}

#[utoipa::path(
    post,
    path = "/api/v1/injections/{scope}/{scope_id}/batch-delete",
    params(
        ("scope" = String, Path),
        ("scope_id" = Uuid, Path),
        ("Idempotency-Key" = String, Header)
    ),
    request_body = BatchDeleteRequest,
    responses(
        (status = 204, description = "Injection batch deleted; missing keys are successful"),
        (status = 400, body = crate::api::ErrorEnvelope),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 403, body = crate::api::ErrorEnvelope),
        (status = 409, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn batch_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((scope, scope_id)): Path<(String, Uuid)>,
    Json(request): Json<BatchDeleteRequest>,
) -> Result<Response, ApiError> {
    let keys = normalized_keys(request.keys)?;
    delete_keys(&state, &headers, &scope, scope_id, DeleteKeys::Batch(keys)).await
}

fn normalized_keys(keys: Vec<String>) -> Result<Vec<String>, ApiError> {
    if keys.is_empty() || keys.len() > MAX_BATCH_KEYS {
        return Err(ApiError::BadRequest(
            "injection batch must contain between 1 and 100 keys",
        ));
    }
    for key in &keys {
        validate_injection_key(key)?;
    }
    let unique = keys.iter().collect::<BTreeSet<_>>();
    if unique.len() != keys.len() {
        return Err(ApiError::BadRequest("injection batch keys must be unique"));
    }
    let mut keys = keys;
    keys.sort_unstable();
    Ok(keys)
}
