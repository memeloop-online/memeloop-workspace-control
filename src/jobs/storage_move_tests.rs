use super::*;
use crate::{
    crypto::EnvelopeCipher,
    kubernetes::{KubernetesCoordinator, ResourceBuilder},
    quota::Resources,
    storage::{Database, StorageMoveRequest, StorageShrinkRequest, StorageVolumeIdentity},
    templates::WorkspaceTemplateSpec,
    workspace_runtime::{WorkspaceRuntimeIdentity, workspace_short_id_for},
    workspaces::{AccessMode, WorkspaceHomeVolumeBinding},
};
use axum::{
    body::Body,
    http::{Request, Response},
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn online_move() -> StorageShrinkOperation {
    let mut operation = StorageShrinkOperation::new(
        Uuid::now_v7(),
        StorageShrinkRequest {
            home_gib: None,
            temporary_storage_gib: None,
            expected_generation: 1,
            reclaim_source: false,
            move_to: Some(StorageMoveRequest {
                node_pool: "development".into(),
                node_name: "east".into(),
                local_project: None,
            }),
            upgrade_scratch_runtime: false,
        },
        Uuid::now_v7(),
        100,
    );
    operation.phase = StorageShrinkPhase::Stopping;
    operation.resume = true;
    operation.move_cutover_deadline = Some(700);
    operation
}

#[test]
fn repair_reuses_the_same_destination_once_per_transfer_phase() {
    let mut operation = online_move();
    operation
        .helper_pod_uids
        .insert("helper".into(), "pinned".into());
    operation.phase = StorageShrinkPhase::Queued;
    assert!(can_repair_delta(&operation, &json!({})));
    let seed_repaired = json!({"repaired_delta": "queued"});
    assert!(!can_repair_delta(&operation, &seed_repaired));
    operation.phase = StorageShrinkPhase::Copying;
    assert!(can_repair_delta(&operation, &seed_repaired));
    assert!(!can_repair_delta(
        &operation,
        &json!({"repaired_delta":"copying"})
    ));
    operation.phase = StorageShrinkPhase::Switching;
    assert!(!can_repair_delta(&operation, &json!({})));
}

#[test]
fn lost_quick_snapshot_checkpoints_a_fresh_transfer_even_after_a_helper_repair() {
    let mut operation = online_move();
    operation.phase = StorageShrinkPhase::Copying;
    operation
        .helper_pod_uids
        .insert("export".into(), "succeeded".into());
    let payload = json!({"operation_id": operation.id, "repaired_delta": "copying"});
    assert!(!can_repair_delta(&operation, &payload));
    let result = Err(transfer_error(MoveError::QuickSeedLost, &payload));
    let Err(JobHandlerError::PendingCutover {
        checkpoint: Some(checkpoint),
        ..
    }) = online_move_retry_result(&operation, result)
    else {
        panic!("lost snapshot must invalidate the completed attempt");
    };
    assert_eq!(
        checkpoint,
        json!({"operation_id": operation.id, "repaired_delta": "copying", "reset_delta": true})
    );
    assert!(matches!(
        transfer_error(MoveError::from("clone UID changed"), &payload),
        JobHandlerError::Failed(_)
    ));
}

#[test]
fn cutover_retries_only_transient_reads_inline() {
    let mut operation = online_move();
    let status = |code: u16| {
        kube::Error::Api(Box::new(
            serde_json::from_value(json!({
                "status": "Failure", "reason": "Test", "message": "private", "code": code
            }))
            .unwrap(),
        ))
    };
    for code in [429, 503] {
        assert!(matches!(
            cutover_observation_error(&operation, MoveError::Observe(status(code))),
            JobHandlerError::Pending(_)
        ));
    }
    for error in [
        MoveError::Observe(status(403)),
        MoveError::Write(status(503)),
        MoveError::Write(kube::Error::Service("client error (SendRequest)".into())),
        MoveError::from("helper Pod UID changed before cleanup"),
    ] {
        assert!(matches!(
            cutover_observation_error(&operation, error),
            JobHandlerError::Failed(_)
        ));
    }
    operation.move_cutover_deadline = None;
    assert!(matches!(
        cutover_observation_error(&operation, MoveError::Observe(status(503))),
        JobHandlerError::Failed(_)
    ));
}

#[tokio::test]
async fn transient_stop_and_switch_reads_keep_the_original_cutover_window() {
    let mut operation = online_move();
    let mut workspace = Workspace {
        id: operation.workspace_id,
        short_id: workspace_short_id_for(operation.workspace_id),
        organization_id: Uuid::now_v7(),
        owner_id: operation.actor_user_id,
        name: "move-test".into(),
        template_id: None,
        node_pool: "default".into(),
        node_name: None,
        runtime: WorkspaceRuntimeIdentity,
        home_volume_binding: None,
        scratch_volume_binding: None,
        template: WorkspaceTemplateSpec::standard(
            "example/workspace:1",
            AccessMode::Internal,
            Resources {
                cpu_millis: 1000,
                memory_mib: 2048,
                gpu_count: 0,
                disk_gib: 60,
            },
        ),
        state: WorkspaceState::Stopping,
        generation: 1,
        created_at: 1,
        updated_at: 100,
    };
    let builder = ResourceBuilder {
        installation_id: "move-test".parse().unwrap(),
        ttyd_image: "example/ttyd:1".into(),
        buildkit_image: "moby/buildkit:test".into(),
        gpu_by_node: Default::default(),
        ttyd_mtls: None,
        higress_namespace: "higress-system".into(),
        higress_pod_labels: Default::default(),
        higress_source_cidrs: Vec::new(),
        internet_egress: None,
        jump_host_namespace: "access".into(),
        jump_host_pod_labels: Default::default(),
        storage_class_name: None,
        scratch_storage_class_name: Some("local-nvme-scratch".into()),
        web_shell_domain: None,
        port_mapping_domain: None,
        higress_gateway_name: "higress".into(),
        higress_https_section_name: "https".into(),
        internal_ssh_node_port_enabled: false,
        internal_ssh_via_jump: false,
    };
    let fault = Arc::new(Mutex::new((String::new(), None::<u16>)));
    let injected = fault.clone();
    let service = tower::service_fn(move |request: Request<kube::client::Body>| {
        let (target, status) = injected.lock().unwrap().clone();
        async move {
            assert_eq!(request.method(), "GET");
            let path = request.uri().path();
            let code = if path.contains(&target) {
                let Some(code) = status else {
                    return Err(std::io::Error::other("client error (SendRequest)"));
                };
                code
            } else if path.ends_with("/pods") {
                200
            } else {
                // Earlier cleanup steps have already removed their objects.
                404
            };
            let body = if code == 200 {
                json!({"apiVersion":"v1", "kind":"PodList", "metadata":{}, "items":[]})
            } else {
                json!({
                    "apiVersion":"v1", "kind":"Status", "status":"Failure",
                    "reason": if code == 404 { "NotFound" } else { "Test" },
                    "message":"private", "code":code
                })
            };
            Ok(Response::builder()
                .status(code)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap())
        }
    });
    let handler = WorkspaceReconcileHandler::new(
        Database::connect("sqlite::memory:", builder.installation_id.clone())
            .await
            .unwrap(),
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap(),
        builder.clone(),
        KubernetesCoordinator::new(kube::Client::new(service, "default"), builder),
    );
    for (now, target) in [(101, "/statefulsets/"), (699, "/pods")] {
        *fault.lock().unwrap() = (target.into(), None);
        let result = handler
            .advance_stopping(&workspace, &mut operation, now)
            .await;
        assert!(matches!(
            online_move_retry_result(&operation, result),
            Err(JobHandlerError::PendingCutover {
                checkpoint: None,
                ..
            })
        ));
        assert_eq!(operation.phase, StorageShrinkPhase::Stopping);
    }
    operation.phase = StorageShrinkPhase::Switching;
    workspace.state = WorkspaceState::Stopped;
    let binding = |name: &str| WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().into(),
        claim_name: name.into(),
        claim_uid: format!("uid-{name}"),
        capacity_gib: 10,
    };
    operation.home.source = Some(binding("source"));
    operation.home.destination = Some(binding("destination"));
    operation.home.destination_volume = Some(StorageVolumeIdentity {
        pv_name: "destination-pv".into(),
        pv_uid: "destination-pv-uid".into(),
        csi_driver: "topolvm.io".into(),
        csi_volume_handle: "destination-lv".into(),
        storage_class_name: "local".into(),
        longhorn_namespace: None,
        longhorn_volume_uid: None,
    });
    let policy = format!("/networkpolicies/move-{}-import", operation.id.simple());
    for (target, status) in [
        ("/pods", None),
        ("-delta-home-import", Some(503)),
        (policy.as_str(), Some(429)),
        ("/secrets/", None),
        ("/persistentvolumeclaims/destination", Some(503)),
    ] {
        *fault.lock().unwrap() = (target.into(), status);
        let result = handler
            .advance_switching(&workspace, &mut operation, 699)
            .await;
        assert!(
            matches!(
                online_move_retry_result(&operation, result),
                Err(JobHandlerError::PendingCutover {
                    checkpoint: None,
                    message,
                }) if message.contains("temporarily unavailable")
            ),
            "{target}"
        );
    }
    *fault.lock().unwrap() = ("/secrets/".into(), Some(403));
    assert!(matches!(
        handler.advance_switching(&workspace, &mut operation, 699).await,
        Err(JobHandlerError::Failed(message)) if message.contains("403") && !message.contains("private")
    ));
    assert_eq!(operation.phase, StorageShrinkPhase::Switching);
    assert!(!operation.switched);
    assert!(operation.error.is_none());
    assert_eq!(operation.updated_at, 100);
    assert_eq!(operation.move_cutover_deadline, Some(700));

    operation.resume = false;
    operation.move_cutover_deadline = None;
    *fault.lock().unwrap() = ("/persistentvolumeclaims/destination".into(), Some(503));
    assert!(matches!(
        handler.advance_switching(&workspace, &mut operation, 699).await,
        Err(JobHandlerError::Failed(message)) if message.contains("503")
    ));
}
