use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::ApiKeyScope,
    storage::{ApiKeySummary, StoredUserProfile},
};

use crate::api::{ApiError, AppState, auth::principal, idempotency::unix_timestamp};

const GENERATED_AVATAR_PREFIX: &str = "data:image/svg+xml;base64,";

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(in crate::api) struct UserProfileResponse {
    pub display_name: String,
    pub avatar_url: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(in crate::api) struct UpdateUserProfileRequest {
    pub display_name: Option<String>,
    /// Omit to preserve the avatar; null restores the generated avatar.
    #[serde(default, deserialize_with = "deserialize_avatar")]
    pub avatar_url: Option<Option<String>>,
}

fn deserialize_avatar<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(in crate::api) struct CreateApiKeyRequest {
    pub name: String,
    pub scopes: Vec<ApiKeyScope>,
    pub expires_at: Option<i64>,
    /// Null means no additional template restriction; an empty list prevents
    /// this key from creating workspaces from every template.
    pub allowed_template_ids: Option<Vec<Uuid>>,
}

#[derive(Serialize, ToSchema)]
pub(in crate::api) struct CreatedApiKeyResponse {
    #[serde(flatten)]
    pub summary: ApiKeySummary,
    /// Plaintext API key. The user editor's administrator-only API-key view
    /// retains it for later copying; ordinary self-service list responses
    /// remain summary-only.
    pub token: String,
}

#[derive(Serialize, ToSchema)]
pub(in crate::api) struct ApiKeyTokenResponse {
    pub token: String,
}

#[utoipa::path(
    get,
    path = "/api/v1/me/profile",
    responses(
        (status = 200, body = UserProfileResponse),
        (status = 401, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn get_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<UserProfileResponse>, ApiError> {
    let actor = principal(&state, &headers).await?;
    let profile = state.database.get_user_profile(actor.user_id).await?;
    Ok(Json(profile_response(profile)))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/profile",
    request_body = UpdateUserProfileRequest,
    responses(
        (status = 200, body = UserProfileResponse),
        (status = 400, body = crate::api::ErrorEnvelope),
        (status = 401, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn update_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<UpdateUserProfileRequest>,
) -> Result<Json<UserProfileResponse>, ApiError> {
    let actor = principal(&state, &headers).await?;
    let fields: &[&str] = match (request.display_name.is_some(), request.avatar_url.is_some()) {
        (true, true) => &["display_name", "avatar_url"],
        (true, false) => &["display_name"],
        (false, true) => &["avatar_url"],
        (false, false) => return Err(ApiError::BadRequest("provide a display name or avatar")),
    };
    let avatar_url = request.avatar_url.as_ref().map(|avatar| {
        avatar
            .as_deref()
            .filter(|value| !value.starts_with(GENERATED_AVATAR_PREFIX))
    });
    let profile = state
        .database
        .patch_user_profile(actor.user_id, request.display_name.as_deref(), avatar_url)
        .await?;
    state
        .database
        .record_audit(
            Some(actor.user_id),
            None,
            None,
            "user.profile.update",
            serde_json::json!({"fields": fields}),
            unix_timestamp()?,
        )
        .await?;
    Ok(Json(profile_response(profile)))
}

#[utoipa::path(
    get,
    path = "/api/v1/me/api-keys",
    responses(
        (status = 200, body = [ApiKeySummary]),
        (status = 401, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn list_api_keys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeySummary>>, ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.may_manage_api_keys() {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(state.database.list_api_keys(actor.user_id).await?))
}

#[utoipa::path(
    get,
    path = "/api/v1/me/api-keys/{key_id}/token",
    params(("key_id" = Uuid, Path)),
    description = "Explicitly retrieves the authenticated user's active, unexpired API key token. Historical hash-only keys cannot be recovered. The response must not be cached.",
    responses(
        (status = 200, body = ApiKeyTokenResponse, headers(("Cache-Control" = String, description = "no-store"))),
        (status = 409, description = "The key is hash-only; its original token cannot be recovered", body = crate::api::ErrorEnvelope),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 403, body = crate::api::ErrorEnvelope),
        (status = 404, description = "The key is missing, belongs to another user or installation, revoked, or expired", body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn get_api_key_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(key_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.may_manage_api_keys() {
        return Err(ApiError::Forbidden);
    }
    let token = state
        .database
        .get_api_key_token(actor.user_id, key_id, unix_timestamp()?)
        .await?
        .ok_or(ApiError::ApiKeyTokenUnavailable)?;
    state
        .database
        .record_audit(
            Some(actor.user_id),
            None,
            None,
            "user.api_key.token_read",
            serde_json::json!({"api_key_id": key_id}),
            unix_timestamp()?,
        )
        .await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(ApiKeyTokenResponse { token }),
    )
        .into_response())
}

#[utoipa::path(
    post,
    path = "/api/v1/me/api-keys",
    request_body = CreateApiKeyRequest,
    description = "Creates an API key for the authenticated user. The plaintext token is available to authorized administrators from that user's API-key editor; ordinary self-service list responses remain summary-only. This endpoint does not support Idempotency-Key replay because each request creates a distinct key.",
    responses(
        (status = 201, description = "Created with its plaintext token", body = CreatedApiKeyResponse),
        (status = 400, body = crate::api::ErrorEnvelope),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 409, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn create_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<CreateApiKeyRequest>,
) -> Result<(StatusCode, Json<CreatedApiKeyResponse>), ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.may_manage_api_keys()
        || !actor_may_grant(&actor.api_key_scopes, &request.scopes)
        || !actor_may_grant_templates(&actor.allowed_template_ids, &request.allowed_template_ids)
        || actor
            .api_key_expires_at
            .is_some_and(|limit| request.expires_at.is_none_or(|requested| requested > limit))
    {
        return Err(ApiError::Forbidden);
    }
    if let Some(template_ids) = &request.allowed_template_ids {
        if !template_ids_are_unique(template_ids) {
            return Err(ApiError::BadRequest("allowed_template_ids must be unique"));
        }
        for template_id in template_ids {
            state.database.get_workspace_template(*template_id).await?;
        }
    }
    let created = state
        .database
        .create_api_key(
            actor.user_id,
            &request.name,
            request.scopes,
            request.expires_at,
            request.allowed_template_ids,
            unix_timestamp()?,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedApiKeyResponse {
            summary: created.summary,
            token: created.token,
        }),
    ))
}

pub(super) fn actor_may_grant(actor_scopes: &[ApiKeyScope], requested: &[ApiKeyScope]) -> bool {
    requested
        .iter()
        .all(|requested_scope| actor_scopes.contains(requested_scope))
}

pub(super) fn actor_may_grant_templates(
    actor_allowed: &Option<Vec<Uuid>>,
    requested: &Option<Vec<Uuid>>,
) -> bool {
    match (actor_allowed, requested) {
        (_, None) => actor_allowed.is_none(),
        (None, Some(_)) => true,
        (Some(actor_allowed), Some(requested)) => requested
            .iter()
            .all(|template_id| actor_allowed.contains(template_id)),
    }
}

pub(super) fn template_ids_are_unique(template_ids: &[Uuid]) -> bool {
    let mut sorted = template_ids.to_vec();
    sorted.sort_unstable();
    sorted.windows(2).all(|pair| pair[0] != pair[1])
}

#[cfg(test)]
mod template_grant_tests {
    use super::*;

    #[test]
    fn restricted_key_cannot_mint_unrestricted_or_wider_template_key() {
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        assert!(!actor_may_grant_templates(&Some(vec![first]), &None));
        assert!(actor_may_grant_templates(&Some(vec![first]), &Some(vec![])));
        assert!(actor_may_grant_templates(
            &Some(vec![first]),
            &Some(vec![first])
        ));
        assert!(!actor_may_grant_templates(
            &Some(vec![first]),
            &Some(vec![second])
        ));
        assert!(actor_may_grant_templates(&None, &Some(vec![second])));
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/api-keys/{key_id}",
    params(("key_id" = Uuid, Path)),
    responses(
        (status = 204),
        (status = 401, body = crate::api::ErrorEnvelope),
        (status = 404, body = crate::api::ErrorEnvelope),
        (status = 409, body = crate::api::ErrorEnvelope)
    )
)]
pub(in crate::api) async fn delete_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(key_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.may_manage_api_keys() {
        return Err(ApiError::Forbidden);
    }
    state
        .database
        .revoke_api_key(actor.user_id, key_id, unix_timestamp()?)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn profile_response(profile: StoredUserProfile) -> UserProfileResponse {
    UserProfileResponse {
        display_name: profile.display_name,
        avatar_url: profile
            .avatar_url
            .unwrap_or_else(|| generated_avatar(profile.user_id)),
    }
}

fn generated_avatar(user_id: Uuid) -> String {
    let digest = Sha256::digest(user_id.as_bytes());
    let foreground = format!("#{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2]);
    let background = format!(
        "#{:02x}{:02x}{:02x}",
        digest[3] | 0x80,
        digest[4] | 0x80,
        digest[5] | 0x80
    );
    let mut cells = String::new();
    for row in 0..5 {
        for column in 0..3 {
            if digest[6 + row] & (1 << column) == 0 {
                continue;
            }
            for x in [column, 4 - column] {
                cells.push_str(&format!(
                    "<rect x='{}' y='{}' width='16' height='16' rx='3'/>",
                    10 + x * 20,
                    10 + row * 20
                ));
                if column == 2 {
                    break;
                }
            }
        }
    }
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 120 120'><rect width='120' height='120' rx='24' fill='{background}'/><g fill='{foreground}'>{cells}</g></svg>"
    );
    format!("{GENERATED_AVATAR_PREFIX}{}", STANDARD.encode(svg))
}
