use super::*;

fn provisioning_workspace() -> Workspace {
    let mut workspace = workspace(workspace_id());
    workspace.state = WorkspaceState::Provisioning;
    workspace.template.cluster_access = true;
    workspace
}

fn prerequisite_paths(coordinator: &KubernetesCoordinator, workspace: &Workspace) -> Vec<String> {
    let names = coordinator
        .builder
        .runtime_names(workspace)
        .unwrap()
        .resources;
    let namespace = workspace.runtime.namespace();
    [
        ("secrets", names.ssh_identity_secret),
        ("configmaps", names.workspace_config),
        ("services", names.service),
    ]
    .into_iter()
    .map(|(kind, name)| format!("/api/v1/namespaces/{namespace}/{kind}/{name}"))
    .collect()
}

async fn wait_for_request(mock: &GateMock) {
    tokio::time::timeout(Duration::from_secs(3), mock.request_started.notified())
        .await
        .expect("the selected prerequisite request must be pending");
}

fn workload_patch_count(mock: &GateMock) -> usize {
    mock.patches
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.contains("/statefulsets/"))
        .count()
}

#[tokio::test]
async fn volumes_can_prepare_while_identity_or_service_writes_are_pending() {
    for index in 0..3 {
        let workspace = provisioning_workspace();
        let mock = Arc::new(GateMock::default());
        let coordinator = Arc::new(coordinator(mock.clone()));
        let held = prerequisite_paths(&coordinator, &workspace)[index].clone();
        *mock.hold_request.lock().unwrap() = Some((Method::PATCH, held.clone()));
        let task = tokio::spawn({
            let coordinator = coordinator.clone();
            let workspace = workspace.clone();
            async move { coordinator.reconcile(&workspace).await }
        });
        wait_for_request(&mock).await;
        wait_for_workload(&mock).await;
        assert_gated(&mock.object("/statefulsets/w-8000000000000001").unwrap());
        assert!(!mock.objects.lock().unwrap().contains_key(&held));
        assert!(mock.object("-startup-gate").is_none());
        assert_eq!(mock.approval_creates.load(Ordering::SeqCst), 0);
        // Admission identity and network isolation were established before the Pod template.
        let names = coordinator
            .builder
            .runtime_names(&workspace)
            .unwrap()
            .resources;
        assert!(
            mock.object(&format!("/serviceaccounts/{}", names.service_account))
                .is_some()
        );
        assert!(
            mock.object(&format!("/networkpolicies/{}", names.network_policy))
                .is_some()
        );
        mock.release_request.add_permits(1);
        task.await.unwrap().unwrap();
        assert!(mock.object("-startup-gate").is_some());
        let patches = mock.writes.lock().unwrap();
        let input_position = patches.iter().position(|(path, _)| path == &held).unwrap();
        let gate_position = patches
            .iter()
            .position(|(path, _)| path.ends_with("-startup-gate"))
            .unwrap();
        assert!(input_position < gate_position);
    }
}

#[tokio::test]
async fn access_and_isolation_must_finish_before_early_workload_creation() {
    for kind in ["serviceaccounts", "networkpolicies"] {
        let workspace = provisioning_workspace();
        let mock = Arc::new(GateMock::default());
        let coordinator = Arc::new(coordinator(mock.clone()));
        let names = coordinator
            .builder
            .runtime_names(&workspace)
            .unwrap()
            .resources;
        let name = if kind == "serviceaccounts" {
            names.service_account
        } else {
            names.network_policy
        };
        let prefix = if kind == "serviceaccounts" {
            "/api/v1"
        } else {
            "/apis/networking.k8s.io/v1"
        };
        let collection = format!(
            "{prefix}/namespaces/{}/{kind}",
            workspace.runtime.namespace()
        );
        let resource = format!("{collection}/{name}");
        let request = if kind == "networkpolicies" {
            (Method::POST, collection)
        } else {
            (Method::PATCH, resource.clone())
        };
        *mock.hold_request.lock().unwrap() = Some(request);
        let task = tokio::spawn({
            let coordinator = coordinator.clone();
            let workspace = workspace.clone();
            async move { coordinator.reconcile(&workspace).await }
        });
        wait_for_request(&mock).await;
        assert_eq!(workload_patch_count(&mock), 0);
        assert!(mock.object("-startup-gate").is_none());
        mock.release_request.add_permits(1);
        task.await.unwrap().unwrap();
        assert_eq!(workload_patch_count(&mock), 1);
        if kind == "networkpolicies" {
            assert!(
                !mock
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(
                        |(operation, path)| (operation == "GET" || operation == "PATCH")
                            && path == &resource
                    )
            );
        }
    }
}

