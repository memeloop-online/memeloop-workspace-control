use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, Response},
};
use k8s_openapi::api::apps::v1::{
    StatefulSetPersistentVolumeClaimRetentionPolicy, StatefulSetStatus,
};
use serde_json::{Value, json};
use tower::service_fn;

use crate::{kubernetes::ResourceBuilder, workspaces::Workspace};

use super::super::KubernetesCoordinator;

struct CapturedRequest {
    method: String,
    uri: String,
    content_type: Option<String>,
    payload: Value,
}

type CapturedRequests = Arc<Mutex<Vec<CapturedRequest>>>;

#[derive(Clone, Copy)]
enum WorkloadPatch {
    RetainSources,
    StopRetention,
    StopReplicas,
}

fn owned_fields(value: &Value, field: &str) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(name, value)| (format!("f:{name}"), owned_fields(value, name)))
                .collect(),
        ),
        Value::Array(items)
            if matches!(
                field,
                "containers" | "initContainers" | "env" | "ports" | "volumes" | "volumeMounts"
            ) =>
        {
            Value::Object(
                items
                    .iter()
                    .map(|item| {
                        let selector = match field {
                            "ports" => json!({
                                "containerPort": item["containerPort"],
                                "protocol": item.get("protocol").cloned().unwrap_or(json!("TCP"))
                            }),
                            "volumeMounts" => json!({"mountPath": item["mountPath"]}),
                            _ => json!({"name": item["name"]}),
                        };
                        let mut fields = owned_fields(item, "");
                        fields
                            .as_object_mut()
                            .unwrap()
                            .insert(".".to_owned(), json!({}));
                        (format!("k:{selector}"), fields)
                    })
                    .collect(),
            )
        }
        _ => json!({}),
    }
}

fn mock_coordinator(
    patch: WorkloadPatch,
) -> (KubernetesCoordinator, Workspace, CapturedRequests, Value) {
    mock_workload(patch, |_| {})
}

