use super::{
    pod_views::{active_pod_node_name, pod_scheduling_event},
    *,
};

#[derive(Debug, Clone, Default)]
pub(super) struct WorkspaceStoragePvcIdentities {
    pub(super) persistent: Option<StorageIdentity>,
    pub(super) temporary: Option<StorageIdentity>,
}

pub(super) struct WorkspaceRuntimeDetails {
    pub(super) storage_pvcs: WorkspaceStoragePvcIdentities,
    pub(super) scratch_backing: StorageBacking,
    pub(super) node_name: Option<String>,
    pub(super) running_pod_uid: Option<String>,
    pub(super) process_container: Option<processes::Container>,
    pub(super) pods: Vec<PodRuntime>,
    pub(super) metrics: Vec<PodMetric>,
    pub(super) scheduling_events: Vec<PodEvent>,
}

// Match the other runtime metric samplers' three-second budget per read.
pub(super) async fn optional_pvc_read<T>(
    read: impl std::future::Future<Output = Result<T, kube::Error>>,
) -> Option<T> {
    match tokio::time::timeout(std::time::Duration::from_secs(3), read).await {
        Ok(Ok(value)) => Some(value),
        _ => {
            tracing::debug!("runtime PVC telemetry read failed or timed out");
            None
        }
    }
}

pub(super) async fn fetch_workspace_runtime_details(
    client: &Client,
    namespace: &str,
    selector: &str,
    workspace: &Workspace,
    scheduling: &crate::runtime_incidents::SchedulingClassifier,
    installation_id: &str,
    observed_metrics: &[PodMetric],
) -> Result<WorkspaceRuntimeDetails, ApiError> {
    let show_runtime = has_live_runtime(workspace.state);
    let pods_api = Api::<Pod>::namespaced(client.clone(), namespace);
    let params = ListParams::default().labels(selector);
    let storage = async {
        let pvcs = Api::<PersistentVolumeClaim>::namespaced(client.clone(), namespace);
        let Some(list) = optional_pvc_read(pvcs.list(&params)).await else {
            return WorkspaceStoragePvcIdentities::default();
        };
        let mut identities = listed_storage_pvc_identities(&list.items, workspace, installation_id);
        if let Some(binding) = &workspace.home_volume_binding {
            identities.persistent = bound_home_identity(client, &list.items, binding).await;
        }
        identities
    };
    let (pod_list, storage_pvcs) = tokio::join!(pods_api.list(&params), storage);
    let pod_list = pod_list.map_err(ApiError::Kubernetes)?;
    let pods = if show_runtime {
        pod_list
            .items
            .iter()
            .filter(|pod| is_active_pod(pod))
            .map(pod_runtime)
            .collect()
    } else {
        Vec::new()
    };

    let scheduling_events = if show_runtime {
        pod_list
            .items
            .iter()
            .filter_map(|pod| pod_scheduling_event(pod, scheduling))
            .collect()
    } else {
        Vec::new()
    };

    let metrics = if show_runtime {
        observed_pod_metrics(observed_metrics, &pod_list.items, unix_timestamp())
    } else {
        Vec::new()
    };
    Ok(WorkspaceRuntimeDetails {
        storage_pvcs,
        scratch_backing: scratch_backing_from_pods(&pod_list.items),
        node_name: show_runtime
            .then(|| active_pod_node_name(&pod_list.items))
            .flatten(),
        running_pod_uid: pod_list
            .items
            .iter()
            .filter_map(ssh_pod_uid)
            .find_map(|(id, uid)| (id == workspace.id).then_some(uid)),
        process_container: pod_list
            .items
            .iter()
            .find_map(|pod| processes::Container::from_pod(pod, workspace.id)),
        pods,
        metrics,
        scheduling_events,
    })
}

pub(super) async fn bound_home_identity(
    client: &Client,
    claims: &[PersistentVolumeClaim],
    binding: &crate::workspaces::WorkspaceHomeVolumeBinding,
) -> Option<StorageIdentity> {
    if let Some(claim) = claims.iter().find(|claim| {
        claim.metadata.namespace.as_deref() == Some(binding.namespace.as_str())
            && claim.metadata.name.as_deref() == Some(binding.claim_name.as_str())
    }) {
        return listed_bound_claim_identity(std::slice::from_ref(claim), binding);
    }
    let pvcs = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &binding.namespace);
    let claim = optional_pvc_read(pvcs.get_opt(&binding.claim_name)).await??;
    listed_bound_claim_identity(std::slice::from_ref(&claim), binding)
}

