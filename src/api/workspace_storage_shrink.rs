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
        IDEMPOTENCY_TTL_SECONDS, hash, idempotency_key, json_response, replay_response,
        unix_timestamp,
    },
};
use crate::{
    storage::{
        IdempotencyDecision, IdempotencyReplay, Principal, StorageMaintenanceAccess,
        StorageShrinkOperation, StorageShrinkRequest,
    },
    workspaces::Workspace,
};

// ManageSystem alone is not a general workspace read permission. Only the
// initiating operator may use it to follow their pinned external transfer.
fn authorize_status(
    actor: &Principal,
    workspace: &Workspace,
    operation: Option<&StorageShrinkOperation>,
) -> Result<bool, ApiError> {
    let initiating_operator = actor.may_manage_system_unrestricted()
        && operation.is_some_and(|op| {
            op.workspace_id == workspace.id
                && op.actor_user_id == actor.user_id
                && op.request.move_to.is_some()
                && (op.block_transfer.is_some() || op.request.local_project().is_some())
        });
    if !initiating_operator && !actor.may_read_workspace_storage(workspace) {
        return Err(ApiError::Forbidden);
    }
    Ok(initiating_operator)
}

fn maintenance_access(
    actor: &Principal,
    workspace: &Workspace,
) -> Result<StorageMaintenanceAccess, ApiError> {
    let access = StorageMaintenanceAccess {
        shrink: actor.may_change_workspace_storage(workspace),
        move_node: actor.may_manage_system_unrestricted(),
    };
    if !access.shrink && !access.move_node {
        return Err(ApiError::Forbidden);
    }
    Ok(access)
}

fn replay_maintenance(
    replay: IdempotencyReplay,
    access: StorageMaintenanceAccess,
    allows: fn(StorageMaintenanceAccess, &StorageShrinkOperation) -> bool,
) -> Result<Response, ApiError> {
    if !serde_json::from_str::<StorageShrinkOperation>(&replay.response_json)
        .is_ok_and(|operation| allows(access, &operation))
    {
        return Err(ApiError::Forbidden);
    }
    replay_response(replay)
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfirmStorageShrinkRequest {
    pub operation_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoverStorageMoveRequest {
    pub operation_id: Uuid,
    /// Set to true to roll back the move, or false to continue it.
    pub rollback: bool,
}

// Hash the original request body, including rollback for recovery.
#[derive(Serialize)]
#[serde(untagged)]
enum ResumeRequest {
    Retry(ConfirmStorageShrinkRequest),
    Recover(RecoverStorageMoveRequest),
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/storage-shrink/retry",
    request_body = ConfirmStorageShrinkRequest,
    params(("workspace_id" = Uuid, Path), ("Idempotency-Key" = String, Header)),
    responses((status = 202, body = StorageShrinkOperation), (status = 401, body = super::ErrorEnvelope), (status = 403, body = super::ErrorEnvelope), (status = 404, body = super::ErrorEnvelope), (status = 409, body = super::ErrorEnvelope), (status = 503, body = super::ErrorEnvelope))
)]
pub(super) async fn retry(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<ConfirmStorageShrinkRequest>,
) -> Result<Response, ApiError> {
    resume(
        &state,
        &headers,
        workspace_id,
        ResumeRequest::Retry(request),
    )
    .await
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/storage-shrink/recover",
    request_body = RecoverStorageMoveRequest,
    params(("workspace_id" = Uuid, Path), ("Idempotency-Key" = String, Header)),
    responses((status = 202, body = StorageShrinkOperation), (status = 400, body = super::ErrorEnvelope), (status = 401, body = super::ErrorEnvelope), (status = 403, body = super::ErrorEnvelope), (status = 404, body = super::ErrorEnvelope), (status = 409, body = super::ErrorEnvelope), (status = 422, body = super::ErrorEnvelope), (status = 503, body = super::ErrorEnvelope))
)]
pub(super) async fn recover(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<RecoverStorageMoveRequest>,
) -> Result<Response, ApiError> {
    resume(
        &state,
        &headers,
        workspace_id,
        ResumeRequest::Recover(request),
    )
    .await
}