fn mock_workload(
    patch: WorkloadPatch,
    customize: impl FnOnce(&mut Value),
) -> (KubernetesCoordinator, Workspace, CapturedRequests, Value) {
    let workspace = super::workspace();
    let builder = ResourceBuilder {
        installation_id: "shrink-field-manager".parse().unwrap(),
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
        scratch_storage_class_name: "local-nvme-scratch".to_owned(),
        web_shell_domain: None,
        port_mapping_domain: None,
        higress_gateway_name: "higress".to_owned(),
        higress_https_section_name: "https".to_owned(),
        internal_ssh_node_port_enabled: false,
        internal_ssh_via_jump: false,
    };
    let mut stateful_set = builder.build(&workspace).unwrap().stateful_set;
    stateful_set.metadata.uid = Some("set-uid".to_owned());
    stateful_set.metadata.resource_version = Some("17".to_owned());
    stateful_set.metadata.generation = Some(1);
    stateful_set.status = Some(StatefulSetStatus {
        observed_generation: Some(1),
        ..Default::default()
    });
    stateful_set.spec.as_mut().unwrap().replicas = Some(3);
    stateful_set
        .spec
        .as_mut()
        .unwrap()
        .persistent_volume_claim_retention_policy = matches!(patch, WorkloadPatch::StopReplicas)
        .then(|| StatefulSetPersistentVolumeClaimRetentionPolicy {
            when_deleted: Some("Retain".to_owned()),
            when_scaled: Some("Retain".to_owned()),
        });
    for container in &mut stateful_set
        .spec
        .as_mut()
        .unwrap()
        .template
        .spec
        .as_mut()
        .unwrap()
        .containers
    {
        for port in container.ports.iter_mut().flatten() {
            if port.protocol.is_none() {
                port.protocol = Some("TCP".to_owned());
            }
        }
    }
    let source = serde_json::to_value(stateful_set).unwrap();
    let fields = json!({
        "f:metadata": {"f:labels": owned_fields(&source["metadata"]["labels"], "labels")},
        "f:spec": owned_fields(&source["spec"], "spec")
    });
    let mut response = source.clone();
    response["metadata"]["annotations"] = json!({"foreign.example/private": "do-not-copy"});
    response["spec"]["revisionHistoryLimit"] = json!(21);
    response["spec"]["template"]["spec"]["priorityClassName"] = json!("foreign-priority");
    let container = &mut response["spec"]["template"]["spec"]["containers"][0];
    if container.get("env").is_none() {
        container["env"] = json!([]);
    }
    container["env"].as_array_mut().unwrap().push(json!({
        "name": "FOREIGN_INJECTED", "value": "not-owned"
    }));
    let container_selector = format!("k:{}", json!({"name": container["name"]}));
    response["metadata"]["managedFields"] = json!([
        {
            "manager": "memeloop-workspace-control", "operation": "Apply",
            "apiVersion": "apps/v1", "fieldsType": "FieldsV1", "fieldsV1": fields
        },
        {
            "manager": "foreign-injector", "operation": "Update", "apiVersion": "apps/v1",
            "fieldsType": "FieldsV1", "fieldsV1": {
                "f:metadata": {"f:annotations": {"f:foreign.example/private": {}}},
                "f:spec": {
                    "f:revisionHistoryLimit": {},
                    "f:template": {"f:spec": {
                        "f:priorityClassName": {},
                        "f:containers": {(container_selector): {
                            "f:env": {"k:{\"name\":\"FOREIGN_INJECTED\"}": {
                                ".": {}, "f:name": {}, "f:value": {}
                            }}
                        }}
                    }}
                }
            }
        },
        {
            "manager": "kube-controller-manager", "operation": "Update",
            "apiVersion": "apps/v1", "subresource": "status", "fieldsType": "FieldsV1",
            "fieldsV1": {"f:status": {"f:observedGeneration": {}}}
        }
    ]);
    customize(&mut response);
    let replies = Arc::new(Mutex::new(VecDeque::from([response.clone(), response])));
    let requests = CapturedRequests::default();
    let captured = requests.clone();
    let service = service_fn(move |request: Request<kube::client::Body>| {
        let captured = captured.clone();
        let replies = replies.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = to_bytes(Body::new(body), 65536).await.unwrap();
            let payload = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            captured.lock().unwrap().push(CapturedRequest {
                method: parts.method.to_string(),
                uri: parts.uri.to_string(),
                content_type: parts
                    .headers
                    .get("content-type")
                    .map(|value| value.to_str().unwrap().to_owned()),
                payload,
            });
            let reply = replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected Kubernetes request");
            Ok::<_, Infallible>(
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(Body::from(reply.to_string()))
                    .unwrap(),
            )
        }
    });
    let client = kube::Client::new(service, crate::workspace_runtime::WORKSPACE_NAMESPACE);
    (
        KubernetesCoordinator::new(client, builder),
        workspace,
        requests,
        source,
    )
}

