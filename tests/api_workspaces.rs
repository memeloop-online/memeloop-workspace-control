use std::{
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, router},
    auth::ApiKeyScope,
    config::AppConfig,
    crypto::EnvelopeCipher,
    injections::InjectionScope,
    quota::{QuotaResources, Resources},
    storage::{
        CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, Database, InjectionScopeRef,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::{AccessMode, WorkspaceObservation},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "api-admin-000000000000000000000000000000";
const OUTSIDER_TOKEN: &str = "api-outsider-0000000000000000000000000000";

fn test_cipher() -> EnvelopeCipher {
    EnvelopeCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
}

async fn test_app() -> (Router, Database, Uuid) {
    let installation_id = "api-test".parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id)
        .await
        .unwrap();
    let (state, admin_id) = test_state(database.clone(), "sqlite::memory:").await;
    (router(Arc::new(state)), database, admin_id)
}

async fn test_state(database: Database, database_url: &str) -> (AppState, Uuid) {
    test_state_with_domain(database, database_url, None).await
}

async fn test_state_with_domain(
    database: Database,
    database_url: &str,
    port_mapping_public_domain: Option<String>,
) -> (AppState, Uuid) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("registry.example/workspace:1", true, 99)
        .await
        .unwrap();
    let admin = database
        .create_user_with_initial_key(
            "API Admin",
            ADMIN_TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            now + 3_600,
            now,
        )
        .await
        .unwrap();
    database
        .create_user_with_initial_key(
            "Outsider",
            OUTSIDER_TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            now + 3_600,
            now,
        )
        .await
        .unwrap();
    let config = AppConfig {
        installation_id: database.installation_id().clone(),
        listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
        database_url: database_url.to_owned(),
        replica_count: 1,
        instance_id: "test".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain,
        prometheus_url: None,
        plugin_dir: None,
    };
    (
        AppState::with_cipher(config, database.clone(), test_cipher()),
        admin.user_id,
    )
}

#[path = "api_workspaces/creation_capacity.rs"]
mod creation_capacity;

#[path = "api_workspaces/member_onboarding.rs"]
mod member_onboarding;

#[path = "api_workspaces/storage_capacity_hints.rs"]
mod storage_capacity_hints;

#[path = "api_workspaces/port_mapping_isolation.rs"]
mod port_mapping_isolation;

fn request(
    method: Method,
    uri: &str,
    token: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    if let Some(key) = idempotency_key {
        builder = builder.header("Idempotency-Key", key);
    }
    if body.is_some() {
        builder = builder.header("Content-Type", "application/json");
    }
    builder
        .body(Body::from(
            body.map_or_else(String::new, |value| value.to_string()),
        ))
        .unwrap()
}

async fn body(response: axum::response::Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

#[tokio::test]
async fn disabled_installation_rejects_cluster_access_even_for_a_system_admin() {
    let database = Database::connect("sqlite::memory:", "api-test".parse().unwrap())
        .await
        .unwrap();
    let (mut state, admin_id) = test_state(database.clone(), "sqlite::memory:").await;
    let organization_id = database
        .create_organization(
            CreateOrganization {
                name: "Stage".to_owned(),
                owner_user_id: admin_id,
            },
            2,
        )
        .await
        .unwrap()
        .id;
    database
        .set_organization_quota(
            organization_id,
            QuotaResources {
                cpu_millis: 2_000,
                memory_mib: 4_096,
                gpu_count: 0,
                disk_gib: 50,
                temporary_storage_gib: 100,
            },
            2,
        )
        .await
        .unwrap();
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 1_024,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.cluster_access = true;
    let yaml = WorkspaceTemplateDocument::new("Privileged", spec)
        .to_yaml()
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: yaml.clone(),
            },
            true,
            3,
        )
        .await
        .unwrap();
    let command = json!({
        "organization_id": organization_id, "owner_id": admin_id, "name": "restored", "template_id": template.id,
    });
    let restored = database
        .create_workspace(
            serde_json::from_value::<CreateWorkspace>(command.clone()).unwrap(),
            true,
            admin_id,
            3,
        )
        .await
        .unwrap();
    state.set_workspace_cluster_access(false);
    let app = router(Arc::new(state));
    for (method, path, payload) in [
        (
            Method::POST,
            "/api/v1/templates".to_owned(),
            Some(json!({"yaml": yaml})),
        ),
        (
            Method::PUT,
            format!("/api/v1/templates/{}", template.id),
            Some(json!({"expected_yaml": template.yaml, "yaml": yaml})),
        ),
        (Method::POST, "/api/v1/workspaces".to_owned(), Some(command)),
        (
            Method::POST,
            format!("/api/v1/workspaces/{}/actions/start", restored.id),
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/workspaces/{}/storage-shrink/retry", restored.id),
            Some(json!({"operation_id": Uuid::nil()})),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                method,
                &path,
                Some(ADMIN_TOKEN),
                Some("restricted-stage"),
                payload,
            ))
            .await
            .unwrap();
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        let payload: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            payload["error"]["message"],
            "workspace cluster access is disabled for this installation",
            "{path}"
        );
    }
    let reloaded = database.get_workspace(restored.id).await.unwrap();
    assert_eq!(reloaded.state, restored.state);
    assert_eq!(reloaded.generation, restored.generation);
}

