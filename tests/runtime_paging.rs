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
use futures::StreamExt;
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, router},
    auth::Role,
    config::{AppConfig, InstallationId},
    crypto::EnvelopeCipher,
    quota::{QuotaResources, Resources},
    storage::{
        CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, Database, WorkspaceSearch,
        WorkspaceSort,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspace_runtime::WORKSPACE_NAMESPACE,
    workspaces::{AccessMode, WorkspaceAction, WorkspaceObservation},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "api-admin-000000000000000000000000000000";
const MEMBER_TOKEN: &str = "api-member-000000000000000000000000000000";

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn test_app() -> (Router, Database, Uuid) {
    let (state, database, user) = test_state(None).await;
    (router(Arc::new(state)), database, user)
}

async fn test_state(prometheus_url: Option<url::Url>) -> (AppState, Database, Uuid) {
    let key_now = unix_timestamp();
    let installation_id = "api-test".parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id)
        .await
        .unwrap();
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
            key_now + 24 * 60 * 60,
            key_now,
        )
        .await
        .unwrap();
    let config = AppConfig {
        installation_id: "api-test".parse().unwrap(),
        listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 1,
        instance_id: "test".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url,
        plugin_dir: None,
    };
    (
        AppState::with_cipher(
            config,
            database.clone(),
            EnvelopeCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap(),
        ),
        database,
        admin.user_id,
    )
}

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

async fn seeded_organization(
    database: &Database,
    owner_id: Uuid,
    name: &str,
    now: i64,
) -> (Uuid, Uuid) {
    let organization = database
        .create_organization(
            CreateOrganization {
                name: name.to_owned(),
                owner_user_id: owner_id,
            },
            now,
        )
        .await
        .unwrap();
    database
        .set_organization_quota(
            organization.id,
            QuotaResources {
                cpu_millis: 100_000,
                memory_mib: 100_000,
                gpu_count: 100,
                disk_gib: 100_000,
                temporary_storage_gib: 100_000,
            },
            now,
        )
        .await
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml: WorkspaceTemplateDocument::new(
                    format!("{name} template"),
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
            now,
        )
        .await
        .unwrap();
    (organization.id, template.id)
}

async fn seeded_workspace(
    database: &Database,
    organization_id: Uuid,
    owner_id: Uuid,
    template_id: Uuid,
    name: &str,
    now: i64,
) -> Uuid {
    database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id,
                name: name.to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            owner_id,
            now,
        )
        .await
        .unwrap()
        .id
}

