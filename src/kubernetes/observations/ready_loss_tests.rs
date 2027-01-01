use super::*;
use crate::{
    auth::ApiKeyScope,
    crypto::EnvelopeCipher,
    jobs::{JobHandler, JobWorker, WorkspaceReconcileHandler},
    kubernetes::{InternetEgressConfig, KubernetesCoordinator, ResourceBuilder},
    quota::Resources,
    storage::{ClaimedJob, CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate},
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::{
        AccessMode, Workspace, WorkspaceAction, WorkspaceHomeVolumeBinding, WorkspaceObservation,
        WorkspaceState,
    },
};
use axum::{
    body::Body,
    http::{Method, Request, Response, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::atomic::{AtomicBool, Ordering},
};
use tower::service_fn;

const INSTALLATION: &str = "ready-loss-test";

pub(in crate::kubernetes) async fn seed(database: &Database, buildkit: bool) -> Workspace {
    let now = unix_now();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("example/workspace:1", true, now)
        .await
        .unwrap();
    let owner = database
        .create_user_with_initial_key(
            "Ready loss",
            "ready-loss-token-000000000000000000000000",
            true,
            ApiKeyScope::initial_key_defaults(true),
            now + 3600,
            now,
        )
        .await
        .unwrap()
        .user_id;
    let org = database
        .create_organization(
            CreateOrganization {
                name: "Ready loss".into(),
                owner_user_id: owner,
            },
            now,
        )
        .await
        .unwrap();
    let mut spec = WorkspaceTemplateSpec::standard(
        "example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1000,
            memory_mib: 2048,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.buildkit = buildkit;
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(org.id),
                yaml: WorkspaceTemplateDocument::new("Ready loss", spec)
                    .to_yaml()
                    .unwrap(),
            },
            true,
            now,
        )
        .await
        .unwrap();
    seed_workspace(database, org.id, owner, template.id, "Ready loss").await
}