pub(super) fn listed_bound_claim_identity(
    claims: &[PersistentVolumeClaim],
    binding: &crate::workspaces::WorkspaceHomeVolumeBinding,
) -> Option<StorageIdentity> {
    claims
        .iter()
        .find(|claim| {
            claim.metadata.namespace.as_deref() == Some(binding.namespace.as_str())
                && claim.metadata.name.as_deref() == Some(binding.claim_name.as_str())
                && claim.metadata.uid.as_deref() == Some(binding.claim_uid.as_str())
                && claim.metadata.deletion_timestamp.is_none()
                && claim
                    .status
                    .as_ref()
                    .and_then(|status| status.phase.as_deref())
                    == Some("Bound")
        })
        .and_then(StorageIdentity::from_claim)
}

pub(super) fn listed_storage_pvc_identities(
    pvcs: &[PersistentVolumeClaim],
    workspace: &Workspace,
    installation_id: &str,
) -> WorkspaceStoragePvcIdentities {
    let mut identities = WorkspaceStoragePvcIdentities::default();
    for pvc in pvcs {
        let labels = pvc.metadata.labels.as_ref();
        if object_workspace_id(&pvc.metadata.labels) != Some(workspace.id)
            || !labels.is_some_and(|labels| {
                labels
                    .get(OWNER_INSTALLATION_LABEL)
                    .is_some_and(|value| value == installation_id)
            })
        {
            continue;
        }
        match labels
            .and_then(|labels| labels.get(STORAGE_ROLE_LABEL))
            .map(String::as_str)
        {
            Some(STORAGE_ROLE_HOME) => identities.persistent = StorageIdentity::from_claim(pvc),
            Some(STORAGE_ROLE_TEMPORARY) => identities.temporary = StorageIdentity::from_claim(pvc),
            _ => {}
        }
    }
    if shared_home_scratch_claim(workspace) {
        identities.temporary = None;
    } else if let Some(binding) = workspace.scratch_volume_binding.as_ref() {
        identities.temporary = listed_bound_claim_identity(pvcs, binding);
    }
    identities
}