#[tokio::test]
async fn authenticated_workspace_api_enforces_rbac_and_exact_idempotent_replay() {
    let (app, database, admin_id) = test_app().await;
    let unauthenticated = app
        .clone()
        .oneshot(request(Method::GET, "/api/v1/me", None, None, None))
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    let organization_request = json!({
        "name": "API Organization",
        "owner_user_id": Uuid::nil()
    });
    let first_org = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/organizations",
            Some(ADMIN_TOKEN),
            Some("org-request-1"),
            Some(organization_request.clone()),
        ))
        .await
        .unwrap();
    let (first_org_status, first_org_body) = body(first_org).await;
    assert_eq!(first_org_status, StatusCode::CREATED);
    let organization: Value = serde_json::from_slice(&first_org_body).unwrap();
    let organization_id = Uuid::parse_str(organization["id"].as_str().unwrap()).unwrap();

    let replay_org = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/organizations",
            Some(ADMIN_TOKEN),
            Some("org-request-1"),
            Some(organization_request),
        ))
        .await
        .unwrap();
    let (replay_org_status, replay_org_body) = body(replay_org).await;
    assert_eq!(replay_org_status, first_org_status);
    assert_eq!(replay_org_body, first_org_body);

    database
        .set_organization_quota(
            organization_id,
            QuotaResources {
                cpu_millis: 2_000,
                memory_mib: 4_096,
                gpu_count: 0,
                disk_gib: 94,
                temporary_storage_gib: 0,
            },
            2,
        )
        .await
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: WorkspaceTemplateDocument::new(
                    "API template",
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        AccessMode::Internal,
                        Resources {
                            cpu_millis: 1_000,
                            memory_mib: 2_048,
                            gpu_count: 0,
                            disk_gib: 20,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            true,
            2,
        )
        .await
        .unwrap();

    let workspace_request = json!({
        "organization_id": organization_id,
        "owner_id": admin_id,
        "name": "primary",
        "template_id": template.id,
        "resources": {
            "cpu_millis": 1500,
            "memory_mib": 3072,
            "gpu_count": 0,
            "disk_gib": 30
        },
        "temporary_storage_gib": 64,
        "use_longhorn": true,
        "inline_workspace_injections": [{
            "key": "multiline-config",
            "kind": "config_file",
            "target": "/home/workspace/.config/example.yml",
            "value": {"encoding": "utf8", "value": "first:\n\n  nested: true\n"},
            "sensitive": false,
            "locked": false,
            "version": 0,
            "file_mode": 384,
            "owner": "workspace",
            "group": "workspace",
            "template_selector": null,
            "labels": {}
        }]
    });
    let mut unknown_ref_request = workspace_request.clone();
    unknown_ref_request["name"] = json!("unknown-ref");
    unknown_ref_request["organization_injection_refs"] = json!(["missing-key"]);
    let unknown_ref = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("unknown-ref-request"),
            Some(unknown_ref_request),
        ))
        .await
        .unwrap();
    assert_eq!(unknown_ref.status(), StatusCode::BAD_REQUEST);

    let mut invalid_workspace_request = workspace_request.clone();
    invalid_workspace_request["inline_workspace_injections"][0]["value"] =
        json!({"encoding": "base64", "value": "not base64!"});
    let invalid = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("workspace-request-1"),
            Some(invalid_workspace_request),
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    for capacity in [8_589_934_592_u64, u64::MAX] {
        let mut invalid_scratch = workspace_request.clone();
        invalid_scratch["temporary_storage_gib"] = json!(capacity);
        let rejected = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/workspaces",
                Some(ADMIN_TOKEN),
                Some(&format!("invalid-scratch-{capacity}")),
                Some(invalid_scratch),
            ))
            .await
            .unwrap();
        let (status, bytes) = body(rejected).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            "invalid_workspace"
        );
    }

    let first_workspace = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("workspace-request-1"),
            Some(workspace_request.clone()),
        ))
        .await
        .unwrap();
    let (first_workspace_status, first_workspace_body) = body(first_workspace).await;
    assert_eq!(
        first_workspace_status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&first_workspace_body)
    );
    let workspace_response: Value = serde_json::from_slice(&first_workspace_body).unwrap();
    assert_eq!(
        workspace_response["workspace"]["resources"]["cpu_millis"],
        1500
    );
    assert_eq!(workspace_response["workspace"]["resources"]["disk_gib"], 94);
    assert_eq!(
        workspace_response["workspace"]["storage_policy"]["use_longhorn"],
        true
    );
    assert_eq!(
        workspace_response["workspace"]["storage_policy"]["temporary_storage_gib"],
        0
    );
    assert_eq!(
        database
            .get_workspace_template(template.id)
            .await
            .unwrap()
            .yaml,
        template.yaml
    );
    let workspace_id =
        Uuid::parse_str(workspace_response["workspace"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        workspace_response["namespace"],
        "memeloop-workspace-control"
    );
    let summaries = database
        .list_injection_summaries(InjectionScopeRef {
            scope: InjectionScope::Workspace,
            scope_id: workspace_id,
        })
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].key, "multiline-config");

    let wait_semantics_conflict = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces?wait_until=ready&timeout=1",
            Some(ADMIN_TOKEN),
            Some("workspace-request-1"),
            Some(workspace_request.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(wait_semantics_conflict.status(), StatusCode::CONFLICT);

    let replay_workspace = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("workspace-request-1"),
            Some(workspace_request),
        ))
        .await
        .unwrap();
    let (replay_status, replay_body) = body(replay_workspace).await;
    assert_eq!(replay_status, first_workspace_status);
    assert_eq!(replay_body, first_workspace_body);

    let conflict = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("workspace-request-1"),
            Some(json!({
                "organization_id": organization_id,
                "owner_id": admin_id,
                "name": "different",
                "template_id": template.id
            })),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    let outsider = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}"),
            Some(OUTSIDER_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(outsider.status(), StatusCode::FORBIDDEN);

    let page = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}&limit=1&search=prim"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let (_, page_body) = body(page).await;
    let page: Value = serde_json::from_slice(&page_body).unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        page["items"][0]["workspace"]["id"],
        workspace_id.to_string()
    );
    assert!(page["next_cursor"].is_null());

    database
        .record_workspace_observation(
            workspace_id,
            database
                .get_workspace(workspace_id)
                .await
                .unwrap()
                .generation,
            WorkspaceObservation::Ready,
            admin_id,
            3,
        )
        .await
        .unwrap()
        .unwrap();
    let ready = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces/{workspace_id}"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (ready_status, ready_body) = body(ready).await;
    assert_eq!(ready_status, StatusCode::OK);
    let ready: Value = serde_json::from_slice(&ready_body).unwrap();
    let alias = format!(
        "mwc-primary-{}",
        ready["workspace"]["short_id"].as_str().unwrap()
    );
    assert_eq!(ready["ssh_connection"]["display_name"], "primary");
    assert_eq!(ready["ssh_connection"]["alias"], alias);
    assert_eq!(ready["ssh_connection"]["port"], 2_222);
    assert_eq!(ready["ssh_connection"]["user"], "workspace");
    assert_eq!(ready["ssh_connection"]["app"]["hostname"], alias);
    assert!(
        ready["ssh_connection"]["config"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Host {alias}\n"))
    );
    assert_eq!(
        ready["ssh_connection"]["app"]["port_strategy"],
        "ssh_config"
    );
    assert!(ready["ssh_connection"]["app"]["ssh_port"].is_null());
    assert_eq!(ready["ssh_command"], ready["ssh_connection"]["command"]);
    assert_eq!(ready["ssh_config"], ready["ssh_connection"]["config"]);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let read_only_key = database
        .create_api_key(
            admin_id,
            "read-only test",
            vec![ApiKeyScope::ReadWorkspace],
            Some(now + 3_600),
            None,
            now,
        )
        .await
        .unwrap();
    let read_only = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces/{workspace_id}"),
            Some(&read_only_key.token),
            None,
            None,
        ))
        .await
        .unwrap();
    let (read_only_status, read_only_body) = body(read_only).await;
    assert_eq!(read_only_status, StatusCode::OK);
    let read_only: Value = serde_json::from_slice(&read_only_body).unwrap();
    for field in [
        "ssh_connection",
        "ssh_host",
        "ssh_port",
        "ssh_command",
        "ssh_config",
        "web_shell_url",
        "workspace_host_key",
        "jump_host_key",
    ] {
        assert!(read_only[field].is_null(), "{field} was exposed");
    }
    let stop = app
        .oneshot(request(
            Method::POST,
            &format!("/api/v1/workspaces/{workspace_id}/actions/stop"),
            Some(ADMIN_TOKEN),
            Some("stop-request-1"),
            None,
        ))
        .await
        .unwrap();
    let (stop_status, stop_body) = body(stop).await;
    assert_eq!(stop_status, StatusCode::ACCEPTED);
    let stopped: Value = serde_json::from_slice(&stop_body).unwrap();
    assert_eq!(stopped["workspace"]["state"], "stopping");
}