async fn seed_workspace(
    database: &Database,
    organization_id: Uuid,
    owner: Uuid,
    template_id: Uuid,
    name: &str,
) -> Workspace {
    let now = unix_now();
    let workspace = database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: owner,
                name: name.into(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            owner,
            now,
        )
        .await
        .unwrap();
    let job = database
        .claim_job("seed", now, Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    database.complete_job(job.id, "seed", now).await.unwrap();
    database
        .record_workspace_observation(
            workspace.id,
            workspace.generation,
            WorkspaceObservation::Ready,
            owner,
            now,
        )
        .await
        .unwrap()
        .unwrap()
}

fn builder() -> ResourceBuilder {
    ResourceBuilder {
        installation_id: INSTALLATION.parse().unwrap(),
        ttyd_image: "example/ttyd:1".into(),
        buildkit_image: "moby/buildkit:test".into(),
        gpu_by_node: Default::default(),
        ttyd_mtls: None,
        higress_namespace: "higress-system".into(),
        higress_pod_labels: BTreeMap::new(),
        higress_source_cidrs: Vec::new(),
        internet_egress: Some(
            InternetEgressConfig::new(
                "kube-system".into(),
                BTreeMap::from([("k8s-app".into(), "kube-dns".into())]),
                Vec::new(),
            )
            .unwrap(),
        ),
        jump_host_namespace: "access".into(),
        jump_host_pod_labels: BTreeMap::new(),
        storage_class_name: None,
        scratch_storage_class_name: Some("local-scratch".into()),
        web_shell_domain: None,
        port_mapping_domain: None,
        higress_gateway_name: "higress".into(),
        higress_https_section_name: "https".into(),
        internal_ssh_node_port_enabled: false,
        internal_ssh_via_jump: false,
    }
}

struct Runtime {
    set: Value,
    pod: Mutex<Option<Value>>,
    fail: AtomicBool,
    storage: BTreeMap<String, Value>,
    deletes: Mutex<Vec<Value>>,
    created_scratch: Mutex<Option<Value>>,
}

impl Runtime {
    fn new(workspace: &Workspace, builder: &ResourceBuilder) -> Self {
        let mut set = serde_json::to_value(builder.build(workspace).unwrap().stateful_set).unwrap();
        set["metadata"]["uid"] = json!("set-current");
        set["metadata"]["generation"] = json!(1);
        // This deliberately remains stale Ready throughout the replacement Pod's Pending phase.
        set["status"] = json!({"observedGeneration":1,"replicas":1,"readyReplicas":1,"updatedReplicas":1,
            "currentRevision":"revision-current","updateRevision":"revision-current"});
        let mut metadata = set["spec"]["template"]["metadata"].clone();
        metadata["name"] = json!(format!("{}-0", set["metadata"]["name"].as_str().unwrap()));
        metadata["namespace"] = json!(WORKSPACE_NAMESPACE);
        metadata["uid"] = json!("replacement-pod");
        metadata["labels"]["controller-revision-hash"] = json!("revision-current");
        metadata["ownerReferences"] = json!([{"apiVersion":"apps/v1","kind":"StatefulSet",
            "name":set["metadata"]["name"],"uid":"set-current","controller":true}]);
        Self {
            set,
            pod: Mutex::new(Some(
                json!({"apiVersion":"v1","kind":"Pod","metadata":metadata,"status":{"phase":"Pending"}}),
            )),
            fail: AtomicBool::new(false),
            storage: BTreeMap::new(),
            deletes: Mutex::new(Vec::new()),
            created_scratch: Mutex::new(None),
        }
    }

    fn client(self: &Arc<Self>) -> kube::Client {
        let runtime = self.clone();
        kube::Client::new(
            service_fn(move |request: Request<kube::client::Body>| {
                let runtime = runtime.clone();
                async move {
                    if request.method() == Method::POST {
                        assert_eq!(
                            request.uri().path(),
                            format!(
                                "/api/v1/namespaces/{WORKSPACE_NAMESPACE}/persistentvolumeclaims"
                            )
                        );
                        let claim: Value = serde_json::from_slice(
                            &request.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        assert!(
                            runtime
                                .created_scratch
                                .lock()
                                .unwrap()
                                .replace(claim.clone())
                                .is_none()
                        );
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::CREATED)
                                .header("content-type", "application/json")
                                .body(Body::from(claim.to_string()))
                                .unwrap(),
                        );
                    }
                    if request.method() == Method::DELETE {
                        assert!(
                            !runtime.storage.is_empty(),
                            "ordinary readiness checks stay read-only"
                        );
                        assert!(request.uri().path().contains("/pods/"));
                        let options: Value = serde_json::from_slice(
                            &request.into_body().collect().await.unwrap().to_bytes(),
                        )
                        .unwrap();
                        let mut pod = runtime.pod.lock().unwrap();
                        let current = pod.as_ref().unwrap();
                        assert_eq!(options["preconditions"]["uid"], current["metadata"]["uid"]);
                        assert_eq!(
                            options["preconditions"]["resourceVersion"],
                            current["metadata"]["resourceVersion"]
                        );
                        assert!(options.get("gracePeriodSeconds").is_none());
                        runtime.deletes.lock().unwrap().push(options);
                        *pod = None;
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Body::from(
                                    json!({"apiVersion":"v1","kind":"Status","status":"Success"})
                                        .to_string(),
                                ))
                                .unwrap(),
                        );
                    }
                    assert_eq!(
                        request.method(),
                        Method::GET,
                        "runtime observation must never reapply workspace resources"
                    );
                    let (status, body) = if runtime.fail.load(Ordering::SeqCst) {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"ServiceUnavailable","message":"injected read failure","code":503}),
                        )
                    } else if request.uri().path().contains("/statefulsets/") {
                        (StatusCode::OK, runtime.set.clone())
                    } else if let Some(object) = runtime.storage.get(request.uri().path()) {
                        (StatusCode::OK, object.clone())
                    } else if request.uri().path().contains("/persistentvolumeclaims/") {
                        (
                            StatusCode::NOT_FOUND,
                            json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"NotFound","message":"missing","code":404}),
                        )
                    } else {
                        assert!(request.uri().path().contains("/pods/"));
                        runtime.pod.lock().unwrap().clone().map(|pod| (StatusCode::OK, pod)).unwrap_or_else(||
                        (StatusCode::NOT_FOUND, json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"NotFound","message":"missing","code":404})))
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                }
            }),
            "default",
        )
    }
}

fn worker(
    database: &Database,
    observer: &WorkspaceObservations,
    runtime: &Arc<Runtime>,
) -> JobWorker<WorkspaceReconcileHandler> {
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let handler = WorkspaceReconcileHandler::new(
        database.clone(),
        cipher,
        builder(),
        KubernetesCoordinator::new(runtime.client(), builder()),
    )
    .with_observations(observer.clone());
    JobWorker::new(
        database.clone(),
        Arc::new(handler),
        "ready-loss-worker".into(),
    )
}

