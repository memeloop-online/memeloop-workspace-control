use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::Response,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::storage::{CreateRequest, IdempotencyDecision, StorageError};

use super::{ApiError, AppState};

pub(super) const IDEMPOTENCY_TTL_SECONDS: i64 = 86_400;

pub(super) async fn reserve(
    state: &AppState,
    scope: &str,
    key: &str,
    request_hash: &str,
    now: i64,
) -> Result<Option<Response>, ApiError> {
    decision_response(
        state
            .database
            .begin_idempotency(scope, key, request_hash, now, now + IDEMPOTENCY_TTL_SECONDS)
            .await?,
    )
}

fn decision_response(decision: IdempotencyDecision) -> Result<Option<Response>, ApiError> {
    match decision {
        IdempotencyDecision::Reserved => Ok(None),
        IdempotencyDecision::Replay(replay) => replay_response(replay).map(Some),
        IdempotencyDecision::Conflict => Err(ApiError::IdempotencyConflict),
        IdempotencyDecision::InProgress => Err(ApiError::IdempotencyInProgress),
    }
}

impl CreateRequest<'_> {
    pub(super) async fn replay(&self, state: &AppState) -> Result<Option<Response>, ApiError> {
        match self.lookup(&state.database).await? {
            Some(decision) => decision_response(decision),
            None => Ok(None),
        }
    }

    pub(super) async fn response<T>(
        self,
        state: &AppState,
        result: Result<T, StorageError>,
    ) -> Result<Response, ApiError> {
        match result {
            Ok(_) => json_response(StatusCode::CREATED, self.body),
            // A concurrent writer committed between lookup and the transaction's claim.
            Err(StorageError::IdempotencyReservationLost) => self
                .replay(state)
                .await?
                .ok_or_else(|| StorageError::IdempotencyReservationLost.into()),
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn replay_response(
    replay: crate::storage::IdempotencyReplay,
) -> Result<Response, ApiError> {
    let status = StatusCode::from_u16(replay.status_code)
        .map_err(|_| ApiError::BadRequest("stored response status is invalid"))?;
    json_response(status, replay.response_json)
}

pub(super) fn json_response(status: StatusCode, body: String) -> Result<Response, ApiError> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .map_err(|_| ApiError::BadRequest("response could not be built"))
}

pub(super) fn idempotency_key(headers: &HeaderMap) -> Result<&str, ApiError> {
    headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or(ApiError::MissingIdempotencyKey)
}

pub(super) fn hash(value: &impl Serialize) -> Result<String, ApiError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| ApiError::BadRequest("request cannot be canonicalized"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn unix_timestamp() -> Result<i64, ApiError> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ApiError::BadRequest("system clock is before Unix epoch"))?
        .as_secs();
    i64::try_from(seconds).map_err(|_| ApiError::BadRequest("system clock overflow"))
}
