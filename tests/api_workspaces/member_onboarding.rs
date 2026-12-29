//! Public API flow with synthetic identities. Only provisioning observations stand in for K8s.
use super::*;
use axum::http::{Method as M, StatusCode as S};
use memeloop_workspace_control::{api::internal_router, auth::Role, workspaces::WorkspaceState};

const PARENT: &str = "member-fixture-0000000000000000000000000000";
const DOMAIN: &str = "apps.example.test";

async fn call(app: &Router, req: Request<Body>, expected: StatusCode) -> Value {
    let endpoint = format!("{} {}", req.method(), req.uri().path());
    let (status, bytes) = body(app.clone().oneshot(req).await.unwrap()).await;
    // Never include a key or ticket response in assertion diagnostics.
    assert_eq!(status, expected, "{endpoint}");
    if bytes.is_empty() || !status.is_success() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

async fn observe(db: &Database, id: Uuid, event: WorkspaceObservation) -> WorkspaceState {
    let current = db.get_workspace(id).await.unwrap();
    db.record_workspace_observation(
        id,
        current.generation,
        event,
        current.owner_id,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
    )
    .await
    .unwrap()
    .unwrap()
    .state
}

async fn authorize(
    internal: &Router,
    host: &str,
    uri: &str,
    cookie: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::get("/api/v1/internal/port-mappings/authorize")
        .header("x-forwarded-method", "GET")
        .header("x-forwarded-host", host)
        .header("x-forwarded-uri", uri);
    if let Some(value) = cookie {
        req = req.header("cookie", value);
    }
    internal
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

// Same organization and owner: only the key's template allowlist differs.
async fn check_other_template(app: &Router, db: &Database, token: &str, payload: Value) {
    let create = |credential, key| {
        request(
            M::POST,
            "/api/v1/workspaces",
            Some(credential),
            Some(key),
            Some(payload.clone()),
        )
    };
    call(app, create(token, "blocked-create"), S::FORBIDDEN).await;
    let created = call(app, create(PARENT, "control-create"), S::CREATED).await;
    let id: Uuid = serde_json::from_value(created["workspace"]["id"].clone()).unwrap();
    assert_eq!(
        observe(db, id, WorkspaceObservation::Ready).await,
        WorkspaceState::Ready
    );
    let path = format!("/api/v1/workspaces/{id}");
    let ports = format!("{path}/port-mappings");
    let publish = |credential, key| {
        request(
            M::POST,
            &ports,
            Some(credential),
            Some(key),
            Some(json!({"internal_port": 3001, "display_name": "Control"})),
        )
    };
    call(app, publish(token, "blocked-port"), S::FORBIDDEN).await;
    let mapping = call(app, publish(PARENT, "control-port"), S::CREATED).await;
    let item = format!("{ports}/{}", mapping["id"].as_str().unwrap());
    let open = format!("{item}/open");
    for (method, uri, data) in [
        (M::GET, &path, None),
        (M::GET, &ports, None),
        (M::PUT, &item, Some(json!({"internal_port": 3002}))),
        (M::POST, &open, None),
        (M::DELETE, &item, None),
    ] {
        call(
            app,
            request(method, uri, Some(token), None, data),
            S::FORBIDDEN,
        )
        .await;
    }
    call(
        app,
        request(M::POST, &open, Some(PARENT), None, None),
        S::OK,
    )
    .await;
    call(
        app,
        request(M::DELETE, &item, Some(PARENT), None, None),
        S::NO_CONTENT,
    )
    .await;
    let delete = format!("{path}/actions/delete");
    call(
        app,
        request(
            M::POST,
            &delete,
            Some(ADMIN_TOKEN),
            Some("control-cleanup"),
            None,
        ),
        S::ACCEPTED,
    )
    .await;
    assert_eq!(
        observe(db, id, WorkspaceObservation::Deleted).await,
        WorkspaceState::Deleted
    );
}

#[tokio::test]
async fn scoped_member_publishes_opens_and_revokes_a_named_port() {
    let db = Database::connect("sqlite::memory:", "member-test".parse().unwrap())
        .await
        .unwrap();
    let (mut state, admin) =
        test_state_with_domain(db.clone(), "sqlite::memory:", Some(DOMAIN.into())).await;
    let app = router(Arc::new(state.clone()));
    state.trust_internal_network();
    let internal = internal_router(Arc::new(state));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let member = db
        .create_user_with_initial_key(
            "Preview service",
            PARENT,
            false,
            ApiKeyScope::initial_key_defaults(false),
            now + 3600,
            now,
        )
        .await
        .unwrap()
        .user_id;
    let mut payload = creation_capacity::scope_payload(&db, admin, "preview", 2).await;
    let org: Uuid = serde_json::from_value(payload["organization_id"].clone()).unwrap();
    let blocked = creation_capacity::seed_template(&db, org, "Other template").await;
    db.upsert_membership(org, member, Role::Member, now)
        .await
        .unwrap();
    let outsider = db
        .authenticate(OUTSIDER_TOKEN)
        .await
        .unwrap()
        .unwrap()
        .user_id;
    let other = creation_capacity::scope_payload(&db, outsider, "unrelated", 1).await;

    let grant = json!({
        "name": "preview run", "expires_at": now + 1800,
        "scopes": ["read_workspace", "create_workspace", "connect_workspace", "change_workspace_state"],
        "allowed_template_ids": [payload["template_id"]]
    });
    let key = call(
        &app,
        request(
            M::POST,
            "/api/v1/me/api-keys",
            Some(PARENT),
            None,
            Some(grant),
        ),
        S::CREATED,
    )
    .await;
    let member_token = key["token"].as_str().unwrap();
    let token = Some(member_token);
    let me = call(
        &app,
        request(M::GET, "/api/v1/me", token, None, None),
        S::OK,
    )
    .await;
    assert_eq!(me["user_id"], member.to_string());
    assert_eq!(me["system_admin"], false);
    assert_eq!(
        me["memberships"],
        json!([{"organization_id": org, "role": "member"}])
    );
    assert_eq!(me["allowed_template_ids"], json!([payload["template_id"]]));
    let scopes = me["api_key_scopes"].as_array().unwrap();
    let expected = [
        "read_workspace",
        "create_workspace",
        "connect_workspace",
        "change_workspace_state",
    ];
    assert_eq!(scopes.len(), expected.len());
    for scope in expected {
        assert!(scopes.contains(&json!(scope)), "missing {scope}");
    }
    // A delegable subset, shorter expiry and identical allowlist isolate manage_api_keys.
    let delegate = json!({
        "name": "nested", "expires_at": now + 900, "scopes": ["read_workspace"],
        "allowed_template_ids": [payload["template_id"]]
    });
    call(
        &app,
        request(M::POST, "/api/v1/me/api-keys", token, None, Some(delegate)),
        S::FORBIDDEN,
    )
    .await;
    let catalog = format!("/api/v1/templates?organization_id={org}");
    let templates = call(&app, request(M::GET, &catalog, token, None, None), S::OK).await;
    assert_eq!(templates.as_array().unwrap().len(), 1);
    assert_eq!(templates[0]["id"], payload["template_id"]);
    check_other_template(
        &app,
        &db,
        member_token,
        json!({"organization_id": org, "owner_id": member, "name": "control", "template_id": blocked}),
    )
    .await;
    let workspaces = "/api/v1/workspaces";
    let foreign = format!(
        "{workspaces}?organization_id={}",
        other["organization_id"].as_str().unwrap()
    );
    call(
        &app,
        request(M::GET, &foreign, token, None, None),
        S::FORBIDDEN,
    )
    .await;
    payload["owner_id"] = me["user_id"].clone();
    let create = || {
        request(
            M::POST,
            workspaces,
            token,
            Some("preview-create"),
            Some(payload.clone()),
        )
    };
    let created = call(&app, create(), S::CREATED).await;
    assert_eq!(
        call(&app, create(), S::CREATED).await["workspace"]["id"],
        created["workspace"]["id"]
    );
    let id: Uuid = serde_json::from_value(created["workspace"]["id"].clone()).unwrap();
    assert_eq!(
        observe(&db, id, WorkspaceObservation::Ready).await,
        WorkspaceState::Ready
    );
    let path = format!("{workspaces}/{id}");
    let ready = call(&app, request(M::GET, &path, token, None, None), S::OK).await;
    assert_eq!(ready["workspace"]["state"], "ready");

    let ports = format!("{path}/port-mappings");
    let publish = || {
        request(
            M::POST,
            &ports,
            token,
            Some("preview-publish"),
            Some(json!({
                "internal_port": 3000, "display_name": "Preview", "subdomain": "preview-347"
            })),
        )
    };
    let mapping = call(&app, publish(), S::CREATED).await;
    assert_eq!(call(&app, publish(), S::CREATED).await, mapping);
    assert_eq!(mapping["display_name"], "Preview");
    assert_eq!(mapping["internal_port"], 3000);
    assert_eq!(mapping["status"], "provisioning");
    let listed = call(&app, request(M::GET, &ports, token, None, None), S::OK).await;
    assert_eq!(listed[0]["id"], mapping["id"]);
    assert_eq!(
        mapping["https_url"],
        format!("https://p-preview-347.{DOMAIN}")
    );
    let item = format!("{ports}/{}", mapping["id"].as_str().unwrap());
    let open = format!("{item}/open");
    for (method, uri) in [
        (M::GET, &path),
        (M::GET, &ports),
        (M::POST, &open),
        (M::DELETE, &item),
    ] {
        call(
            &app,
            request(method, uri, Some(OUTSIDER_TOKEN), None, None),
            S::FORBIDDEN,
        )
        .await;
    }
    let issue = || request(M::POST, &open, token, None, None);
    let link = call(&app, issue(), S::OK).await;
    assert!(link["expires_at"].as_i64().unwrap() > now);
    let origin = mapping["https_url"].as_str().unwrap();
    let host = origin.strip_prefix("https://").unwrap();
    let uri = link["bootstrap_url"]
        .as_str()
        .unwrap()
        .strip_prefix(origin)
        .unwrap();
    assert!(uri.starts_with("/_mwc/bootstrap?ticket="));
    assert_eq!(
        authorize(&internal, host, "/", None).await.status(),
        S::UNAUTHORIZED
    );
    let exchange = authorize(&internal, host, uri, None).await;
    assert_eq!(exchange.status(), S::SEE_OTHER);
    assert_eq!(exchange.headers()["location"], "/");
    let cookie = exchange.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next();
    assert_eq!(
        authorize(&internal, host, uri, None).await.status(),
        S::UNAUTHORIZED
    );
    assert_eq!(
        authorize(&internal, host, "/", cookie).await.status(),
        S::OK
    );

    let unused = call(&app, issue(), S::OK).await;
    let pending = unused["bootstrap_url"]
        .as_str()
        .unwrap()
        .strip_prefix(origin)
        .unwrap();
    call(
        &app,
        request(M::DELETE, &item, token, None, None),
        S::NO_CONTENT,
    )
    .await;
    assert_eq!(
        authorize(&internal, host, "/", cookie).await.status(),
        S::UNAUTHORIZED
    );
    assert_eq!(
        authorize(&internal, host, pending, None).await.status(),
        S::UNAUTHORIZED
    );
    call(&app, issue(), S::NOT_FOUND).await;
    let stop = format!("{path}/actions/stop");
    call(
        &app,
        request(M::POST, &stop, token, Some("preview-stop"), None),
        S::ACCEPTED,
    )
    .await;
    assert_eq!(
        observe(&db, id, WorkspaceObservation::Stopped).await,
        WorkspaceState::Stopped
    );
    let delete = format!("{path}/actions/delete");
    call(
        &app,
        request(M::POST, &delete, token, Some("member-delete"), None),
        S::FORBIDDEN,
    )
    .await;
    // Fixture grants isolate the two independent checks without changing member defaults.
    for (user, scope, name, status) in [
        (
            member,
            ApiKeyScope::DeleteWorkspace,
            "role-denied",
            S::FORBIDDEN,
        ),
        (
            admin,
            ApiKeyScope::ChangeWorkspaceState,
            "scope-denied",
            S::FORBIDDEN,
        ),
        (admin, ApiKeyScope::DeleteWorkspace, "cleanup", S::ACCEPTED),
    ] {
        let fixture = db
            .create_api_key(user, name, vec![scope], Some(now + 900), None, now)
            .await
            .unwrap();
        call(
            &app,
            request(M::POST, &delete, Some(&fixture.token), Some(name), None),
            status,
        )
        .await;
    }
    assert_eq!(
        observe(&db, id, WorkspaceObservation::Deleted).await,
        WorkspaceState::Deleted
    );
    let revoke = format!("/api/v1/me/api-keys/{}", key["id"].as_str().unwrap());
    call(
        &app,
        request(M::DELETE, &revoke, Some(PARENT), None, None),
        S::NO_CONTENT,
    )
    .await;
    call(
        &app,
        request(M::GET, "/api/v1/me", token, None, None),
        S::UNAUTHORIZED,
    )
    .await;
}