#[tokio::test]
async fn ready_workspace_automatically_replaces_inactive_scratch_consumer_and_recovers() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, true).await;
    let mut runtime = Runtime::new(&workspace, &builder());
    let names = builder().runtime_names(&workspace).unwrap().resources;
    let home_name = names.data_pvc_ordinal_zero();
    let scratch_name = format!("{}-workspace-scratch", names.pod_ordinal_zero());
    let labels = runtime.set["metadata"]["labels"].clone();
    {
        let mut current = runtime.pod.lock().unwrap();
        let pod = current.as_mut().unwrap();
        pod["metadata"]["creationTimestamp"] = json!("2026-11-04T06:01:46Z");
        pod["metadata"]["resourceVersion"] = json!("stalled-pod-rv");
        pod["spec"] = runtime.set["spec"]["template"]["spec"].clone();
        pod["spec"]["nodeName"] = json!("worker-1");
        let volumes = pod["spec"]["volumes"].as_array_mut().unwrap();
        *volumes
            .iter_mut()
            .find(|volume| volume["name"] == "workspace-scratch")
            .unwrap() = json!({
            "name":"workspace-scratch","ephemeral":{"volumeClaimTemplate":{"spec":{
                "accessModes":["ReadWriteOnce"],"storageClassName":"local-scratch"}}}});
        volumes.push(json!({"name":names.data_claim_template,"persistentVolumeClaim":{"claimName":home_name}}));
        let statuses = |containers: &Value, exit_code: i32| {
            containers.as_array().into_iter().flatten().map(|container| json!({
            "name":container["name"],"image":"example/workspace:1","imageID":"image-id","ready":false,
            "restartCount":0,"state":{"terminated":{"exitCode":exit_code,"reason":if exit_code == 0 {"Completed"} else {"Unknown"}}}})).collect::<Vec<_>>()
        };
        pod["status"] = json!({"phase":"Running","conditions":[{"type":"Ready","status":"False"}],
            "containerStatuses":statuses(&pod["spec"]["containers"],255),"initContainerStatuses":statuses(&pod["spec"]["initContainers"],0)});
    }
    let mut scratch_labels = labels.clone();
    scratch_labels["workspace.memeloop.dev/storage-role"] = json!("temporary");
    runtime.storage.extend([
        (format!("/api/v1/namespaces/{WORKSPACE_NAMESPACE}/persistentvolumeclaims/{scratch_name}"),json!({
            "apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":scratch_name,"namespace":WORKSPACE_NAMESPACE,
                "uid":"new-empty-scratch","creationTimestamp":"2026-11-04T06:04:08Z","labels":scratch_labels,
                "ownerReferences":[{"apiVersion":"v1","kind":"Pod","name":names.pod_ordinal_zero(),"uid":"replacement-pod","controller":true}]},
            "spec":{"storageClassName":"local-scratch"},"status":{"phase":"Pending"}})),
        (format!("/api/v1/namespaces/{WORKSPACE_NAMESPACE}/persistentvolumeclaims/{home_name}"),json!({
            "apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":home_name,"namespace":WORKSPACE_NAMESPACE,
                "uid":"original-home","creationTimestamp":"2026-11-04T06:00:00Z","labels":labels},
            "spec":{"volumeName":"original-home-pv"},"status":{"phase":"Bound","capacity":{"storage":"20Gi"}}})),
        ("/api/v1/persistentvolumes/original-home-pv".into(),json!({"apiVersion":"v1","kind":"PersistentVolume",
            "metadata":{"name":"original-home-pv","uid":"original-home-pv-uid"},"spec":{"claimRef":{
                "name":home_name,"namespace":WORKSPACE_NAMESPACE,"uid":"original-home"}},"status":{"phase":"Bound"}})),
        ("/apis/storage.k8s.io/v1/storageclasses/local-scratch".into(),json!({"apiVersion":"storage.k8s.io/v1","kind":"StorageClass",
            "metadata":{"name":"local-scratch"},"provisioner":"topolvm.io","volumeBindingMode":"WaitForFirstConsumer"})),
    ]);
    let runtime = Arc::new(runtime);
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let replacement = runtime.pod.lock().unwrap().clone().unwrap();
    observer
        .apply_event(
            WatchEvent::Modified(
                serde_json::from_value::<StatefulSet>(runtime.set.clone()).unwrap(),
            ),
            &mut None,
        )
        .await;
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(replacement.clone()).unwrap()),
            &mut None,
        )
        .await;
    let worker = worker(&database, &observer, &runtime);
    assert!(worker.run_once(unix_now()).await.unwrap());
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap().state,
        WorkspaceState::Starting
    );
    assert!(runtime.pod.lock().unwrap().is_none());
    assert_eq!(runtime.deletes.lock().unwrap().len(), 1);
    let mut ready = replacement;
    ready["metadata"]["uid"] = json!("recovered-pod");
    ready["status"] = json!({"phase":"Running","conditions":[{"type":"Ready","status":"True"}]});
    *runtime.pod.lock().unwrap() = Some(ready.clone());
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(ready).unwrap()),
            &mut None,
        )
        .await;
    assert!(worker.run_once(unix_now()).await.unwrap());
    let recovered = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovered.state, WorkspaceState::Ready);
    assert_eq!(recovered.generation, workspace.generation);
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
    assert_eq!(
        runtime.storage[&format!(
            "/api/v1/namespaces/{WORKSPACE_NAMESPACE}/persistentvolumeclaims/{home_name}"
        )]["metadata"]["uid"],
        json!("original-home")
    );
}

