use super::*;
use crate::{
    crypto::EnvelopeCipher,
    jobs::{JobHandler, JobHandlerError, JobWorker, WorkspaceReconcileHandler},
    kubernetes::{
        KubernetesCoordinator, ResourceBuilder,
        storage_growth::{GrowthClaim, GrowthVolume},
    },
    storage::workspace_storage_growth::StorageGrowth,
};
use axum::{
    body::Body,
    http::{Request, Response},
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

fn handler(db: &Database, uid: Option<&'static str>) -> WorkspaceReconcileHandler {
    let builder = ResourceBuilder {
        installation_id: "storage-shrink-test".parse().unwrap(),
        gpu_by_node: Default::default(),
        ttyd_image: "example/ttyd:1".into(),
        buildkit_image: "moby/buildkit:test".into(),
        ttyd_mtls: None,
        higress_namespace: "higress-system".into(),
        higress_pod_labels: Default::default(),
        higress_source_cidrs: Vec::new(),
        internet_egress: None,
        jump_host_namespace: "access".into(),
        jump_host_pod_labels: Default::default(),
        storage_class_name: None,
        scratch_storage_class_name: "local-nvme-scratch".into(),
        web_shell_domain: None,
        port_mapping_domain: None,
        higress_gateway_name: "higress".into(),
        higress_https_section_name: "https".into(),
        internal_ssh_node_port_enabled: false,
        internal_ssh_via_jump: false,
    };
    let service = tower::service_fn(move |request: Request<kube::client::Body>| async move {
        assert_eq!(request.method(), "GET");
        assert!(
            request
                .uri()
                .path()
                .ends_with("/persistentvolumeclaims/scratch")
        );
        let (status, body) = match uid {
            Some("replacement") => (
                200,
                json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
                    "metadata":{"name":"scratch","uid":"replacement","resourceVersion":"2"},
                    "spec":{"volumeName":"new-pv","resources":{"requests":{"storage":"10Gi"}}},
                    "status":{"phase":"Bound","capacity":{"storage":"10Gi"}}}),
            ),
            Some(uid) => (
                200,
                json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
                "metadata":{"name":"scratch","uid":uid}}),
            ),
            None => (
                404,
                json!({"apiVersion":"v1","kind":"Status","status":"Failure",
                "reason":"NotFound","message":"gone","code":404}),
            ),
        };
        Ok::<_, std::convert::Infallible>(
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    });
    WorkspaceReconcileHandler::new(
        db.clone(),
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap(),
        builder.clone(),
        KubernetesCoordinator::new(kube::Client::new(service, "default"), builder),
    )
}