async fn assert_workload_patch(patch: WorkloadPatch) {
    let (coordinator, workspace, requests, source) = mock_coordinator(patch);
    let operation = super::operation(&workspace);
    let result = match patch {
        WorkloadPatch::RetainSources => {
            coordinator
                .retain_shrink_sources(&workspace, &operation)
                .await
        }
        WorkloadPatch::StopRetention | WorkloadPatch::StopReplicas => {
            coordinator
                .stop_for_storage_shrink(&workspace, &operation)
                .await
        }
    };
    assert!(!result.unwrap());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    let request = &requests[1];
    assert_eq!(request.method, "PATCH");
    assert_eq!(
        request.content_type.as_deref(),
        Some("application/apply-patch+yaml")
    );
    assert_eq!(
        request.uri.split('?').next(),
        requests[0].uri.split('?').next()
    );
    let query = request.uri.split_once('?').unwrap().1;
    assert!(
        query
            .split('&')
            .any(|parameter| { parameter == "fieldManager=memeloop-workspace-control" })
    );
    assert!(!query.split('&').any(|parameter| parameter == "force=true"));
    let mut spec = source["spec"].clone();
    spec["persistentVolumeClaimRetentionPolicy"] = json!({
        "whenScaled": "Retain", "whenDeleted": "Retain"
    });
    if matches!(patch, WorkloadPatch::StopReplicas) {
        spec["replicas"] = json!(0);
    }
    let payload = &request.payload;
    assert_eq!(payload["spec"]["template"], source["spec"]["template"]);
    assert_eq!(payload["spec"]["selector"], source["spec"]["selector"]);
    assert_eq!(
        payload["spec"]["serviceName"],
        source["spec"]["serviceName"]
    );
    assert_eq!(
        payload["spec"]["volumeClaimTemplates"],
        source["spec"]["volumeClaimTemplates"]
    );
    assert_eq!(
        payload,
        &json!({
            "apiVersion": "apps/v1", "kind": "StatefulSet",
            "metadata": {
                "name": source["metadata"]["name"],
                "namespace": source["metadata"]["namespace"],
                "uid": "set-uid", "resourceVersion": "17", "labels": source["metadata"]["labels"]
            },
            "spec": spec
        })
    );
}

#[tokio::test]
async fn online_move_rejects_scale_coowner_before_provisioning() {
    let (coordinator, workspace, requests, _) =
        mock_workload(WorkloadPatch::RetainSources, |set| {
            set["metadata"]["managedFields"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "manager": "kubectl", "operation": "Update", "subresource": "scale",
                    "apiVersion": "apps/v1", "fieldsType": "FieldsV1",
                    "fieldsV1": {"f:spec": {"f:replicas": {}}}
                }));
        });
    let mut operation = super::operation(&workspace);
    operation.resume = true;
    operation.request.move_to = Some(crate::storage::StorageMoveRequest {
        local_project: None,
        node_pool: "development".into(),
        node_name: "east".into(),
    });
    let error = coordinator
        .discover_shrink_sources(&workspace, &mut operation)
        .await
        .unwrap_err();
    assert!(error.contains("workspace replicas have another field owner"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert!(requests[0].uri.contains("/statefulsets/"));
}

#[tokio::test]
async fn block_secret_read_retries_only_transient_kubernetes_errors() {
    for (code, retryable) in [(503_u16, true), (429, true), (403, false), (404, false)] {
        let (base, workspace, _, _) = mock_coordinator(WorkloadPatch::RetainSources);
        let name = format!("mwc-block-{}", uuid::Uuid::now_v7());
        let path = format!(
            "/api/v1/namespaces/{}/secrets/{name}",
            workspace.runtime.namespace()
        );
        let service = service_fn(move |request: Request<kube::client::Body>| {
            assert_eq!(request.method(), "GET");
            assert_eq!(request.uri().path(), path);
            async move {
                let status = json!({
                    "apiVersion":"v1", "kind":"Status", "status":"Failure",
                    "reason":"Test", "message":"private diagnostic", "code":code
                });
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(Body::from(status.to_string()))
                        .unwrap(),
                )
            }
        });
        let coordinator =
            KubernetesCoordinator::new(kube::Client::new(service, "default"), base.builder);
        let mut operation = super::operation(&workspace);
        let error = coordinator
            .select_block_transfer(&workspace, &operation, &name, 10)
            .await
            .unwrap_err();
        assert_eq!(error.retryable_observation(), retryable);
        assert!(!error.to_string().contains("private diagnostic"));
        operation.block_transfer = Some(crate::storage::BlockTransfer {
            name,
            uid: "pinned".to_owned(),
            expires_at: 500,
        });
        operation.phase = crate::storage::StorageShrinkPhase::Copying;
        let error = coordinator
            .observe_block_transfer(&workspace, &mut operation, 11)
            .await
            .unwrap_err();
        assert_eq!(error.retryable_observation(), retryable);
    }
}