async fn resume(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: Uuid,
    request: ResumeRequest,
) -> Result<Response, ApiError> {
    let actor = principal(state, headers).await?;
    let workspace = state.database.get_workspace(workspace_id).await?;
    let access = maintenance_access(&actor, &workspace)?;
    state.check_workspace_cluster_access(workspace.template.cluster_access)?;
    if state.kubernetes_client.is_none() {
        return Err(ApiError::KubernetesUnavailable);
    }
    let key = idempotency_key(headers)?;
    let request_hash = hash(&(workspace_id, &request))?;
    let action = match &request {
        ResumeRequest::Retry(_) => "retry",
        ResumeRequest::Recover(_) => "recover",
    };
    let scope = format!("{}:workspace-storage-shrink-{action}", actor.user_id);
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
        IdempotencyDecision::Replay(replay) => {
            return replay_maintenance(replay, access, StorageMaintenanceAccess::allows_retry);
        }
        IdempotencyDecision::Conflict => return Err(ApiError::IdempotencyConflict),
        IdempotencyDecision::InProgress => return Err(ApiError::IdempotencyInProgress),
        IdempotencyDecision::Reserved => {}
    }
    let result = match request {
        ResumeRequest::Retry(request) => {
            state
                .database
                .retry_storage_shrink_resume(
                    workspace_id,
                    request.operation_id,
                    actor.user_id,
                    access,
                    now,
                )
                .await
        }
        ResumeRequest::Recover(request) => {
            state
                .database
                .recover_storage_move(
                    workspace_id,
                    request.operation_id,
                    actor.user_id,
                    access,
                    request.rollback,
                    now,
                )
                .await
        }
    };
    let operation = match result {
        Ok(operation) => operation,
        Err(error) => {
            state
                .database
                .abandon_idempotency(&scope, key, &request_hash)
                .await?;
            return Err(error.into());
        }
    };
    let json = serde_json::to_string(&operation.public_status())
        .map_err(|_| ApiError::BadRequest("response serialization failed"))?;
    state
        .database
        .finish_idempotency(
            &scope,
            key,
            &request_hash,
            StatusCode::ACCEPTED.as_u16(),
            &json,
        )
        .await?;
    json_response(StatusCode::ACCEPTED, json)
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/storage-shrink/confirm",
    request_body = ConfirmStorageShrinkRequest,
    params(("workspace_id" = Uuid, Path), ("Idempotency-Key" = String, Header)),
    responses((status = 202, body = StorageShrinkOperation), (status = 401, body = super::ErrorEnvelope), (status = 403, body = super::ErrorEnvelope), (status = 404, body = super::ErrorEnvelope), (status = 409, body = super::ErrorEnvelope))
)]
pub(super) async fn confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<ConfirmStorageShrinkRequest>,
) -> Result<Response, ApiError> {
    let actor = principal(&state, &headers).await?;
    let workspace = state.database.get_workspace(workspace_id).await?;
    let access = maintenance_access(&actor, &workspace)?;
    state.check_workspace_cluster_access(workspace.template.cluster_access)?;
    if state.kubernetes_client.is_none() {
        return Err(ApiError::KubernetesUnavailable);
    }
    let key = idempotency_key(&headers)?;
    let request_hash = hash(&(workspace_id, &request))?;
    let scope = format!("{}:workspace-storage-shrink-confirm", actor.user_id);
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
        IdempotencyDecision::Replay(replay) => {
            return replay_maintenance(replay, access, StorageMaintenanceAccess::allows);
        }
        IdempotencyDecision::Conflict => return Err(ApiError::IdempotencyConflict),
        IdempotencyDecision::InProgress => return Err(ApiError::IdempotencyInProgress),
        IdempotencyDecision::Reserved => {}
    }
    let operation = match state
        .database
        .confirm_storage_shrink(
            workspace_id,
            request.operation_id,
            actor.user_id,
            access,
            now,
        )
        .await
    {
        Ok(operation) => operation,
        Err(error) => {
            state
                .database
                .abandon_idempotency(&scope, key, &request_hash)
                .await?;
            return Err(error.into());
        }
    };
    let json = serde_json::to_string(&operation.public_status())
        .map_err(|_| ApiError::BadRequest("response serialization failed"))?;
    state
        .database
        .finish_idempotency(
            &scope,
            key,
            &request_hash,
            StatusCode::ACCEPTED.as_u16(),
            &json,
        )
        .await?;
    json_response(StatusCode::ACCEPTED, json)
}

