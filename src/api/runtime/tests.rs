use super::*;
use k8s_openapi::{
    api::core::v1::PersistentVolumeClaim, apimachinery::pkg::apis::meta::v1::ObjectMeta,
};

#[test]
fn workspace_id_query_is_deduplicated_and_bounded() {
    let first = Uuid::parse_str("01a05874-0f29-78f2-95ca-086b4debca09").unwrap();
    let second = Uuid::parse_str("01a05875-87b8-74c1-a252-412a71050991").unwrap();
    let parsed = parse_workspace_ids(&format!("{second},{first},{second}")).unwrap();
    assert_eq!(parsed, vec![first, second]);

    assert!(parse_workspace_ids("").is_err());
    assert!(parse_workspace_ids("not-a-uuid").is_err());
    let too_many = (0..101)
        .map(|_| Uuid::now_v7().to_string())
        .collect::<Vec<_>>()
        .join(",");
    assert!(parse_workspace_ids(&too_many).is_err());
}

#[test]
fn pvc_observation_uses_explicit_storage_role() {
    let workspace_id = Uuid::now_v7();
    let labels = |role: &str| {
        BTreeMap::from([
            (WORKSPACE_ID_LABEL.to_owned(), workspace_id.to_string()),
            (STORAGE_ROLE_LABEL.to_owned(), role.to_owned()),
            (OWNER_INSTALLATION_LABEL.to_owned(), "test".to_owned()),
        ])
    };
    let pvc = |name: &str, role: &str| PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(WORKSPACE_NAMESPACE.to_owned()),
            labels: Some(labels(role)),
            ..ObjectMeta::default()
        },
        ..PersistentVolumeClaim::default()
    };

    let observed = index_storage_pvcs(
        &[
            pvc("workspace-data-w-example-0", STORAGE_ROLE_HOME),
            pvc("w-example-0-workspace-scratch", STORAGE_ROLE_TEMPORARY),
            pvc("unclassified", "other"),
        ],
        &[],
    );
    let storage = observed.get(&workspace_id).unwrap();
    assert_eq!(
        storage.persistent,
        StorageIdentity::from_claim(&pvc("workspace-data-w-example-0", STORAGE_ROLE_HOME))
    );
    assert_eq!(
        storage.temporary,
        StorageIdentity::from_claim(&pvc(
            "w-example-0-workspace-scratch",
            STORAGE_ROLE_TEMPORARY
        ))
    );

    let mut active = pvc("current-scratch", STORAGE_ROLE_TEMPORARY);
    active.metadata.uid = Some("current-uid".into());
    active.status = Some(k8s_openapi::api::core::v1::PersistentVolumeClaimStatus {
        phase: Some("Bound".into()),
        ..Default::default()
    });
    let mut retained = pvc("retained-scratch", STORAGE_ROLE_TEMPORARY);
    retained.metadata.uid = Some("retained-uid".into());
    retained.status.clone_from(&active.status);
    let mut workspace = Workspace {
        id: workspace_id,
        short_id: crate::workspace_runtime::workspace_short_id_for(workspace_id),
        organization_id: Uuid::now_v7(),
        owner_id: Uuid::now_v7(),
        name: "Runtime storage".into(),
        template_id: None,
        node_pool: "default".into(),
        node_name: None,
        runtime: Default::default(),
        home_volume_binding: None,
        scratch_volume_binding: Some(crate::workspaces::WorkspaceHomeVolumeBinding {
            namespace: WORKSPACE_NAMESPACE.into(),
            claim_name: "current-scratch".into(),
            claim_uid: "current-uid".into(),
            capacity_gib: 10,
        }),
        template: crate::templates::WorkspaceTemplateSpec::standard(
            "registry.example/dev:latest",
            crate::workspaces::AccessMode::Internal,
            Resources::default(),
        ),
        state: crate::workspaces::WorkspaceState::Stopped,
        generation: 1,
        created_at: 1,
        updated_at: 1,
    };
    for claims in [
        [active.clone(), retained.clone()],
        [retained.clone(), active.clone()],
    ] {
        let indexed = index_storage_pvcs(&claims, std::slice::from_ref(&workspace));
        assert_eq!(
            indexed[&workspace_id].temporary,
            StorageIdentity::from_claim(&active)
        );
    }
    let home_identity = StorageIdentity::from_claim(&pvc("home", STORAGE_ROLE_HOME));
    let temporary_identity = StorageIdentity::from_claim(&active);
    let metrics = StorageMetricBatch::with_usage(&[("home", 95), ("current-scratch", 95)]);
    let dual_ids = WorkspaceStoragePvcIdentities {
        persistent: home_identity,
        temporary: temporary_identity,
    };
    let (persistent, temporary) = storage_telemetry(
        &workspace,
        &dual_ids,
        StorageBacking::Unknown,
        &metrics,
        1_100,
    );
    assert_eq!(persistent.used_bytes, Some(95));
    assert_eq!(temporary.used_bytes, Some(95));
    assert_eq!(temporary.configured_bytes, gibibytes(10));

    let shared_binding = crate::workspaces::WorkspaceHomeVolumeBinding {
        namespace: WORKSPACE_NAMESPACE.into(),
        claim_name: "current-scratch".into(),
        claim_uid: "current-uid".into(),
        capacity_gib: 10,
    };
    let mut shared = workspace.clone();
    shared.home_volume_binding = Some(shared_binding.clone());
    shared.scratch_volume_binding = Some(shared_binding);
    let indexed = index_storage_pvcs(std::slice::from_ref(&active), std::slice::from_ref(&shared));
    assert!(indexed[&workspace_id].temporary.is_none());
    let listed =
        details::listed_storage_pvc_identities(std::slice::from_ref(&active), &shared, "test");
    assert!(listed.temporary.is_none());
    let (persistent, temporary) =
        storage_telemetry(&shared, &dual_ids, StorageBacking::Unknown, &metrics, 1_100);
    assert_eq!(persistent.used_bytes, Some(95));
    assert_eq!(temporary.configured_bytes, 0);
    assert_eq!(temporary.used_bytes, None);
    assert!(matches!(
        temporary.coverage,
        StorageTelemetryCoverage::Unavailable
    ));
    assert!(temporary.pressure.is_none());

    let mut single = workspace.clone();
    single.scratch_volume_binding = None;
    single.template.resources.disk_gib = 30;
    single.template.storage_policy.temporary_storage_gib = 0;
    let claims = [pvc("home", STORAGE_ROLE_HOME), active.clone()];
    let indexed = index_storage_pvcs(&claims, std::slice::from_ref(&single));
    let listed = details::listed_storage_pvc_identities(&claims, &single, "test");
    for ids in [&indexed[&workspace_id], &listed] {
        assert!(ids.temporary.is_none());
        let (home, scratch) =
            storage_telemetry(&single, ids, StorageBacking::Unknown, &metrics, 1_100);
        assert_eq!(home.configured_bytes, gibibytes(30));
        assert_eq!(home.used_bytes, Some(95));
        assert_eq!(scratch.configured_bytes, 0);
        assert_eq!(scratch.used_bytes, None);
    }

    workspace.scratch_volume_binding.as_mut().unwrap().claim_uid = "mismatched-uid".into();
    let indexed = index_storage_pvcs(&[active, retained], &[workspace]);
    assert!(indexed[&workspace_id].temporary.is_none());
}