pub(super) fn scratch_backing_from_pods(pods: &[Pod]) -> StorageBacking {
    let Some(volume) = pods.iter().find_map(|pod| {
        pod.spec
            .as_ref()?
            .volumes
            .as_ref()?
            .iter()
            .find(|volume| volume.name == "workspace-scratch")
    }) else {
        return StorageBacking::Unknown;
    };
    if volume.ephemeral.is_some() {
        StorageBacking::EphemeralVolume
    } else if volume.persistent_volume_claim.is_some() {
        StorageBacking::PersistentVolume
    } else {
        StorageBacking::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn adopted_workspace() -> Workspace {
        let id = Uuid::now_v7();
        Workspace {
            id,
            short_id: crate::workspace_runtime::workspace_short_id_for(id),
            organization_id: Uuid::now_v7(),
            owner_id: Uuid::now_v7(),
            name: "runtime concurrency".into(),
            template_id: None,
            node_pool: "default".into(),
            node_name: None,
            runtime: crate::workspace_runtime::WorkspaceRuntimeIdentity,
            home_volume_binding: Some(crate::workspaces::WorkspaceHomeVolumeBinding {
                namespace: "workspaces".into(),
                claim_name: "adopted-home".into(),
                claim_uid: "home-uid".into(),
                capacity_gib: 20,
            }),
            scratch_volume_binding: None,
            template: crate::templates::WorkspaceTemplateSpec::standard(
                "registry.example/dev:latest",
                crate::workspaces::AccessMode::Internal,
                crate::quota::Resources {
                    cpu_millis: 1_000,
                    memory_mib: 1_024,
                    gpu_count: 0,
                    disk_gib: 20,
                },
            ),
            state: crate::workspaces::WorkspaceState::Ready,
            generation: 1,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[tokio::test]
    async fn pvc_failures_preserve_process_target_and_unrelated_storage() {
        let mut workspace = adopted_workspace();
        workspace.template.storage_policy.temporary_storage_gib = 10;
        let mut other = adopted_workspace();
        other.home_volume_binding = None;
        let pods = serde_json::json!({
            "apiVersion":"v1", "kind":"PodList", "metadata":{}, "items":[{
                "metadata":{"name":format!("w-{}-0", workspace.short_id), "uid":"pod-uid",
                    "labels":{(WORKSPACE_ID_LABEL):workspace.id}},
                "spec":{"containers":[{"name":"workspace"}]},
                "status":{"phase":"Running","containerStatuses":[{
                    "name":"workspace","ready":true,"containerID":"containerd://live",
                    "image":"dev","imageID":"dev","restartCount":0
                }]}
            }]
        });
        let claim = |id: Uuid, name: &str, role: &str| {
            serde_json::json!({"metadata":{
                "namespace":"workspaces","name":name,"labels":{
                    (WORKSPACE_ID_LABEL):id,(STORAGE_ROLE_LABEL):role,
                    (OWNER_INSTALLATION_LABEL):"test"
                }
            }})
        };
        let claims = serde_json::json!({
            "apiVersion":"v1", "kind":"PersistentVolumeClaimList", "metadata":{}, "items":[
                claim(workspace.id,"retained-home",STORAGE_ROLE_HOME),
                claim(workspace.id,"scratch",STORAGE_ROLE_TEMPORARY),
                claim(other.id,"other-home",STORAGE_ROLE_HOME)
            ]
        });
        for list_failed in [true, false] {
            let rows = pods.clone();
            let volumes = claims.clone();
            let service = tower::service_fn(
                move |request: axum::http::Request<kube::client::Body>| {
                    let path = request.uri().path();
                    let (status, body) = if path.ends_with("/pods") {
                        (200_u16, rows.clone())
                    } else if path.ends_with("/persistentvolumeclaims") && !list_failed {
                        (200, volumes.clone())
                    } else {
                        assert!(path.ends_with(if list_failed {
                            "/persistentvolumeclaims"
                        } else {
                            "/adopted-home"
                        }));
                        (
                            403,
                            serde_json::json!({"kind":"Status","status":"Failure","code":403,"reason":"Forbidden","message":"denied"}),
                        )
                    };
                    async move {
                        axum::http::Response::builder()
                            .status(status)
                            .body(axum::body::Body::from(body.to_string()))
                    }
                },
            );
            let client = Client::new(service, "default");
            let details = fetch_workspace_runtime_details(
                &client,
                "workspaces",
                "test",
                &workspace,
                &Default::default(),
                "test",
                &[],
            )
            .await
            .unwrap();
            assert_eq!(details.running_pod_uid.as_deref(), Some("pod-uid"));
            assert!(details.process_container.is_some());
            assert!(details.storage_pvcs.persistent.is_none());
            assert_eq!(details.storage_pvcs.temporary.is_some(), !list_failed);
            let batch = fetch_kubernetes_runtime(
                &crate::observability::Observability::default(),
                client,
                "test",
                &[workspace.clone(), other.clone()],
                None,
            )
            .await
            .unwrap();
            if !list_failed {
                assert!(batch.storage_pvcs[&workspace.id].persistent.is_none());
                assert!(batch.storage_pvcs[&workspace.id].temporary.is_some());
                assert!(batch.storage_pvcs[&other.id].persistent.is_some());
            }
            let cache = storage_metrics::StorageMetricsCache::new(true);
            let entries = build_runtime_entries(
                vec![workspace.clone(), other.clone()],
                batch,
                &cache.snapshot(),
                unix_timestamp(),
                BTreeMap::new(),
                None,
            );
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].runtime.pods.len(), 1);
            let storage = &entries[0].runtime.persistent_storage;
            assert!(matches!(
                storage.coverage,
                StorageTelemetryCoverage::Unavailable
            ));
            assert!(storage.used_bytes.is_none() && storage.used_percent.is_none());
            assert!(storage.capacity_bytes.is_none() && storage.available_bytes.is_none());
            assert!(storage.configured_bytes > 0);
        }
    }

    #[tokio::test]
    async fn runtime_details_read_independently_and_resolve_an_adopted_home() {
        let workspace = adopted_workspace();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = tower::service_fn({
            let paths = paths.clone();
            move |request: axum::http::Request<kube::client::Body>| {
                let barrier = barrier.clone();
                let paths = paths.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    paths.lock().unwrap().push(path.clone());
                    let (version, kind) = match path.as_str() {
                        "/api/v1/namespaces/workspaces/pods" => ("v1", "PodList"),
                        "/api/v1/namespaces/workspaces/persistentvolumeclaims" => {
                            ("v1", "PersistentVolumeClaimList")
                        }
                        "/api/v1/namespaces/workspaces/persistentvolumeclaims/adopted-home" => {
                            ("v1", "PersistentVolumeClaim")
                        }
                        other => panic!("unexpected runtime request: {other}"),
                    };
                    let body = if kind == "PersistentVolumeClaim" {
                        assert_eq!(paths.lock().unwrap().len(), 3);
                        serde_json::json!({
                            "apiVersion": version, "kind": kind,
                            "metadata": {"namespace":"workspaces", "name":"adopted-home", "uid":"home-uid"},
                            "status": {"phase":"Bound"},
                        })
                    } else {
                        barrier.wait().await;
                        let items = if kind == "PodList" {
                            serde_json::json!([{
                                "metadata": {"name": "workspace-0", "uid": "80000000-0000-4000-8000-000000000001"},
                                "spec": {"containers": []},
                                "status": {"phase": "Pending", "conditions": [{
                                    "type": "PodScheduled", "status": "False", "reason": "Unschedulable",
                                    "lastTransitionTime": "2026-10-18T12:14:00Z",
                                    "message": "0/9 nodes are available: 9 Insufficient cpu"
                                }]}
                            }])
                        } else {
                            serde_json::json!([])
                        };
                        serde_json::json!({"apiVersion":version,"kind":kind,"metadata":{},"items":items})
                    };
                    Ok::<_, std::convert::Infallible>(axum::http::Response::new(
                        axum::body::Body::from(body.to_string()),
                    ))
                }
            }
        });
        let details = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fetch_workspace_runtime_details(
                &Client::new(service, "default"),
                "workspaces",
                "workspace.memeloop.dev/owner-installation=test",
                &workspace,
                &Default::default(),
                "test",
                &[],
            ),
        )
        .await
        .expect("independent runtime reads must start together")
        .unwrap();
        assert!(details.metrics.is_empty());
        assert_eq!(
            details.storage_pvcs.persistent,
            StorageIdentity::from_claim(&PersistentVolumeClaim {
                metadata: ObjectMeta {
                    namespace: Some("workspaces".into()),
                    name: Some("adopted-home".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
        );
        assert!(details.storage_pvcs.temporary.is_none());
        assert_eq!(details.scheduling_events.len(), 1);
        assert_eq!(
            details.scheduling_events[0].details.scheduling_blockers,
            vec![crate::runtime_incidents::SchedulingBlocker::CpuCapacity]
        );
        assert_eq!(paths.lock().unwrap().len(), 3);
    }

    #[test]
    fn listed_home_uses_exact_bound_claim_instead_of_retained_pre_migration_home() {
        let binding = crate::workspaces::WorkspaceHomeVolumeBinding {
            namespace: "workspaces".into(),
            claim_name: "home-thin".into(),
            claim_uid: "original-home-uid".into(),
            capacity_gib: 20,
        };
        let claim = PersistentVolumeClaim {
            metadata: ObjectMeta {
                namespace: Some(binding.namespace.clone()),
                name: Some(binding.claim_name.clone()),
                uid: Some(binding.claim_uid.clone()),
                ..ObjectMeta::default()
            },
            status: Some(k8s_openapi::api::core::v1::PersistentVolumeClaimStatus {
                phase: Some("Bound".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut retained = claim.clone();
        retained.metadata.name = Some("old-home".into());
        assert_eq!(
            listed_bound_claim_identity(&[retained, claim.clone()], &binding),
            StorageIdentity::from_claim(&claim)
        );
        let mut replaced = claim.clone();
        replaced.metadata.uid = Some("replacement-uid".into());
        assert_eq!(listed_bound_claim_identity(&[replaced], &binding), None);
        let mut pending = claim.clone();
        pending.status.as_mut().unwrap().phase = Some("Pending".into());
        assert_eq!(listed_bound_claim_identity(&[pending], &binding), None);
        let mut terminating = claim;
        terminating.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                "2026-11-02T00:00:00Z".parse().unwrap(),
            ));
        assert_eq!(listed_bound_claim_identity(&[terminating], &binding), None);
    }

    #[tokio::test]
    async fn bound_home_only_fetches_claims_absent_from_the_labeled_list() {
        let binding = crate::workspaces::WorkspaceHomeVolumeBinding {
            namespace: "workspaces".into(),
            claim_name: "adopted-home".into(),
            claim_uid: "original-home-uid".into(),
            capacity_gib: 20,
        };
        let claim: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": {
                "namespace": binding.namespace, "name": binding.claim_name,
                "uid": binding.claim_uid,
            },
            "status": {"phase": "Bound"},
        }))
        .unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = tower::service_fn({
            let requests = requests.clone();
            let body = serde_json::to_string(&claim).unwrap();
            move |request: axum::http::Request<kube::client::Body>| {
                assert_eq!(request.method(), axum::http::Method::GET);
                assert_eq!(
                    request.uri().path(),
                    "/api/v1/namespaces/workspaces/persistentvolumeclaims/adopted-home"
                );
                requests.lock().unwrap().push(request.uri().to_string());
                let body = body.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(axum::http::Response::new(
                        axum::body::Body::from(body),
                    ))
                }
            }
        });
        let client = Client::new(service, "default");
        let expected = StorageIdentity::from_claim(&claim);
        assert_eq!(bound_home_identity(&client, &[], &binding).await, expected);
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(
            bound_home_identity(&client, std::slice::from_ref(&claim), &binding).await,
            expected
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        let mut replaced = claim;
        replaced.metadata.uid = Some("replacement-uid".into());
        assert_eq!(
            bound_home_identity(&client, &[replaced], &binding).await,
            None
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}