#[tokio::test]
async fn rejected_shrink_releases_safe_phases_and_pauses_in_place_otherwise() {
    use StorageShrinkPhase::*;
    for (phase, helper) in [
        (Queued, false),
        (Queued, true),
        (Stopping, true),
        (Copying, false),
        (RollingBack, false),
        (Reclaiming, false),
    ] {
        let (db, ws, actor) = stopped_workspace().await;
        complete_fixture_jobs(&db, 6).await;
        let mut op = db
            .enqueue_storage_shrink(ws.id, request(&ws), actor, 7)
            .await
            .unwrap();
        let job = db
            .claim_job("worker", 8, Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        // The old worker claimed untouched Queued. Start the checkpoint first
        // on the single-connection SQLite pool, with the refusal waiting on it.
        let worker = handler(&db, None);
        let refusal = JobHandlerError::Rejected("access disabled".into());
        let callback = worker.on_terminal_failure(&job, &refusal, 9);
        if helper {
            op.helper_pod_uids
                .insert("preflight".into(), "uid-1".into());
        }
        op.phase = phase;
        let update = if phase == Stopping {
            verified(&mut op);
            ShrinkWorkspaceUpdate::Stopping
        } else {
            ShrinkWorkspaceUpdate::None
        };
        let (checkpoint, rejected) = tokio::join!(biased;
            db.save_storage_shrink(&op, update),
            callback,
        );
        checkpoint.unwrap();
        rejected.unwrap();
        db.fail_job(job.id, "worker", 9).await.unwrap();
        let saved = db.latest_storage_shrink(ws.id).await.unwrap().unwrap();
        assert_eq!(saved.helper_pod_uids, op.helper_pod_uids);
        assert_eq!(saved.temporary.source, op.temporary.source);
        assert_eq!(saved.error.as_deref(), Some("access disabled"));
        assert_eq!(
            saved.phase,
            match phase {
                Queued if !helper => Failed,
                Reclaiming => Completed,
                _ => phase,
            }
        );
        assert_eq!(
            db.storage_shrink_active(ws.id).await.unwrap(),
            saved.move_paused()
        );
        assert_pause_status(&saved, saved.phase.active());
        assert!(
            db.claim_job("worker", 100, Duration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );
        if saved.phase.active() {
            let resumed = db
                .recover_storage_move(ws.id, op.id, actor, SHRINK_ACCESS, false, 101)
                .await
                .unwrap();
            assert_eq!(resumed.phase, phase);
            assert!(!resumed.move_paused());
            assert_pause_status(&resumed, false);
            if matches!(phase, Queued | RollingBack) {
                assert_eq!(resumed.error, saved.error);
            }
            let job = db
                .claim_job("worker", 101, Duration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.payload["operation_id"], op.id.to_string());
        }
    }
}

fn assert_pause_status(op: &StorageShrinkOperation, paused: bool) {
    for operator in [true, false] {
        let status = serde_json::to_value(op.clone().status_for_storage_reader(operator)).unwrap();
        assert_eq!(status["paused"], paused);
        assert_eq!(status["recovery_only"].as_bool(), paused.then_some(true));
        assert!(status.get("recovery_paused").is_none());
        assert!(status.get("reset_delta").is_none());
    }
    let public = serde_json::to_value(op.clone().public_status()).unwrap();
    assert!(public.get("recovery_only").is_none());
    assert!(public.get("recovery_paused").is_none());
}

#[tokio::test]
async fn dynamic_growth_only_waits_for_the_original_disk() {
    for uid in [None, Some("replacement"), Some("original")] {
        let (db, ws, actor) = stopped_workspace().await;
        let starting = db
            .request_workspace_action(ws.id, WorkspaceAction::Start, actor, 7)
            .await
            .unwrap();
        let ready = db
            .record_workspace_observation(
                ws.id,
                starting.generation,
                WorkspaceObservation::Ready,
                actor,
                8,
            )
            .await
            .unwrap()
            .unwrap();
        complete_fixture_jobs(&db, 8).await;
        let growth = StorageGrowth {
            volume: GrowthVolume::TemporaryStorage,
            claim: GrowthClaim {
                name: "scratch".into(),
                uid: "original".into(),
            },
            previous_gib: 10,
            requested_gib: 20,
            rejection: None,
        };
        db.enqueue_storage_growth(ws.id, ready.generation, actor, growth, 9)
            .await
            .unwrap();
        let worker = JobWorker::new(db.clone(), Arc::new(handler(&db, uid)), "worker".into());
        assert!(worker.run_once(10).await.unwrap());
        let status = db.latest_storage_growth(ws.id).await.unwrap().unwrap();
        let waiting = uid == Some("original");
        assert_eq!(status.status, if waiting { "pending" } else { "failed" });
        assert_eq!(status.rejection.is_none(), waiting);
        assert_eq!(
            db.get_workspace(ws.id)
                .await
                .unwrap()
                .template
                .storage_policy
                .temporary_storage_gib,
            10
        );
    }
}

#[tokio::test]
async fn home_cannot_adopt_the_independent_scratch_root() {
    let (db, ws, actor) = stopped_workspace().await;
    let mut op = db
        .enqueue_storage_shrink(ws.id, request(&ws), actor, 7)
        .await
        .unwrap();
    verified(&mut op);
    op.phase = StorageShrinkPhase::Completed;
    op.switched = true;
    db.save_storage_shrink(&op, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let before = db.get_workspace(ws.id).await.unwrap();
    let scratch = before.scratch_volume_binding.as_ref().unwrap();
    assert!(matches!(
        db.bind_workspace_home_volume(ws.id, scratch, before.generation, actor, 9, false)
            .await,
        Err(StorageError::WorkspaceHomePvcInUse)
    ));
    let after = db.get_workspace(ws.id).await.unwrap();
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.home_volume_binding, before.home_volume_binding);
    assert_eq!(after.scratch_volume_binding, before.scratch_volume_binding);
    db.bind_workspace_home_volume(
        ws.id,
        &binding("other-home", 20),
        before.generation,
        actor,
        10,
        false,
    )
    .await
    .unwrap();
}