#[tokio::test]
async fn workspace_actions_wake_one_worker_only_for_new_jobs() {
    use futures::FutureExt;
    use tokio::sync::Notify;

    let db = Database::connect("sqlite::memory:", "api-test".parse().unwrap())
        .await
        .unwrap();
    let (mut state, admin) = test_state(db.clone(), "sqlite::memory:").await;
    let payload = creation_capacity::scope_payload(&db, admin, "wake-worker", 1).await;
    let workspace = db
        .create_workspace(serde_json::from_value(payload).unwrap(), true, admin, 3)
        .await
        .unwrap();
    let wakeup = Arc::new(Notify::new());
    state.set_job_wakeup(wakeup.clone());
    let app = router(Arc::new(state));
    let post = |action: &str, key: &str| {
        app.clone().oneshot(request(
            Method::POST,
            &format!("/api/v1/workspaces/{}/actions/{action}", workspace.id),
            Some(ADMIN_TOKEN),
            Some(key),
            None,
        ))
    };

    let notified = wakeup.notified();
    let rejected = post("start", "invalid-start").await.unwrap();
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    assert!(notified.now_or_never().is_none());

    for action in ["stop", "start", "restart", "delete"] {
        // The second POST replays the same idempotency key without enqueueing a job.
        for expected_wakes in [1, 0] {
            let first = wakeup.notified();
            let second = wakeup.notified();
            tokio::pin!(first, second);
            first.as_mut().enable();
            second.as_mut().enable();
            let response = post(action, action).await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{action}");
            assert_eq!(
                usize::from(first.now_or_never().is_some())
                    + usize::from(second.now_or_never().is_some()),
                expected_wakes,
                "{action}"
            );
        }
        if action == "stop" {
            let stopping = db.get_workspace(workspace.id).await.unwrap();
            db.record_workspace_observation(
                stopping.id,
                stopping.generation,
                WorkspaceObservation::Stopped,
                admin,
                stopping.updated_at,
            )
            .await
            .unwrap()
            .unwrap();
        }
    }
}

