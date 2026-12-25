use super::*;

const WORKLOAD: &str = "/statefulsets/w-8000000000000001";

fn pool_coordinator(mock: &Arc<GateMock>, class: &str) -> KubernetesCoordinator {
    coordinator(mock.clone()).with_shared_storage_class_by_node_pool(BTreeMap::from([(
        "compute".to_owned(),
        class.to_owned(),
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
async fn only_new_local_shared_claims_in_a_mapped_pool_use_the_override() {
    for (pool, temporary, longhorn, expected) in [
        ("compute", 0, false, "project-quota"),
        ("other", 0, false, "installation-default"),
        ("compute", 5, false, "installation-default"),
        ("compute", 0, true, "longhorn"),
    ] {
        let mut ws = shared_workspace();
        ws.node_pool = pool.to_owned();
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
    for state in [WorkspaceState::Provisioning, WorkspaceState::Starting] {
        let mut ws = shared_workspace();
        ws.state = state;
        let mock = Arc::new(GateMock::default());
        let client = if state == WorkspaceState::Provisioning {
            coordinator(mock.clone())
        } else {
            pool_coordinator(&mock, "new-pool-class")
        };
        client.reconcile(&ws).await.unwrap();
        let workload = mock.object(WORKLOAD).unwrap();
        let spec = &workload["spec"]["volumeClaimTemplates"][0]["spec"];
        assert!(spec.get("storageClassName").is_none());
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
    for (state, phase) in [
        (WorkspaceState::Provisioning, "Pending"),
        (WorkspaceState::Starting, "Bound"),
    ] {
        let mut ws = shared_workspace();
        ws.state = state;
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