fn authorize_create(
    actor: &Principal,
    workspace: &Workspace,
    request: &StorageShrinkRequest,
) -> Result<(), ApiError> {
    if request.upgrade_scratch_runtime || request.local_project().is_some() {
        return actor
            .may_manage_system_unrestricted()
            .then_some(())
            .ok_or(ApiError::Forbidden);
    }
    if request.move_to.is_some() && actor.may_manage_system_unrestricted() {
        return Ok(());
    }
    actor
        .may_change_workspace_storage(workspace)
        .then_some(())
        .ok_or(ApiError::Forbidden)
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/storage-shrink",
    request_body = StorageShrinkRequest,
    params(("workspace_id" = Uuid, Path), ("Idempotency-Key" = String, Header)),
    responses((status = 202, body = StorageShrinkOperation), (status = 400, body = super::ErrorEnvelope), (status = 401, body = super::ErrorEnvelope), (status = 403, body = super::ErrorEnvelope), (status = 404, body = super::ErrorEnvelope), (status = 409, body = super::ErrorEnvelope), (status = 422, body = super::ErrorEnvelope), (status = 503, body = super::ErrorEnvelope))
)]
pub(super) async fn create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
    Json(request): Json<StorageShrinkRequest>,
) -> Result<Response, ApiError> {
    let actor = principal(&state, &headers).await?;
    let workspace = state.database.get_workspace(workspace_id).await?;
    authorize_create(&actor, &workspace, &request)?;
    state.check_workspace_cluster_access(workspace.template.cluster_access)?;
    if state.kubernetes_client.is_none() {
        return Err(ApiError::KubernetesUnavailable);
    }
    crate::kubernetes::storage_shrink_image()?;
    let key = idempotency_key(&headers)?;
    let request_hash = hash(&(workspace_id, &request))?;
    let scope = format!("{}:workspace-storage-shrink", actor.user_id);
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
    let operation = match state
        .database
        .enqueue_storage_shrink(workspace_id, request, actor.user_id, now)
        .await
    {
        Ok(operation) => operation,
        Err(error) => {
            state
                .database
                .abandon_idempotency(&scope, key, &request_hash)
                .await?;
            return Err(error.into());
        }
    };
    let json = serde_json::to_string(&operation.public_status())
        .map_err(|_| ApiError::BadRequest("response serialization failed"))?;
    state
        .database
        .finish_idempotency(
            &scope,
            key,
            &request_hash,
            StatusCode::ACCEPTED.as_u16(),
            &json,
        )
        .await?;
    json_response(StatusCode::ACCEPTED, json)
}