#[tokio::test]
async fn ready_workspace_restores_a_missing_canonical_scratch_for_its_pending_pod() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let builder = builder();
    let runtime = Arc::new(Runtime::new(&workspace, &builder));
    let mut pending = runtime.pod.lock().unwrap().clone().unwrap();
    pending["spec"] = runtime.set["spec"]["template"]["spec"].clone();
    *runtime.pod.lock().unwrap() = Some(pending.clone());
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let mut rv = None;
    observer
        .apply_event(
            WatchEvent::Modified(
                serde_json::from_value::<StatefulSet>(runtime.set.clone()).unwrap(),
            ),
            &mut rv,
        )
        .await;
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(pending.clone()).unwrap()),
            &mut rv,
        )
        .await;
    let worker = worker(&database, &observer, &runtime);
    assert!(worker.run_once(unix_now()).await.unwrap());
    let recovering = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovering.state, WorkspaceState::Starting);
    assert_eq!(recovering.generation, workspace.generation);
    let desired = builder.build(&workspace).unwrap().scratch_claim.unwrap();
    assert_eq!(
        runtime.created_scratch.lock().unwrap().as_ref(),
        Some(&serde_json::to_value(desired).unwrap())
    );
    let mut ready = pending;
    ready["spec"]["nodeName"] = json!("worker-1");
    ready["status"] = json!({"phase":"Running","conditions":[{"type":"Ready","status":"True"}]});
    *runtime.pod.lock().unwrap() = Some(ready.clone());
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(ready).unwrap()),
            &mut rv,
        )
        .await;
    assert!(worker.run_once(unix_now()).await.unwrap());
    let recovered = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovered.state, WorkspaceState::Ready);
    assert_eq!(recovered.generation, workspace.generation);
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
    assert!(runtime.deletes.lock().unwrap().is_empty());
}