#[tokio::test]
async fn a_foreign_network_policy_blocks_the_first_workload_without_modifying_it() {
    let workspace = provisioning_workspace();
    let mock = Arc::new(GateMock::default());
    let coordinator = coordinator(mock.clone());
    let names = coordinator
        .builder
        .runtime_names(&workspace)
        .unwrap()
        .resources;
    let policy = format!(
        "/apis/networking.k8s.io/v1/namespaces/{}/networkpolicies/{}",
        workspace.runtime.namespace(),
        names.network_policy,
    );
    let foreign = json!({"apiVersion":"v1", "kind":"PartialObjectMetadata", "metadata":{
        "labels":ownership_labels("another-installation", workspace.id)
    }});
    mock.objects
        .lock()
        .unwrap()
        .insert(policy.clone(), foreign.clone());

    let error = coordinator.reconcile(&workspace).await.unwrap_err();
    assert!(matches!(error, ReconcileError::Ownership(_)));
    assert_eq!(mock.objects.lock().unwrap().get(&policy), Some(&foreign));
    assert_eq!(workload_patch_count(&mock), 0);
    assert!(mock.object("-startup-gate").is_none());
}

#[tokio::test]
async fn a_late_input_failure_or_foreign_owner_never_approves_the_early_workload() {
    for (index, foreign) in
        (0..3).flat_map(|index| [false, true].map(move |foreign| (index, foreign)))
    {
        let workspace = provisioning_workspace();
        let mock = Arc::new(GateMock::default());
        let coordinator = Arc::new(coordinator(mock.clone()));
        let held = prerequisite_paths(&coordinator, &workspace)[index].clone();
        let method = if foreign { Method::GET } else { Method::PATCH };
        *mock.hold_request.lock().unwrap() = Some((method, held.clone()));
        let foreign_object = json!({"apiVersion":"v1", "kind":"PartialObjectMetadata", "metadata":{
            "labels":ownership_labels("another-installation", workspace.id)
        }});
        if foreign {
            mock.objects
                .lock()
                .unwrap()
                .insert(held.clone(), foreign_object.clone());
        } else {
            *mock.fail_suffix.lock().unwrap() = Some(held.clone());
        }
        let task = tokio::spawn({
            let coordinator = coordinator.clone();
            let workspace = workspace.clone();
            async move { coordinator.reconcile(&workspace).await }
        });
        wait_for_request(&mock).await;
        wait_for_workload(&mock).await;
        let before = mock.object("/statefulsets/w-8000000000000001").unwrap();
        assert_gated(&before);
        mock.release_request.add_permits(1);
        let error = task.await.unwrap().unwrap_err();
        if foreign {
            assert!(matches!(error, ReconcileError::Ownership(_)));
            assert_eq!(
                mock.objects.lock().unwrap().get(&held),
                Some(&foreign_object)
            );
        } else {
            assert!(matches!(error, ReconcileError::Kubernetes(_)));
        }
        assert!(mock.object("-startup-gate").is_none());
        assert_eq!(mock.approval_creates.load(Ordering::SeqCst), 0);
        assert_eq!(
            before,
            mock.object("/statefulsets/w-8000000000000001").unwrap()
        );
        if !foreign {
            *mock.hold_request.lock().unwrap() = None;
            *mock.fail_suffix.lock().unwrap() = None;
            coordinator.reconcile(&workspace).await.unwrap();
            assert!(mock.object("-startup-gate").is_some());
            assert_eq!(
                before["spec"]["template"],
                mock.object("/statefulsets/w-8000000000000001").unwrap()["spec"]["template"]
            );
        }
    }
}

#[tokio::test]
async fn previously_approved_workloads_wait_for_pending_inputs_before_being_applied_again() {
    let workspace = provisioning_workspace();
    let mock = Arc::new(GateMock::default());
    let coordinator = Arc::new(coordinator(mock.clone()));
    coordinator.reconcile(&workspace).await.unwrap();
    assert_eq!(workload_patch_count(&mock), 1);
    let before = mock.object("/statefulsets/w-8000000000000001").unwrap();
    let held = prerequisite_paths(&coordinator, &workspace)[0].clone();
    *mock.hold_request.lock().unwrap() = Some((Method::PATCH, held));
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let workspace = workspace.clone();
        async move { coordinator.reconcile(&workspace).await }
    });
    wait_for_request(&mock).await;
    assert_eq!(workload_patch_count(&mock), 1);
    mock.release_request.add_permits(1);
    task.await.unwrap().unwrap();
    assert_eq!(workload_patch_count(&mock), 2);
    assert_eq!(
        before["spec"]["template"],
        mock.object("/statefulsets/w-8000000000000001").unwrap()["spec"]["template"]
    );
}

