//! Pod-only routes. Never merge this router into the console or gateway router.
use std::{net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::Deserialize;

use super::{
    ApiError, AppState,
    idempotency::unix_timestamp,
    port_mappings::{self, CreatePortMappingRequest, Creator, PortMappingResponse},
};
use crate::workspaces::Workspace;

mod identity;

const PATH: &str = "/api/v1/self/port-mappings";

pub fn workspace_port_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(PATH, get(list).post(create))
        .with_state(state)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    internal_port: u16,
    display_name: Option<String>,
}

async fn caller(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(Workspace, String), ApiError> {
    let (id, pod_uid) = identity::authenticate(state, peer.ip(), headers).await?;
    let workspace = state.database.get_workspace(id).await?;
    if workspace.template.restricted_ssh {
        return Err(ApiError::Forbidden);
    }
    Ok((workspace, pod_uid))
}

async fn list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<PortMappingResponse>>, ApiError> {
    let (workspace, _) = caller(&state, peer, &headers).await?;
    port_mappings::list_for(&state, &workspace).await
}

async fn create(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(input): Json<Publish>,
) -> Result<(StatusCode, Json<PortMappingResponse>), ApiError> {
    let (workspace, uid) = caller(&state, peer, &headers).await?;
    port_mappings::validate_create(&state, &workspace, input.internal_port)?;
    // The existing unique (installation, workspace, port) declaration handles
    // retries. A pod cannot select a hostname or modify an existing route.
    let mapping = port_mappings::create_for(
        &state,
        &workspace,
        CreatePortMappingRequest {
            internal_port: input.internal_port,
            display_name: input.display_name,
            subdomain: None,
        },
        Creator::Pod(uid),
        unix_timestamp()?,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(mapping)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn self_service_is_not_a_console_or_a_general_port_manager() {
        let state = Arc::new(crate::api::tests::test_state().await);
        let app = workspace_port_router(state.clone());
        for (method, path, code) in [
            ("GET", "/api/v1/me", StatusCode::NOT_FOUND),
            ("GET", "/metrics", StatusCode::NOT_FOUND),
            (
                "GET",
                "/api/v1/workspaces/other/port-mappings",
                StatusCode::NOT_FOUND,
            ),
            ("DELETE", PATH, StatusCode::METHOD_NOT_ALLOWED),
            ("PUT", PATH, StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), code);
        }
        for other in [
            crate::api::router(state.clone()),
            crate::api::internal_router(state),
        ] {
            let req = Request::post(PATH).body(Body::empty()).unwrap();
            assert_eq!(
                other.oneshot(req).await.unwrap().status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    #[test]
    fn publish_accepts_only_the_port_and_its_label() {
        let mut input = serde_json::json!({"internal_port": 3000, "display_name": "测试版"});
        assert!(serde_json::from_value::<Publish>(input.clone()).is_ok());
        for field in ["workspace_id", "subdomain", "owner_id"] {
            input[field] = "other".into();
            assert!(serde_json::from_value::<Publish>(input.clone()).is_err());
            input.as_object_mut().unwrap().remove(field);
        }
    }
}
