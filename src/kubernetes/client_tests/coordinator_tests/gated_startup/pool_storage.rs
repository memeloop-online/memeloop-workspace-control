use super::*;

const WORKLOAD: &str = "/statefulsets/w-8000000000000001";

fn pool_coordinator(mock: &Arc<GateMock>, class: &str) -> KubernetesCoordinator {
    coordinator(mock.clone())
        .with_shared_storage_class_by_node_pool(BTreeMap::from([
            ("compute".into(), class.into()),
            ("compute/worker-1".into(), "fast".into()),
            ("local-only".into(), class.into()),
        ]))
        .with_longhorn_storage_class_by_node_pool(BTreeMap::from([(
            "compute".into(),
            "replicated".into(),
        )]))
}

fn shared_workspace() -> Workspace {
    let mut ws = workspace(workspace_id());
    ws.node_pool = "compute".to_owned();
    ws.state = WorkspaceState::Provisioning;
    ws.template.storage_policy.temporary_storage_gib = 0;
    ws
}

#[tokio::test]
async fn new_shared_claims_use_the_selected_backend_pool_and_explicit_host() {
    for (pool, host, temporary, longhorn, expected) in [
        ("compute", None, 0, false, "project-quota"),
        ("compute", Some("worker-1"), 0, false, "fast"),
        ("compute", Some("worker-2"), 0, false, "project-quota"),
        ("other", Some("worker-1"), 0, false, "installation-default"),
        ("compute", None, 5, false, "installation-default"),
        ("compute", Some("worker-1"), 0, true, "replicated"),
        ("compute", None, 0, true, "replicated"),
        ("local-only", None, 0, true, "longhorn"),
        ("compute", None, 5, true, "longhorn"),
    ] {
        let mut ws = shared_workspace();
        ws.node_pool = pool.to_owned();
        ws.node_name = host.map(str::to_owned);
        ws.template.storage_policy.temporary_storage_gib = temporary;
        ws.template.storage_policy.use_longhorn = longhorn;
        let mock = Arc::new(GateMock::default());
        let mut coordinator = pool_coordinator(&mock, "project-quota");
        coordinator.builder.storage_class_name = Some("installation-default".to_owned());
        coordinator.reconcile(&ws).await.unwrap();
        let workload = mock.object(WORKLOAD).unwrap();
        let home = &workload["spec"]["volumeClaimTemplates"][0];
        assert_eq!(home["spec"]["storageClassName"], expected);
        assert_eq!(home["spec"]["resources"]["requests"]["storage"], "10Gi");
        assert_eq!(mock.object("-scratch").is_some(), temporary != 0);
    }
}

#[tokio::test]
async fn no_override_by_default_or_when_recreating_a_missing_workload_on_start() {
    for (state, longhorn, expected) in [
        (WorkspaceState::Provisioning, false, None),
        (WorkspaceState::Provisioning, true, Some("longhorn")),
        (WorkspaceState::Starting, false, None),
        (WorkspaceState::Starting, true, Some("longhorn")),
    ] {
        let mut ws = shared_workspace();
        ws.state = state;
        ws.template.storage_policy.use_longhorn = longhorn;
        let mock = Arc::new(GateMock::default());
        let client = if state == WorkspaceState::Provisioning {
            coordinator(mock.clone())
        } else {
            pool_coordinator(&mock, "new-pool-class")
        };
        client.reconcile(&ws).await.unwrap();
        let workload = mock.object(WORKLOAD).unwrap();
        let spec = &workload["spec"]["volumeClaimTemplates"][0]["spec"];
        assert_eq!(
            spec.get("storageClassName"),
            expected.map(Value::from).as_ref()
        );
    }
}

#[tokio::test]
async fn changed_pool_mapping_does_not_change_an_existing_template_on_update_or_restart() {
    let mut ws = shared_workspace();
    let mock = Arc::new(GateMock::default());
    pool_coordinator(&mock, "original")
        .reconcile(&ws)
        .await
        .unwrap();
    let updated = pool_coordinator(&mock, "replacement");
    for state in [WorkspaceState::Ready, WorkspaceState::Restarting] {
        ws.state = state;
        ws.generation += 1;
        updated.reconcile(&ws).await.unwrap();
        let workload = mock.object(WORKLOAD).unwrap();
        assert_eq!(
            workload["spec"]["volumeClaimTemplates"][0]["spec"]["storageClassName"],
            "original"
        );
    }
}