async fn exercise(database: Database) {
    let workspace = seed(&database, false).await;
    let runtime = Arc::new(Runtime::new(&workspace, &builder()));
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    {
        let mut state = observer.state.lock().unwrap();
        StatefulSet::update(
            &mut state,
            serde_json::from_value(runtime.set.clone()).unwrap(),
            INSTALLATION,
            false,
        );
        // The old Ready Pod disappeared. A matching replacement remains Pending.
        let mut old = runtime.pod.lock().unwrap().clone().unwrap();
        old["metadata"]["uid"] = json!("old-ready-pod");
        old["status"] = json!({"phase":"Running","conditions":[{"type":"Ready","status":"True"}]});
        Pod::update(
            &mut state,
            serde_json::from_value(old).unwrap(),
            INSTALLATION,
            false,
        );
    }
    let mut rv = None;
    let mut foreign = runtime.pod.lock().unwrap().clone().unwrap();
    foreign["metadata"]["labels"][OWNER_INSTALLATION_LABEL] = json!("another-installation");
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(foreign).unwrap()),
            &mut rv,
        )
        .await;
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
    let pending = runtime.pod.lock().unwrap().clone().unwrap();
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(pending).unwrap()),
            &mut rv,
        )
        .await;
    let counts = database.job_counts().await.unwrap();
    assert_eq!(counts.pending, 1);
    // A second resource stream and duplicate event coalesce with the first durable job.
    observer
        .apply_event(
            WatchEvent::Modified(
                serde_json::from_value::<StatefulSet>(runtime.set.clone()).unwrap(),
            ),
            &mut rv,
        )
        .await;
    assert_eq!(database.job_counts().await.unwrap().pending, 1);
    let worker = worker(&database, &observer, &runtime);
    assert!(worker.run_once(unix_now()).await.unwrap());
    let recovering = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovering.state, WorkspaceState::Starting);
    assert_eq!(recovering.generation, workspace.generation);
    let parked = database
        .list_parked_workspace_jobs(None, 256, unix_now())
        .await
        .unwrap();
    assert_eq!(parked.jobs.len(), 1);
    assert_eq!(parked.jobs[0].generation, workspace.generation);
    assert_eq!(parked.jobs[0].desired_replicas, 1);
    assert!(
        !worker.run_once(unix_now()).await.unwrap(),
        "no immediate repeated GET while Pending"
    );
    let ready = {
        let mut pod = runtime.pod.lock().unwrap();
        let pod = pod.as_mut().unwrap();
        pod["status"] = json!({"phase":"Running","conditions":[{"type":"Ready","status":"True"}]});
        pod.clone()
    };
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(ready).unwrap()),
            &mut rv,
        )
        .await;
    assert!(
        worker.run_once(unix_now()).await.unwrap(),
        "Ready event must wake the parked job before its deadline"
    );
    let ready = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(ready.state, WorkspaceState::Ready);
    assert_eq!(ready.generation, workspace.generation);
    assert_eq!(database.job_counts().await.unwrap().pending, 0);

    // Kube read failure retains Ready instead of falsely reporting a lost Pod.
    runtime.fail.store(true, Ordering::SeqCst);
    let (a, b) = tokio::join!(
        database.enqueue_ready_workspace_observation(workspace.id, unix_now()),
        database.enqueue_ready_workspace_observation(workspace.id, unix_now())
    );
    assert_eq!(usize::from(a.unwrap()) + usize::from(b.unwrap()), 1);
    assert!(worker.run_once(unix_now()).await.unwrap());
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap().state,
        WorkspaceState::Ready
    );

    // A user Stop supersedes the parked observation. It must neither recover Ready
    // nor run deletion/reconcile writes when its old job becomes claimable.
    let stopping = database
        .request_workspace_action(
            workspace.id,
            WorkspaceAction::Stop,
            workspace.owner_id,
            unix_now(),
        )
        .await
        .unwrap();
    assert!(
        database
            .list_parked_workspace_jobs(None, 256, unix_now())
            .await
            .unwrap()
            .jobs
            .is_empty(),
        "old-generation parked marker is no longer eligible"
    );
    let stale = ClaimedJob {
        id: Uuid::now_v7(),
        kind: "reconcile_workspace".into(),
        workspace_id: Some(workspace.id),
        payload: json!({"generation":workspace.generation,"runtime_observation":true}),
        attempts: 1,
        lease_expires_at: unix_now() + 60,
    };
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let handler = WorkspaceReconcileHandler::new(
        database.clone(),
        cipher,
        builder(),
        KubernetesCoordinator::new(runtime.client(), builder()),
    );
    assert!(
        handler.handle(&stale).await.is_ok(),
        "stale observation must finish without GET or apply"
    );
    let deleting = database
        .request_workspace_action(
            workspace.id,
            WorkspaceAction::Delete,
            workspace.owner_id,
            unix_now(),
        )
        .await
        .unwrap();
    assert!(
        handler.handle(&stale).await.is_ok(),
        "observation must not enter the deletion reconciler"
    );
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap(),
        deleting
    );
    assert_eq!(stopping.generation, workspace.generation + 1);
    // Enqueue refuses stopped-intent workspaces, even when their cached Pod was Ready.
    assert!(
        !database
            .enqueue_ready_workspace_observation(workspace.id, unix_now())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn loss_during_an_earlier_ready_job_is_rechecked_after_that_job_completes() {
    for recovering in [false, true] {
        let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
            .await
            .unwrap();
        let workspace = seed(&database, false).await;
        let runtime = Arc::new(Runtime::new(&workspace, &builder()));
        let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
        assert!(
            database
                .enqueue_ready_workspace_observation(workspace.id, unix_now())
                .await
                .unwrap()
        );
        let earlier = database
            .claim_job("earlier-ready-read", unix_now(), Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        if recovering {
            database
                .record_workspace_observation(
                    workspace.id,
                    workspace.generation,
                    WorkspaceObservation::NotReady,
                    workspace.owner_id,
                    unix_now(),
                )
                .await
                .unwrap()
                .unwrap();
        }
        let pending = runtime.pod.lock().unwrap().clone().unwrap();
        observer
            .apply_event(
                WatchEvent::Modified(serde_json::from_value::<Pod>(pending).unwrap()),
                &mut None,
            )
            .await;
        assert!(
            observer
                .state
                .lock()
                .unwrap()
                .ready_checks
                .contains_key(&workspace.id)
        );
        assert_eq!(database.job_counts().await.unwrap().pending, 0);
        // Its GET had already returned Ready before the loss, so it leaves the row Ready.
        if recovering {
            database
                .record_workspace_observation(
                    workspace.id,
                    workspace.generation,
                    WorkspaceObservation::Ready,
                    workspace.owner_id,
                    unix_now(),
                )
                .await
                .unwrap()
                .unwrap();
        }
        database
            .complete_job(earlier.id, "earlier-ready-read", unix_now())
            .await
            .unwrap();
        observer.repair().await.unwrap();
        assert_eq!(database.job_counts().await.unwrap().pending, 1);
        assert!(
            worker(&database, &observer, &runtime)
                .run_once(unix_now())
                .await
                .unwrap()
        );
        assert_eq!(
            database.get_workspace(workspace.id).await.unwrap().state,
            WorkspaceState::Starting
        );
    }
}

#[tokio::test]
async fn complete_relist_finds_ready_rows_with_no_cached_pod_or_statefulset() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    {
        let mut state = observer.state.lock().unwrap();
        state.pods_listed = true;
        state.sets_listed = true;
        state.ready_scan_pending = true;
    }
    observer.scan_ready_after_relist().await.unwrap();
    assert_eq!(database.job_counts().await.unwrap().pending, 1);
    observer.scan_ready_after_relist().await.unwrap();
    assert_eq!(database.job_counts().await.unwrap().pending, 1);
    let runtime = Arc::new(Runtime::new(&workspace, &builder()));
    *runtime.pod.lock().unwrap() = None;
    assert!(
        worker(&database, &observer, &runtime)
            .run_once(unix_now())
            .await
            .unwrap()
    );
    let recovering = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovering.state, WorkspaceState::Starting);
    assert_eq!(recovering.generation, workspace.generation);
}