#[tokio::test]
async fn template_put_preserves_implicit_scratch_and_checks_the_original_yaml() {
    let (app, db, admin) = test_app().await;
    let payload = creation_capacity::scope_payload(&db, admin, "implicit", 1).await;
    let id: Uuid = serde_json::from_value(payload["template_id"].clone()).unwrap();
    let template = db.get_workspace_template(id).await.unwrap();
    // Reproduce the original YAML of a pre-single-volume row in the in-memory fixture.
    let original = template.yaml.replace("    temporary_storage_gib: 10\n", "");
    assert!(!original.contains("temporary_storage_gib"));
    let Database::Sqlite { pool, .. } = &db else {
        unreachable!()
    };
    sqlx::query("UPDATE workspace_templates SET template_yaml = ? WHERE id = ?")
        .bind(&original)
        .bind(id.to_string())
        .execute(pool)
        .await
        .unwrap();
    let put = |key: &str, expected: &str, yaml: &str| {
        app.clone().oneshot(request(
            Method::PUT,
            &format!("/api/v1/templates/{id}"),
            Some(ADMIN_TOKEN),
            Some(key),
            Some(json!({"expected_yaml": expected, "yaml": yaml})),
        ))
    };
    let renamed = original.replace("Acceptance template", "Renamed");
    let (status, bytes) = body(put("rename", &original, &renamed).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["yaml"], renamed);
    assert_eq!(saved["storage_policy"]["temporary_storage_gib"], 10);
    let (status, bytes) = body(put("stale", &original, &original).await.unwrap()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let conflict: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(conflict["error"]["code"], "template_update_conflict");

    let resized = renamed.replace("disk_gib: 1\n", "disk_gib: 20\n");
    let result = put("resize", &renamed, &resized).await.unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    let updated = db.get_workspace_template(id).await.unwrap();
    assert_eq!(updated.template.resources.disk_gib, 20);
    assert_eq!(updated.template.storage_policy.temporary_storage_gib, 0);
}

#[tokio::test]
async fn template_disk_is_the_total_unless_scratch_is_explicit() {
    let (app, db, owner) = test_app().await;
    let org = db
        .create_organization(
            CreateOrganization {
                name: "storage defaults".into(),
                owner_user_id: owner,
            },
            2,
        )
        .await
        .unwrap();
    for (name, policy, total) in [
        ("single", "", 20),
        ("split", "  storage_policy: {temporary_storage_gib: 10}", 30),
    ] {
        let yaml = format!(
            "apiVersion: workspace.memeloop.dev/v1
kind: WorkspaceTemplate
metadata: {{name: {name}}}
spec:
  image: registry.example/workspace:1
  access_mode: internal
  resources: {{cpu_millis: 500, memory_mib: 512, gpu_count: 0, disk_gib: 20}}
  pod_requests: {{cpu_millis: 500, memory_mib: 512}}
  workspace_user: workspace
  workspace_home: /workspace
{policy}"
        );
        let post = |path: &str, data| {
            app.clone().oneshot(request(
                Method::POST,
                path,
                Some(ADMIN_TOKEN),
                Some(name),
                Some(data),
            ))
        };
        let template = post(
            "/api/v1/templates",
            json!({"organization_id": org.id, "yaml": yaml}),
        )
        .await
        .unwrap();
        let (status, bytes) = body(template).await;
        assert_eq!(status, StatusCode::CREATED);
        let template: Value = serde_json::from_slice(&bytes).unwrap();
        let workspace = post(
            "/api/v1/workspaces",
            json!({"organization_id": org.id, "owner_id": owner, "name": name, "template_id": template["id"]}),
        )
        .await
        .unwrap();
        let (status, bytes) = body(workspace).await;
        assert_eq!(status, StatusCode::CREATED);
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["workspace"]["resources"]["disk_gib"], total);
        assert_eq!(
            result["workspace"]["storage_policy"]["temporary_storage_gib"],
            0
        );
    }
    let usage = db.workspace_usage_summary(org.id, None).await.unwrap();
    assert_eq!(usage.requested.disk_gib, 50);
    assert_eq!(usage.requested.temporary_storage_gib, 0);
}