#[test]
fn runtime_history_replays_complete_details_after_kubernetes_event_expiry() {
    use crate::runtime_incidents::{RuntimeContainer, RuntimeDiagnostic, RuntimeEventDetails};

    let pod_uid = "80000000-0000-4000-8000-000000000001".parse().unwrap();
    let at = "2026-09-15T12:30:00Z"
        .parse::<k8s_openapi::jiff::Timestamp>()
        .unwrap()
        .as_second();
    let diagnostic = RuntimeDiagnostic::ContainerLocalEphemeralLimit {
        container: RuntimeContainer::Workspace,
        limit_bytes: 2 * 1024 * 1024 * 1024,
    };
    for (reason, category, diagnostic) in [
        (
            "Evicted",
            RuntimeEventCategory::EphemeralStorage,
            Some(diagnostic),
        ),
        ("FailedSync", RuntimeEventCategory::Other, None),
    ] {
        let stored = WorkspaceRuntimeIncident {
            id: Uuid::now_v7().to_string(),
            details: RuntimeEventDetails {
                pod_uid: Some(pod_uid),
                reason: Some(reason.into()),
                diagnostic: diagnostic.clone(),
                ..Default::default()
            },
            workspace_id: Uuid::now_v7(),
            category,
            observed_at: at,
            last_observed_at: at + 60,
            count: 4,
        };
        let events = merge_current_events(vec![stored], &[]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details.reason.as_deref(), Some(reason));
        assert_eq!(events[0].details.pod_uid, Some(pod_uid));
        assert_eq!(events[0].details.diagnostic, diagnostic);
        assert_eq!(events[0].category, category);
        assert_eq!(
            events[0].observed_at.as_deref(),
            Some("2026-09-15T12:30:00Z")
        );
        assert_eq!(
            events[0].last_observed_at.as_deref(),
            Some("2026-09-15T12:31:00Z")
        );
        assert_eq!(events[0].count, Some(4));
    }
}

