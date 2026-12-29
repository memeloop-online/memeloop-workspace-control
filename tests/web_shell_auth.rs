use std::{
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, internal_router, router},
    config::{AppConfig, InstallationId},
    quota::Resources,
    storage::{CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, Database},
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspace_runtime::WorkspaceRuntimeNames,
    workspaces::{AccessMode, WorkspaceObservation},
};
use serde_json::Value;
use tower::ServiceExt;

const USER_TOKEN: &str = "web-shell-user-token-000000000000000000000000";
const INTERNAL_TOKEN: &str = "web-shell-internal-token-000000000000000000";

#[tokio::test]
async fn browser_access_tickets_are_scoped_and_consumed_once() {
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let installation_id = "shell-test".parse::<InstallationId>().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id.clone())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("registry.example/workspace:1", true, 99)
        .await
        .unwrap();
    let user = database
        .create_user_with_initial_key(
            "Shell User",
            USER_TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            now + 24 * 60 * 60,
            now,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Shell Org".to_owned(),
                owner_user_id: user.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml: WorkspaceTemplateDocument::new(
                    "Web shell",
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        AccessMode::Public,
                        Resources {
                            cpu_millis: 500,
                            memory_mib: 512,
                            gpu_count: 0,
                            disk_gib: 5,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            false,
            101,
        )
        .await
        .unwrap();
    let workspace = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: user.user_id,
                name: "shell".to_owned(),
                template_id: template.id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            false,
            user.user_id,
            102,
        )
        .await
        .unwrap();
    database
        .record_workspace_observation(
            workspace.id,
            workspace.generation,
            WorkspaceObservation::Ready,
            user.user_id,
            103,
        )
        .await
        .unwrap()
        .unwrap();
    let mapping = database
        .create_port_mapping(
            organization.id,
            workspace.id,
            3000,
            Some("test app"),
            Some("preview"),
            user.user_id,
            now,
        )
        .await
        .unwrap();
    let mapping_ticket = database
        .issue_port_mapping_ticket(&mapping, user.user_id, now)
        .await
        .unwrap();
    let web_shell_path = WorkspaceRuntimeNames::for_workspace(
        &installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .unwrap()
    .web_shell_path();

    let mut state = AppState::new(
        AppConfig {
            installation_id,
            listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
            database_url: "sqlite::memory:".to_owned(),
            replica_count: 1,
            instance_id: "test".to_owned(),
            ssh_public_host: None,
            internal_ssh_via_jump: false,
            internal_ssh_host: None,
            web_shell_public_origin: Some("https://shell.example.com".to_owned()),
            port_mapping_public_domain: Some("apps.example.com".to_owned()),
            prometheus_url: None,
            plugin_dir: None,
        },
        database.clone(),
    );
    state.set_internal_auth_token(INTERNAL_TOKEN);
    let app = router(Arc::new(state.clone()));
    state.trust_internal_network();
    let without_login_origin = internal_router(Arc::new(state.clone()));
    state
        .set_port_login_origin("https://mwc.example.com")
        .unwrap();
    let internal_app = internal_router(Arc::new(state));

    let response = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/workspaces/{}/web-shell-tickets",
                workspace.id
            ))
            .header("authorization", format!("Bearer {USER_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let ticket = body["ticket"].as_str().unwrap();
    assert!(ticket.len() >= 32);
    assert!(
        body["web_shell_url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("https://shell.example.com{}", web_shell_path))
    );
    assert!(body["web_shell_url"].as_str().unwrap().contains(ticket));

    let authorize = || {
        Request::get("/api/v1/internal/web-shell/authorize")
            .header("authorization", format!("Bearer {INTERNAL_TOKEN}"))
            .header(
                "x-forwarded-uri",
                format!("{}ws?ticket={ticket}", web_shell_path),
            )
            .body(Body::empty())
            .unwrap()
    };
    let page = internal_app
        .clone()
        .oneshot(
            Request::get("/api/v1/internal/web-shell/authorize")
                .header(
                    "x-forwarded-uri",
                    format!("{}?ticket={ticket}", web_shell_path),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(!page.headers().contains_key("x-mwc-user-id"));

    let first = internal_app.clone().oneshot(authorize()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()["x-mwc-user-id"], user.user_id.to_string());
    let replay = internal_app.clone().oneshot(authorize()).await.unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    let mapping_host = mapping.hostname("apps.example.com");
    let port_request = |uri: &str, cookie: Option<&str>| {
        let mut request = Request::get("/api/v1/internal/port-mappings/authorize")
            .header("x-forwarded-method", "GET")
            .header("x-forwarded-host", &mapping_host)
            .header("x-forwarded-uri", uri);
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        request.body(Body::empty()).unwrap()
    };
    let denied = internal_app
        .clone()
        .oneshot(port_request("/", None))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let mut navigation = port_request("/docs/a?x=one%20two&y=1", None);
    let mut unconfigured = port_request("/", None);
    unconfigured
        .headers_mut()
        .insert("accept", "text/html".parse().unwrap());
    assert_eq!(
        without_login_origin
            .oneshot(unconfigured)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    navigation
        .headers_mut()
        .insert("accept", "text/html,application/xhtml+xml".parse().unwrap());
    navigation
        .headers_mut()
        .insert("sec-fetch-mode", "navigate".parse().unwrap());
    let login = internal_app.clone().oneshot(navigation).await.unwrap();
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(login.headers()["cache-control"], "no-store");
    assert_eq!(
        login.headers()["location"],
        format!(
            "https://mwc.example.com/#mwc-port={}&workspace={}&next=%2Fdocs%2Fa%3Fx%3Done%2520two%26y%3D1",
            mapping.id, workspace.id
        )
    );
    for (key, value) in [
        ("sec-fetch-mode", "cors"),
        ("x-forwarded-method", "POST"),
        ("sec-fetch-dest", "iframe"),
        ("accept", "application/json,text/html;q=0"),
    ] {
        let mut request = port_request("/", None);
        request
            .headers_mut()
            .insert("accept", "text/html".parse().unwrap());
        request.headers_mut().insert(key, value.parse().unwrap());
        assert_eq!(
            internal_app
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let bootstrap_uri = format!("/_mwc/bootstrap?ticket={}", mapping_ticket.ticket);
    for bad in [
        "%2F%2Fevil.example",
        "%2F%5Cevil.example",
        "https%3A%2F%2Fevil.example",
        "%2F%0D%0A",
    ] {
        let request = port_request(&format!("{bootstrap_uri}&next={bad}"), None);
        assert_eq!(
            internal_app
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let unknown_host = internal_app
        .clone()
        .oneshot(
            Request::get("/api/v1/internal/port-mappings/authorize")
                .header("x-forwarded-host", "p-unknown.apps.example.com")
                .header("x-forwarded-uri", &bootstrap_uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_host.status(), StatusCode::UNAUTHORIZED);
    let bootstrap = internal_app
        .clone()
        .oneshot(port_request(
            &format!("{bootstrap_uri}&next=%2Fdocs%2Fa%3Fx%3D1"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), StatusCode::SEE_OTHER);
    assert_eq!(bootstrap.headers()["location"], "/docs/a?x=1");
    let cookie = bootstrap.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert!(cookie.starts_with("__Host-mwc-port-session="));
    let another = database
        .issue_port_mapping_ticket(&mapping, user.user_id, now)
        .await
        .unwrap();
    let fresh = internal_app
        .clone()
        .oneshot(port_request(
            &format!("/_mwc/bootstrap?ticket={}", another.ticket),
            Some(&cookie),
        ))
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::SEE_OTHER);
    assert_eq!(fresh.headers()["location"], "/");

    let replay = internal_app
        .clone()
        .oneshot(port_request(&bootstrap_uri, None))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    let authorized = internal_app
        .clone()
        .oneshot(port_request("/", Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(authorized.status(), StatusCode::OK);

    assert!(
        database
            .delete_port_mapping(workspace.id, mapping.id, now)
            .await
            .unwrap()
    );
    let revoked = internal_app
        .oneshot(port_request("/", Some(&cookie)))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ticket_storage_rejects_expired_or_wrong_workspace_without_leaking_debug_value() {
    let database = Database::connect("sqlite::memory:", "ticket-test".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    let organization_id = uuid::Uuid::now_v7();
    let workspace_id = uuid::Uuid::now_v7();
    let user_id = uuid::Uuid::now_v7();
    let issued = database
        .issue_web_shell_ticket(organization_id, workspace_id, user_id, 100, 60)
        .await
        .unwrap();
    assert!(!format!("{issued:?}").contains(&issued.ticket));
    assert!(
        database
            .consume_web_shell_ticket(&issued.ticket, uuid::Uuid::now_v7(), 101)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        database
            .consume_web_shell_ticket(&issued.ticket, workspace_id, 161)
            .await
            .unwrap()
            .is_none()
    );
}