#[tokio::test]
async fn template_restricted_key_filters_catalog_and_enforces_http_boundaries() {
    let (app, database, admin_id) = test_app().await;
    let organization = database
        .create_organization(
            memeloop_workspace_control::storage::CreateOrganization {
                name: "restricted templates".to_owned(),
                owner_user_id: admin_id,
            },
            2,
        )
        .await
        .unwrap();
    database
        .set_organization_quota(
            organization.id,
            QuotaResources {
                cpu_millis: 5_000,
                memory_mib: 10_240,
                gpu_count: 0,
                disk_gib: 150,
                temporary_storage_gib: 0,
            },
            2,
        )
        .await
        .unwrap();
    let template = |name: &str| CreateWorkspaceTemplate {
        organization_id: Some(organization.id),
        yaml: WorkspaceTemplateDocument::new(
            name,
            WorkspaceTemplateSpec::standard(
                "registry.example/workspace:1",
                AccessMode::Internal,
                Resources {
                    cpu_millis: 1_000,
                    memory_mib: 2_048,
                    gpu_count: 0,
                    disk_gib: 20,
                },
            ),
        )
        .to_yaml()
        .unwrap(),
    };
    let template_a = database
        .create_workspace_template(template("allowed"), true, 3)
        .await
        .unwrap();
    let template_b = database
        .create_workspace_template(template("blocked"), true, 3)
        .await
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let restricted = database
        .create_api_key(
            admin_id,
            "template A automation",
            vec![
                ApiKeyScope::ManageApiKeys,
                ApiKeyScope::ReadWorkspace,
                ApiKeyScope::CreateWorkspace,
                ApiKeyScope::ChangeWorkspaceState,
                ApiKeyScope::ManageSystem,
            ],
            Some(now + 3600),
            Some(vec![template_a.id]),
            now,
        )
        .await
        .unwrap();
    let catalog_path = format!("/api/v1/templates?organization_id={}", organization.id);
    for (token, expected) in [
        (restricted.token.as_str(), vec![template_a.id]),
        (ADMIN_TOKEN, vec![template_a.id, template_b.id]),
    ] {
        let response = app
            .clone()
            .oneshot(request(Method::GET, &catalog_path, Some(token), None, None))
            .await
            .unwrap();
        let (status, bytes) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        let templates: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
        let ids: Vec<Uuid> = templates
            .iter()
            .map(|template| serde_json::from_value(template["id"].clone()).unwrap())
            .collect();
        assert_eq!(ids, expected);
    }
    let workspace = |name: &str, template_id: Uuid| {
        json!({
            "organization_id": organization.id, "owner_id": admin_id, "name": name, "template_id": template_id,
        })
    };
    let allowed = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(&restricted.token),
            Some("restricted-a"),
            Some({
                let mut payload = workspace("allowed", template_a.id);
                payload["temporary_storage_gib"] = Value::Null;
                payload
            }),
        ))
        .await
        .unwrap();
    let (status, bytes) = body(allowed).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let allowed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(allowed["workspace"]["resources"]["disk_gib"], 30);
    assert_eq!(
        allowed["workspace"]["storage_policy"]["temporary_storage_gib"],
        0
    );
    let usage = database
        .workspace_usage_summary(organization.id, Some(&[template_a.id]))
        .await
        .unwrap();
    assert_eq!(usage.requested.disk_gib, 30);
    assert_eq!(usage.requested.temporary_storage_gib, 0);
    let workspace_id = Uuid::parse_str(allowed["workspace"]["id"].as_str().unwrap()).unwrap();
    let blocked = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(&restricted.token),
            Some("restricted-b"),
            Some(workspace("blocked", template_b.id)),
        ))
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let workspace_b = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(ADMIN_TOKEN),
            Some("admin-b"),
            Some(workspace("admin-b", template_b.id)),
        ))
        .await
        .unwrap();
    let (status, workspace_b_body) = body(workspace_b).await;
    assert_eq!(status, StatusCode::CREATED);
    let workspace_b: Value = serde_json::from_slice(&workspace_b_body).unwrap();
    assert_eq!(workspace_b["workspace"]["resources"]["disk_gib"], 30);
    assert_eq!(
        workspace_b["workspace"]["storage_policy"]["temporary_storage_gib"],
        0
    );
    let workspace_b_id = Uuid::parse_str(workspace_b["workspace"]["id"].as_str().unwrap()).unwrap();
    let overridden = app.clone().oneshot(request(Method::POST, "/api/v1/workspaces", Some(&restricted.token), Some("restricted-resources"), Some(json!({
        "organization_id": organization.id, "owner_id": admin_id, "name": "override", "template_id": template_a.id,
        "resources": { "cpu_millis": 1500, "memory_mib": 2048, "gpu_count": 0, "disk_gib": 20 }
    })))).await.unwrap();
    assert_eq!(overridden.status(), StatusCode::FORBIDDEN);
    let overridden_scratch = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/workspaces",
            Some(&restricted.token),
            Some("restricted-scratch"),
            Some(json!({
                "organization_id": organization.id, "owner_id": admin_id,
                "name": "scratch-override", "template_id": template_a.id,
                "temporary_storage_gib": 20
            })),
        ))
        .await
        .unwrap();
    assert_eq!(overridden_scratch.status(), StatusCode::FORBIDDEN);
    let mut combined = template_a.template.resources;
    combined.disk_gib += template_a.template.storage_policy.temporary_storage_gib;
    for (label, disk, old_scratch, expected) in [
        (
            "over",
            combined.disk_gib + 1,
            Some(0),
            StatusCode::FORBIDDEN,
        ),
        ("combined", combined.disk_gib, Some(0), StatusCode::CREATED),
        ("total", combined.disk_gib, None, StatusCode::CREATED),
        ("split", 20, Some(10), StatusCode::CREATED),
    ] {
        let mut payload = workspace(label, template_a.id);
        payload["resources"] = json!(combined);
        payload["resources"]["disk_gib"] = json!(disk);
        if let Some(gib) = old_scratch {
            payload["temporary_storage_gib"] = json!(gib);
        }
        let result = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/workspaces",
                Some(&restricted.token),
                Some(&format!("restricted-combined-{label}")),
                Some(payload),
            ))
            .await
            .unwrap();
        assert_eq!(result.status(), expected);
    }
    let action = app
        .clone()
        .oneshot(request(
            Method::POST,
            &format!("/api/v1/workspaces/{workspace_id}/actions/restart"),
            Some(&restricted.token),
            Some("restricted-action"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(action.status(), StatusCode::ACCEPTED);
    let image = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &format!("/api/v1/workspaces/{workspace_id}/image"),
            Some(&restricted.token),
            Some("restricted-image"),
            Some(json!({"image":"registry.example/workspace:1","expected_generation":0})),
        ))
        .await
        .unwrap();
    assert_eq!(image.status(), StatusCode::FORBIDDEN);
    let mint = app.clone().oneshot(request(Method::POST, "/api/v1/me/api-keys", Some(&restricted.token), None, Some(json!({
        "name": "unrestricted child", "scopes": ["create_workspace"], "expires_at": now + 1800, "allowed_template_ids": null
    })))).await.unwrap();
    assert_eq!(mint.status(), StatusCode::FORBIDDEN);
    let injection = json!({
        "key": "restricted-test", "kind": "environment_variable", "target": "RESTRICTED_TEST",
        "value": {"encoding": "utf8", "value": "value"}, "sensitive": false, "locked": false,
        "version": 0, "file_mode": null, "owner": null, "group": null, "template_selector": null, "labels": {}
    });
    for path in [
        format!(
            "/api/v1/injections/organization/{}/restricted-test",
            organization.id
        ),
        format!("/api/v1/injections/user/{admin_id}/restricted-test"),
        format!("/api/v1/injections/workspace/{workspace_b_id}/restricted-test"),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::PUT,
                &path,
                Some(&restricted.token),
                Some("restricted-injection-denied"),
                Some(injection.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let allowed_injection = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &format!("/api/v1/injections/workspace/{workspace_id}/restricted-test"),
            Some(&restricted.token),
            Some("restricted-injection-allowed"),
            Some(injection),
        ))
        .await
        .unwrap();
    assert_eq!(allowed_injection.status(), StatusCode::OK);
}