#[tokio::test]
async fn stop_defers_only_host_key_and_bootstrap_until_the_next_start() {
    for initial in [WorkspaceState::Provisioning, WorkspaceState::Starting] {
        // Starting with no existing set also exercises the older ungated template.
        let mut workspace = provisioning_workspace();
        workspace.state = initial;
        let mock = Arc::new(GateMock::default());
        let coordinator = coordinator(mock.clone());
        coordinator.reconcile(&workspace).await.unwrap();
        let identity = &prerequisite_paths(&coordinator, &workspace)[..2];
        for (state, replicas) in [(WorkspaceState::Stopping, 0), (WorkspaceState::Starting, 1)] {
            workspace.state = state;
            workspace.generation += 1;
            mock.events.lock().unwrap().clear();
            coordinator.reconcile(&workspace).await.unwrap();
            let set = mock.object("/statefulsets/w-8000000000000001").unwrap();
            assert_eq!(set["spec"]["replicas"], replicas);
            let events = mock.events.lock().unwrap();
            let workload = events
                .iter()
                .position(|(op, path)| op == "PATCH" && path.contains("/statefulsets/"))
                .unwrap();
            for path in startup_prerequisite_paths(&coordinator.builder, &workspace) {
                if state == WorkspaceState::Stopping && identity.contains(&path) {
                    assert!(!events.iter().any(|(_, p)| p == &path), "{path}");
                } else {
                    assert!(
                        events[..workload]
                            .iter()
                            .any(|(op, p)| op == "APPLIED" && p == &path),
                        "{path}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn stop_still_requires_identity_before_recreating_a_workload_or_approval() {
    for missing in ["/statefulsets/w-8000000000000001", "-startup-gate"] {
        let mut workspace = provisioning_workspace();
        let mock = Arc::new(GateMock::default());
        let coordinator = coordinator(mock.clone());
        coordinator.reconcile(&workspace).await.unwrap();
        mock.objects
            .lock()
            .unwrap()
            .retain(|p, _| !p.ends_with(missing));
        *mock.fail_suffix.lock().unwrap() = Some("-ssh-identity".to_owned());
        workspace.state = WorkspaceState::Stopping;
        workspace.generation += 1;
        assert!(matches!(
            coordinator.reconcile(&workspace).await,
            Err(ReconcileError::Kubernetes(_))
        ));
        assert_eq!(workload_patch_count(&mock), 1);
        assert_eq!(mock.approval_creates.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn stop_leaves_foreign_identity_untouched_and_start_rejects_it_before_scale_up() {
    for index in 0..2 {
        let mut workspace = provisioning_workspace();
        let mock = Arc::new(GateMock::default());
        let coordinator = coordinator(mock.clone());
        coordinator.reconcile(&workspace).await.unwrap();
        let path = &prerequisite_paths(&coordinator, &workspace)[index];
        let mut foreign = mock.object(path).unwrap();
        foreign["metadata"]["labels"] = ownership_labels("another-installation", workspace.id);
        mock.objects
            .lock()
            .unwrap()
            .insert(path.clone(), foreign.clone());

        workspace.state = WorkspaceState::Stopping;
        workspace.generation += 1;
        coordinator.reconcile(&workspace).await.unwrap();
        workspace.state = WorkspaceState::Starting;
        workspace.generation += 1;
        assert!(matches!(
            coordinator.reconcile(&workspace).await,
            Err(ReconcileError::Ownership(_))
        ));
        assert_eq!(mock.object(path), Some(foreign));
        assert_eq!(workload_patch_count(&mock), 2);
    }
}

#[tokio::test]
async fn a_foreign_workload_is_not_adopted_for_early_volume_preparation() {
    let workspace = provisioning_workspace();
    let mock = Arc::new(GateMock::default());
    let coordinator = coordinator(mock.clone());
    let mut workload = coordinator.builder.build(&workspace).unwrap().stateful_set;
    workload.metadata.labels = Some(
        serde_json::from_value(ownership_labels("another-installation", workspace.id)).unwrap(),
    );
    let path = format!(
        "/apis/apps/v1/namespaces/{}/statefulsets/{}",
        workspace.runtime.namespace(),
        workload.metadata.name.as_ref().unwrap()
    );
    let foreign = serde_json::to_value(workload).unwrap();
    mock.objects.lock().unwrap().insert(path, foreign.clone());
    assert!(matches!(
        coordinator.reconcile(&workspace).await,
        Err(ReconcileError::Ownership(_))
    ));
    assert_eq!(workload_patch_count(&mock), 0);
    assert_eq!(
        foreign,
        mock.object("/statefulsets/w-8000000000000001").unwrap()
    );
    assert!(mock.object("-startup-gate").is_none());
}