#[tokio::test]
async fn retained_claim_wins_when_the_stateful_set_is_missing() {
    for (state, phase, longhorn) in [
        (WorkspaceState::Provisioning, "Pending", false),
        (WorkspaceState::Starting, "Bound", false),
        (WorkspaceState::Provisioning, "Pending", true),
        (WorkspaceState::Starting, "Bound", true),
    ] {
        let mut ws = shared_workspace();
        ws.state = state;
        ws.template.storage_policy.use_longhorn = longhorn;
        let mock = Arc::new(GateMock::default());
        let coordinator = pool_coordinator(&mock, "replacement");
        let desired = coordinator.builder.build(&ws).unwrap().stateful_set;
        let template = &desired.spec.unwrap().volume_claim_templates.unwrap()[0];
        let name = coordinator
            .builder
            .runtime_names(&ws)
            .unwrap()
            .resources
            .data_pvc_ordinal_zero();
        let path = format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims/{name}",
            ws.runtime.namespace()
        );
        let claim = json!({
            "apiVersion":"v1", "kind":"PersistentVolumeClaim",
            "metadata":{"name":name,"uid":"retained","labels":template.metadata.labels},
            "spec":{"storageClassName":"retained-class"}, "status":{"phase":phase}
        });
        mock.objects.lock().unwrap().insert(path, claim.clone());
        coordinator.reconcile(&ws).await.unwrap();
        let workload = mock.object(WORKLOAD).unwrap();
        assert_eq!(
            workload["spec"]["volumeClaimTemplates"][0]["spec"]["storageClassName"],
            "retained-class"
        );
        assert_eq!(mock.object(&name), Some(claim));
    }
}

#[tokio::test]
async fn restart_uses_metadata_to_repair_home_labels_then_delete_the_stale_pod() {
    let (mut ws, workload, mut previous) = ready_pod_fixture();
    ws.state = WorkspaceState::Restarting;
    ws.generation += 1;
    previous["metadata"]["resourceVersion"] = json!("42");
    let mock = Arc::new(GateMock::default());
    let builder = coordinator(mock.clone()).builder;
    let names = builder.runtime_names(&ws).unwrap().resources;
    let ns = ws.runtime.namespace();
    let set = format!("/apis/apps/v1/namespaces/{ns}{WORKLOAD}");
    let base = format!("/api/v1/namespaces/{ns}");
    let claim = format!(
        "{base}/persistentvolumeclaims/{}",
        names.data_pvc_ordinal_zero()
    );
    let pod = format!("{base}/pods/{}", names.pod_ordinal_zero());
    let partial = |metadata: Value| {
        json!({
            "apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata","metadata":metadata
        })
    };
    mock.objects.lock().unwrap().extend([
        (set.clone(), workload),
        (
            claim.clone(),
            partial(json!({"labels":ownership_labels("public-a", ws.id)})),
        ),
        (pod.clone(), partial(previous["metadata"].take())),
    ]);
    let service = service_fn({
        let mock = mock.clone();
        let claim = claim.clone();
        let pod = pod.clone();
        move |request: Request<kube::client::Body>| {
            let path = request.uri().path();
            if path == claim || (path == pod && request.method() == Method::GET) {
                assert_eq!(
                    request.headers()["accept"],
                    "application/json;as=PartialObjectMetadata;g=meta.k8s.io;v=v1"
                );
                if request.method() == Method::PATCH {
                    assert_eq!(
                        request.headers()["content-type"],
                        "application/merge-patch+json"
                    );
                }
            }
            let mock = mock.clone();
            async move { Ok::<_, Infallible>(mock.respond(request).await) }
        }
    });
    KubernetesCoordinator::new(kube::Client::new(service, "default"), builder)
        .reconcile(&ws)
        .await
        .unwrap();
    let events = mock.events.lock().unwrap();
    let calls: Vec<_> = events
        .iter()
        .filter(|(method, path)| {
            method != "APPLIED"
                && (path == &claim || path == &pod || (path == &set && method == "PATCH"))
        })
        .map(|(method, path)| (method.as_str(), path.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            ("PATCH", set.as_str()),
            ("GET", claim.as_str()),
            ("PATCH", claim.as_str()),
            ("GET", pod.as_str()),
            ("DELETE", pod.as_str()),
        ]
    );
}

#[tokio::test]
async fn explicitly_bound_shared_home_never_gets_a_claim_template() {
    let mut ws = shared_workspace();
    bind_home(&mut ws, "bound-home");
    let mock = Arc::new(GateMock::default());
    let path = format!(
        "/api/v1/namespaces/{}/persistentvolumeclaims/bound-home",
        ws.runtime.namespace()
    );
    let claim = json!({
        "apiVersion":"v1", "kind":"PersistentVolumeClaim",
        "metadata":{"name":"bound-home","uid":"home-uid"},
        "spec":{"storageClassName":"original"},
        "status":{"phase":"Bound","capacity":{"storage":"10Gi"}}
    });
    mock.objects.lock().unwrap().insert(path, claim.clone());
    pool_coordinator(&mock, "replacement")
        .reconcile(&ws)
        .await
        .unwrap();
    let workload = mock.object(WORKLOAD).unwrap();
    assert!(workload["spec"].get("volumeClaimTemplates").is_none());
    assert_eq!(mock.object("bound-home"), Some(claim));
}
