use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    http::{Method, StatusCode, Uri},
};
use serde_json::Value;
use tokio::{io::AsyncReadExt, net::TcpListener};

use super::*;

fn mock_coordinator(address: std::net::SocketAddr) -> KubernetesCoordinator {
    KubernetesCoordinator::new(
        crate::kubernetes::request_client(kube::Config::new(
            format!("http://{address}").parse().unwrap(),
        ))
        .unwrap(),
        crate::kubernetes::ResourceBuilder {
            installation_id: "move-observation".parse().unwrap(),
            ttyd_image: "example/ttyd:1".to_owned(),
            buildkit_image: "moby/buildkit:test".to_owned(),
            gpu_by_node: Default::default(),
            ttyd_mtls: None,
            higress_namespace: "higress-system".to_owned(),
            higress_pod_labels: BTreeMap::new(),
            higress_source_cidrs: Vec::new(),
            internet_egress: None,
            jump_host_namespace: "access".to_owned(),
            jump_host_pod_labels: BTreeMap::new(),
            storage_class_name: None,
            scratch_storage_class_name: Some("local-nvme-scratch".to_owned()),
            web_shell_domain: None,
            port_mapping_domain: None,
            higress_gateway_name: "higress".to_owned(),
            higress_https_section_name: "https".to_owned(),
            internal_ssh_node_port_enabled: false,
            internal_ssh_via_jump: false,
        },
    )
}

