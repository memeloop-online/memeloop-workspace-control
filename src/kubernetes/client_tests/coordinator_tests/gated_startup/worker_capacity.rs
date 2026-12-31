//! Finite worker/watch mechanism acceptance, not CSI or sustained creation throughput.
use super::*;
use crate::{
    auth::ApiKeyScope,
    crypto::EnvelopeCipher,
    jobs::{
        ControlPlaneJobHandler, JobHandler, JobHandlerError, JobWorker, WebhookDeliveryHandler,
        WorkspaceReconcileHandler,
    },
    kubernetes::{OWNER_INSTALLATION_LABEL, WorkspaceObservations},
    observability::Observability,
    quota::QuotaResources,
    storage::{
        ClaimedJob, CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, Database,
        ShrinkWorkspaceUpdate, StorageError, StorageShrinkPhase, StorageShrinkRequest,
    },
    templates::WorkspaceTemplateDocument,
};
use axum::{Router, response::IntoResponse};
use futures::FutureExt;
use std::{io::Write, panic::AssertUnwindSafe, sync::atomic::AtomicU64, time::Instant};
use tokio::{
    net::TcpListener,
    sync::{Barrier, oneshot, watch},
};

#[derive(Clone, Copy)]
struct Load {
    workspaces: usize,
    slots: usize,
    write_delay_ms: u64,
    enforce_peak: bool,
}