#[tokio::test]
async fn events_deliver_only_the_current_workspace_hint_and_repair_handles_the_rest() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let runtime = Runtime::new(&workspace, &builder());
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let unrelated = Uuid::now_v7();
    observer
        .state
        .lock()
        .unwrap()
        .request_ready_check(unrelated);
    let pending = runtime.pod.lock().unwrap().clone().unwrap();
    let mut foreign = pending.clone();
    foreign["metadata"]["labels"][OWNER_INSTALLATION_LABEL] = json!("another-installation");
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(foreign).unwrap()),
            &mut None,
        )
        .await;
    assert!(
        observer
            .state
            .lock()
            .unwrap()
            .ready_checks
            .contains_key(&unrelated),
        "an unowned event must not deliver another workspace's hint"
    );
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
    observer
        .apply_event(
            WatchEvent::Modified(serde_json::from_value::<Pod>(pending).unwrap()),
            &mut None,
        )
        .await;
    assert_eq!(database.job_counts().await.unwrap().pending, 1);
    assert!(
        observer
            .state
            .lock()
            .unwrap()
            .ready_checks
            .contains_key(&unrelated),
        "an owned event must deliver only its own workspace hint"
    );
    observer.repair().await.unwrap();
    assert!(
        !observer
            .state
            .lock()
            .unwrap()
            .ready_checks
            .contains_key(&unrelated),
        "the existing repair pass must process unrelated retained hints"
    );
}

#[tokio::test]
async fn newer_hint_ticket_survives_an_older_delivery_result() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let (old, new) = {
        let mut state = observer.state.lock().unwrap();
        state.request_ready_check(workspace.id);
        let old = state.ready_checks[&workspace.id];
        state.request_ready_check(workspace.id);
        (old, state.ready_checks[&workspace.id])
    };
    observer.deliver_ready_check(workspace.id, old).await;
    assert_eq!(database.job_counts().await.unwrap().pending, 1);
    assert_eq!(
        observer
            .state
            .lock()
            .unwrap()
            .ready_checks
            .get(&workspace.id),
        Some(&new),
        "a delayed delivery may clear only the ticket it captured"
    );
}

#[tokio::test]
async fn sqlite_ready_loss_recovers_without_reapplying_or_changing_generation() {
    exercise(
        Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
            .await
            .unwrap(),
    )
    .await;
}

#[tokio::test]
async fn runtime_watch_recovers_the_applied_generation_before_its_deadline() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let runtime = Arc::new(Runtime::new(&workspace, &builder()));
    let desired = database
        .bind_workspace_home_volume(
            workspace.id,
            &WorkspaceHomeVolumeBinding {
                namespace: WORKSPACE_NAMESPACE.to_owned(),
                claim_name: "existing-home".to_owned(),
                claim_uid: "existing-home-uid".to_owned(),
                capacity_gib: 20,
            },
            workspace.generation,
            workspace.owner_id,
            unix_now(),
            true,
        )
        .await
        .unwrap();
    assert_eq!(desired.generation, workspace.generation + 1);
    let coordinator = KubernetesCoordinator::new(runtime.client(), builder());
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let worker = worker(&database, &observer, &runtime);
    let set_pod_status = |status| {
        let mut pod = runtime.pod.lock().unwrap();
        let pod = pod.as_mut().unwrap();
        pod["status"] = status;
        serde_json::from_value::<Pod>(pod.clone()).unwrap()
    };
    let ready = json!({"phase":"Running","conditions":[{"type":"Ready","status":"True"}]});
    observer
        .apply_event(
            WatchEvent::Modified(
                serde_json::from_value::<StatefulSet>(runtime.set.clone()).unwrap(),
            ),
            &mut None,
        )
        .await;
    observer
        .apply_event(
            WatchEvent::Modified(set_pod_status(ready.clone())),
            &mut None,
        )
        .await;
    assert!(
        !coordinator
            .has_observed_replicas(&desired, 1)
            .await
            .unwrap()
    );
    assert!(worker.run_once(unix_now()).await.unwrap());
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap().state,
        WorkspaceState::Ready
    );
    assert_eq!(database.job_counts().await.unwrap().pending, 0);

    observer
        .apply_event(
            WatchEvent::Modified(set_pod_status(json!({"phase":"Pending"}))),
            &mut None,
        )
        .await;
    assert!(worker.run_once(unix_now()).await.unwrap());
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap().state,
        WorkspaceState::Starting
    );
    let parked = database
        .list_parked_workspace_jobs(None, 256, unix_now())
        .await
        .unwrap();
    assert_eq!(parked.jobs.len(), 1);
    let parked = &parked.jobs[0];
    assert!(parked.runtime_observation);
    assert_eq!(parked.generation, desired.generation);
    assert!(!worker.run_once(unix_now()).await.unwrap());

    observer
        .apply_event(WatchEvent::Modified(set_pod_status(ready)), &mut None)
        .await;
    let now = unix_now();
    assert!(
        now < parked.until,
        "the Pod event must wake before the deadline"
    );
    assert!(worker.run_once(now).await.unwrap());
    let recovered = database.get_workspace(workspace.id).await.unwrap();
    assert_eq!(recovered.state, WorkspaceState::Ready);
    assert_eq!(recovered.generation, desired.generation);
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
    assert!(runtime.deletes.lock().unwrap().is_empty());
    assert!(runtime.created_scratch.lock().unwrap().is_none());
}