async fn bind_workspace_storage(
    database: &Database,
    workspace_id: Uuid,
    home: Option<(&str, &str, u64)>,
    scratch: Option<(&str, &str, u64)>,
) {
    let (home_namespace, home_name, home_uid, home_capacity) = match home {
        Some((claim_name, claim_uid, capacity_gib)) => (
            Some(WORKSPACE_NAMESPACE),
            Some(claim_name),
            Some(claim_uid),
            Some(i64::try_from(capacity_gib).unwrap()),
        ),
        None => (None, None, None, None),
    };
    let scratch_json = scratch.map(|(claim_name, claim_uid, capacity_gib)| {
        json!({
            "namespace": WORKSPACE_NAMESPACE,
            "claim_name": claim_name,
            "claim_uid": claim_uid,
            "capacity_gib": capacity_gib,
        })
        .to_string()
    });
    match database {
        Database::Sqlite { pool, .. } => {
            sqlx::query("UPDATE workspaces SET home_pvc_namespace = ?1, home_pvc_name = ?2, home_pvc_uid = ?3, home_pvc_capacity_gib = ?4, scratch_volume_binding_json = ?5 WHERE id = ?6")
                .bind(home_namespace)
                .bind(home_name)
                .bind(home_uid)
                .bind(home_capacity)
                .bind(scratch_json.as_deref())
                .bind(workspace_id.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
        Database::Postgres { pool, .. } => {
            sqlx::query("UPDATE workspaces SET home_pvc_namespace = $1, home_pvc_name = $2, home_pvc_uid = $3, home_pvc_capacity_gib = $4, scratch_volume_binding_json = $5 WHERE id = $6")
                .bind(home_namespace)
                .bind(home_name)
                .bind(home_uid)
                .bind(home_capacity)
                .bind(scratch_json.as_deref())
                .bind(workspace_id.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn workspace_runtime_query_ids_are_rejected_before_kubernetes() {
    let (app, _, _) = test_app().await;
    let organization_id = Uuid::nil();

    for (label, uri) in [
        (
            "missing workspace_ids",
            format!("/api/v1/workspace-runtimes?organization_id={organization_id}"),
        ),
        (
            "empty workspace_ids",
            format!("/api/v1/workspace-runtimes?organization_id={organization_id}&workspace_ids="),
        ),
        (
            "invalid workspace_ids",
            format!(
                "/api/v1/workspace-runtimes?organization_id={organization_id}&workspace_ids=not-a-uuid"
            ),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(Method::GET, &uri, Some(ADMIN_TOKEN), None, None))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{label} should be rejected without contacting Kubernetes"
        );
    }

    let too_many = (1..=101)
        .map(|value| Uuid::from_u128(value).to_string())
        .collect::<Vec<_>>()
        .join(",");
    let response = app
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspace-runtimes?organization_id={organization_id}&workspace_ids={too_many}"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn runtime_routes_do_not_wait_for_stalled_disk_telemetry() {
    use memeloop_workspace_control::{
        runtime_incidents::RuntimeEventDetails,
        storage::{NewWorkspaceRuntimeIncident, RuntimeEventCategory},
        workspace_runtime::WORKSPACE_NAMESPACE,
    };
    use tokio::{
        net::TcpListener,
        sync::{Notify, watch},
        time::{Duration, timeout},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/prometheus", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let (started, unblock) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let prometheus = Router::new().route("/prometheus/api/v1/query", axum::routing::get({
        let started = started.clone();
        let unblock = unblock.clone();
        move |axum::extract::Query(params): axum::extract::Query<std::collections::BTreeMap<String, String>>| {
            let (started, unblock) = (started.clone(), unblock.clone());
            async move {
                assert!(params["query"].contains(&format!(r#"namespace="{WORKSPACE_NAMESPACE}""#)));
                assert!(params["query"].ends_with("[2m]"));
                assert!(params["query"].contains("kubelet_volume_stats_inodes_free"));
                started.notify_one();
                unblock.notified().await;
                let now = unix_timestamp();
                let result = ["used_bytes", "capacity_bytes", "available_bytes", "inodes", "inodes_free"]
                    .into_iter()
                    .zip(["9", "100", "91", "512", "0"])
                    .map(|(kind, value)| json!({
                        "metric": {"__name__": format!("kubelet_volume_stats_{kind}"), "namespace": WORKSPACE_NAMESPACE, "persistentvolumeclaim":"test-home"},
                        "values": [[now, value]],
                    }))
                    .collect::<Vec<_>>();
                axum::Json(json!({"status":"success","data":{"resultType":"matrix","result": result}}))
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, prometheus).await.unwrap() });
    let (mut state, database, admin_id) = test_state(Some(url)).await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Runtime storage metrics", 10).await;
    let id = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "telemetry",
        20,
    )
    .await;
    let now = unix_timestamp();
    let eviction_id = Uuid::now_v7().to_string();
    database
        .upsert_workspace_runtime_incidents(
            id,
            &[NewWorkspaceRuntimeIncident {
                id: eviction_id.clone(),
                details: RuntimeEventDetails {
                    reason: Some("Evicted".into()),
                    ..Default::default()
                },
                category: RuntimeEventCategory::Evicted,
                count: 19,
                observed_at: now - 5,
                last_observed_at: now,
            }],
            now,
        )
        .await
        .unwrap();
    let kube = tower::service_fn(move |request: Request<kube::client::Body>| async move {
        let path = request.uri().path();
        let (api_version, kind, items) = match path.rsplit('/').next() {
            Some("persistentvolumeclaims") => (
                "v1",
                "PersistentVolumeClaimList",
                json!([{
                    "metadata": {
                        "name":"test-home", "namespace": WORKSPACE_NAMESPACE, "creationTimestamp":"2026-01-01T00:00:00Z",
                        "labels": {
                            "workspace.memeloop.dev/owner-installation":"api-test",
                            "workspace.memeloop.dev/workspace-id":id,
                            "workspace.memeloop.dev/storage-role":"home"
                        }
                    },
                    "status": {"phase":"Bound"}
                }]),
            ),
            Some("pods") if path.starts_with("/apis/metrics.k8s.io/") => {
                ("metrics.k8s.io/v1beta1", "PodMetricsList", json!([]))
            }
            Some("pods") => (
                "v1",
                "PodList",
                json!([{
                    "metadata": {
                        "name":"test-0", "uid":"90000000-0000-4000-8000-000000000001",
                        "labels": {"workspace.memeloop.dev/workspace-id":id}
                    },
                    "status": {"phase":"Pending","conditions":[{
                        "type":"PodScheduled","status":"False","reason":"Unschedulable",
                        "lastTransitionTime":"2026-01-01T00:00:00Z","message":"0/1 nodes are available: 1 Insufficient cpu"
                    }]}
                }]),
            ),
            _ => panic!("unexpected runtime Kubernetes request {path}"),
        };
        Ok::<_, std::convert::Infallible>(axum::http::Response::new(Body::from(
            json!({"apiVersion":api_version,"kind":kind,"metadata":{},"items":items}).to_string(),
        )))
    });
    state.set_kubernetes_client(kube::Client::new(kube, "default"));
    let (stop, shutdown) = watch::channel(false);
    let collector = state.spawn_storage_metrics(shutdown).unwrap();
    let app = router(Arc::new(state));
    let detail = format!("/api/v1/workspaces/{id}/runtime");
    let batch =
        format!("/api/v1/workspace-runtimes?organization_id={organization_id}&workspace_ids={id}");
    let fetch_runtime = |uri: String, batched: bool| {
        let app = app.clone();
        async move {
            let reply = app
                .oneshot(request(Method::GET, &uri, Some(ADMIN_TOKEN), None, None))
                .await
                .unwrap();
            let (code, bytes) = body(reply).await;
            assert_eq!(code, StatusCode::OK);
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            if batched {
                value[0]["runtime"].clone()
            } else {
                value
            }
        }
    };
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let [mut detail_before, batch_before] = timeout(Duration::from_secs(1), async {
        let (first, second) = tokio::join!(
            fetch_runtime(detail.clone(), false),
            fetch_runtime(batch.clone(), true)
        );
        [first, second]
    })
    .await
    .expect("runtime routes must respond before the storage backend is released");
    let details = detail_before.as_object_mut().unwrap();
    let events = details.remove("events").unwrap();
    let events = events.as_array().unwrap();
    assert!(events.iter().any(|event| {
        event["id"] == eviction_id && event["category"] == "evicted" && event["count"] == 19
    }));
    assert!(events.iter().any(|event| {
        event["category"] == "scheduling"
            && event["details"]["scheduling_blockers"][0] == "cpu_capacity"
    }));
    assert_eq!(details.remove("memory_resize_failure"), Some(Value::Null));
    assert_eq!(batch_before, detail_before);
    assert_eq!(
        batch_before["persistent_storage"]["coverage"],
        "unavailable"
    );
    assert_eq!(
        batch_before["persistent_storage"]["configured_bytes"],
        20_u64 << 30
    );
    assert_eq!(batch_before["pods"][0]["phase"], "Pending");
    unblock.notify_one();
    let detail_after = timeout(Duration::from_secs(2), async {
        loop {
            let runtime = fetch_runtime(detail.clone(), false).await;
            if runtime["persistent_storage"]["coverage"] == "exact" {
                break runtime;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("storage metrics should appear after the collector receives a sample");
    for runtime in [detail_after, fetch_runtime(batch, true).await] {
        assert_eq!(runtime["persistent_storage"]["used_bytes"], 9);
        assert_eq!(runtime["persistent_storage"]["available_inodes"], 0);
        assert_eq!(
            runtime["diagnostics"],
            json!([{"code":"home_inodes_exhausted","action":"review_storage"}])
        );
    }
    stop.send(true).unwrap();
    collector.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn workspace_runtime_ids_are_scoped_to_the_requested_organization() {
    let (app, database, admin_id) = test_app().await;
    let (own_organization_id, own_template_id) =
        seeded_organization(&database, admin_id, "Runtime own", 10).await;
    let (other_organization_id, other_template_id) =
        seeded_organization(&database, admin_id, "Runtime other", 20).await;
    let other_workspace_id = seeded_workspace(
        &database,
        other_organization_id,
        admin_id,
        other_template_id,
        "foreign",
        20,
    )
    .await;
    let own_workspace_id = seeded_workspace(
        &database,
        own_organization_id,
        admin_id,
        own_template_id,
        "own",
        10,
    )
    .await;

    assert!(
        database
            .list_workspaces_by_ids(own_organization_id, &[other_workspace_id])
            .await
            .unwrap()
            .is_empty()
    );

    let admin_response = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspace-runtimes?organization_id={own_organization_id}&workspace_ids={other_workspace_id}"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(admin_response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&response_body).unwrap(),
        json!([])
    );

    let key_now = unix_timestamp();
    let member = database
        .create_user_with_initial_key(
            "Runtime member",
            MEMBER_TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            key_now + 24 * 60 * 60,
            key_now,
        )
        .await
        .unwrap();
    database
        .upsert_membership(own_organization_id, member.user_id, Role::Member, 30)
        .await
        .unwrap();

    let member_response = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspace-runtimes?organization_id={own_organization_id}&workspace_ids={other_workspace_id}"
            ),
            Some(MEMBER_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(member_response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&response_body).unwrap(),
        json!([])
    );

    let limited = database
        .create_api_key(
            member.user_id,
            "Runtime template access",
            vec![memeloop_workspace_control::auth::ApiKeyScope::ReadWorkspace],
            Some(key_now + 24 * 60 * 60),
            Some(Vec::new()),
            key_now,
        )
        .await
        .unwrap();
    let restricted_response = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspace-runtimes?organization_id={own_organization_id}&workspace_ids={own_workspace_id}"),
            Some(&limited.token),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, contents) = body(restricted_response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&contents).unwrap(),
        json!([])
    );
    let cross_organization_query = app
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspace-runtimes?organization_id={other_organization_id}&workspace_ids={own_workspace_id}"
            ),
            Some(MEMBER_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(cross_organization_query.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn workspace_page_cursor_and_search_are_keyset_scoped() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Workspace page", 10).await;
    seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "alpha-first",
        10,
    )
    .await;
    seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "beta",
        20,
    )
    .await;
    seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "alpha-second",
        30,
    )
    .await;

    let first = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}&limit=1"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, first_body) = body(first).await;
    assert_eq!(status, StatusCode::OK);
    let first: Value = serde_json::from_slice(&first_body).unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["workspace"]["name"], "alpha-second");
    let first_cursor = first["next_cursor"].as_str().unwrap();

    let second = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspaces?organization_id={organization_id}&limit=1&cursor={first_cursor}"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, second_body) = body(second).await;
    assert_eq!(status, StatusCode::OK);
    let second: Value = serde_json::from_slice(&second_body).unwrap();
    assert_eq!(second["items"][0]["workspace"]["name"], "beta");

    // Applying search before the cursor is important when a cursor came from a broader page.
    let filtered = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspaces?organization_id={organization_id}&limit=1&search=alpha&cursor={first_cursor}"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, filtered_body) = body(filtered).await;
    assert_eq!(status, StatusCode::OK);
    let filtered: Value = serde_json::from_slice(&filtered_body).unwrap();
    assert_eq!(filtered["items"][0]["workspace"]["name"], "alpha-first");
    assert!(filtered["next_cursor"].is_null());
}

#[tokio::test]
async fn workspace_sort_keeps_equal_creation_times_stable_across_pages() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Workspace sorting", 10).await;
    let mut workspace_ids = Vec::new();
    for name in ["same-time-a", "same-time-b", "same-time-c"] {
        workspace_ids.push(
            seeded_workspace(&database, organization_id, admin_id, template_id, name, 20).await,
        );
    }
    workspace_ids.sort();
    for sort in ["newest", "oldest"] {
        let expected = if sort == "newest" {
            workspace_ids.iter().rev().copied().collect::<Vec<_>>()
        } else {
            workspace_ids.clone()
        };
        let mut cursor = None;
        let mut actual = Vec::new();
        for _ in 0..3 {
            let mut uri =
                format!("/api/v1/workspaces?organization_id={organization_id}&limit=1&sort={sort}");
            if let Some(cursor) = &cursor {
                uri.push_str(&format!("&cursor={cursor}"));
            }
            let response = app
                .clone()
                .oneshot(request(Method::GET, &uri, Some(ADMIN_TOKEN), None, None))
                .await
                .unwrap();
            let (status, response_body) = body(response).await;
            assert_eq!(status, StatusCode::OK);
            let page: Value = serde_json::from_slice(&response_body).unwrap();
            assert_eq!(page["items"].as_array().unwrap().len(), 1);
            actual.push(
                Uuid::parse_str(page["items"][0]["workspace"]["id"].as_str().unwrap()).unwrap(),
            );
            cursor = page["next_cursor"].as_str().map(str::to_owned);
        }
        assert_eq!(actual, expected);
        assert!(cursor.is_none());
    }

    let first = database
        .list_workspaces_page(
            organization_id,
            Some(1),
            None,
            WorkspaceSearch::default(),
            WorkspaceSort::Newest,
            None,
        )
        .await
        .unwrap();
    let cursor = first.next_cursor.unwrap();
    for query in [
        format!("sort=oldest&cursor={cursor}"),
        "sort=name".to_owned(),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/api/v1/workspaces?organization_id={organization_id}&{query}"),
                Some(ADMIN_TOKEN),
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn workspace_page_summary_covers_every_matching_workspace_not_only_the_cursor_page() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Workspace summary", 10).await;
    for (name, now) in [("alpha-first", 10), ("beta", 20), ("alpha-second", 30)] {
        seeded_workspace(&database, organization_id, admin_id, template_id, name, now).await;
    }
    let deleted_workspace = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "alpha-deleted",
        40,
    )
    .await;
    database
        .request_workspace_action(deleted_workspace, WorkspaceAction::Delete, admin_id, 41)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            deleted_workspace,
            database
                .get_workspace(deleted_workspace)
                .await
                .unwrap()
                .generation,
            WorkspaceObservation::Deleted,
            admin_id,
            42,
        )
        .await
        .unwrap()
        .unwrap();

    let first_page = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}&limit=1"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, first_page_body) = body(first_page).await;
    assert_eq!(status, StatusCode::OK);
    let first_page: Value = serde_json::from_slice(&first_page_body).unwrap();
    assert_eq!(first_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(first_page["summary"]["total_count"], 3);
    assert_eq!(
        first_page["summary"]["requested"],
        json!({
            "cpu_millis": 3_000,
            "memory_mib": 6_144,
            "gpu_count": 0,
            "disk_gib": 60,
        })
    );
    assert_eq!(first_page["summary"]["temporary_requested_gib"], 30);
    assert_eq!(first_page["summary"]["state_counts"]["provisioning"], 3);

    let cursor = first_page["next_cursor"].as_str().unwrap();
    let later_page = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/workspaces?organization_id={organization_id}&limit=1&cursor={cursor}"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, later_page_body) = body(later_page).await;
    assert_eq!(status, StatusCode::OK);
    let later_page: Value = serde_json::from_slice(&later_page_body).unwrap();
    assert_eq!(later_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(later_page["summary"], first_page["summary"]);

    let filtered = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}&limit=1&search=alpha"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, filtered_body) = body(filtered).await;
    assert_eq!(status, StatusCode::OK);
    let filtered: Value = serde_json::from_slice(&filtered_body).unwrap();
    assert_eq!(filtered["items"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["summary"]["total_count"], 2);
    assert_eq!(filtered["summary"]["requested"]["cpu_millis"], 2_000);
    assert_eq!(filtered["summary"]["temporary_requested_gib"], 20);
    assert_eq!(filtered["summary"]["state_counts"]["provisioning"], 2);

    let empty = app
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/workspaces?organization_id={organization_id}&search=no-match"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, empty_body) = body(empty).await;
    assert_eq!(status, StatusCode::OK);
    let empty: Value = serde_json::from_slice(&empty_body).unwrap();
    assert_eq!(empty["summary"]["total_count"], 0);
    assert_eq!(
        empty["summary"]["requested"],
        json!({
            "cpu_millis": 0,
            "memory_mib": 0,
            "gpu_count": 0,
            "disk_gib": 0,
        })
    );
    assert_eq!(empty["summary"]["temporary_requested_gib"], 0);
    assert_eq!(empty["summary"]["state_counts"], json!({}));
}

#[tokio::test]
async fn workspace_search_combines_a_state_alias_with_the_original_text_before_paging() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Localized state search", 10).await;
    for (name, now) in [("active", 10), ("就绪", 20), ("unrelated", 30)] {
        let id =
            seeded_workspace(&database, organization_id, admin_id, template_id, name, now).await;
        if name == "active" {
            database
                .record_workspace_observation(id, 1, WorkspaceObservation::Ready, admin_id, now + 1)
                .await
                .unwrap()
                .unwrap();
        }
    }

    let query = format!("/api/v1/workspaces?organization_id={organization_id}&limit=1");
    let page = |suffix: &str| {
        app.clone().oneshot(request(
            Method::GET,
            &format!("{query}{suffix}"),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
    };
    let search = "&search=%E5%B0%B1%E7%BB%AA&search_state=ready";
    let (status, response) = body(page(search).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let first: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(first["items"][0]["workspace"]["name"], "就绪");
    assert_eq!(first["summary"]["total_count"], 2);
    assert_eq!(
        first["summary"]["state_counts"],
        json!({"provisioning": 1, "ready": 1})
    );

    let next = first["next_cursor"].as_str().unwrap();
    let (status, response) = body(page(&format!("{search}&cursor={next}")).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let second: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(second["items"][0]["workspace"]["name"], "active");
    assert_eq!(second["summary"], first["summary"]);
    assert!(second["next_cursor"].is_null());

    let (status, response) = body(page("&search=ready").await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let english: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(english["summary"]["total_count"], 1);
    assert_eq!(english["items"][0]["workspace"]["name"], "active");
}

#[tokio::test]
async fn workspace_usage_summary_aggregates_in_sql_and_honors_template_scope() {
    let (_, database, admin_id) = test_app().await;
    let (organization_id, default_template_id) =
        seeded_organization(&database, admin_id, "Usage summary aggregate", 10).await;
    let other_template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: WorkspaceTemplateDocument::new(
                    "Usage summary other template".to_owned(),
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        AccessMode::Internal,
                        Resources {
                            cpu_millis: 300,
                            memory_mib: 400,
                            gpu_count: 2,
                            disk_gib: 5,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            true,
            11,
        )
        .await
        .unwrap();
    let stopped = database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: admin_id,
                name: "usage-stopped".to_owned(),
                template_id: default_template_id,
                resources: Some(Resources {
                    cpu_millis: 1_200,
                    memory_mib: 2_200,
                    gpu_count: 1,
                    disk_gib: 21,
                }),
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin_id,
            12,
        )
        .await
        .unwrap()
        .id;
    database
        .request_workspace_action(stopped, WorkspaceAction::Stop, admin_id, 13)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            stopped,
            database.get_workspace(stopped).await.unwrap().generation,
            WorkspaceObservation::Stopped,
            admin_id,
            14,
        )
        .await
        .unwrap()
        .unwrap();
    seeded_workspace(
        &database,
        organization_id,
        admin_id,
        other_template.id,
        "usage-active",
        15,
    )
    .await;
    let deleted = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        default_template_id,
        "usage-deleted",
        16,
    )
    .await;
    database
        .request_workspace_action(deleted, WorkspaceAction::Delete, admin_id, 17)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            deleted,
            database.get_workspace(deleted).await.unwrap().generation,
            WorkspaceObservation::Deleted,
            admin_id,
            18,
        )
        .await
        .unwrap()
        .unwrap();
    let deleting = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        default_template_id,
        "usage-deleting",
        19,
    )
    .await;
    database
        .request_workspace_action(deleting, WorkspaceAction::Delete, admin_id, 20)
        .await
        .unwrap();

    let summary = database
        .workspace_usage_summary(organization_id, None)
        .await
        .unwrap();
    assert_eq!(summary.total_count, 3);
    assert_eq!(summary.active_count, 2);
    assert_eq!(
        summary.requested,
        QuotaResources {
            cpu_millis: 2_500,
            memory_mib: 4_648,
            gpu_count: 3,
            disk_gib: 46,
            temporary_storage_gib: 20,
        }
    );
    assert_eq!(summary.state_counts.get("stopped"), Some(&1));
    assert_eq!(summary.state_counts.get("provisioning"), Some(&1));
    assert_eq!(summary.state_counts.get("deleting"), Some(&1));

    let restricted = database
        .workspace_usage_summary(organization_id, Some(&[default_template_id]))
        .await
        .unwrap();
    assert_eq!(restricted.total_count, 2);
    assert_eq!(restricted.active_count, 1);
    assert_eq!(restricted.requested.cpu_millis, 2_200);
    assert_eq!(restricted.requested.temporary_storage_gib, 10);
    assert_eq!(restricted.state_counts.len(), 2);
    assert_eq!(restricted.state_counts.get("stopped"), Some(&1));
    assert_eq!(restricted.state_counts.get("deleting"), Some(&1));

    assert_eq!(
        database
            .workspace_usage_summary(organization_id, Some(&[]))
            .await
            .unwrap()
            .total_count,
        0
    );
}

#[tokio::test]
async fn storage_summaries_count_a_shared_claim_only_as_home_storage() {
    let (_, database, admin_id) = test_app().await;
    let (organization_id, template_id) =
        seeded_organization(&database, admin_id, "Shared claim summary", 10).await;
    let shared = database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: admin_id,
                name: "shared".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: Some(20),
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin_id,
            11,
        )
        .await
        .unwrap()
        .id;
    let dual = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "dual",
        12,
    )
    .await;
    let home_only = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        template_id,
        "home-only",
        13,
    )
    .await;
    // New single-volume workspaces have no explicit bindings, unlike a
    // migrated pair of bindings pointing at the same project PVC.
    let single = database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: admin_id,
                name: "single".to_owned(),
                template_id,
                resources: Some(Resources {
                    cpu_millis: 1_000,
                    memory_mib: 2_048,
                    gpu_count: 0,
                    disk_gib: 30,
                }),
                temporary_storage_gib: Some(0),
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin_id,
            14,
        )
        .await
        .unwrap();
    assert!(single.home_volume_binding.is_none());
    assert!(single.scratch_volume_binding.is_none());
    bind_workspace_storage(
        &database,
        shared,
        Some(("shared-claim", "shared-pvc-uid", 20)),
        Some(("shared-claim", "shared-pvc-uid", 20)),
    )
    .await;
    bind_workspace_storage(
        &database,
        home_only,
        Some(("home-only-claim", "home-only-uid", 20)),
        None,
    )
    .await;
    bind_workspace_storage(
        &database,
        dual,
        Some(("dual-home", "dual-home-uid", 20)),
        Some(("dual-scratch", "dual-scratch-uid", 10)),
    )
    .await;

    let expected = QuotaResources {
        cpu_millis: 4_000,
        memory_mib: 8_192,
        gpu_count: 0,
        disk_gib: 90,
        temporary_storage_gib: 20,
    };
    let summary = database
        .workspace_usage_summary(organization_id, None)
        .await
        .unwrap();
    assert_eq!(summary.total_count, 4);
    assert_eq!(summary.active_count, 4);
    assert_eq!(summary.requested, expected);

    let page = database
        .list_workspaces_page(
            organization_id,
            Some(10),
            None,
            WorkspaceSearch::default(),
            WorkspaceSort::Newest,
            None,
        )
        .await
        .unwrap();
    assert_eq!(page.total_count, 4);
    assert_eq!(page.requested, expected);
    assert_eq!(page.temporary_requested_gib, 20);

    let metrics = database.workspace_metrics().await.unwrap();
    assert_eq!(metrics.states.get("provisioning"), Some(&4));
    assert_eq!(metrics.users.len(), 1);
    assert_eq!(metrics.users[0].user_id, admin_id);
    assert_eq!(metrics.users[0].resources, expected);

    let shared_workspace = database.get_workspace(shared).await.unwrap();
    assert_eq!(
        shared_workspace
            .template
            .storage_policy
            .temporary_storage_gib,
        20
    );
    assert_eq!(
        shared_workspace.home_volume_binding,
        shared_workspace.scratch_volume_binding
    );
    assert!(shared_workspace.scratch_volume_binding.is_some());
    let dual_workspace = database.get_workspace(dual).await.unwrap();
    assert_eq!(
        dual_workspace.template.storage_policy.temporary_storage_gib,
        10
    );
    assert_ne!(
        dual_workspace
            .home_volume_binding
            .as_ref()
            .map(|binding| &binding.claim_uid),
        dual_workspace
            .scratch_volume_binding
            .as_ref()
            .map(|binding| &binding.claim_uid)
    );
    let home_only_workspace = database.get_workspace(home_only).await.unwrap();
    assert!(home_only_workspace.home_volume_binding.is_some());
    assert!(home_only_workspace.scratch_volume_binding.is_none());
}