const ACCEPTANCE: Load = Load {
    workspaces: 32,
    slots: 4,
    write_delay_ms: 0,
    enforce_peak: true,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_workers_park_and_shared_relist_completes_all_before_repair() {
    sqlite_case(ACCEPTANCE).await;
}

#[tokio::test]
async fn jump_startup_retries_publication_from_checkpoint_before_committing_ready() {
    let database = Database::connect("sqlite::memory:", "public-a".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    seed(&database, 1).await;
    let mut job = database
        .claim_job("jump", now(), Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let id = job.workspace_id.unwrap();
    let http = Arc::new(HttpState::default());
    let service = service_fn({
        let http = http.clone();
        move |request: Request<kube::client::Body>| {
            let http = http.clone();
            async move { Ok::<_, Infallible>(http.respond(request.map(Body::new)).await) }
        }
    });
    let builder = coordinator(Arc::new(GateMock::default())).builder;
    let handler = WorkspaceReconcileHandler::new(
        database.clone(),
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap(),
        builder.clone(),
        KubernetesCoordinator::new(kube::Client::new(service, "default"), builder),
    );
    let Err(JobHandlerError::PendingWithCheckpoint {
        payload,
        retry_after_seconds: None,
        ..
    }) = handler.handle(&job).await
    else {
        panic!("initial apply must wait for the Pod");
    };
    job.payload = payload;
    let writes = http.mock.writes.lock().unwrap().len();
    let mut gets = http.verbs()["GET"];
    http.ready(1);
    let [throttled, unavailable] = busy_discovery_responses();
    for (response, delay) in [(ssh_slices(None), 1), (throttled, 5), (unavailable, 5)] {
        *http.next_ssh_slices.lock().unwrap() = Some(response);
        let Err(JobHandlerError::PendingWithCheckpoint {
            payload,
            retry_after_seconds,
            ..
        }) = handler.handle(&job).await
        else {
            panic!("a Ready Pod without confirmed SSH publication must stay pending");
        };
        assert_eq!(retry_after_seconds, Some(delay));
        gets += 3;
        assert_eq!(http.verbs()["GET"], gets);
        assert_eq!(payload, job.payload);
        assert_eq!(
            database.get_workspace(id).await.unwrap().state,
            WorkspaceState::Provisioning
        );
        job.payload = payload;
    }

    handler.handle(&job).await.unwrap();
    assert_eq!(http.verbs()["GET"], gets + 3);
    assert_eq!(http.mock.writes.lock().unwrap().len(), writes);
    assert_eq!(
        database.get_workspace(id).await.unwrap().state,
        WorkspaceState::Ready
    );
}

#[tokio::test]
async fn deletion_rechecks_an_accepted_delete_early_but_waits_on_a_finalizer() {
    let database = Database::connect("sqlite::memory:", "public-a".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    seed(&database, 1).await;
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    let (id, short): (String, String) =
        sqlx::query_as("UPDATE workspaces SET state = 'deleting' RETURNING id, short_id")
            .fetch_one(pool)
            .await
            .unwrap();
    let mock = Arc::new(GateMock::default());
    let namespace = "/api/v1/namespaces/memeloop-workspace-control";
    mock.objects.lock().unwrap().insert(
        namespace.to_owned(),
        json!({"apiVersion":"v1","kind":"Namespace","metadata":{
            "name":"memeloop-workspace-control","labels":{(OWNER_INSTALLATION_LABEL):"public-a"}
        }}),
    );
    let coordinator = coordinator(mock.clone()).with_workspace_cluster_access(false);
    let handler = WorkspaceReconcileHandler::new(
        database.clone(),
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap(),
        coordinator.builder.clone(),
        coordinator,
    );
    let worker = JobWorker::new(database.clone(), Arc::new(handler), "delete-test".into());
    let path = format!("{namespace}/services/w-{short}");
    let mut at = now();
    // Kubernetes accepts the first DELETE but retains the same Service behind a finalizer.
    for (timestamp, delay) in [(None, 1), (Some("2026-10-21T00:00:00Z"), 5)] {
        mock.objects.lock().unwrap().insert(
            path.clone(),
            json!({"apiVersion":"v1","kind":"Service","metadata":{
                "name":format!("w-{short}"),"uid":"service-uid","deletionTimestamp":timestamp,
                "finalizers":["example.invalid/cleanup"],
                "labels":ownership_labels("public-a", Uuid::parse_str(&id).unwrap())
            }}),
        );
        assert!(worker.run_once(at).await.unwrap());
        assert_eq!(mock.object(&path).is_some(), timestamp.is_some());
        let (due, updated, attempts, watched): (i64, i64, i64, bool) = sqlx::query_as(
            "SELECT available_at, updated_at, attempts, json_type(payload_json, '$.runtime_wait') IS NOT NULL \
             FROM jobs WHERE status = 'pending'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!((due - updated, attempts, watched), (delay, 0, false));
        assert!(!worker.run_once(due - 1).await.unwrap());
        at = due;
    }
}

#[tokio::test]
async fn foreign_namespace_rejects_create_and_a_later_standalone_mapping_job_without_writes() {
    let database = Database::connect("sqlite::memory:", "public-a".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    seed(&database, 1).await;
    let mock = Arc::new(GateMock::default());
    let coordinator = coordinator(mock.clone());
    let namespace = "/api/v1/namespaces/memeloop-workspace-control";
    mock.objects.lock().unwrap().insert(
        namespace.to_owned(),
        json!({"apiVersion":"v1","kind":"Namespace","metadata":{
            "name":"memeloop-workspace-control", "labels":{(OWNER_INSTALLATION_LABEL):"other-installation"}
        }}),
    );
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let handler = ControlPlaneJobHandler::new(
        Some(WorkspaceReconcileHandler::new(
            database.clone(),
            cipher.clone(),
            coordinator.builder.clone(),
            coordinator,
        )),
        WebhookDeliveryHandler::new(database.clone(), cipher, Observability::default()).unwrap(),
    );
    let worker = JobWorker::new(database.clone(), Arc::new(handler), "namespace-test".into());
    assert!(worker.run_once(now()).await.unwrap());
    assert_eq!(database.job_counts().await.unwrap().failed, 1);
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    let workspace_id: String = sqlx::query_scalar("SELECT id FROM workspaces")
        .fetch_one(pool)
        .await
        .unwrap();
    let workspace_id = Uuid::parse_str(&workspace_id).unwrap();
    assert_eq!(
        database.get_workspace(workspace_id).await.unwrap().state,
        WorkspaceState::Failed
    );
    assert!(mock.writes.lock().unwrap().is_empty());

    // A separately queued route job must not bypass the namespace gate after initial rejection.
    database
        .enqueue_job(
            crate::storage::NewJob {
                kind: crate::storage::PORT_MAPPING_RECONCILE_JOB.to_owned(),
                workspace_id: Some(workspace_id),
                payload: json!({}),
                available_at: now(),
            },
            now(),
        )
        .await
        .unwrap();
    mock.events.lock().unwrap().clear();
    assert!(worker.run_once(now()).await.unwrap());
    assert_eq!(database.job_counts().await.unwrap().failed, 2);
    assert!(mock.writes.lock().unwrap().is_empty());
    assert_eq!(
        *mock.events.lock().unwrap(),
        [("GET".to_owned(), namespace.to_owned())]
    );
}

#[tokio::test]
async fn rejected_storage_jobs_finish_or_pause_without_automatic_rollback_or_requeue() {
    use StorageShrinkPhase::{Completed, Copying, Failed, Queued, Reclaiming};

    for (phase, has_helper, expected) in [
        (Queued, false, Failed),
        (Reclaiming, false, Completed),
        (Queued, true, Queued),
        (Copying, true, Copying),
    ] {
        let database = Database::connect("sqlite::memory:", "public-a".parse().unwrap())
            .await
            .unwrap();
        database.migrate().await.unwrap();
        seed(&database, 1).await;
        let Database::Sqlite { pool, .. } = &database else {
            unreachable!()
        };
        let (id, yaml): (String, String) =
            sqlx::query_as("SELECT id, template_snapshot_yaml FROM workspaces")
                .fetch_one(pool)
                .await
                .unwrap();
        let mut document = WorkspaceTemplateDocument::parse(&yaml).unwrap();
        document.spec.cluster_access = true;
        sqlx::query("UPDATE workspaces SET state = 'stopped', template_snapshot_yaml = $1")
            .bind(document.to_yaml().unwrap())
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM jobs").execute(pool).await.unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        let workspace = database.get_workspace(id).await.unwrap();
        let at = now();
        let mut operation = database
            .enqueue_storage_shrink(
                id,
                StorageShrinkRequest {
                    home_gib: Some(8),
                    temporary_storage_gib: None,
                    expected_generation: workspace.generation,
                    reclaim_source: false,
                    move_to: None,
                    upgrade_scratch_runtime: false,
                },
                workspace.owner_id,
                at,
            )
            .await
            .unwrap();
        operation.phase = phase;
        if has_helper {
            operation
                .helper_pod_uids
                .insert("helper".into(), "pinned-uid".into());
        }
        if phase == Reclaiming {
            operation.switched = true;
            operation.reclaimable = true;
        }
        if phase != Queued || has_helper {
            database
                .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
                .await
                .unwrap();
        }

        let mock = Arc::new(GateMock::default());
        let coordinator = coordinator(mock.clone()).with_workspace_cluster_access(false);
        let cipher =
            EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
        let handler = ControlPlaneJobHandler::new(
            Some(WorkspaceReconcileHandler::new(
                database.clone(),
                cipher.clone(),
                coordinator.builder.clone(),
                coordinator,
            )),
            WebhookDeliveryHandler::new(database.clone(), cipher, Observability::default())
                .unwrap(),
        );
        let worker = JobWorker::new(database.clone(), Arc::new(handler), "storage-test".into());
        assert!(worker.run_once(at).await.unwrap());
        let counts = database.job_counts().await.unwrap();
        assert_eq!((counts.failed, counts.pending), (1, 0));
        assert!(!worker.run_once(at + 120).await.unwrap());
        assert!(mock.events.lock().unwrap().is_empty());
        let after = database.latest_storage_shrink(id).await.unwrap().unwrap();
        assert_eq!(after.id, operation.id);
        assert_eq!(after.phase, expected);
        assert_eq!(
            after.error,
            Some(crate::kubernetes::ReconcileError::WorkspaceClusterAccessDisabled.to_string())
        );
        assert_eq!(after.switched, operation.switched);
        assert_eq!(after.reclaimable, operation.reclaimable);
        assert_eq!(after.helper_pod_uids, operation.helper_pod_uids);
        assert_eq!(after.home, operation.home);
        assert_eq!(after.temporary, operation.temporary);
        assert_eq!(
            database.get_workspace(id).await.unwrap().state,
            WorkspaceState::Stopped
        );

        let paused = matches!(expected, Queued | Copying);
        assert_eq!(after.move_paused(), paused);
        assert_eq!(database.storage_shrink_active(id).await.unwrap(), paused);
        let resume = || {
            database.recover_storage_move(
                id,
                operation.id,
                workspace.owner_id,
                crate::storage::StorageMaintenanceAccess {
                    shrink: true,
                    move_node: false,
                },
                false,
                at + 121,
            )
        };
        if paused {
            let resumed = resume().await.unwrap();
            assert_eq!(resumed.phase, phase);
            assert!(!resumed.move_paused());
            assert_eq!(resumed.helper_pod_uids, operation.helper_pod_uids);
            assert!(database.storage_shrink_active(id).await.unwrap());
        }
        // Neither a terminal operation nor a second continue can queue another job.
        assert!(matches!(
            resume().await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        let counts = database.job_counts().await.unwrap();
        assert_eq!(
            (counts.failed, counts.pending),
            (1, if paused { 1 } else { 0 })
        );
    }
}

async fn sqlite_case(load: Load) {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("workers.sqlite").display()
    );
    let result = run_case("sqlite", &url, load).await;
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_workers_park_and_shared_relist_completes_all_before_repair() {
    postgres_case(ACCEPTANCE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "finite reconcile capacity sweep; invoked in GitHub Actions"]
async fn reconcile_worker_capacity_sweep() {
    assert!(std::env::var_os("MWC_TEST_POSTGRES_URL").is_some());
    for write_delay_ms in [0, 30] {
        for slots in [32, 64] {
            let load = Load {
                workspaces: 128,
                slots,
                write_delay_ms,
                enforce_peak: false,
            };
            sqlite_case(load).await;
            postgres_case(load).await;
        }
    }
}

async fn postgres_case(load: Load) {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        report(
            "postgres",
            load,
            false,
            &[json!({"phase":"postgres_unavailable"})],
        );
        return;
    };
    let schema = format!("mwc_worker_watch_{}", Uuid::now_v7().simple());
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let result = run_case("postgres", scoped.as_str(), load).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

fn report(backend: &str, load: Load, completed: bool, stages: &[Value]) {
    writeln!(std::io::stdout().lock(), "MWC_WORKER_WATCH_ACCEPTANCE {}",
        json!({"backend":backend,"completed":completed,"workspaces":load.workspaces,"slots":load.slots,"write_delay_ms":load.write_delay_ms,"stages":stages})).unwrap();
}

struct Counted {
    inner: ControlPlaneJobHandler,
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: AtomicUsize,
    registered: AtomicUsize,
    first_wave: Option<(Barrier, usize)>,
    handle_micros: AtomicU64,
    registration_micros: AtomicU64,
}
impl JobHandler for Counted {
    async fn handle(&self, job: &ClaimedJob) -> Result<(), JobHandlerError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((barrier, slots)) = &self.first_wave
            && call < *slots
        {
            barrier.wait().await;
        }
        let started = Instant::now();
        let result = self.inner.handle(job).await;
        self.handle_micros
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::SeqCst);
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
    async fn on_checkpoint_deferred(&self, id: Uuid, now: i64) -> Result<(), StorageError> {
        let started = Instant::now();
        self.inner.on_checkpoint_deferred(id, now).await?;
        self.registration_micros
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::SeqCst);
        self.registered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct HttpState {
    mock: GateMock,
    verbs: Mutex<BTreeMap<String, usize>>,
    lists: AtomicUsize,
    pod_watches: AtomicUsize,
    set_watches: AtomicUsize,
    next_ssh_slices: Mutex<Option<Response<Body>>>,
    release_ready: Arc<Notify>,
    write_delay_ms: u64,
}
impl Default for HttpState {
    fn default() -> Self {
        Self {
            mock: GateMock::default(),
            verbs: Mutex::default(),
            lists: AtomicUsize::new(0),
            pod_watches: AtomicUsize::new(0),
            set_watches: AtomicUsize::new(0),
            next_ssh_slices: Mutex::default(),
            release_ready: Arc::new(Notify::new()),
            write_delay_ms: 0,
        }
    }
}
impl HttpState {
    fn verbs(&self) -> BTreeMap<String, usize> {
        self.verbs.lock().unwrap().clone()
    }
    async fn respond(&self, request: Request<Body>) -> Response<Body> {
        let method = request.method().clone();
        *self
            .verbs
            .lock()
            .unwrap()
            .entry(method.to_string())
            .or_default() += 1;
        let path = request.uri().path();
        if method == Method::GET
            && ["/services", "/ingresses", "/networkpolicies"]
                .into_iter()
                .any(|collection| path.ends_with(collection))
        {
            // This cohort never publishes a port. Workspace readiness must not
            // depend on listing port mapping resources.
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"apiVersion":"v1","kind":"Status","status":"Failure",
                    "reason":"Forbidden","code":403,"message":"mapping inventory unavailable"})
                    .to_string(),
                ))
                .unwrap();
        }
        if method == Method::GET
            && ["/pods", "/statefulsets", "/endpointslices"]
                .into_iter()
                .any(|collection| path.ends_with(collection))
        {
            let query: BTreeMap<_, _> =
                url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            if path.ends_with("/endpointslices") {
                assert_eq!(
                    path,
                    "/apis/discovery.k8s.io/v1/namespaces/memeloop-workspace-control/endpointslices"
                );
                let service = query["labelSelector"]
                    .strip_prefix("kubernetes.io/service-name=")
                    .unwrap();
                let pod = self
                    .mock
                    .object(&format!("/pods/{service}-0"))
                    .expect("current Ready Pod");
                return self
                    .next_ssh_slices
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or_else(|| ssh_slices(Some(&pod)));
            }
            assert_eq!(
                query["labelSelector"],
                format!("{OWNER_INSTALLATION_LABEL}=public-a")
            );
            let pods = path.ends_with("/pods");
            if query.contains_key("watch") {
                let number = if pods {
                    &self.pod_watches
                } else {
                    &self.set_watches
                }
                .fetch_add(1, Ordering::SeqCst);
                assert!(pods || number < 2, "unexpected StatefulSet watch reconnect");
                assert!(
                    !pods || number == 0,
                    "Pod watch must remain shared and open"
                );
                if !pods && number == 0 {
                    // The one expiry forces a single complete snapshot containing all Ready sets.
                    // No per-workspace watch/HTTP event is synthesized.
                    let release = self.release_ready.clone();
                    return Response::new(Body::from_stream(futures::stream::once(async move {
                        release.notified().await;
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(format!(
                            "{}\n",
                            json!({"type":"ERROR","object":{"apiVersion":"v1","kind":"Status",
                            "status":"Failure","reason":"Expired","code":410,"message":"test expiry"}})
                        )))
                    })));
                }
                return Response::new(Body::from_stream(futures::stream::pending::<
                    Result<axum::body::Bytes, std::io::Error>,
                >()));
            }
            let items = if pods {
                vec![]
            } else {
                let sequence = self.lists.fetch_add(1, Ordering::SeqCst);
                assert!(
                    sequence < 2,
                    "only initial snapshot and one expired-watch relist"
                );
                if sequence == 0 {
                    vec![]
                } else {
                    self.mock
                        .objects
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(path, _)| path.contains("/statefulsets/"))
                        .map(|(_, value)| value.clone())
                        .collect::<Vec<_>>()
                }
            };
            return json_response(
                StatusCode::OK,
                json!({"apiVersion":if pods {"v1"} else {"apps/v1"},
                "kind":if pods {"PodList"} else {"StatefulSetList"},"metadata":{"resourceVersion":"snapshot-1"},"items":items}),
            );
        }
        if self.write_delay_ms > 0 && (method == Method::PATCH || method == Method::POST) {
            tokio::time::sleep(Duration::from_millis(self.write_delay_ms)).await;
        }
        self.mock.respond(request).await
    }
    fn ready(&self, workspaces: usize) {
        let mut objects = self.mock.objects.lock().unwrap();
        let mut count = 0;
        let mut pods = Vec::new();
        for (path, value) in objects
            .iter_mut()
            .filter(|(path, _)| path.contains("/statefulsets/"))
        {
            value["metadata"]["generation"] = json!(1);
            value["metadata"]["resourceVersion"] = json!(format!("ready-{count}"));
            value["status"] = json!({"replicas":1,"readyReplicas":1,"updatedReplicas":1,
                "observedGeneration":1,"currentRevision":"ready","updateRevision":"ready"});
            assert!(path.starts_with("/apis/apps/v1/namespaces/"));
            let name = value["metadata"]["name"].as_str().unwrap();
            let namespace = value["metadata"]["namespace"].as_str().unwrap();
            let mut metadata = value["spec"]["template"]["metadata"].clone();
            metadata["name"] = json!(format!("{name}-0"));
            metadata["namespace"] = json!(namespace);
            metadata["uid"] = json!(format!("{name}-pod-uid"));
            metadata["labels"]["controller-revision-hash"] = json!("ready");
            metadata["ownerReferences"] = json!([{"apiVersion":"apps/v1","kind":"StatefulSet",
                "name":name,"uid":value["metadata"]["uid"],"controller":true}]);
            pods.push((
                format!("/api/v1/namespaces/{namespace}/pods/{name}-0"),
                json!({"apiVersion":"v1","kind":"Pod","metadata":metadata,
                    "status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}}),
            ));
            count += 1;
        }
        assert_eq!(count, workspaces);
        objects.extend(pods);
    }
}

async fn seed(database: &Database, workspaces: usize) -> f64 {
    let now = now();
    database
        .upsert_image_policy("example/workspace:1", true, now)
        .await
        .unwrap();
    let owner = database
        .create_user_with_initial_key(
            "Worker test",
            "worker-test-token-000000000000000000000",
            true,
            ApiKeyScope::initial_key_defaults(true),
            now + 3600,
            now,
        )
        .await
        .unwrap()
        .user_id;
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Workers".into(),
                owner_user_id: owner,
            },
            now,
        )
        .await
        .unwrap();
    let quota = QuotaResources {
        cpu_millis: 256_000,
        memory_mib: 256_000,
        gpu_count: 0,
        disk_gib: 10_000,
        temporary_storage_gib: 10_000,
    };
    database.set_user_quota(owner, quota, now).await.unwrap();
    database
        .set_organization_quota(organization.id, quota, now)
        .await
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml: WorkspaceTemplateDocument::new(
                    "Worker template",
                    workspace(workspace_id()).template,
                )
                .to_yaml()
                .unwrap(),
            },
            true,
            now,
        )
        .await
        .unwrap();
    let start = Instant::now();
    for index in 0..workspaces {
        database
            .create_workspace(
                CreateWorkspace {
                    organization_id: organization.id,
                    owner_id: owner,
                    name: format!("worker-{index}"),
                    template_id: template.id,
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
    }
    start.elapsed().as_secs_f64()
}

async fn queue(database: &Database) -> Value {
    let sql = "SELECT status, attempts, lease_owner, lease_expires_at, payload_json, available_at FROM jobs";
    type QueueJob = (String, i64, Option<String>, Option<i64>, String, i64);
    let (rows, leases, ready): (Vec<QueueJob>, i64, i64) = match database {
        Database::Sqlite { pool, .. } => (
            sqlx::query_as(sql).fetch_all(pool).await.unwrap(),
            sqlx::query_scalar("SELECT COUNT(*) FROM workspace_leases")
                .fetch_one(pool)
                .await
                .unwrap(),
            sqlx::query_scalar("SELECT COUNT(*) FROM workspaces WHERE state = 'ready'")
                .fetch_one(pool)
                .await
                .unwrap(),
        ),
        Database::Postgres { pool, .. } => (
            sqlx::query_as(sql).fetch_all(pool).await.unwrap(),
            sqlx::query_scalar("SELECT COUNT(*) FROM workspace_leases")
                .fetch_one(pool)
                .await
                .unwrap(),
            sqlx::query_scalar("SELECT COUNT(*) FROM workspaces WHERE state = 'ready'")
                .fetch_one(pool)
                .await
                .unwrap(),
        ),
    };
    json!({"total":rows.len(),"pending":rows.iter().filter(|r|r.0=="pending").count(),
        "completed":rows.iter().filter(|r|r.0=="completed").count(),"attempts_zero":rows.iter().filter(|r|r.1==0).count(),
        "attempts_one":rows.iter().filter(|r|r.1==1).count(),"job_leases":rows.iter().filter(|r|r.2.is_some()||r.3.is_some()).count(),
        "workspace_leases":leases,"ready":ready,"checkpointed":rows.iter().filter(|r| serde_json::from_str::<Value>(&r.4).unwrap()["reconciled_generation"]==1).count(),
        "earliest_repair":rows.iter().map(|r|r.5).min()})
}
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn run_case(backend: &str, url: &str, load: Load) -> std::thread::Result<()> {
    let total = load.workspaces;
    let database = Database::connect(url, "public-a".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .set_job_worker_concurrency(load.slots as u16, now())
        .await
        .unwrap();
    let enqueue_seconds = seed(&database, total).await;
    let http = Arc::new(HttpState {
        write_delay_ms: load.write_delay_ms,
        ..HttpState::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = kube::Config::new(
        format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    let finite = crate::kubernetes::request_client(config.clone()).unwrap();
    let stream = crate::kubernetes::watch_client(config).unwrap();
    let app = Router::new().fallback({
        let http = http.clone();
        move |request: Request<Body>| {
            let http = http.clone();
            async move { http.respond(request).await.into_response() }
        }
    });
    let (stop_server, server_shutdown) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = server_shutdown.await;
            })
            .await
            .unwrap()
    });
    let observations = WorkspaceObservations::new(database.clone(), "public-a".parse().unwrap());
    let builder = coordinator(Arc::new(GateMock::default())).builder;
    let coordinator = KubernetesCoordinator::new(finite.clone(), builder.clone());
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let handler = Arc::new(Counted {
        inner: ControlPlaneJobHandler::new(
            Some(
                WorkspaceReconcileHandler::new(
                    database.clone(),
                    cipher.clone(),
                    builder,
                    coordinator,
                )
                .with_observations(observations.clone()),
            ),
            WebhookDeliveryHandler::new(database.clone(), cipher, Observability::default())
                .unwrap(),
        ),
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        registered: AtomicUsize::new(0),
        first_wave: load
            .enforce_peak
            .then(|| (Barrier::new(load.slots), load.slots)),
        handle_micros: AtomicU64::new(0),
        registration_micros: AtomicU64::new(0),
    });
    let (shutdown, stopped) = watch::channel(false);
    let observation =
        tokio::spawn(observations.run_until_shutdown(finite, stream, stopped.clone()));
    let worker = JobWorker::new(database.clone(), handler.clone(), "capacity-worker".into());
    let started = Instant::now();
    let pool = tokio::spawn(async move { worker.run_pool_until_shutdown(stopped).await.unwrap() });
    let mut stages = vec![json!({"phase":"enqueued","seconds":enqueue_seconds,"workspaces":total})];
    let outcome = AssertUnwindSafe(async {
        tokio::time::timeout(Duration::from_secs(45), async {
            while http.pod_watches.load(Ordering::SeqCst) != 1 || http.set_watches.load(Ordering::SeqCst) != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            loop {
                let state=queue(&database).await;
                if state["pending"]==total && state["checkpointed"]==total && state["job_leases"]==0 && state["workspace_leases"]==0 && handler.registered.load(Ordering::SeqCst)==total {break;}
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handler.active.load(Ordering::SeqCst),0);
            let peak = handler.peak.load(Ordering::SeqCst);
            assert!(peak > 0 && peak <= load.slots);
            if load.enforce_peak { assert_eq!(peak, load.slots); }
            assert_eq!(handler.calls.load(Ordering::SeqCst),total);
            assert_eq!(http.pod_watches.load(Ordering::SeqCst),1);
            assert_eq!(http.set_watches.load(Ordering::SeqCst),1);
            let parked=queue(&database).await;
            assert_eq!(parked["attempts_zero"],total);
            assert_eq!(parked["ready"],0);
            let verbs=http.verbs();
            let writes=http.mock.writes.lock().unwrap().len();
            let park_seconds=started.elapsed().as_secs_f64();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(queue(&database).await,parked);
            assert_eq!(http.verbs(),verbs,"parked jobs must release slots without polling Kubernetes");
            assert_eq!(handler.active.load(Ordering::SeqCst),0);
            stages.push(json!({"phase":"parked","seconds":park_seconds,"quiet_millis":300,"queue":parked,"verbs":verbs,"handler_peak":handler.peak.load(Ordering::SeqCst)}));
            http.ready(total);
            let released=Instant::now();
            http.release_ready.notify_one();
            loop {
                let state=queue(&database).await;
                if state["completed"]==total && state["ready"]==total && state["workspace_leases"]==0 {break;}
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let final_state=queue(&database).await;
            assert_eq!(final_state["attempts_one"],total);
            assert_eq!(final_state["job_leases"],0);
            assert!(now()<parked["earliest_repair"].as_i64().unwrap(),"Ready must precede the original repair deadline");
            assert_eq!(http.mock.writes.lock().unwrap().len(),writes,"checkpoint resumes must not reapply resources");
            assert_eq!(http.verbs().get("PATCH"),verbs.get("PATCH"));
            assert_eq!(http.verbs().get("POST"),verbs.get("POST"));
            assert_eq!(http.lists.load(Ordering::SeqCst),2);
            assert_eq!(http.pod_watches.load(Ordering::SeqCst),1);
            assert_eq!(handler.calls.load(Ordering::SeqCst),2*total);
            stages.push(json!({"phase":"completed","seconds":started.elapsed().as_secs_f64(),"ready_after_release_seconds":released.elapsed().as_secs_f64(),"queue":final_state,"verbs":http.verbs(),"handler_peak":handler.peak.load(Ordering::SeqCst),"pod_watches":http.pod_watches.load(Ordering::SeqCst),"set_watches":http.set_watches.load(Ordering::SeqCst),"statefulset_lists":http.lists.load(Ordering::SeqCst),
                "mean_handler_plus_registration_ms_per_workspace":
                    (handler.handle_micros.load(Ordering::SeqCst)+handler.registration_micros.load(Ordering::SeqCst)) as f64 / (1000.0*total as f64)}));
        }).await.expect("worker/watch acceptance exceeded its 45 second budget");
    }).catch_unwind().await;
    shutdown.send(true).unwrap();
    // Both stop before the HTTP server: shutdown must cancel open streaming bodies.
    tokio::time::timeout(Duration::from_secs(5), async {
        pool.await.unwrap();
        observation.await.unwrap();
    })
    .await
    .expect("background worker/observer shutdown");
    stop_server.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("HTTP graceful shutdown")
        .unwrap();
    match &database {
        Database::Sqlite { pool, .. } => pool.close().await,
        Database::Postgres { pool, .. } => pool.close().await,
    };
    report(backend, load, outcome.is_ok(), &stages);
    outcome
}