#[tokio::test]
async fn external_block_wait_only_reads_the_pinned_secret_and_never_deletes_failed_targets() {
    let name = format!("mwc-block-{}", uuid::Uuid::now_v7());
    let operator = uuid::Uuid::now_v7();
    let (coordinator, workspace, requests, _) =
        mock_workload(WorkloadPatch::RetainSources, |reply| {
            let authorization = k8s_openapi::ByteString(serde_json::to_vec(&json!({
                "workspace_id": reply["metadata"]["labels"]["workspace.memeloop.dev/workspace-id"],
                "actor_user_id": operator,
                "expected_generation": 1,
                "source_home_uid": "uid-home", "source_temporary_uid": "uid-temporary",
                "target_node": "east", "expires_at": 500
            })).unwrap());
            *reply = json!({
                "apiVersion":"v1", "kind":"Secret", "type":"Opaque",
                "metadata":{"name":name, "uid":"pinned"},
                "data":{"authorization":authorization}
            });
        });
    let mut operation = super::operation(&workspace);
    operation.actor_user_id = operator;
    operation.request.home_gib = None;
    operation.request.move_to = Some(crate::storage::StorageMoveRequest {
        local_project: None,
        node_pool: "dev".into(),
        node_name: "east".into(),
    });
    operation.resume = true;
    for (volume, role) in [
        (&mut operation.home, "home"),
        (&mut operation.temporary, "temporary"),
    ] {
        volume.source = Some(super::binding(role, 10));
        volume.target_gib = Some(10);
    }
    assert!(
        coordinator
            .select_block_transfer(&workspace, &operation, "other-secret", 10)
            .await
            .is_err()
    );
    operation.block_transfer = Some(
        coordinator
            .select_block_transfer(&workspace, &operation, &name, 10)
            .await
            .unwrap(),
    );
    operation.home.destination = Some(super::binding("replacement", 10));
    assert!(
        !coordinator
            .observe_block_transfer(&workspace, &mut operation, 11)
            .await
            .unwrap()
    );
    operation.phase = crate::storage::StorageShrinkPhase::Failed;
    assert!(
        coordinator
            .delete_workspace_shrink_storage(&workspace, &[operation])
            .await
            .unwrap()
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request.method, "GET");
        assert!(
            request
                .uri
                .split('?')
                .next()
                .unwrap()
                .ends_with(&format!("/secrets/{name}"))
        );
    }
}

#[tokio::test]
async fn retaining_sources_uses_workload_field_manager_with_identity_guards() {
    assert_workload_patch(WorkloadPatch::RetainSources).await;
}

#[tokio::test]
async fn stopping_retention_uses_workload_field_manager_with_identity_guards() {
    assert_workload_patch(WorkloadPatch::StopRetention).await;
}

#[tokio::test]
async fn stopping_replicas_uses_workload_field_manager_with_identity_guards() {
    assert_workload_patch(WorkloadPatch::StopReplicas).await;
}