#[test]
fn event_identity_keeps_same_second_events_distinct_and_does_not_borrow_details() {
    let at = "2026-10-18T12:14:00Z"
        .parse::<k8s_openapi::jiff::Timestamp>()
        .unwrap()
        .as_second();
    let current = PodEvent {
        id: "pod-condition:80000000-0000-4000-8000-000000000001:PodScheduled:2026-10-18T12:14:00Z"
            .into(),
        category: RuntimeEventCategory::Scheduling,
        count: None,
        observed_at: Some("2026-10-18T12:14:00Z".into()),
        last_observed_at: Some("2026-10-18T12:14:00Z".into()),
        details: crate::runtime_incidents::RuntimeEventDetails {
            reason: Some("FailedScheduling".into()),
            pod_uid: Some("80000000-0000-4000-8000-000000000001".parse().unwrap()),
            scheduling_blockers: vec![crate::runtime_incidents::SchedulingBlocker::CpuCapacity],
            ..Default::default()
        },
    };
    let historical = WorkspaceRuntimeIncident {
        id: Uuid::now_v7().to_string(),
        details: Default::default(),
        workspace_id: Uuid::now_v7(),
        category: RuntimeEventCategory::Scheduling,
        observed_at: at,
        last_observed_at: at,
        count: 7,
    };
    let historical_id = historical.id.clone();
    let merged = merge_current_events(vec![historical], &[current.clone(), current]);
    assert_eq!(merged.len(), 2);
    let historical = merged
        .iter()
        .find(|event| event.id == historical_id)
        .unwrap();
    assert_eq!(historical.count, Some(7));
    assert!(historical.details.event_uid.is_none());
    assert!(historical.details.scheduling_blockers.is_empty());
}

#[test]
fn standing_gpu_condition_precedes_fifty_newer_warnings_without_changing_time() {
    use crate::runtime_incidents::{RuntimeEventDetails, SchedulingBlocker};

    let at = "2026-10-18T12:14:00Z";
    let start = at
        .parse::<k8s_openapi::jiff::Timestamp>()
        .unwrap()
        .as_second();
    let live = PodEvent {
        id: "pod-condition:pending".into(),
        category: RuntimeEventCategory::Scheduling,
        count: None,
        observed_at: Some(at.into()),
        last_observed_at: Some(at.into()),
        details: RuntimeEventDetails {
            scheduling_blockers: vec![SchedulingBlocker::GpuCapacity],
            ..Default::default()
        },
    };
    let workspace_id = Uuid::now_v7();
    let history = (1..=50)
        .map(|i| WorkspaceRuntimeIncident {
            id: format!("warning-{i}"),
            workspace_id,
            category: RuntimeEventCategory::Scheduling,
            observed_at: start + i,
            last_observed_at: start + i,
            count: 1,
            details: Default::default(),
        })
        .collect();
    let events = merge_current_events(history, std::slice::from_ref(&live));
    assert_eq!(events.len(), 50);
    assert_eq!(events[0].details, live.details);
    assert_eq!(events[0].observed_at, live.observed_at);
    assert_eq!(events[0].last_observed_at, live.last_observed_at);
    assert_eq!(events[1].id, "warning-50");
    assert_eq!(events[49].id, "warning-2");
}