#[tokio::test]
async fn queued_replacements_keep_one_wake_and_release_it_on_shutdown() {
    let database = Database::connect("sqlite::memory:", INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    let workspace = seed(&database, false).await;
    let observer = WorkspaceObservations::new(database, INSTALLATION.parse().unwrap());
    let deliveries = Deliveries::new(&observer);
    let now = unix_now();
    let job = ParkedWorkspaceJob {
        id: Uuid::now_v7(),
        workspace_id: workspace.id,
        payload_json: "parked".into(),
        until: now + 60,
        generation: workspace.generation,
        reconciled_at: now,
        desired_replicas: 1,
        runtime_observation: false,
    };
    let cycle = Cycle::for_job(&job);
    assert!(observer.state.lock().unwrap().register(job, now).is_empty());
    let mut set: StatefulSet =
        serde_json::from_value(Runtime::new(&workspace, &builder()).set).unwrap();
    for uid in ["first", "second", "third"] {
        set.metadata.uid = Some(uid.into());
        observer.schedule_event(&deliveries, WatchEvent::Added(set.clone()), &mut None);
    }
    {
        let work = deliveries.work.lock().unwrap();
        assert_eq!(work.queue.len(), 1);
        let wakes = &work.pending[&workspace.id].reservations;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].edge, 3);
    }
    assert_eq!(
        observer.state.lock().unwrap().cycles[&cycle]
            .in_flight
            .len(),
        1
    );
    drop(deliveries);
    assert!(
        observer.state.lock().unwrap().cycles[&cycle]
            .in_flight
            .is_empty()
    );
}

#[tokio::test]
async fn postgres_ready_loss_recovers_and_coalesces_concurrent_producers() {
    with_postgres(exercise).await;
}

#[tokio::test]
async fn postgres_locked_workspace_does_not_stall_watch_or_other_workspace() {
    with_postgres(locked_watch).await;
}