#[tokio::test]
async fn scratch_discovery_reads_owned_default_or_explicit_claim_without_a_pod() {
    for explicit in [false, true] {
        let (base, mut workspace, _, _) = mock_coordinator(WorkloadPatch::RetainSources);
        workspace.state = crate::workspaces::WorkspaceState::Stopped;
        let name = if explicit {
            "retained-scratch".to_owned()
        } else {
            base.builder
                .runtime_names(&workspace)
                .unwrap()
                .resources
                .scratch_pvc()
        };
        if explicit {
            workspace.scratch_volume_binding = Some(super::binding(&name, 10));
        }
        let labels = base.builder.labels(workspace.id);
        let expected_path = format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims/{name}",
            workspace.runtime.namespace()
        );
        let claim = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name,"namespace":workspace.runtime.namespace(),"uid":format!("uid-{name}"),"labels":labels},"spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"10Gi"}}},"status":{"phase":"Bound","capacity":{"storage":"10Gi"}}});
        let service = service_fn(move |request: Request<kube::client::Body>| {
            assert_eq!(request.method(), "GET");
            assert_eq!(request.uri().path(), expected_path);
            let claim = claim.clone();
            async move {
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(claim.to_string()))
                        .unwrap(),
                )
            }
        });
        let coordinator =
            KubernetesCoordinator::new(kube::Client::new(service, "default"), base.builder);
        let mut operation = super::operation(&workspace);
        coordinator
            .discover_scratch_source(&workspace, &mut operation)
            .await
            .unwrap();
        assert_eq!(operation.temporary.source, Some(super::binding(&name, 10)));
    }
}

#[tokio::test]
async fn stopped_project_move_requires_an_absent_default_scratch_through_cutover() {
    let (base, _, _, _) = mock_coordinator(WorkloadPatch::RetainSources);
    let (workspace, mut op) = super::stopped_home_project();
    let names = base.builder.runtime_names(&workspace).unwrap();
    let scratch = names.resources.scratch_pvc();
    let path = format!(
        "/api/v1/namespaces/{}/persistentvolumeclaims/{scratch}",
        names.namespace
    );
    let mut replies = VecDeque::from([404_u16, 503, 200, 200]);
    let service = service_fn(move |request: Request<kube::client::Body>| {
        assert_eq!(request.method(), "GET");
        assert_eq!(request.uri().path(), path);
        let code = replies.pop_front().unwrap();
        let body = match code {
            200 => json!({"metadata":{"name":scratch,"uid":"new-pvc"}}),
            _ => json!({
                "status":"Failure","code":code,"message":"lookup failed",
                "reason":if code == 404 { "NotFound" } else { "ServiceUnavailable" }
            }),
        };
        async move {
            Ok::<_, Infallible>(
                Response::builder()
                    .status(code)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        }
    });
    let coordinator =
        KubernetesCoordinator::new(kube::Client::new(service, "default"), base.builder);
    op.request.validate(&workspace).unwrap();
    coordinator
        .discover_scratch_source(&workspace, &mut op)
        .await
        .unwrap();
    assert!(op.temporary.source.is_none() && op.temporary.source_volume.is_none());
    for expected in ["503", "source_temporary_uid"] {
        let error = coordinator
            .discover_scratch_source(&workspace, &mut op)
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(op.temporary.source.is_none());
    }
    op.phase = crate::storage::StorageShrinkPhase::Switching;
    let error = coordinator
        .storage_move_source_node(&workspace, &op)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("source_temporary_uid"));
}

