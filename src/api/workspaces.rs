use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use tracing::Instrument;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    auth::Permission,
    injections::{InjectionItem, ResolvedInjectionSummary},
    quota::QuotaResources,
    storage::{CreateWorkspace, IdempotencyDecision, WorkspaceSearch, WorkspaceSort},
    workspaces::{Workspace, WorkspaceAction, WorkspaceState},
};

mod creation;

use super::{
    ApiError, AppState,
    auth::principal,
    idempotency::{
        IDEMPOTENCY_TTL_SECONDS, hash, idempotency_key, replay_response, unix_timestamp,
    },
    workspace_creation::wait_until_ready,
    workspace_response::{complete_workspace_response, workspace_response},
};

pub(super) use creation::creation_template;
use creation::{authorize_creation, create_admitted_workspace};

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(super) struct CreateWorkspaceRequest {
    #[serde(flatten)]
    pub workspace: CreateWorkspace,
    #[serde(default)]
    pub node_pool: Option<String>,
    /// Optional hostname from the explicitly selected node pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default)]
    pub inline_workspace_injections: Vec<InjectionItem>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub(super) struct CreateWorkspaceQuery {
    pub wait_until: Option<String>,
    pub timeout: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceResponse {
    pub workspace: Workspace,
    pub namespace: String,
    /// The installation accepts requests to increase a running workspace's memory limit.
    pub live_memory_resize_supported: bool,
    pub ssh_connection: Option<WorkspaceSshConnection>,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_command: Option<String>,
    pub ssh_config: Option<String>,
    pub web_shell_url: Option<String>,
    pub injection_sources: Vec<ResolvedInjectionSummary>,
    pub workspace_host_key: Option<crate::storage::WorkspaceSshPublicIdentity>,
    pub jump_host_key: Option<crate::storage::WorkspaceSshPublicIdentity>,
    /// The template-owned browser desktop mapping, when this workspace
    /// snapshot configures one. Opening it uses the existing mapping ticket
    /// endpoint; no direct RDP connection is exposed.
    pub desktop: Option<WorkspaceDesktopConnection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_move: Option<super::workspace_move_progress::WorkspaceStorageMoveStatus>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceDesktopConnection {
    pub mapping_id: Uuid,
    pub display_name: String,
    pub status: &'static str,
    /// Stable HTTPS address, never an authorization credential. It is hidden
    /// while the workspace cannot accept a desktop session.
    pub https_url: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceSshConnection {
    pub display_name: String,
    pub alias: String,
    pub host_key_alias: String,
    pub known_hosts_entry: Option<String>,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub command: String,
    pub config: String,
    pub app: WorkspaceAppSshConnection,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceAppSshConnection {
    pub display_name: String,
    pub hostname: String,
    pub ssh_port: Option<u16>,
    pub port_strategy: SshPortStrategy,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SshPortStrategy {
    SshConfig,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct WorkspaceListQuery {
    pub organization_id: Uuid,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
    pub search: Option<String>,
    /// Also match this state when the search term is a localized state label.
    pub search_state: Option<WorkspaceState>,
    /// Creation time order; defaults to newest first.
    pub sort: Option<WorkspaceSort>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceResponsePage {
    pub items: Vec<WorkspaceResponse>,
    pub next_cursor: Option<String>,
    /// Aggregate for all matching workspaces, independent of the current cursor page.
    pub summary: WorkspaceListSummary,
}

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct WorkspaceListSummary {
    pub total_count: u64,
    pub requested: QuotaResources,
    pub temporary_requested_gib: u64,
    pub state_counts: BTreeMap<String, u64>,
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces",
    request_body = CreateWorkspaceRequest,
    params(CreateWorkspaceQuery, ("Idempotency-Key" = String, Header, description = "Unique key for this request")),
    responses(
        (status = 201, description = "Workspace accepted for provisioning", body = WorkspaceResponse),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 409, body = super::ErrorEnvelope),
        (status = 422, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<CreateWorkspaceQuery>,
    Json(request): Json<CreateWorkspaceRequest>,
) -> Result<Response, ApiError> {
    if query
        .wait_until
        .as_deref()
        .is_some_and(|value| value != "ready")
    {
        return Err(ApiError::BadRequest("wait_until must be ready"));
    }
    let command = request.workspace.clone();
    let actor = principal(&state, &headers).await?;
    let template = authorize_creation(&state, &actor, &command).await?;
    if template.template.desktop.is_some() && state.config.port_mapping_public_domain.is_none() {
        return Err(ApiError::KubernetesUnavailable);
    }
    let key = idempotency_key(&headers)?;
    let request_hash = hash(&serde_json::json!({
        "request": &request,
        "wait_until": &query.wait_until,
        "timeout": query.timeout,
    }))?;
    let scope = format!("{}:create-workspace", actor.user_id);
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

    let mut workspace =
        match create_admitted_workspace(&state, &actor, &request, &template, now).await {
            Ok(workspace) => workspace,
            Err(error) => {
                state
                    .database
                    .abandon_idempotency(&scope, key, &request_hash)
                    .await?;
                return Err(error);
            }
        };
    if query.wait_until.as_deref() == Some("ready") {
        workspace =
            wait_until_ready(&state, workspace, query.timeout.unwrap_or(30).clamp(1, 120)).await?;
    }
    let expose_connection = actor.allows(Permission::ConnectWorkspace, workspace.organization_id);
    complete_workspace_response(
        &state,
        &scope,
        key,
        &request_hash,
        StatusCode::CREATED,
        workspace,
        expose_connection,
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/workspaces",
    params(WorkspaceListQuery),
    responses(
        (status = 200, description = "Visible workspaces", body = WorkspaceResponsePage),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceListQuery>,
) -> Result<Json<WorkspaceResponsePage>, ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.allows(Permission::ReadWorkspace, query.organization_id) {
        return Err(ApiError::Forbidden);
    }
    let workspaces = state
        .database
        .list_workspaces_page(
            query.organization_id,
            query.limit,
            query.cursor.as_deref(),
            WorkspaceSearch {
                text: query.search.as_deref(),
                state: query.search_state,
            },
            query.sort.unwrap_or_default(),
            actor.allowed_template_ids.as_deref(),
        )
        .await?;
    // Organization read access and the template allowlist already scope this page.
    let maintenance_ids = workspaces
        .items
        .iter()
        .filter(|workspace| actor.is_workspace_owner_or_admin(workspace))
        .map(|workspace| workspace.id)
        .collect::<Vec<_>>();
    let storage_operations = state
        .database
        .recent_storage_operations(&maintenance_ids, unix_timestamp()?.saturating_sub(86_400))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|operation| (operation.workspace_id, operation))
        .collect::<BTreeMap<_, _>>();
    let responses = futures::future::try_join_all(workspaces.items.into_iter().map(|workspace| {
        let expose_connection =
            actor.allows(Permission::ConnectWorkspace, workspace.organization_id);
        let storage_move = storage_operations.get(&workspace.id).and_then(|operation| {
            state.move_progress.workspace_status(
                state.kubernetes_client.as_ref(),
                workspace.runtime.namespace(),
                operation,
            )
        });
        let state = &state;
        async move {
            let mut response = workspace_response(state, workspace, expose_connection).await?;
            response.storage_move = storage_move;
            Ok::<_, ApiError>(response)
        }
    }))
    .await?;
    Ok(Json(WorkspaceResponsePage {
        items: responses,
        next_cursor: workspaces.next_cursor,
        summary: WorkspaceListSummary {
            total_count: workspaces.total_count,
            requested: workspaces.requested,
            temporary_requested_gib: workspaces.temporary_requested_gib,
            state_counts: workspaces.state_counts,
        },
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/workspaces/{workspace_id}",
    params(("workspace_id" = Uuid, Path)),
    responses(
        (status = 200, body = WorkspaceResponse),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 404, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workspace_id): Path<Uuid>,
) -> Result<Json<WorkspaceResponse>, ApiError> {
    let actor = observe_get_stage("principal", principal(&state, &headers)).await?;
    let workspace =
        observe_get_stage("workspace_read", state.database.get_workspace(workspace_id)).await?;
    if !actor.allows(Permission::ReadWorkspace, workspace.organization_id)
        || !actor.may_access_workspace_template(workspace.template_id)
    {
        return Err(ApiError::Forbidden);
    }
    let expose_connection = actor.allows(Permission::ConnectWorkspace, workspace.organization_id);
    let snapshot = tracing::info_span!(
        "workspace_get_response",
        workspace_state = ?workspace.state,
        generation = workspace.generation,
    );
    Ok(Json(
        observe_get_stage(
            "response",
            workspace_response(&state, workspace, expose_connection),
        )
        .instrument(snapshot)
        .await?,
    ))
}

async fn observe_get_stage<T, E>(
    phase: &'static str,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let started = Instant::now();
    let result = future.await;
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_secs(1) || result.is_err() {
        tracing::info!(
            phase,
            elapsed_ms = elapsed.as_secs_f64() * 1_000.0,
            success = result.is_ok(),
            "workspace GET stage completed",
        );
    }
    result
}

#[utoipa::path(
    post,
    path = "/api/v1/workspaces/{workspace_id}/actions/{action}",
    params(
        ("workspace_id" = Uuid, Path),
        ("action" = String, Path, description = "start, stop, restart, or delete"),
        ("Idempotency-Key" = String, Header)
    ),
    responses(
        (status = 202, body = WorkspaceResponse),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope),
        (status = 409, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn action(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((workspace_id, action_name)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let action = WorkspaceAction::from_api(&action_name).ok_or(ApiError::BadRequest(
        "action must be start, stop, restart, or delete",
    ))?;
    let actor = principal(&state, &headers).await?;
    let existing = state.database.get_workspace(workspace_id).await?;
    let permission = if action == WorkspaceAction::Delete {
        Permission::DeleteWorkspace
    } else {
        Permission::ChangeWorkspaceState
    };
    if !actor.allows(permission, existing.organization_id)
        || !actor.may_access_workspace_template(existing.template_id)
    {
        return Err(ApiError::Forbidden);
    }
    state.check_workspace_cluster_access(existing.template.cluster_access)?;
    let key = idempotency_key(&headers)?;
    let request_hash = hash(&serde_json::json!({
        "workspace_id": workspace_id,
        "action": action.as_str()
    }))?;
    let scope = format!("{}:workspace-action", actor.user_id);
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
        .request_workspace_action(workspace_id, action, actor.user_id, now)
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
    state.wake_job_worker();
    let expose_connection = actor.allows(Permission::ConnectWorkspace, workspace.organization_id);
    complete_workspace_response(
        &state,
        &scope,
        key,
        &request_hash,
        StatusCode::ACCEPTED,
        workspace,
        expose_connection,
    )
    .await
}