#[tokio::test]
async fn reclaim_accepts_completed_growth_only_on_the_verified_destination() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator = mock_coordinator(listener.local_addr().unwrap());
    let mut workspace = super::super::super::tests::workspace();
    let mut op = operation(false);
    op.workspace_id = workspace.id;
    op.phase = crate::storage::StorageShrinkPhase::Reclaiming;
    op.switched = true;
    op.sources_retained = true;
    op.home.target_gib = Some(10);
    op.home.verified = true;
    let source_uid = Uuid::now_v7();
    op.home.source.as_mut().unwrap().claim_uid = source_uid.to_string();
    workspace.home_volume_binding = op.home.destination.clone();
    workspace.home_volume_binding.as_mut().unwrap().capacity_gib = 15;

    let namespace = workspace.runtime.namespace();
    let core = format!("/api/v1/namespaces/{namespace}");
    let labels = coordinator.builder.labels(workspace.id);
    // Neither the original StorageClass nor a controller for it is required.
    let mut objects = BTreeMap::from([(
        format!("{core}/pods"),
        json!({"apiVersion":"v1","kind":"PodList","metadata":{},"items":[]}),
    )]);
    for (binding, size, identity) in [
        (&op.home.source, "10Gi", &mut op.home.source_volume),
        (
            &op.home.destination,
            "15Gi",
            &mut op.home.destination_volume,
        ),
    ] {
        let binding = binding.as_ref().unwrap();
        let name = &binding.claim_name;
        let uid = &binding.claim_uid;
        let record = StorageVolumeIdentity {
            pv_name: format!("pv-{name}"),
            pv_uid: format!("pv-uid-{name}"),
            csi_driver: "topolvm.io".into(),
            csi_volume_handle: format!("lv-{name}"),
            storage_class_name: "thin".into(),
            longhorn_namespace: None,
            longhorn_volume_uid: None,
        };
        objects.insert(format!("{core}/persistentvolumeclaims/{name}"), json!({
            "apiVersion":"v1","kind":"PersistentVolumeClaim",
            "metadata":{"name":name,"uid":uid,"namespace":namespace,"labels":labels,"resourceVersion":"7"},
            "spec":{"volumeName":record.pv_name,"storageClassName":"thin","resources":{"requests":{"storage":size}}},
            "status":{"phase":"Bound","capacity":{"storage":size}}
        }));
        objects.insert(
            format!("/api/v1/persistentvolumes/{}", record.pv_name),
            json!({
                "metadata":{"name":record.pv_name,"uid":record.pv_uid},
                "spec":{"storageClassName":"thin","persistentVolumeReclaimPolicy":"Delete",
                    "claimRef":{"namespace":namespace,"name":name,"uid":uid},
                    "csi":{"driver":"topolvm.io","volumeHandle":record.csi_volume_handle}}
            }),
        );
        *identity = Some(record);
    }

    let objects = Arc::new(Mutex::new(objects));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().fallback({
        let objects = objects.clone();
        let writes = writes.clone();
        move |method: Method, uri: Uri, body: axum::body::Bytes| {
            assert!(!uri.path().contains("/storageclasses/"));
            if method != Method::GET {
                let params: Value = serde_json::from_slice(&body).unwrap();
                writes.lock().unwrap().push((
                    method,
                    uri.path().to_owned(),
                    params["preconditions"].clone(),
                ));
            }
            let object = objects.lock().unwrap()[uri.path()].clone();
            async move { Json(object) }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    for change in [
        "smaller",
        "uid",
        "pv",
        "csi",
        "missing",
        "source",
        "unconfirmed",
    ] {
        let mut changed = op.clone();
        let mut current = workspace.clone();
        let home = &mut changed.home;
        match change {
            "smaller" => {
                home.target_gib = Some(16);
                home.destination.as_mut().unwrap().capacity_gib = 16;
            }
            "uid" => home.destination.as_mut().unwrap().claim_uid = "other".into(),
            "pv" => home.destination_volume.as_mut().unwrap().pv_uid = "other".into(),
            "csi" => home.destination_volume.as_mut().unwrap().csi_volume_handle = "other".into(),
            "missing" => home.destination_volume = None,
            "source" => home.source_volume.as_mut().unwrap().pv_uid = "other".into(),
            "unconfirmed" => current.home_volume_binding.as_mut().unwrap().capacity_gib = 16,
            _ => unreachable!(),
        }
        assert!(
            coordinator
                .reclaim_shrink_sources(&current, &changed)
                .await
                .is_err(),
            "{change}"
        );
        assert!(writes.lock().unwrap().is_empty(), "{change}");
    }
    let expected = (
        Method::DELETE,
        format!("{core}/persistentvolumeclaims/home-source"),
        json!({"uid":source_uid,"resourceVersion":"7"}),
    );
    let destination = format!("{core}/persistentvolumeclaims/home-destination");
    for applied in ["14Gi", "15Gi", "16Gi"] {
        objects.lock().unwrap().get_mut(&destination).unwrap()["status"]["capacity"]["storage"] =
            json!(applied);
        let result = coordinator.reclaim_shrink_sources(&workspace, &op).await;
        if applied == "14Gi" {
            assert!(result.is_err());
            assert!(writes.lock().unwrap().is_empty());
        } else {
            assert!(!result.unwrap());
            assert_eq!(
                std::mem::take(&mut *writes.lock().unwrap()),
                std::slice::from_ref(&expected)
            );
        }
    }

    // A single shared source moves to one retained, non-CSI project PV.
    let mut project = op;
    let uid = Uuid::now_v7();
    project.request.home_gib = project.home.target_gib;
    project.request.move_to.as_mut().unwrap().local_project =
        Some(crate::storage::LocalProjectTarget {
            source_home_uid: source_uid.to_string(),
            source_temporary_uid: Some(source_uid.to_string()),
            discard_temporary: true,
            claim_name: "shared".into(),
            claim_uid: uid.to_string(),
            pv_name: "local".into(),
            pv_uid: "pv-uid".into(),
            path: "/projects/a".into(),
        });
    let shared = project.home.destination.as_mut().unwrap();
    shared.claim_name = "shared".into();
    shared.claim_uid = uid.to_string();
    project.home.destination_volume = None;
    project.temporary = project.home.clone();
    project.temporary.verified = false;
    workspace.home_volume_binding = project.home.destination.clone();
    workspace.home_volume_binding.as_mut().unwrap().capacity_gib = 15;
    {
        let mut objects = objects.lock().unwrap();
        objects.insert(
            format!("{core}/persistentvolumeclaims/shared"),
            json!({
                "metadata":{"name":"shared","uid":uid,"namespace":namespace,"labels":labels},
                "spec":{"volumeName":"local","resources":{"requests":{"storage":"15Gi"}}},
                "status":{"phase":"Bound","capacity":{"storage":"16Gi"}}
            }),
        );
        objects.insert(
            "/api/v1/persistentvolumes/local".into(),
            json!({
                "metadata":{"name":"local","uid":"pv-uid"}, "status":{"phase":"Bound"},
                "spec":{"local":{"path":"/projects/a"},"persistentVolumeReclaimPolicy":"Retain",
                    "capacity":{"storage":"16Gi"},
                    "claimRef":{"namespace":namespace,"name":"shared","uid":uid},
                    "nodeAffinity":{"required":{"nodeSelectorTerms":[{"matchExpressions":[
                        {"key":"kubernetes.io/hostname","operator":"In","values":["chenhouse"]}
                    ]}]}}
                }
            }),
        );
    }
    assert!(
        coordinator
            .reclaim_shrink_sources(&workspace, &project)
            .await
            .is_err()
    );
    workspace.scratch_volume_binding = workspace.home_volume_binding.clone();
    assert!(writes.lock().unwrap().is_empty());
    assert!(
        !coordinator
            .reclaim_shrink_sources(&workspace, &project)
            .await
            .unwrap()
    );
    assert_eq!(
        std::mem::take(&mut *writes.lock().unwrap()),
        std::slice::from_ref(&expected)
    );
    // The stopped, independent Home has no second source to look up or delete.
    project.original_temporary_storage_gib = 10;
    project.temporary.source = None;
    project.temporary.source_volume = None;
    project
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap()
        .source_temporary_uid = None;
    assert!(
        !coordinator
            .reclaim_shrink_sources(&workspace, &project)
            .await
            .unwrap()
    );
    assert_eq!(std::mem::take(&mut *writes.lock().unwrap()), [expected]);
    objects
        .lock()
        .unwrap()
        .get_mut("/api/v1/persistentvolumes/local")
        .unwrap()["metadata"]["uid"] = json!("other");
    assert!(
        coordinator
            .reclaim_shrink_sources(&workspace, &project)
            .await
            .is_err()
    );
    assert!(writes.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn project_probe_retry_requires_a_failed_pod_and_the_original_pair() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator = mock_coordinator(listener.local_addr().unwrap());
    let workspace = super::super::super::tests::workspace();
    let mut op = online_project_operation();
    op.workspace_id = workspace.id;
    op.project_idmap_max = None;
    let source = project_ids::probe_name(&op, false);
    let target = project_ids::probe_name(&op, true);
    let mut labels = coordinator.builder.labels(workspace.id);
    labels.insert(OPERATION_LABEL.into(), op.id.to_string());
    let mut pods = BTreeMap::new();
    for (name, phase) in [(&source, "Succeeded"), (&target, "Failed")] {
        let uid = format!("uid-{name}");
        pods.insert(
            name.clone(),
            json!({
                "metadata": {"name": name, "uid": uid, "namespace": workspace.runtime.namespace(),
                             "labels": labels, "resourceVersion": "7"},
                "status": {"phase": phase}
            }),
        );
        op.helper_pod_uids.insert(name.clone(), uid);
    }
    let pods = Arc::new(Mutex::new(pods));
    let live = pods.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri| {
        assert_eq!(method, Method::GET);
        let name = uri.path().rsplit('/').next().unwrap();
        let pod = live.lock().unwrap()[name].clone();
        async move { Json(pod) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let failed = async |op: &StorageShrinkOperation| {
        coordinator
            .failed_delta_helper(&workspace, op)
            .await
            .unwrap()
    };
    assert!(failed(&op).await);
    for name in [&target, &source] {
        let mut stale = op.clone();
        stale
            .helper_pod_uids
            .insert(name.clone(), "replaced".into());
        assert!(!failed(&stale).await);
    }
    let mut completed = op.clone();
    completed.project_idmap_max = Some(65535);
    assert!(!failed(&completed).await);
    for phase in ["Pending", "Running", "Succeeded"] {
        pods.lock().unwrap().get_mut(&target).unwrap()["status"]["phase"] = json!(phase);
        assert!(!failed(&op).await);
    }
    pods.lock().unwrap().get_mut(&source).unwrap()["status"]["phase"] = json!("Failed");
    assert!(failed(&op).await);
    server.abort();
}

#[tokio::test]
async fn project_seed_recovers_only_the_exact_importer_after_create_before_save() {
    use super::super::super::move_manifests::{DeltaVolume, delta_move_pod, delta_move_policy};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator = mock_coordinator(listener.local_addr().unwrap());
    let workspace = super::super::super::tests::workspace();
    let mut op = online_project_operation();
    op.workspace_id = workspace.id;
    let seed = KubernetesCoordinator::seed_view(&op).unwrap();
    let role = DeltaVolume::Home;
    let name = role.resource_name(&seed, Side::Import);
    let image = "example/move:fixture";
    let mut metadata = coordinator.move_metadata(&workspace, &seed, Side::Import);
    metadata.uid = Some("policy-uid".into());
    let policy = delta_move_policy(&seed, Side::Import, metadata.clone(), role).unwrap();
    let path = format!(
        "/apis/networking.k8s.io/v1/namespaces/{}/networkpolicies/{name}",
        workspace.runtime.namespace()
    );
    let router = Router::new().fallback(move |method: Method, uri: Uri| {
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), path);
        let policy = policy.clone();
        async move { Json(policy) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    metadata.uid = Some("live-uid".into());
    let pod = delta_move_pod(
        &seed,
        metadata,
        &MovePod {
            side: Side::Import,
            node: "chenhouse",
            image,
            peer_ip: None,
            seed: true,
        },
        role,
        false,
    )
    .unwrap();
    let recovery = Some((&seed, image));
    assert!(
        coordinator
            .check_project_consumers(&workspace, &op, None, vec![pod.clone()])
            .await
            .is_err()
    );
    let pins = coordinator
        .check_project_consumers(&workspace, &op, recovery, vec![pod.clone()])
        .await
        .unwrap();
    assert_eq!(pins, BTreeMap::from([(name, "live-uid".to_owned())]));
    assert!(op.helper_pod_uids.is_empty());
    // A controller upgrade must also recover the previous full-proof importer.
    let mut unflagged_importer = pod.clone();
    unflagged_importer.spec.as_mut().unwrap().containers[0]
        .env
        .as_mut()
        .unwrap()
        .retain(|v| v.name != "MWC_MOVE_SEED");
    assert_eq!(
        coordinator
            .check_project_consumers(&workspace, &op, recovery, vec![unflagged_importer])
            .await
            .unwrap(),
        pins
    );
    for (pointer, value) in [
        ("/metadata/name".to_owned(), json!("staging")),
        ("/metadata/uid".to_owned(), Value::Null),
        (
            format!("/metadata/labels/{}", WORKSPACE_ID_LABEL.replace('/', "~1")),
            json!("other"),
        ),
        (
            format!("/metadata/labels/{}", OPERATION_LABEL.replace('/', "~1")),
            json!("other"),
        ),
        ("/spec/hostUsers".into(), json!(true)),
        ("/spec/containers/0/env/1/value".into(), json!("0")),
        ("/spec/containers/0/args/3".into(), json!("uid-home-source")),
        (
            "/spec/containers/0/volumeMounts/2/subPath".into(),
            json!("temporary"),
        ),
        ("/spec/containers/0/image".into(), json!("other")),
    ] {
        let mut changed = json!(pod);
        *changed.pointer_mut(&pointer).unwrap() = value;
        let changed = serde_json::from_value(changed).unwrap();
        assert!(
            coordinator
                .check_project_consumers(&workspace, &op, recovery, vec![changed])
                .await
                .is_err(),
            "{pointer}"
        );
    }
    op.helper_pod_uids = pins;
    let persisted = KubernetesCoordinator::seed_view(&op).unwrap();
    let mut replaced = pod.clone();
    replaced.metadata.uid = Some("replacement".into());
    assert!(
        coordinator
            .check_project_consumers(&workspace, &op, Some((&persisted, image)), vec![replaced])
            .await
            .is_err()
    );
    assert!(
        coordinator
            .check_project_consumers(&workspace, &op, None, vec![pod])
            .await
            .unwrap()
            .is_empty()
    );
    server.abort();
}

#[tokio::test]
async fn quick_seed_rejects_source_aliases_and_replaced_claims_on_retry_and_cleanup() {
    use super::super::super::move_seed_claims::seed_claim_name;
    use crate::storage::StorageShrinkPhase;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator = mock_coordinator(listener.local_addr().unwrap());
    let workspace = super::super::super::tests::workspace();
    let mut op = online_project_operation();
    op.workspace_id = workspace.id;
    op.phase = StorageShrinkPhase::Copying;
    op.move_seed_complete = true;
    op.home.source_volume = Some(StorageVolumeIdentity {
        pv_name: "original".into(),
        pv_uid: "original-uid".into(),
        csi_driver: "topolvm.io".into(),
        csi_volume_handle: "original-lv".into(),
        storage_class_name: "local".into(),
        longhorn_volume_uid: None,
        longhorn_namespace: None,
    });
    let name = seed_claim_name(&op, "home");
    op.move_seeds.get_mut("home").unwrap().claim_name = name.clone();
    let seed = &op.move_seeds["home"];
    let mut labels = coordinator.builder.labels(workspace.id);
    labels.insert(OPERATION_LABEL.into(), op.id.to_string());
    labels.insert(STORAGE_ROLE_LABEL.into(), "move-seed".into());
    let claim = Arc::new(Mutex::new(json!({
        "metadata": {"name": name, "namespace": seed.namespace, "uid": seed.claim_uid,
            "labels": labels, "annotations": {"workspace.memeloop.dev/move-seed-source-uid": "uid-home-source"}},
        "spec": {"storageClassName": "local", "volumeMode": "Filesystem", "volumeName": "clone",
            "dataSource": {"kind": "PersistentVolumeClaim", "name": "home-source"},
            "resources": {"requests": {"storage": "10Gi"}}},
        "status": {"phase": "Bound", "capacity": {"storage": "10Gi"}}
    })));
    let pv = json!({
        "metadata": {"name": "clone", "uid": "clone-uid"},
        "spec": {"storageClassName": "local", "csi": {"driver": "topolvm.io", "volumeHandle": "clone-lv"},
            "claimRef": {"namespace": seed.namespace, "name": name, "uid": seed.claim_uid}}
    });
    let fault = Arc::new(Mutex::new(None::<(&str, StatusCode)>));
    let router = Router::new().fallback({
        let claim = claim.clone();
        let fault = fault.clone();
        move |method: Method, uri: Uri| {
            assert_eq!(method, Method::GET);
            let response = match uri.path() {
                "/api/v1/persistentvolumes/clone" => pv.clone(),
                "/apis/storage.k8s.io/v1/storageclasses/local" => {
                    json!({"metadata":{"name":"local"},"provisioner":"topolvm.io"})
                }
                path if path.ends_with(&name) => claim.lock().unwrap().clone(),
                path => panic!("unexpected seed lookup: {path}"),
            };
            let failed = fault
                .lock()
                .unwrap()
                .filter(|&(path, _)| uri.path().contains(path));
            async move {
                if let Some((_, status)) = failed {
                    let error = json!({
                        "status": "Failure", "message": "lookup failed", "reason": "Test",
                        "code": status.as_u16()
                    });
                    (status, Json(error))
                } else {
                    (StatusCode::OK, Json(response))
                }
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    op.error = Some("interrupted".into());
    assert!(op.move_paused());
    let mut op: StorageShrinkOperation = serde_json::from_value(json!(op)).unwrap();
    op.error = None;
    assert!(op.uses_project_seed());
    let observe = |mounted| coordinator.observe_quick_seed(&workspace, &op, "home", mounted);
    assert!(observe(false).await.unwrap());
    assert!(observe(true).await.unwrap());
    *fault.lock().unwrap() = Some(("/persistentvolumes/", StatusCode::NOT_FOUND));
    assert!(matches!(observe(false).await, Err(MoveError::Observe(_))));
    *fault.lock().unwrap() = Some(("/persistentvolumeclaims/", StatusCode::SERVICE_UNAVAILABLE));
    assert!(observe(false).await.unwrap_err().retryable_observation());
    *fault.lock().unwrap() = Some(("/persistentvolumeclaims/", StatusCode::NOT_FOUND));
    // The old controller's missing clone permits a plain QUICK exporter.
    // The very same 404 invalidates a receipt from a mounted exporter.
    assert!(!observe(false).await.unwrap());
    assert!(matches!(observe(true).await, Err(MoveError::QuickSeedLost)));
    assert!(!observe(false).await.unwrap());
    *fault.lock().unwrap() = None;
    let mut aliased = op.clone();
    aliased
        .home
        .source_volume
        .as_mut()
        .unwrap()
        .csi_volume_handle = "clone-lv".into();
    assert!(matches!(
        coordinator
            .observe_quick_seed(&workspace, &aliased, "home", false)
            .await,
        Err(MoveError::Fail(_))
    ));
    // PVC protection can leave the mounted clone Terminating rather than 404.
    claim.lock().unwrap()["metadata"]["deletionTimestamp"] = json!("2026-12-26T00:00:00Z");
    assert!(matches!(observe(true).await, Err(MoveError::QuickSeedLost)));
    // After resetting a Pending or completed exporter, a replacement can
    // use the conservative path even while PVC protection is clearing.
    assert!(!observe(false).await.unwrap());
    assert!(matches!(
        coordinator
            .observe_quick_seed(&workspace, &aliased, "home", true)
            .await,
        Err(MoveError::Fail(_))
    ));
    claim.lock().unwrap()["metadata"]["labels"][OPERATION_LABEL] = json!("foreign");
    assert!(matches!(observe(true).await, Err(MoveError::Fail(_))));
    claim.lock().unwrap()["metadata"]["labels"][OPERATION_LABEL] = json!(op.id);
    claim.lock().unwrap()["metadata"]["uid"] = json!("replaced");
    assert!(matches!(observe(false).await, Err(MoveError::Fail(_))));
    assert!(matches!(observe(true).await, Err(MoveError::Fail(_))));
    claim.lock().unwrap()["metadata"]["deletionTimestamp"] = Value::Null;
    assert!(matches!(observe(true).await, Err(MoveError::Fail(_))));
    op.phase = StorageShrinkPhase::RollingBack;
    assert!(op.uses_project_seed());
    assert!(
        coordinator
            .remove_move_seed_claim(&workspace, &op, "home")
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn failed_move_cleanup_waits_for_binding_and_only_deletes_the_pinned_replacement() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator = mock_coordinator(listener.local_addr().unwrap());
    let mut workspace = super::super::super::tests::workspace();
    let mut op = operation(false);
    op.workspace_id = workspace.id;
    let destination = op.home.destination.as_ref().unwrap();
    let mut labels = coordinator.builder.labels(workspace.id);
    labels.insert(OPERATION_LABEL.into(), op.id.to_string());
    let claim = Arc::new(Mutex::new(json!({
        "apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"namespace": destination.namespace, "name": destination.claim_name,
            "uid": destination.claim_uid, "resourceVersion": "42", "labels": labels},
        "spec": {"volumeName": "just-bound"}
    })));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().fallback({
        let claim = claim.clone();
        let requests = requests.clone();
        move |method: Method, uri: Uri, body: axum::body::Bytes| {
            let path = uri.path();
            let payload = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            requests
                .lock()
                .unwrap()
                .push((method, path.to_owned(), payload));
            let response = if path.ends_with("/pods") {
                json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": []})
            } else {
                claim.lock().unwrap().clone()
            };
            async move { Json(response) }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // A failed move may already have switched. Neither active mount can be deleted.
    for home in [true, false] {
        workspace.home_volume_binding = home.then(|| destination.clone());
        workspace.scratch_volume_binding = (!home).then(|| destination.clone());
        let error = coordinator
            .clean_failed_move_destinations(&workspace, &op)
            .await
            .unwrap_err();
        assert!(error.contains("workspace references the replacement claim"));
    }
    assert!(requests.lock().unwrap().is_empty());

    workspace.home_volume_binding = op.home.source.clone();
    workspace.scratch_volume_binding = None;
    let cleanup = || coordinator.clean_failed_move_destinations(&workspace, &op);
    // Binding won the race with cleanup: wait for durable PV identity capture.
    assert!(!cleanup().await.unwrap());
    {
        let mut pvc = claim.lock().unwrap();
        pvc["spec"] = json!({});
        pvc["metadata"]["uid"] = json!("recreated");
    }
    assert!(cleanup().await.unwrap_err().contains("ownership changed"));
    claim.lock().unwrap()["metadata"]["uid"] = json!(destination.claim_uid);
    // A successful DELETE is not yet proof that the claim has disappeared.
    assert!(!cleanup().await.unwrap());
    server.abort();
    let requests = requests.lock().unwrap();
    let core = format!("/api/v1/namespaces/{}", workspace.runtime.namespace());
    let pvc = format!("{core}/persistentvolumeclaims/{}", destination.claim_name);
    assert_eq!(requests.len(), 5);
    for request in &requests[..3] {
        assert_eq!(request.0, Method::GET);
        assert_eq!(request.1, pvc);
    }
    assert_eq!(requests[3].0, Method::GET);
    assert_eq!(requests[3].1, format!("{core}/pods"));
    assert_eq!(requests[4].0, Method::DELETE);
    assert_eq!(requests[4].1, pvc);
    assert_eq!(
        requests[4].2["preconditions"],
        json!({"uid": destination.claim_uid, "resourceVersion": "42"})
    );
}

#[tokio::test]
async fn interrupted_policy_read_can_resume_copying_with_the_same_helper_proofs() {
    use crate::storage::StorageShrinkPhase;

    let workspace = super::super::super::tests::workspace();
    let mut operation = operation(true);
    operation.workspace_id = workspace.id;
    operation.phase = StorageShrinkPhase::Copying;
    let namespace = workspace.runtime.namespace();
    let core = format!("/api/v1/namespaces/{namespace}");
    let networking = format!("/apis/networking.k8s.io/v1/namespaces/{namespace}/networkpolicies");
    let import_policy = format!("{networking}/{}", Side::Import.resource_name(&operation));
    let calls = Arc::new(AtomicUsize::new(0));
    let destination_claim_reads = Arc::new(AtomicUsize::new(0));
    let objects = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
    let router = Router::new().fallback({
        let objects = objects.clone();
        let calls = calls.clone();
        let destination_claim_reads = destination_claim_reads.clone();
        move |method: Method, uri: Uri| {
            assert_eq!(method, Method::GET, "must not recreate either helper");
            let path = uri.path();
            if path == import_policy {
                calls.fetch_add(1, Ordering::Relaxed);
            }
            if path.contains("/persistentvolumeclaims/") && path.ends_with("-destination") {
                destination_claim_reads.fetch_add(1, Ordering::Relaxed);
            }
            let object = objects.lock().unwrap()[path].clone();
            async move { Json(object) }
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Accept the first GET and close before sending any response headers.
        let (mut interrupted, _) = listener.accept().await.unwrap();
        let mut request = [0; 8192];
        assert!(interrupted.read(&mut request).await.unwrap() > 0);
        drop(interrupted);
        axum::serve(listener, router).await.unwrap();
    });
    let coordinator = mock_coordinator(address);
    let image = "example/move:fixture";
    let peer = "10.10.0.11".parse().unwrap();
    {
        let mut responses = objects.lock().unwrap();
        for (side, node) in [(Side::Import, "chenhouse"), (Side::Export, "westlake")] {
            let mut metadata = coordinator.move_metadata(&workspace, &operation, side);
            let name = side.resource_name(&operation);
            let uid = format!("{}-uid", side.name());
            metadata.uid = Some(uid.clone());
            operation.helper_pod_uids.insert(name.clone(), uid);
            let policy = move_policy(&operation, side, metadata.clone()).unwrap();
            responses.insert(format!("{networking}/{name}"), json!(policy));
            let mut pod = move_pod(
                &operation,
                metadata,
                &MovePod {
                    side,
                    node,
                    peer_ip: (side == Side::Export).then_some(peer),
                    image,
                    seed: false,
                },
            )
            .unwrap();
            pod.spec.as_mut().unwrap().node_name = Some(node.to_owned());
            let checksum = |role| if role == "home" { "a" } else { "b" }.repeat(64);
            let volumes: BTreeMap<_, _> = selected_volumes(&operation)
                .map(|(role, volume)| {
                    (
                        role,
                        json!({"claim_uid": side_binding(side, volume).unwrap().claim_uid,
                    "entries": 7, "sha256": checksum(role)}),
                    )
                })
                .collect();
            let proof =
                json!({"operation_id": operation.id, "role": side.name(), "volumes": volumes});
            pod.status = Some(serde_json::from_value(json!({"phase": "Succeeded", "containerStatuses": [{
                "name": "migrate", "image": image, "imageID": "fixture", "ready": false, "restartCount": 0,
                "state": {"terminated": {"exitCode": 0, "message": proof.to_string()}}
            }]})).unwrap());
            responses.insert(format!("{core}/pods/{name}"), json!(pod));
        }
        let mut labels = coordinator.builder.labels(workspace.id);
        labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
        for (role, volume) in [
            ("home", &mut operation.home),
            ("temporary", &mut operation.temporary),
        ] {
            for (binding, identity, side, node) in [
                (
                    &volume.source,
                    &mut volume.source_volume,
                    "source",
                    "westlake",
                ),
                (
                    &volume.destination,
                    &mut volume.destination_volume,
                    "destination",
                    "chenhouse",
                ),
            ] {
                let binding = binding.as_ref().unwrap();
                let record = StorageVolumeIdentity {
                    pv_name: format!("{role}-{side}-pv"),
                    pv_uid: format!("{role}-{side}-pv-uid"),
                    csi_driver: "topolvm.io".to_owned(),
                    csi_volume_handle: format!("{role}-{side}-lv"),
                    storage_class_name: "local".to_owned(),
                    longhorn_volume_uid: None,
                    longhorn_namespace: None,
                };
                responses.insert(format!("{core}/persistentvolumeclaims/{}", binding.claim_name), json!({
                    "metadata": {"name": binding.claim_name, "namespace": namespace, "uid": binding.claim_uid, "labels": labels},
                    "spec": {"volumeName": record.pv_name, "resources": {"requests": {"storage": "10Gi"}}},
                    "status": {"phase": "Bound", "capacity": {"storage": "10Gi"}}
                }));
                responses.insert(format!("/api/v1/persistentvolumes/{}", record.pv_name), json!({
                    "metadata": {"name": record.pv_name, "uid": record.pv_uid},
                    "spec": {"storageClassName": record.storage_class_name,
                        "csi": {"driver": record.csi_driver, "volumeHandle": record.csi_volume_handle},
                        "claimRef": {"namespace": namespace, "name": binding.claim_name, "uid": binding.claim_uid},
                        "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [{
                            "key": "topology.topolvm.io/node", "operator": "In", "values": [node]
                        }]}]}}}
                }));
                *identity = Some(record);
            }
        }
    }
    let helpers = operation.helper_pod_uids.clone();
    let deadline_epoch = operation.updated_at;
    let error = tokio::time::timeout(
        Duration::from_secs(4),
        coordinator.reconcile_move_copy(&workspace, &mut operation, image, CopyPass::Final),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.retryable_observation());
    assert_eq!(operation.phase, StorageShrinkPhase::Copying);
    assert_eq!(operation.updated_at, deadline_epoch);
    assert!(!operation.home.verified);
    assert!(
        coordinator
            .reconcile_move_copy(&workspace, &mut operation, image, CopyPass::Final)
            .await
            .unwrap()
    );
    assert_eq!(operation.helper_pod_uids, helpers);
    assert_eq!(operation.home.digest, Some("a".repeat(64)));
    assert_eq!(operation.temporary.digest, Some("b".repeat(64)));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    operation.phase = StorageShrinkPhase::Switching;
    coordinator
        .observe_move_destination_bindings(&workspace, &operation)
        .await
        .unwrap();
    assert_eq!(destination_claim_reads.load(Ordering::Relaxed), 2);
    // Both proofs still match. A fresh read must catch a changed scratch PV
    // placement independently of the already verified Home volume.
    objects
        .lock()
        .unwrap()
        .get_mut("/api/v1/persistentvolumes/temporary-destination-pv")
        .unwrap()["spec"]["nodeAffinity"]["required"]["nodeSelectorTerms"][0]["matchExpressions"]
        [0]["values"] = json!(["westlake"]);
    let error = coordinator
        .observe_move_destination_bindings(&workspace, &operation)
        .await
        .unwrap_err();
    assert!(!error.retryable_observation());
    assert_eq!(
        error.to_string(),
        "replacement volume no longer belongs to the selected node"
    );
    assert_eq!(destination_claim_reads.load(Ordering::Relaxed), 4);
    objects
        .lock()
        .unwrap()
        .get_mut(&format!("{core}/persistentvolumeclaims/home-destination"))
        .unwrap()["metadata"]["labels"][OPERATION_LABEL] = json!("another-operation");
    assert_eq!(
        coordinator
            .observe_move_destination_bindings(&workspace, &operation)
            .await
            .unwrap_err()
            .to_string(),
        "replacement claim belongs to another operation"
    );
    server.abort();
}

#[test]
fn denied_exporter_write_preserves_http_status_without_admission_details() {
    let status = serde_json::from_value(json!({
        "status": "Failure", "code": 403, "reason": "Forbidden", "message": "private diagnostic"
    }))
    .unwrap();
    let error = MoveError::Write(kube::Error::Api(Box::new(status)));
    assert!(!error.retryable_observation());
    assert_eq!(
        error.to_string(),
        "Kubernetes storage move write failed (HTTP 403)"
    );
}

#[test]
fn only_transient_observation_errors_can_defer_rollback() {
    let disconnect = || kube::Error::Service("client error (SendRequest)".into());
    assert!(MoveError::Observe(disconnect()).retryable_observation());
    assert!(!MoveError::Write(disconnect()).retryable_observation());
    for (code, retryable) in [
        (403, false),
        (404, false),
        (422, false),
        (429, true),
        (503, true),
    ] {
        let status = serde_json::from_value(json!({"status": "Failure", "code": code})).unwrap();
        assert_eq!(
            MoveError::Observe(kube::Error::Api(Box::new(status))).retryable_observation(),
            retryable
        );
    }
    assert!(!MoveError::from("verified helper Pod UID changed").retryable_observation());
}