#[tokio::test]
async fn stopped_shared_local_source_is_pinned_and_excluded_from_csi_cleanup() {
    let (base, _, _, _) = mock_coordinator(WorkloadPatch::RetainSources);
    let (mut workspace, mut op) = super::stopped_home_project();
    workspace.scratch_volume_binding = workspace.home_volume_binding.clone();
    op.temporary.source = op.home.source.clone();
    let target = op
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap();
    target.source_temporary_uid = Some(target.source_home_uid.clone());
    op.request.validate(&workspace).unwrap();
    let ns = workspace.runtime.namespace();
    let labels = base.builder.labels(workspace.id);
    let mut objects = BTreeMap::new();
    for (binding, pv, uid, path, fs) in [
        (
            op.home.source.as_ref().unwrap(),
            "old",
            "old-uid",
            "/ext4/volume",
            "ext4",
        ),
        (
            op.home.destination.as_ref().unwrap(),
            "local-target",
            "local-uid",
            "/projects/a",
            "xfs",
        ),
    ] {
        let name = &binding.claim_name;
        let size = format!("{}Gi", binding.capacity_gib);
        objects.insert(
            format!("/api/v1/namespaces/{ns}/persistentvolumeclaims/{name}"),
            json!({
                "metadata":{"name":name,"namespace":ns,"uid":binding.claim_uid,"labels":labels},
                "spec":{"volumeName":pv,"resources":{"requests":{"storage":size}}},
                "status":{"phase":"Bound","capacity":{"storage":size}}
            }),
        );
        objects.insert(
            format!("/api/v1/persistentvolumes/{pv}"),
            json!({
                "metadata":{"name":pv,"uid":uid},"status":{"phase":"Bound"},
                "spec":{"local":{"path":path,"fsType":fs},"persistentVolumeReclaimPolicy":"Retain",
                    "capacity":{"storage":size},
                    "claimRef":{"namespace":ns,"name":name,"uid":binding.claim_uid},
                    "nodeAffinity":{"required":{"nodeSelectorTerms":[{"matchExpressions":[
                        {"key":"kubernetes.io/hostname","operator":"In","values":["east"]}
                    ]}]}}
                }
            }),
        );
    }
    objects.insert(
        format!("/api/v1/namespaces/{ns}/pods"),
        json!({"items":[],"metadata":{}}),
    );
    let objects = std::sync::Arc::new(std::sync::Mutex::new(objects));
    let service = service_fn({
        let objects = objects.clone();
        move |request: Request<kube::client::Body>| {
            assert_eq!(request.method(), "GET");
            let body = objects.lock().unwrap()[request.uri().path()].to_string();
            async move { Ok::<_, Infallible>(Response::new(Body::from(body))) }
        }
    });
    let coordinator =
        KubernetesCoordinator::new(kube::Client::new(service, "default"), base.builder);
    let mut online = op.clone();
    online.resume = true;
    assert!(
        coordinator
            .discover_shrink_sources(&workspace, &mut online)
            .await
            .is_err()
    );
    coordinator
        .discover_shrink_sources(&workspace, &mut op)
        .await
        .unwrap();
    assert!(op.home.source_volume.is_none() && op.temporary.source_volume.is_none());
    assert_eq!(
        coordinator
            .storage_move_source_node(&workspace, &op)
            .await
            .unwrap(),
        "east"
    );
    coordinator
        .adopt_project_target(&workspace, &mut op)
        .await
        .unwrap();
    let key = "/api/v1/persistentvolumes/old";
    let original = objects.lock().unwrap()[key].clone();
    for (pointer, value) in [
        ("/metadata/uid", "replacement"),
        ("/spec/persistentVolumeReclaimPolicy", "Delete"),
        ("/spec/claimRef/uid", "unrelated"),
        ("/spec/local/path", "/other"),
        ("/spec/local/fsType", "xfs"),
        (
            "/spec/nodeAffinity/required/nodeSelectorTerms/0/matchExpressions/0/values/0",
            "west",
        ),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(pointer).unwrap() = json!(value);
        objects.lock().unwrap().insert(key.into(), changed);
        assert!(
            coordinator
                .storage_move_source_node(&workspace, &op)
                .await
                .is_err(),
            "{pointer}"
        );
    }
    objects.lock().unwrap().clear();
    coordinator
        .capture_shrink_cleanup_identities(&workspace, &mut op)
        .await
        .unwrap();
    assert!(
        coordinator
            .delete_workspace_shrink_storage(&workspace, &[op])
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn project_move_discovers_one_dynamic_claim_or_two_independent_sources() {
    use crate::storage::{LocalProjectTarget, StorageMoveRequest};
    use uuid::Uuid;

    for single in [true, false] {
        let (base, mut workspace, _, workload) = mock_coordinator(WorkloadPatch::RetainSources);
        if single {
            workspace.template.storage_policy.temporary_storage_gib = 0;
        }
        let names = base.builder.runtime_names(&workspace).unwrap().resources;
        let ns = workspace.runtime.namespace();
        let labels = base.builder.labels(workspace.id);
        let home_uid = Uuid::now_v7().to_string();
        let mut sources = vec![(names.data_pvc_ordinal_zero(), home_uid.clone())];
        if !single {
            sources.push((names.scratch_pvc(), Uuid::now_v7().to_string()));
        }
        let mut objects = BTreeMap::from([
            (
                format!(
                    "/apis/apps/v1/namespaces/{ns}/statefulsets/{}",
                    names.stateful_set
                ),
                workload,
            ),
            (
                "/apis/storage.k8s.io/v1/storageclasses/local".into(),
                json!({"metadata":{"name":"local"},"provisioner":"topolvm.io"}),
            ),
        ]);
        for (name, uid) in &sources {
            objects.insert(format!("/api/v1/namespaces/{ns}/persistentvolumeclaims/{name}"), json!({
                "metadata":{"name":name,"namespace":ns,"uid":uid,"labels":labels},
                "spec":{"storageClassName":"local","volumeName":uid,"resources":{"requests":{"storage":"60Gi"}}},
                "status":{"phase":"Bound","capacity":{"storage":"60Gi"}}
            }));
            objects.insert(format!("/api/v1/persistentvolumes/{uid}"), json!({
                "metadata":{"name":uid,"uid":format!("pv-{uid}")},
                "spec":{"storageClassName":"local","claimRef":{"namespace":ns,"name":name,"uid":uid},
                    "csi":{"driver":"topolvm.io","volumeHandle":uid}}
            }));
        }
        let service = service_fn(move |request: Request<kube::client::Body>| {
            assert_eq!(request.method(), "GET");
            // There is no separate scratch PVC for the single-volume workspace.
            let body = objects[request.uri().path()].to_string();
            async move { Ok::<_, Infallible>(Response::new(Body::from(body))) }
        });
        let coordinator =
            KubernetesCoordinator::new(kube::Client::new(service, "default"), base.builder);
        let mut op = super::operation(&workspace);
        op.resume = true;
        let mut destination = super::binding("shared", 20);
        destination.claim_uid = Uuid::now_v7().to_string();
        op.request.move_to = Some(StorageMoveRequest {
            node_pool: "development".into(),
            node_name: "east".into(),
            local_project: Some(LocalProjectTarget {
                source_home_uid: home_uid,
                source_temporary_uid: Some(sources.last().unwrap().1.clone()),
                discard_temporary: single,
                claim_name: destination.claim_name.clone(),
                claim_uid: destination.claim_uid.clone(),
                pv_name: "local-target".into(),
                pv_uid: "local-uid".into(),
                path: "/projects/a".into(),
            }),
        });
        op.request.validate(&workspace).unwrap();
        let mut wrong = op.clone();
        coordinator
            .discover_shrink_sources(&workspace, &mut op)
            .await
            .unwrap();
        assert_eq!(op.source_bindings().count(), sources.len());
        assert_eq!(op.copy_roles().len(), sources.len());
        assert_eq!(op.home.source_volume == op.temporary.source_volume, single);
        for volume in [&mut op.home, &mut op.temporary] {
            volume.destination = Some(destination.clone());
            volume.target_gib = Some(destination.capacity_gib);
        }
        op.validate_project_bindings().unwrap();
        // A matching pair of requested UIDs proves neither the actual Home
        // identity nor the absence of a separate temporary claim.
        let target = wrong
            .request
            .move_to
            .as_mut()
            .unwrap()
            .local_project
            .as_mut()
            .unwrap();
        if single {
            target.source_home_uid = Uuid::now_v7().to_string();
        }
        target.source_temporary_uid = Some(target.source_home_uid.clone());
        target.discard_temporary = true;
        coordinator
            .discover_shrink_sources(&workspace, &mut wrong)
            .await
            .unwrap();
        assert!(
            coordinator
                .adopt_project_target(&workspace, &mut wrong)
                .await
                .is_err()
        );
    }
}