async fn blocked_writers(pool: &sqlx::PgPool, blocker: i32) -> Vec<i32> {
    sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))")
        .bind(blocker)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn wait_idle(deliveries: &Deliveries) {
    loop {
        {
            let work = deliveries.work.lock().unwrap();
            if work.active.is_empty() && work.pending.is_empty() {
                return;
            }
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn postgres_all_writers_locked_fifth_progresses_and_repair_retries() {
    with_postgres(locked_writers).await;
}

async fn locked_writers(database: Database) {
    let free = seed(&database, false).await;
    let mut locked = Vec::new();
    for n in 0..WATCH_WRITERS {
        let workspace = seed_workspace(
            &database,
            free.organization_id,
            free.owner_id,
            free.template_id.unwrap(),
            &format!("Locked {n}"),
        )
        .await;
        locked.push(workspace.id);
    }
    let Database::Postgres { pool, .. } = &database else {
        unreachable!()
    };
    let mut lock = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    for id in &locked {
        sqlx::query("SELECT id FROM workspaces WHERE id = $1 FOR UPDATE")
            .bind(id.to_string())
            .fetch_one(&mut *lock)
            .await
            .unwrap();
    }
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let deliveries = Deliveries::new(&observer);
    let schedule = |id| {
        let mut state = observer.state.lock().unwrap();
        state.request_ready_check(id);
        deliveries.schedule(id, &mut state, Vec::new());
    };
    for id in &locked {
        schedule(*id);
    }
    let tickets = observer.state.lock().unwrap().ready_checks.clone();
    let scenario = async {
        let writers = loop {
            let pids = blocked_writers(pool, blocker).await;
            if pids.len() == WATCH_WRITERS {
                break pids;
            }
            tokio::task::yield_now().await;
        };
        schedule(free.id);
        wait_idle(&deliveries).await;
        // Keep the locks while checking that the original transactions ended.
        // The shared pool may reuse a writer for this very query.
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE pid = ANY($1) \
             AND pid <> pg_backend_pid() AND xact_start IS NOT NULL)",
        )
        .bind(&writers)
        .fetch_one(pool)
        .await
        .unwrap()
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(observer.state.lock().unwrap().ready_checks, tickets);
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT workspace_id FROM jobs WHERE status = 'pending'")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(pending, [free.id.to_string()]);
        lock.rollback().await.unwrap();
        observer.schedule_repair(&deliveries).await.unwrap();
        wait_idle(&deliveries).await;
        assert!(observer.state.lock().unwrap().ready_checks.is_empty());
        assert_eq!(
            database.job_counts().await.unwrap().pending as usize,
            locked.len() + 1
        );
    };
    tokio::select! {
        _ = observer.write_observations(&deliveries) => panic!("writers exited"),
        result = tokio::time::timeout(DELIVERY_TIMEOUT * 3, scenario) => result.expect("blocked writers did not recover"),
    }
}

async fn locked_watch(database: Database) {
    let a = seed(&database, false).await;
    let b = seed_workspace(
        &database,
        a.organization_id,
        a.owner_id,
        a.template_id.unwrap(),
        "Other workspace",
    )
    .await;
    let observer = WorkspaceObservations::new(database.clone(), INSTALLATION.parse().unwrap());
    let pod = |workspace: &Workspace| -> Pod {
        let runtime = Runtime::new(workspace, &builder());
        serde_json::from_value(runtime.pod.into_inner().unwrap().unwrap()).unwrap()
    };
    let old = pod(&a);
    let mut replacement = old.clone();
    replacement.metadata.uid = Some("recreated".into());
    let mut modified = replacement.clone();
    modified.spec = Some(k8s_openapi::api::core::v1::PodSpec {
        node_name: Some("latest-node".into()),
        ..Default::default()
    });
    let Database::Postgres { pool, .. } = &database else {
        unreachable!()
    };
    let mut lock = pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM workspaces WHERE id = $1 FOR UPDATE")
            .bind(a.id.to_string())
            .fetch_one(&mut *lock)
            .await
            .unwrap();
    let deliveries = Deliveries::new(&observer);
    let (tx, stream) = futures::channel::mpsc::unbounded();
    let (_shutdown, mut shutdown) = watch::channel(false);
    let mut rv = None;
    let scenario = async {
        tx.unbounded_send(Ok(WatchEvent::Added(old.clone())))
            .unwrap();
        // Synchronize on the actual row wait, not an assumed SQL latency.
        while blocked_writers(pool, blocker).await.is_empty() {
            tokio::task::yield_now().await;
        }
        tx.unbounded_send(Ok(WatchEvent::Deleted(old.clone())))
            .unwrap();
        while observer.state.lock().unwrap().pods.contains_key(&a.id) {
            tokio::task::yield_now().await;
        }
        for event in [
            WatchEvent::Added(replacement),
            WatchEvent::Modified(modified),
            WatchEvent::Deleted(old), // Delayed tombstone must not erase the replacement.
            WatchEvent::Added(pod(&b)),
        ] {
            tx.unbounded_send(Ok(event)).unwrap();
        }
        loop {
            if database.job_counts().await.unwrap().pending == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let first: String =
            sqlx::query_scalar("SELECT workspace_id FROM jobs WHERE status = 'pending'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(first, b.id.to_string());
        {
            let state = observer.state.lock().unwrap();
            assert_eq!(state.pods[&a.id].uid, "recreated");
            assert_eq!(state.pods[&a.id].node.as_deref(), Some("latest-node"));
            let work = deliveries.work.lock().unwrap();
            assert!(work.active.contains(&a.id));
            assert!(work.pending.contains_key(&a.id));
            assert!(!work.queue.contains(&a.id));
        }
        lock.rollback().await.unwrap();
        wait_idle(&deliveries).await;
        assert_eq!(database.job_counts().await.unwrap().pending, 2);
    };
    tokio::select! {
        _ = observer.consume_stream(&deliveries, stream, &mut rv, &mut shutdown) => panic!("watch exited"),
        _ = observer.write_observations(&deliveries) => panic!("writers exited"),
        result = tokio::time::timeout(Duration::from_secs(10), scenario) => result.expect("watch stalled behind a workspace row lock"),
    }
}

async fn with_postgres(run: impl AsyncFnOnce(Database)) {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = format!("mwc_ready_loss_{}", Uuid::now_v7().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let database = Database::connect(scoped.as_str(), INSTALLATION.parse().unwrap())
        .await
        .unwrap();
    run(database.clone()).await;
    if let Database::Postgres { pool, .. } = database {
        pool.close().await;
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
