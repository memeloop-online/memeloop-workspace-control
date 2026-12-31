use super::*;
use memeloop_workspace_control::{
    kubernetes::WorkspaceCapacitySource, storage::PutNodePool, workspaces::ResolvedPlacement,
};
use std::sync::atomic::{AtomicUsize, Ordering};

async fn fixture() -> (AppState, Database, Uuid, Uuid) {
    let db = Database::connect("sqlite::memory:", "capacity-test".parse().unwrap())
        .await
        .unwrap();
    let (mut state, admin) = test_state(db.clone(), "sqlite::memory:").await;
    let org = db
        .create_organization(
            CreateOrganization {
                name: "capacity".into(),
                owner_user_id: admin,
            },
            2,
        )
        .await
        .unwrap();
    for (pool, hosts) in [
        ("default", vec!["haixia", "empty", "unknown", "masked"]),
        ("project", vec!["haixia", "empty"]),
        ("excluded", vec!["hidden"]),
    ] {
        db.put_node_pool(
            pool,
            &PutNodePool {
                display_name: pool.into(),
                placement: ResolvedPlacement {
                    required_hosts: hosts.into_iter().map(String::from).collect(),
                    ..Default::default()
                },
                enabled: true,
            },
            2,
        )
        .await
        .unwrap();
    }
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1000,
            memory_mib: 2048,
            gpu_count: 0,
            disk_gib: 30,
        },
    );
    spec.placement.allowed_node_pools.push("project".into());
    let template = db
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(org.id),
                yaml: WorkspaceTemplateDocument::new("capacity", spec)
                    .to_yaml()
                    .unwrap(),
            },
            true,
            3,
        )
        .await
        .unwrap();
    state.set_manual_only_workspace_nodes(Arc::new(vec!["haixia".into()]));
    state.set_workspace_capacity_source(Some(WorkspaceCapacitySource {
        namespace: "topolvm-system".into(),
        default_class: Some("home-thin".into()),
        by_pool: [
            ("project".into(), "ext4-project".into()),
            ("project/empty".into(), "fast".into()),
            ("default/masked".into(), "ext4-project".into()),
        ]
        .into(),
    }));
    (state, db, org.id, template.id)
}

fn client(calls: Arc<AtomicUsize>) -> kube::Client {
    kube::Client::new(
        tower::service_fn(move |req: Request<kube::client::Body>| {
            calls.fetch_add(1, Ordering::Relaxed);
            async move {
                assert_eq!(req.method(), Method::GET);
                let node = |host: &str| {
                    json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata","metadata":{"name":format!("node-{host}"),"labels":{
                        "kubernetes.io/hostname":host, "topology.topolvm.io/node":format!("node-{host}")
                    }}})
                };
                let report = |host: &str, class: &str, size: &str| {
                    json!({
                        "metadata":{"name":format!("{host}-{class}")}, "storageClassName":class,
                        "nodeTopology":{"matchLabels":{"topology.topolvm.io/node":format!("node-{host}")}},
                        "capacity":size, "maximumVolumeSize":"4608Mi"
                    })
                };
                let data = match req.uri().path() {
                    "/api/v1/nodes" => {
                        assert!(!req.uri().query().unwrap().contains("hidden"));
                        json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","metadata":{},
                        "items":[node("haixia"),node("empty"),node("unknown"),node("masked"),node("hidden")]})
                    }
                    "/apis/storage.k8s.io/v1/namespaces/topolvm-system/csistoragecapacities" => {
                        json!({"apiVersion":"storage.k8s.io/v1","kind":"CSIStorageCapacityList","metadata":{},
                        "items":[report("haixia","home-thin","8Gi"),report("empty","home-thin","0"),
                                 report("empty","fast","2Gi"),report("masked","home-thin","3Gi"),
                                 report("hidden","home-thin","1Gi")]})
                    }
                    path => panic!("unexpected request: {path}"),
                };
                Ok::<_, std::convert::Infallible>(axum::response::Response::new(Body::from(
                    data.to_string(),
                )))
            }
        }),
        "default",
    )
}

async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(Method::GET, path, token, None, None))
        .await
        .unwrap();
    let (status, bytes) = body(response).await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn capacity_is_optional_and_scoped_to_the_selected_template_and_class() {
    let (mut state, db, org, template) = fixture().await;
    let uri = |organization_id, template_id| {
        format!(
            "/api/v1/workspace-storage-capacities?organization_id={organization_id}&template_id={template_id}"
        )
    };
    let path = uri(org, template);
    let calls = Arc::new(AtomicUsize::new(0));
    state.set_kubernetes_client(client(calls.clone()));
    let app = router(Arc::new(state));
    let (_, schema) = get(&app, "/api/v1/openapi.json", None).await;
    let endpoint = &schema["paths"]["/api/v1/workspace-storage-capacities"]["get"];
    assert_eq!(
        endpoint["responses"]["200"]["content"]["application/json"]["schema"]["type"],
        "array"
    );
    let admin = db.authenticate(ADMIN_TOKEN).await.unwrap().unwrap().user_id;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let restricted = db
        .create_api_key(
            admin,
            "selected template",
            vec![ApiKeyScope::CreateWorkspace],
            Some(now + 3600),
            Some(vec![template]),
            now,
        )
        .await
        .unwrap();
    assert_eq!(get(&app, &path, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get(&app, &path, Some(OUTSIDER_TOKEN)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&app, &uri(org, Uuid::now_v7()), Some(&restricted.token))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&app, &uri(Uuid::now_v7(), template), Some(ADMIN_TOKEN))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(
            &app,
            &format!("{path}&use_longhorn=true"),
            Some(ADMIN_TOKEN)
        )
        .await,
        (StatusCode::OK, json!([]))
    );
    assert_eq!(
        get(&app, "/api/v1/node-pools", Some(ADMIN_TOKEN)).await.0,
        StatusCode::OK
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        get(&app, &path, Some(&restricted.token)).await,
        (
            StatusCode::OK,
            json!([
                {"node_pool":"default","node_name":"empty","available_bytes":0},
                {"node_pool":"default","node_name":"haixia","available_bytes":4_831_838_208_u64},
                {"node_pool":"project","node_name":"empty","available_bytes":2_147_483_648_u64}
            ])
        )
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn missing_or_unreachable_capacity_source_is_not_zero_free_space() {
    let (mut state, _, org, template) = fixture().await;
    let path = format!(
        "/api/v1/workspace-storage-capacities?organization_id={org}&template_id={template}"
    );
    let app = router(Arc::new(state.clone()));
    assert_eq!(
        get(&app, &path, Some(ADMIN_TOKEN)).await,
        (StatusCode::OK, json!([]))
    );
    state.set_kubernetes_client(kube::Client::new(
        tower::service_fn(|_: Request<kube::client::Body>| async {
            Err::<axum::response::Response, _>(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            ))
        }),
        "default",
    ));
    let app = router(Arc::new(state));
    assert_eq!(
        get(&app, &path, Some(ADMIN_TOKEN)).await,
        (StatusCode::OK, json!([]))
    );
}