#[test]
fn same_source_uses_latest_facts_without_decreasing_count_or_changing_start() {
    use crate::runtime_incidents::{RuntimeEventDetails, SchedulingBlocker};
    let historical = WorkspaceRuntimeIncident {
        id: Uuid::now_v7().to_string(),
        workspace_id: Uuid::now_v7(),
        category: RuntimeEventCategory::Scheduling,
        observed_at: 2_000_000_000,
        last_observed_at: 2_000_000_010,
        count: 5,
        details: RuntimeEventDetails {
            reason: Some("FailedScheduling".into()),
            scheduling_blockers: vec![SchedulingBlocker::StorageCapacity],
            ..Default::default()
        },
    };
    let mut live = pod_event_from_incident(historical.clone());
    live.last_observed_at = Some(
        k8s_openapi::jiff::Timestamp::new(2_000_000_020, 0)
            .unwrap()
            .to_string(),
    );
    live.count = Some(2);
    live.details.scheduling_blockers = vec![SchedulingBlocker::CpuCapacity];
    let mut stale = pod_event_from_incident(historical.clone());
    stale.count = Some(7);
    let expected_details = live.details.clone();
    let events = merge_current_events(vec![historical.clone()], &[live, stale]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, historical.id);
    assert_eq!(events[0].count, Some(7));
    assert_eq!(events[0].details, expected_details);
    assert_eq!(
        events[0].observed_at,
        pod_event_from_incident(historical).observed_at
    );
}

#[tokio::test]
async fn runtime_batch_returns_while_optional_metrics_request_is_blocked() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let metrics_started = Arc::new(tokio::sync::Notify::new());
    let service = tower::service_fn({
        let metrics_started = metrics_started.clone();
        move |request: axum::http::Request<kube::client::Body>| {
            let barrier = barrier.clone();
            let metrics_started = metrics_started.clone();
            async move {
                assert!(
                    request
                        .uri()
                        .query()
                        .unwrap()
                        .contains("owner-installation%3Dtest")
                );
                let kind = match request.uri().path() {
                    "/api/v1/namespaces/memeloop-workspace-control/pods" => "PodList",
                    "/api/v1/namespaces/memeloop-workspace-control/persistentvolumeclaims" => {
                        "PersistentVolumeClaimList"
                    }
                    "/apis/metrics.k8s.io/v1beta1/namespaces/memeloop-workspace-control/pods" => {
                        metrics_started.notify_one();
                        std::future::pending().await
                    }
                    other => panic!("unexpected runtime request: {other}"),
                };
                barrier.wait().await;
                Ok::<_, std::convert::Infallible>(axum::http::Response::new(
                    axum::body::Body::from(
                        serde_json::json!({"apiVersion":"v1","kind":kind,"metadata":{},"items":[]})
                            .to_string(),
                    ),
                ))
            }
        }
    });
    let client = kube::Client::new(service, "default");
    let cache = pod_metrics::PodMetricsCache::default();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let collector = tokio::spawn(cache.clone().collect(
        client.clone(),
        "test".parse().unwrap(),
        stopped,
    ));
    let observed = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        metrics_started.notified().await;
        let metrics = cache.snapshot();
        fetch_kubernetes_runtime(
            &crate::observability::Observability::default(),
            client,
            "workspace.memeloop.dev/owner-installation=test",
            &[],
            metrics.as_ref().map(|latest| &latest.metrics),
        )
        .await
    })
    .await
    .expect("Pod and PVC state must return independently of metrics-server")
    .unwrap();
    assert!(observed.metrics.is_empty());
    assert!(observed.pods.is_empty());
    stop.send(true).unwrap();
    collector.await.unwrap();
}