#[utoipa::path(
    get,
    path = "/api/v1/workspaces/{workspace_id}/storage-shrink",
    params(("workspace_id" = Uuid, Path)),
    responses((status = 200, body = Option<StorageShrinkOperation>), (status = 401, body = super::ErrorEnvelope), (status = 403, body = super::ErrorEnvelope), (status = 404, body = super::ErrorEnvelope))
)]
pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
) -> Result<Json<Option<StorageShrinkOperation>>, ApiError> {
    let actor = principal(&state, &headers).await?;
    let workspace = state.database.get_workspace(workspace_id).await?;
    let operation = state.database.latest_storage_shrink(workspace_id).await?;
    let operator = authorize_status(&actor, &workspace, operation.as_ref())?;
    Ok(Json(operation.map(|mut operation| {
        operation.move_progress = state.kubernetes_client.as_ref().and_then(|client| {
            state
                .move_progress
                .observe(client, workspace.runtime.namespace(), &operation)
        });
        operation.status_for_storage_reader(operator)
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{ApiKeyScope, Role};

    fn move_fixture() -> (Workspace, Principal, StorageShrinkRequest) {
        use crate::{
            quota::Resources,
            storage::{Membership, StorageMoveRequest},
            templates::WorkspaceTemplateSpec,
            workspaces::{AccessMode, WorkspaceState},
        };
        let organization_id = Uuid::now_v7();
        let workspace = Workspace {
            id: Uuid::now_v7(),
            short_id: "auth-test".into(),
            organization_id,
            owner_id: Uuid::now_v7(),
            name: "Workspace".into(),
            template_id: Some(Uuid::now_v7()),
            node_pool: "west".into(),
            node_name: None,
            runtime: Default::default(),
            home_volume_binding: None,
            scratch_volume_binding: None,
            template: WorkspaceTemplateSpec::standard(
                "workspace",
                AccessMode::Internal,
                Resources::default(),
            ),
            state: WorkspaceState::Stopped,
            generation: 1,
            created_at: 0,
            updated_at: 0,
        };
        let actor = Principal {
            user_id: Uuid::now_v7(),
            display_name: "Organization administrator".into(),
            system_admin: false,
            memberships: vec![Membership {
                organization_id,
                role: Role::OrganizationAdmin,
            }],
            api_key_scopes: vec![ApiKeyScope::ChangeWorkspaceState],
            api_key_expires_at: None,
            allowed_template_ids: None,
        };
        let request = StorageShrinkRequest {
            home_gib: Some(20),
            temporary_storage_gib: None,
            expected_generation: 1,
            reclaim_source: false,
            move_to: Some(StorageMoveRequest {
                local_project: None,
                node_pool: "east".into(),
                node_name: "east-one".into(),
            }),
            upgrade_scratch_runtime: false,
        };
        (workspace, actor, request)
    }

    #[test]
    fn workspace_storage_scopes_are_independent_and_respect_owner_and_template() {
        let (workspace, mut actor, _) = move_fixture();
        actor.allowed_template_ids = Some(vec![workspace.template_id.unwrap()]);
        assert!(actor.may_change_workspace_storage(&workspace));
        assert!(!actor.may_read_workspace_storage(&workspace));

        actor.api_key_scopes = vec![ApiKeyScope::ReadWorkspace];
        assert!(actor.may_read_workspace_storage(&workspace));
        assert!(!actor.may_change_workspace_storage(&workspace));

        actor.api_key_scopes.push(ApiKeyScope::ChangeWorkspaceState);
        actor.memberships[0].role = Role::Member;
        assert!(!actor.may_read_workspace_storage(&workspace));
        assert!(!actor.may_change_workspace_storage(&workspace));
        actor.user_id = workspace.owner_id;
        assert!(actor.may_read_workspace_storage(&workspace));
        assert!(actor.may_change_workspace_storage(&workspace));

        actor.allowed_template_ids = Some(vec![]);
        assert!(!actor.may_read_workspace_storage(&workspace));
        assert!(!actor.may_change_workspace_storage(&workspace));
    }

    #[test]
    fn absent_project_scratch_accepts_omission_or_null_without_changing_uid_requests() {
        let (mut workspace, mut actor, request) = move_fixture();
        workspace.template.storage_policy.temporary_storage_gib = 10;
        assert!(!request.missing_temporary_source());
        let mut body = serde_json::to_value(request).unwrap();
        body["move_to"]["local_project"] = serde_json::json!({
            "source_home_uid": Uuid::now_v7(),
            "discard_temporary": true,
            "claim_name": "shared",
            "claim_uid": Uuid::now_v7(),
            "pv_name": "local",
            "pv_uid": "p",
            "path": "/projects/a"
        });
        let omitted: StorageShrinkRequest = serde_json::from_value(body.clone()).unwrap();
        assert!(omitted.missing_temporary_source());
        assert!(!omitted.shared_source());
        omitted.validate(&workspace).unwrap();
        assert!(authorize_create(&actor, &workspace, &omitted).is_err());
        actor.system_admin = true;
        actor.api_key_scopes = vec![ApiKeyScope::ManageSystem];
        authorize_create(&actor, &workspace, &omitted).unwrap();

        body["move_to"]["local_project"]["source_temporary_uid"] = serde_json::Value::Null;
        let null: StorageShrinkRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(null, omitted);
        assert_eq!(hash(&null).unwrap(), hash(&omitted).unwrap());
        body["move_to"]["local_project"]["source_temporary_uid"] =
            serde_json::json!(Uuid::now_v7());
        let explicit: StorageShrinkRequest = serde_json::from_value(body.clone()).unwrap();
        explicit.validate(&workspace).unwrap();
        assert!(!explicit.missing_temporary_source());
        assert_eq!(serde_json::to_value(explicit).unwrap(), body);
    }

    #[test]
    fn static_project_requires_unrestricted_system_operator() {
        let (mut workspace, mut actor, mut request) = move_fixture();
        assert!(authorize_create(&actor, &workspace, &request).is_ok());
        request.move_to.as_mut().unwrap().local_project =
            Some(crate::storage::LocalProjectTarget {
                source_home_uid: Uuid::now_v7().to_string(),
                source_temporary_uid: Some(Uuid::now_v7().to_string()),
                discard_temporary: false,
                claim_name: "shared".into(),
                claim_uid: Uuid::now_v7().to_string(),
                pv_name: "local".into(),
                pv_uid: "p".into(),
                path: "/projects/a".into(),
            });
        assert!(authorize_create(&actor, &workspace, &request).is_err());
        actor.system_admin = true;
        actor.api_key_scopes = vec![ApiKeyScope::ManageSystem];
        assert!(authorize_create(&actor, &workspace, &request).is_ok());
        assert!(request.validate(&workspace).is_ok());
        workspace.template.storage_policy.temporary_storage_gib = 0;
        let target = request
            .move_to
            .as_mut()
            .unwrap()
            .local_project
            .as_mut()
            .unwrap();
        target.source_temporary_uid = Some(target.source_home_uid.clone());
        target.discard_temporary = true;
        assert!(request.validate(&workspace).is_ok());
        assert!(authorize_create(&actor, &workspace, &request).is_ok());
        actor.system_admin = false;
        assert!(authorize_create(&actor, &workspace, &request).is_err());
        actor.system_admin = true;
        actor.allowed_template_ids = Some(vec![workspace.template_id.unwrap()]);
        assert!(authorize_create(&actor, &workspace, &request).is_err());
        request
            .move_to
            .as_mut()
            .unwrap()
            .local_project
            .as_mut()
            .unwrap()
            .path = "/projects/../other".into();
        assert!(request.validate(&workspace).is_err());
    }

    #[test]
    fn only_the_initiating_unrestricted_operator_can_read_the_block_challenge() {
        use crate::storage::{BlockTransfer, StorageShrinkPhase};
        let (workspace, mut actor, request) = move_fixture();
        actor.system_admin = true;
        actor.api_key_scopes = vec![ApiKeyScope::ManageSystem];
        let mut op = StorageShrinkOperation::new(workspace.id, request, actor.user_id, 1);
        op.resume = true;
        assert!(authorize_create(&actor, &workspace, &op.request).is_ok());
        assert!(!actor.may_read_workspace_storage(&workspace));
        assert!(authorize_status(&actor, &workspace, None).is_err());
        assert!(authorize_status(&actor, &workspace, Some(&op)).is_err());
        op.block_transfer = Some(BlockTransfer {
            name: format!("mwc-block-{}", Uuid::now_v7()),
            uid: "pinned".into(),
            expires_at: 500,
        });
        op.phase = StorageShrinkPhase::Copying;
        let challenge = Uuid::now_v7();
        op.block_transfer_challenge = Some(challenge);
        let read = |actor: &Principal| {
            let operator = authorize_status(actor, &workspace, Some(&op))?;
            Ok::<_, ApiError>(
                op.clone()
                    .status_for_storage_reader(operator)
                    .block_transfer_challenge,
            )
        };
        assert_eq!(read(&actor).unwrap(), Some(challenge));
        actor.allowed_template_ids = Some(vec![workspace.template_id.unwrap()]);
        assert!(read(&actor).is_err());
        actor.allowed_template_ids = None;
        actor.user_id = Uuid::now_v7();
        assert!(read(&actor).is_err());
        actor.api_key_scopes.push(ApiKeyScope::ReadWorkspace);
        assert_eq!(read(&actor).unwrap(), None);
        actor.system_admin = false;
        actor.memberships[0].role = Role::Member;
        assert!(read(&actor).is_err());
        actor.user_id = workspace.owner_id;
        assert_eq!(read(&actor).unwrap(), None);
    }

    #[test]
    fn workspace_move_authority_is_scoped_and_does_not_allow_source_reclaim() {
        use crate::storage::Membership;
        let (workspace, mut actor, request) = move_fixture();
        let organization_id = workspace.organization_id;
        assert!(authorize_create(&actor, &workspace, &request).is_ok());
        let mut operation =
            StorageShrinkOperation::new(workspace.id, request.clone(), actor.user_id, 1);
        let access = maintenance_access(&actor, &workspace).unwrap();
        assert!(!access.allows_retry(&operation));
        operation.switched = true;
        assert!(access.allows_retry(&operation));
        assert!(!access.allows(&operation));
        let upgrade = StorageShrinkRequest {
            upgrade_scratch_runtime: true,
            move_to: None,
            home_gib: None,
            ..request.clone()
        };
        assert!(matches!(
            authorize_create(&actor, &workspace, &upgrade),
            Err(ApiError::Forbidden)
        ));

        actor.allowed_template_ids = Some(vec![Uuid::now_v7()]);
        assert!(matches!(
            authorize_create(&actor, &workspace, &request),
            Err(ApiError::Forbidden)
        ));
        actor.allowed_template_ids = None;
        actor.memberships[0].organization_id = Uuid::now_v7();
        assert!(matches!(
            authorize_create(&actor, &workspace, &request),
            Err(ApiError::Forbidden)
        ));
        assert!(matches!(
            maintenance_access(&actor, &workspace),
            Err(ApiError::Forbidden)
        ));

        actor.user_id = workspace.owner_id;
        actor.memberships[0] = Membership {
            organization_id,
            role: Role::Member,
        };
        assert!(authorize_create(&actor, &workspace, &request).is_ok());
    }

    #[test]
    fn resume_hash_preserves_retry_keys_and_distinguishes_rollback() {
        let workspace_id = Uuid::now_v7();
        let operation_id = Uuid::now_v7();
        let retry = ConfirmStorageShrinkRequest { operation_id };
        let original = hash(&(workspace_id, &retry)).unwrap();
        assert_eq!(
            hash(&(workspace_id, ResumeRequest::Retry(retry))).unwrap(),
            original
        );
        let recover = |rollback| {
            let request = ResumeRequest::Recover(RecoverStorageMoveRequest {
                operation_id,
                rollback,
            });
            hash(&(workspace_id, request)).unwrap()
        };
        assert_ne!(recover(false), recover(true));
    }

    #[tokio::test]
    async fn resume_replay_rechecks_access_and_keeps_public_recovery_status() {
        use http_body_util::BodyExt;
        let (workspace, actor, request) = move_fixture();
        let mut operation = StorageShrinkOperation::new(workspace.id, request, actor.user_id, 1);
        operation.resume = true;
        operation.error = Some("copy interrupted".into());
        operation.block_transfer_challenge = Some(Uuid::now_v7());
        let replay = IdempotencyReplay {
            status_code: StatusCode::ACCEPTED.as_u16(),
            response_json: serde_json::to_string(&operation.public_status()).unwrap(),
        };
        let workspace_access = maintenance_access(&actor, &workspace).unwrap();
        assert!(matches!(
            replay_maintenance(
                replay.clone(),
                workspace_access,
                StorageMaintenanceAccess::allows_retry
            ),
            Err(ApiError::Forbidden)
        ));
        let operator = StorageMaintenanceAccess {
            shrink: false,
            move_node: true,
        };
        let response =
            replay_maintenance(replay, operator, StorageMaintenanceAccess::allows_retry).unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["error"], "copy interrupted");
        assert_eq!(status["resume"], true);
        assert!(status.get("block_transfer_challenge").is_none());
    }

    #[test]
    fn request_rejects_unknown_fields() {
        let operation_id = Uuid::now_v7();
        assert!(
            serde_json::from_value::<ConfirmStorageShrinkRequest>(serde_json::json!({
                "operation_id": operation_id,
                "reclaim_source": true,
            }))
            .is_err()
        );
        assert!(serde_json::from_str::<ConfirmStorageShrinkRequest>("{}").is_err());
        assert!(
            serde_json::from_str::<StorageShrinkRequest>(
                r#"{"home_gib":20,"expected_generation":1,"delete_source":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<StorageShrinkRequest>(
                r#"{"home_gib":20,"expected_generation":1}"#
            )
            .is_ok()
        );
        assert!(
            serde_json::from_str::<StorageShrinkRequest>(
                r#"{"expected_generation":1,"move_to":{"node_pool":"dev","node_name":"east"}}"#
            )
            .unwrap()
            .move_to
            .is_some()
        );
        for invalid in [
            r#"{"expected_generation":1,"move_to":{"node_pool":"dev"}}"#,
            r#"{"expected_generation":1,"move_to":{"node_pool":"dev","node_name":"east","claim":"other"}}"#,
        ] {
            assert!(serde_json::from_str::<StorageShrinkRequest>(invalid).is_err());
        }
    }
}