#[tokio::test]
async fn organization_usage_summary_requires_workspace_read_access() {
    let (app, database, admin_id) = test_app().await;
    let (allowed_organization_id, _) =
        seeded_organization(&database, admin_id, "Usage access allowed", 10).await;
    let (other_organization_id, _) =
        seeded_organization(&database, admin_id, "Usage access denied", 11).await;

    let unauthenticated = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/organizations/{allowed_organization_id}/usage-summary"),
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    let key_now = unix_timestamp();
    let member = database
        .create_user_with_initial_key(
            "Usage summary member",
            MEMBER_TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            key_now + 24 * 60 * 60,
            key_now,
        )
        .await
        .unwrap();
    database
        .upsert_membership(allowed_organization_id, member.user_id, Role::Member, 12)
        .await
        .unwrap();
    let forbidden = app
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/organizations/{other_organization_id}/usage-summary"),
            Some(MEMBER_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn organization_usage_exposes_observed_home_usage_separately_from_the_total() {
    use axum::{
        Json,
        extract::{Query, State},
        routing::get,
    };
    use std::{collections::HashMap, sync::mpsc};

    async fn metrics(
        State(times): State<mpsc::Sender<i64>>,
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        let time = params["time"].parse::<i64>().unwrap();
        times.send(time).unwrap();
        let query = &params["query"];
        let result = if query.starts_with("count(max by(namespace,pod) (")
            && query.contains("label_workspace_memeloop_dev_template_id=~")
        {
            json!([{"metric": {}, "value": [time, "1"]}])
        } else if query.contains(r#"volume="workspace-data""#)
            && query.contains("kubelet_volume_stats_used_bytes")
            && !query.contains("kube_persistentvolumeclaim_labels")
        {
            let value = if query.starts_with("count(") {
                "1"
            } else {
                "123"
            };
            json!([{"metric": {}, "value": [time, value]}])
        } else {
            json!([])
        };
        Json(json!({"status": "success", "data": {"resultType": "vector", "result": result}}))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let (record_time, times) = mpsc::channel();
    let prometheus = Router::new()
        .route("/api/v1/query", get(metrics))
        .with_state(record_time);
    let server = tokio::spawn(async move { axum::serve(listener, prometheus).await.unwrap() });
    let (state, database, admin_id) = test_state(Some(url)).await;
    let (org, template) = seeded_organization(&database, admin_id, "Home coverage", 10).await;
    seeded_workspace(&database, org, admin_id, template, "active", 11).await;
    let stopped = seeded_workspace(&database, org, admin_id, template, "stopped", 12).await;
    database
        .request_workspace_action(stopped, WorkspaceAction::Stop, admin_id, 13)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            stopped,
            database.get_workspace(stopped).await.unwrap().generation,
            WorkspaceObservation::Stopped,
            admin_id,
            14,
        )
        .await
        .unwrap()
        .unwrap();

    let restricted_key = database
        .create_api_key(
            admin_id,
            "Home coverage restricted",
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            Some(unix_timestamp() + 24 * 60 * 60),
            Some(vec![template]),
            unix_timestamp(),
        )
        .await
        .unwrap();
    let response = router(Arc::new(state))
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/organizations/{org}/usage-summary"),
            Some(&restricted_key.token),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(response).await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    let summary: Value = serde_json::from_slice(&response_body).unwrap();
    let evaluated_at = summary["observed_at"].as_i64().unwrap();
    assert_eq!(times.try_iter().collect::<Vec<_>>(), vec![evaluated_at; 11]);
    assert_eq!(summary["coverage"]["total_workspaces"], 2);
    assert_eq!(summary["coverage"]["template_label_coverage"], "complete");
    assert_eq!(summary["coverage"]["observed_disk_workspaces"], 1);
    assert_eq!(summary["coverage"]["observed_disk_bytes"], 123);
    assert!(summary["actual"]["disk_bytes"].is_null());
    assert_eq!(summary["availability"]["disk"], "unknown");
}

#[tokio::test]
async fn workspace_list_and_organization_usage_honor_template_scope() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, allowed_template_id) =
        seeded_organization(&database, admin_id, "HTTP usage summary", 10).await;
    let other_template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: WorkspaceTemplateDocument::new(
                    "HTTP usage other template".to_owned(),
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        AccessMode::Internal,
                        Resources {
                            cpu_millis: 300,
                            memory_mib: 400,
                            gpu_count: 2,
                            disk_gib: 5,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            true,
            11,
        )
        .await
        .unwrap();
    let visible = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        allowed_template_id,
        "usage-allowed",
        12,
    )
    .await;
    let hidden = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        other_template.id,
        "usage-other",
        13,
    )
    .await;

    let unrestricted = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "/api/v1/organizations/{organization_id}/usage-summary?search=usage-allowed&cursor=ignored"
            ),
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, unrestricted_body) = body(unrestricted).await;
    assert_eq!(status, StatusCode::OK);
    let unrestricted: Value = serde_json::from_slice(&unrestricted_body).unwrap();
    assert_eq!(unrestricted["total_count"], 2);
    assert_eq!(
        unrestricted["requested"],
        json!({"cpu_millis": 1300, "memory_mib": 2448, "gpu_count": 2, "disk_gib": 25})
    );
    assert_eq!(unrestricted["temporary_requested_gib"], 20);
    assert_eq!(unrestricted["state_counts"], json!({"provisioning": 2}));
    assert_eq!(
        unrestricted["actual"],
        json!({"cpu_millis": null, "memory_mib": null, "disk_bytes": null, "temporary_bytes": null})
    );
    assert!(unrestricted["observed_at"].is_null());
    assert_eq!(
        unrestricted["availability"],
        json!({"cpu": "unavailable", "memory": "unavailable", "disk": "unavailable", "temporary": "unknown"})
    );
    assert_eq!(unrestricted["coverage"]["total_workspaces"], 2);
    assert_eq!(unrestricted["coverage"]["eligible_workspaces"], 2);
    assert_eq!(
        unrestricted["coverage"].get("observed_disk_bytes"),
        Some(&Value::Null)
    );
    assert_eq!(
        unrestricted["coverage"].get("observed_disk_workspaces"),
        Some(&Value::Null)
    );
    assert_eq!(
        unrestricted["coverage"]["template_label_coverage"],
        "complete"
    );

    let restricted_key = database
        .create_api_key(
            admin_id,
            "usage summary restricted",
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            Some(unix_timestamp() + 24 * 60 * 60),
            Some(vec![allowed_template_id]),
            unix_timestamp(),
        )
        .await
        .unwrap();
    let restricted = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/organizations/{organization_id}/usage-summary"),
            Some(&restricted_key.token),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, restricted_body) = body(restricted).await;
    assert_eq!(status, StatusCode::OK);
    let restricted: Value = serde_json::from_slice(&restricted_body).unwrap();
    assert_eq!(restricted["total_count"], 1);
    assert_eq!(
        restricted["requested"],
        json!({"cpu_millis": 1000, "memory_mib": 2048, "gpu_count": 0, "disk_gib": 20})
    );
    assert_eq!(restricted["temporary_requested_gib"], 10);
    assert_eq!(restricted["state_counts"], json!({"provisioning": 1}));
    assert_eq!(
        restricted["actual"],
        json!({"cpu_millis": null, "memory_mib": null, "disk_bytes": null, "temporary_bytes": null})
    );
    assert_eq!(
        restricted["availability"],
        json!({"cpu": "unknown", "memory": "unknown", "disk": "unknown", "temporary": "unknown"})
    );
    assert_eq!(restricted["coverage"]["total_workspaces"], 1);
    assert_eq!(restricted["coverage"]["eligible_workspaces"], 1);
    assert_eq!(
        restricted["coverage"].get("observed_disk_bytes"),
        Some(&Value::Null)
    );
    assert_eq!(
        restricted["coverage"].get("observed_disk_workspaces"),
        Some(&Value::Null)
    );
    assert_eq!(
        restricted["coverage"]["template_label_coverage"],
        "incomplete"
    );

    seeded_workspace(
        &database,
        organization_id,
        admin_id,
        allowed_template_id,
        "usage-allowed-newest",
        14,
    )
    .await;
    let list_path = format!("/api/v1/workspaces?organization_id={organization_id}&limit=1");
    let get_page = |query: String| {
        app.clone().oneshot(request(
            Method::GET,
            &query,
            Some(&restricted_key.token),
            None,
            None,
        ))
    };
    let (status, first) = body(get_page(list_path.clone()).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let first: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["items"][0]["workspace"]["name"],
        "usage-allowed-newest"
    );
    assert_eq!(first["summary"]["total_count"], 2);
    assert_eq!(first["summary"]["requested"]["cpu_millis"], 2_000);
    assert_eq!(first["summary"]["state_counts"], json!({"provisioning": 2}));

    let cursor = first["next_cursor"].as_str().unwrap();
    let (status, second) = body(
        get_page(format!("{list_path}&cursor={cursor}"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second: Value = serde_json::from_slice(&second).unwrap();
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["workspace"]["name"], "usage-allowed");
    assert_eq!(second["summary"], first["summary"]);
    assert!(second["next_cursor"].is_null());

    let (status, filtered) = body(
        get_page(format!("{list_path}&search=usage-other"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let filtered: Value = serde_json::from_slice(&filtered).unwrap();
    assert_eq!(filtered["items"], json!([]));
    assert_eq!(filtered["summary"]["total_count"], 0);
    assert_eq!(filtered["summary"]["requested"]["disk_gib"], 0);
    assert_eq!(filtered["summary"]["state_counts"], json!({}));

    // Reconnecting from this cursor skips unrelated workspace events and
    // still delivers the next event for an allowed workspace immediately.
    let mut event_ids = Vec::new();
    for workspace_id in [Some(visible), Some(hidden), None, Some(visible)] {
        let event = database
            .append_event(
                memeloop_workspace_control::events::NewEvent {
                    organization_id,
                    workspace_id,
                    kind: "workspace.state_changed".into(),
                    payload: json!({"fixture": true}),
                },
                15,
            )
            .await
            .unwrap();
        event_ids.push(event.id);
    }
    let stream = app
        .oneshot(
            Request::get(format!("/api/v1/events?organization_id={organization_id}"))
                .header("Authorization", format!("Bearer {}", restricted_key.token))
                .header("Last-Event-ID", event_ids[0].to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let mut stream = stream.into_body().into_data_stream();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&frame).contains(&format!("id: {}", event_ids[3])));
}

#[tokio::test]
async fn workspace_runtime_openapi_distinguishes_list_status_from_detail_events() {
    let (app, _, _) = test_app().await;
    let response = app
        .oneshot(request(
            Method::GET,
            "/api/v1/openapi.json",
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(response).await;
    assert_eq!(status, StatusCode::OK);
    let document: Value = serde_json::from_slice(&response_body).unwrap();
    let response_schema = |path: &str| {
        &document["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
    };
    let schemas = &document["components"]["schemas"];
    assert_eq!(
        response_schema("/api/v1/workspace-runtimes")["items"]["$ref"],
        "#/components/schemas/WorkspaceRuntimeEntry"
    );
    let common_ref = "#/components/schemas/WorkspaceRuntimeStatus";
    assert_eq!(
        schemas["WorkspaceRuntimeEntry"]["properties"]["runtime"]["$ref"],
        common_ref
    );
    let common = &schemas["WorkspaceRuntimeStatus"]["properties"];
    assert!(common["pods"].is_object() && common["metrics"].is_object());
    assert!(common.get("events").is_none() && common.get("memory_resize_failure").is_none());
    assert_eq!(
        response_schema("/api/v1/workspaces/{workspace_id}/runtime")["$ref"],
        "#/components/schemas/WorkspaceRuntimeResponse"
    );
    let detail = schemas["WorkspaceRuntimeResponse"]["allOf"]
        .as_array()
        .unwrap();
    assert!(detail.iter().any(|part| part["$ref"] == common_ref));
    assert!(detail.iter().any(|part| {
        part["properties"]["events"].is_object()
            && part["properties"]["memory_resize_failure"].is_object()
    }));
}

#[tokio::test]
async fn organization_usage_summary_openapi_declares_the_response_shape() {
    let (app, _, _) = test_app().await;
    let response = app
        .oneshot(request(
            Method::GET,
            "/api/v1/openapi.json",
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(response).await;
    assert_eq!(status, StatusCode::OK);
    let openapi: Value = serde_json::from_slice(&response_body).unwrap();
    let response_schema = &openapi["paths"]["/api/v1/organizations/{organization_id}/usage-summary"]
        ["get"]["responses"]["200"]["content"]["application/json"]["schema"];
    let schema_name = response_schema["$ref"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    let schema = &openapi["components"]["schemas"][schema_name];
    assert_eq!(schema["properties"]["total_count"]["type"], "integer");
    assert!(schema["properties"]["requested"].is_object());
    assert!(schema["properties"]["state_counts"].is_object());
    assert!(schema["properties"]["actual"].is_object());
    assert!(schema["properties"]["coverage"].is_object());
    let coverage = &openapi["components"]["schemas"]["UsageCoverage"]["properties"];
    assert!(coverage["observed_disk_bytes"].is_object());
    assert!(coverage["observed_disk_workspaces"].is_object());
}

#[tokio::test]
async fn workspace_page_openapi_declares_the_summary_shape() {
    let (app, _, _) = test_app().await;
    let response = app
        .oneshot(request(
            Method::GET,
            "/api/v1/openapi.json",
            Some(ADMIN_TOKEN),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, response_body) = body(response).await;
    assert_eq!(status, StatusCode::OK);
    let openapi: Value = serde_json::from_slice(&response_body).unwrap();
    let summary = &openapi["components"]["schemas"]["WorkspaceListSummary"];
    assert_eq!(summary["properties"]["total_count"]["type"], "integer");
    assert!(summary["properties"]["requested"].is_object());
    assert_eq!(summary["properties"]["state_counts"]["type"], "object");
    let sort = openapi["paths"]["/api/v1/workspaces"]["get"]["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|parameter| parameter["name"] == "sort")
        .unwrap();
    assert_eq!(sort["required"], false);
    assert_eq!(sort["in"], "query");
    assert_eq!(
        openapi["components"]["schemas"]["WorkspaceSort"]["enum"],
        json!(["newest", "oldest"])
    );
}

#[tokio::test]
async fn postgres_workspace_page_summary_matches_the_filtered_collection() {
    let Ok(database_url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL workspace summary test: MWC_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("mwc_workspace_summary_{}", Uuid::now_v7().simple());
    let administration = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&administration)
        .await
        .unwrap();
    let mut scoped_url = url::Url::parse(&database_url).unwrap();
    scoped_url
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let suffix = &Uuid::now_v7().simple().to_string()[..8];
    let installation_id: InstallationId = format!("summary-pg-{suffix}").parse().unwrap();
    let database = Database::connect(scoped_url.as_str(), installation_id)
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("registry.example/workspace:1", true, 1)
        .await
        .unwrap();
    let key_now = unix_timestamp();
    let admin = database
        .create_user_with_initial_key(
            "PostgreSQL summary admin",
            &format!("summary-pg-admin-{suffix}-000000000000000000000000"),
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            key_now + 24 * 60 * 60,
            key_now,
        )
        .await
        .unwrap();
    let (organization_id, template_id) =
        seeded_organization(&database, admin.user_id, "PostgreSQL summary", 10).await;
    let mut workspace_ids = Vec::new();
    for (name, now) in [("alpha-first", 10), ("beta", 20), ("alpha-second", 30)] {
        workspace_ids.push(
            seeded_workspace(
                &database,
                organization_id,
                admin.user_id,
                template_id,
                name,
                now,
            )
            .await,
        );
    }
    bind_workspace_storage(
        &database,
        workspace_ids[0],
        Some(("shared-pg", "shared-pg-uid", 20)),
        Some(("shared-pg", "shared-pg-uid", 20)),
    )
    .await;
    bind_workspace_storage(
        &database,
        workspace_ids[1],
        Some(("dual-home-pg", "dual-home-pg-uid", 20)),
        Some(("dual-scratch-pg", "dual-scratch-pg-uid", 10)),
    )
    .await;

    let hidden_template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: WorkspaceTemplateDocument::new(
                    "Other PostgreSQL template",
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        AccessMode::Internal,
                        Resources {
                            cpu_millis: 300,
                            memory_mib: 512,
                            gpu_count: 0,
                            disk_gib: 5,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            true,
            11,
        )
        .await
        .unwrap();
    let hidden = seeded_workspace(
        &database,
        organization_id,
        admin.user_id,
        hidden_template.id,
        "alpha-other-template",
        40,
    )
    .await;

    let page = database
        .list_workspaces_page(
            organization_id,
            Some(1),
            None,
            WorkspaceSearch {
                text: Some("alpha"),
                state: None,
            },
            WorkspaceSort::Newest,
            Some(&[template_id]),
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].name, "alpha-second");
    assert_eq!(page.total_count, 2);
    assert_eq!(
        page.requested,
        QuotaResources {
            cpu_millis: 2_000,
            memory_mib: 4_096,
            gpu_count: 0,
            disk_gib: 40,
            temporary_storage_gib: 10,
        }
    );
    assert_eq!(page.state_counts.get("provisioning"), Some(&2));

    let oldest = database
        .list_workspaces_page(
            organization_id,
            Some(1),
            None,
            WorkspaceSearch {
                text: Some("alpha"),
                state: None,
            },
            WorkspaceSort::Oldest,
            Some(&[template_id]),
        )
        .await
        .unwrap();
    assert_eq!(oldest.items[0].name, "alpha-first");
    let following = database
        .list_workspaces_page(
            organization_id,
            Some(1),
            oldest.next_cursor.as_deref(),
            WorkspaceSearch {
                text: Some("alpha"),
                state: None,
            },
            WorkspaceSort::Oldest,
            Some(&[template_id]),
        )
        .await
        .unwrap();
    assert_eq!(following.items[0].name, "alpha-second");
    assert!(following.next_cursor.is_none());

    let no_templates = database
        .list_workspaces_page(
            organization_id,
            Some(1),
            None,
            WorkspaceSearch::default(),
            WorkspaceSort::Newest,
            Some(&[]),
        )
        .await
        .unwrap();
    assert!(no_templates.items.is_empty());
    assert_eq!(no_templates.total_count, 0);
    assert_eq!(no_templates.requested, QuotaResources::default());
    assert!(no_templates.state_counts.is_empty());

    let scoped_events = database
        .list_scoped_events(organization_id, None, 20, Some(&[template_id]))
        .await
        .unwrap();
    let all_events = database
        .list_events(organization_id, None, 20)
        .await
        .unwrap();
    assert!(
        all_events
            .iter()
            .any(|event| event.workspace_id == Some(hidden))
    );
    assert!(!scoped_events.is_empty());
    assert_eq!(all_events.len() - scoped_events.len(), 1);
    assert!(
        scoped_events
            .iter()
            .all(|event| event.workspace_id != Some(hidden))
    );

    let summary = database
        .workspace_usage_summary(organization_id, Some(&[template_id]))
        .await
        .unwrap();
    assert_eq!(summary.total_count, 3);
    assert_eq!(summary.active_count, 3);
    assert_eq!(
        summary.requested,
        QuotaResources {
            cpu_millis: 3_000,
            memory_mib: 6_144,
            gpu_count: 0,
            disk_gib: 60,
            temporary_storage_gib: 20,
        }
    );
    assert_eq!(summary.state_counts.get("provisioning"), Some(&3));

    let metrics = database.workspace_metrics().await.unwrap();
    assert_eq!(metrics.states.get("provisioning"), Some(&4));
    assert_eq!(metrics.users.len(), 1);
    assert_eq!(
        metrics.users[0].resources,
        QuotaResources {
            cpu_millis: 3_300,
            memory_mib: 6_656,
            gpu_count: 0,
            disk_gib: 65,
            temporary_storage_gib: 30,
        }
    );

    drop(database);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&administration)
        .await
        .unwrap();
}

#[tokio::test]
async fn workspace_page_search_covers_workspace_fields_case_insensitively() {
    let (app, database, admin_id) = test_app().await;
    let (organization_id, default_template_id) =
        seeded_organization(&database, admin_id, "Workspace search", 10).await;
    database
        .upsert_image_policy("registry.example/Search-Image:42", true, 99)
        .await
        .unwrap();

    for (name, now) in [("first", 10), ("second", 20)] {
        seeded_workspace(
            &database,
            organization_id,
            admin_id,
            default_template_id,
            name,
            now,
        )
        .await;
    }

    let mut searchable_spec = WorkspaceTemplateSpec::standard(
        "registry.example/Search-Image:42",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    searchable_spec.workspace_user = "node-dev".to_owned();
    let searchable_template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml: WorkspaceTemplateDocument::new("Search template", searchable_spec)
                    .to_yaml()
                    .unwrap(),
            },
            true,
            30,
        )
        .await
        .unwrap();
    let searchable_workspace_id = seeded_workspace(
        &database,
        organization_id,
        admin_id,
        searchable_template.id,
        "searchable workspace",
        30,
    )
    .await;
    let searchable_workspace = database
        .get_workspace(searchable_workspace_id)
        .await
        .unwrap();

    async fn search_names(app: &Router, organization_id: Uuid, search: &str) -> Vec<String> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("organization_id", &organization_id.to_string())
            .append_pair("search", search)
            .finish();
        let response = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/api/v1/workspaces?{query}"),
                Some(ADMIN_TOKEN),
                None,
                None,
            ))
            .await
            .unwrap();
        let (status, response_body) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice::<Value>(&response_body).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["workspace"]["name"].as_str().unwrap().to_owned())
            .collect()
    }

    assert_eq!(
        search_names(&app, organization_id, "SEARCHABLE WORKSPACE").await,
        vec!["searchable workspace"]
    );
    assert_eq!(
        search_names(&app, organization_id, "SEARCH-IMAGE:42").await,
        vec!["searchable workspace"]
    );
    assert_eq!(
        search_names(&app, organization_id, "NODE-DEV").await,
        vec!["searchable workspace"]
    );
    assert_eq!(
        search_names(&app, organization_id, "PROVISIONING")
            .await
            .len(),
        3
    );
    assert_eq!(
        search_names(&app, organization_id, &searchable_workspace.short_id).await,
        vec!["searchable workspace"]
    );
    // LIKE metacharacters are treated literally rather than broadening the result set.
    assert!(search_names(&app, organization_id, "%").await.is_empty());
}
