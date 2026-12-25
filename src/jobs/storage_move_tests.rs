use super::*;
use crate::{
    crypto::EnvelopeCipher,
    kubernetes::{KubernetesCoordinator, ResourceBuilder},
    quota::Resources,
    storage::{Database, StorageMoveRequest, StorageShrinkRequest},
    templates::WorkspaceTemplateSpec,
    workspace_runtime::{WorkspaceRuntimeIdentity, workspace_short_id_for},
    workspaces::AccessMode,
};
use axum::{
    body::Body,
    http::{Request, Response},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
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
fn cutover_retries_only_transient_reads_with_a_deadline() {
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
async fn disconnected_stop_and_switch_reads_keep_the_original_cutover_window() {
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
    };
    let first_get = Arc::new(AtomicBool::new(true));
    let service = tower::service_fn(move |request: Request<kube::client::Body>| {
        let first = first_get.swap(false, Ordering::Relaxed);
        async move {
            assert_eq!(request.method(), "GET");
            if request.uri().path().contains("/statefulsets/") {
                if first {
                    return Err(std::io::Error::other("client error (SendRequest)"));
                }
                // A removed StatefulSet still requires the post-stop mount check.
                let missing = json!({
                    "apiVersion":"v1", "kind":"Status", "status":"Failure",
                    "reason":"NotFound", "message":"gone", "code":404
                });
                return Ok(Response::builder()
                    .status(404)
                    .header("content-type", "application/json")
                    .body(Body::from(missing.to_string()))
                    .unwrap());
            }
            assert!(request.uri().path().ends_with("/pods"));
            Err(std::io::Error::other("client error (SendRequest)"))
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
    for now in [101, 699] {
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
    let result = handler
        .advance_switching(&workspace, &mut operation, 699)
        .await;
    assert!(matches!(
        online_move_retry_result(&operation, result),
        Err(JobHandlerError::PendingCutover {
            checkpoint: None,
            ..
        })
    ));
    assert_eq!(operation.phase, StorageShrinkPhase::Switching);
    assert!(!operation.switched);
    assert!(operation.error.is_none());
    assert_eq!(operation.updated_at, 100);
    assert_eq!(operation.move_cutover_deadline, Some(700));
    assert!(operation.move_cutover_expired(700));
}
