use k8s_openapi::api::core::v1::Node;

use super::{scratch_runtime_upgrade::upgrade_runtime_node_matches, *};
use crate::{
    quota::Resources,
    storage::{StorageShrinkOperation, StorageShrinkRequest},
    templates::WorkspaceTemplateSpec,
    workspace_runtime::{WorkspaceRuntimeIdentity, workspace_short_id_for},
    workspaces::{AccessMode, ResolvedPlacement, WorkspaceState},
};
use uuid::Uuid;

#[path = "field_manager_tests.rs"]
mod field_manager;

#[path = "workload_apply_tests.rs"]
mod workload_apply;

#[test]
fn shared_capacity_allows_completed_growth_but_not_partial_or_smaller_volumes() {
    let grown = 46_u64 << 30;
    assert!(scratch_capacity_matches(42, grown, grown, true));
    assert!(!scratch_capacity_matches(47, grown, grown, true));
    let bytes = 80_u64 << 30;
    assert!(scratch_capacity_matches(80, bytes, bytes, true));
    for drift in [bytes - 1, bytes + 1] {
        assert!(!scratch_capacity_matches(80, bytes, drift, true));
        assert!(!scratch_capacity_matches(80, drift, bytes, true));
    }
    assert!(scratch_capacity_matches(80, bytes + 1, bytes, false));
    assert!(!scratch_capacity_matches(80, bytes, bytes - 1, false));
}

pub(super) fn workspace() -> Workspace {
    let id = Uuid::now_v7();
    Workspace {
        id,
        short_id: workspace_short_id_for(id),
        organization_id: Uuid::now_v7(),
        owner_id: Uuid::now_v7(),
        name: "shrink-test".to_owned(),
        template_id: None,
        node_pool: "default".to_owned(),
        node_name: None,
        runtime: WorkspaceRuntimeIdentity,
        home_volume_binding: None,
        scratch_volume_binding: None,
        template: WorkspaceTemplateSpec::standard(
            "untrusted-workspace:latest",
            AccessMode::Internal,
            Resources {
                cpu_millis: 1000,
                memory_mib: 2048,
                gpu_count: 0,
                disk_gib: 60,
            },
        ),
        state: WorkspaceState::Ready,
        generation: 1,
        created_at: 1,
        updated_at: 1,
    }
}

#[test]
fn installed_runtime_candidates_still_obey_original_placement_and_pv_node() {
    let mut workspace = workspace();
    workspace.template.automatic_excluded_hosts = vec!["westlake".to_owned()];
    let mut placement = ResolvedPlacement {
        required_hosts: vec!["westlake".to_owned()],
        ..Default::default()
    };
    let node: Node = serde_json::from_value(json!({
        "metadata": {"name": "westlake", "labels": {"kubernetes.io/hostname": "westlake"}}
    }))
    .unwrap();
    assert!(!upgrade_runtime_node_matches(
        &node, &workspace, &placement, None
    ));
    workspace.node_name = Some("westlake".to_owned());
    assert!(upgrade_runtime_node_matches(
        &node,
        &workspace,
        &placement,
        Some("westlake")
    ));
    assert!(!upgrade_runtime_node_matches(
        &node,
        &workspace,
        &placement,
        Some("chenhouse")
    ));
    placement.required_hosts = vec!["chenhouse".to_owned()];
    assert!(!upgrade_runtime_node_matches(
        &node, &workspace, &placement, None
    ));
}

fn binding(name: &str, capacity_gib: u64) -> WorkspaceHomeVolumeBinding {
    WorkspaceHomeVolumeBinding {
        namespace: crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned(),
        claim_name: name.to_owned(),
        claim_uid: format!("uid-{name}"),
        capacity_gib,
    }
}

fn operation(workspace: &Workspace) -> StorageShrinkOperation {
    StorageShrinkOperation::new(
        workspace.id,
        StorageShrinkRequest {
            home_gib: Some(20),
            temporary_storage_gib: None,
            expected_generation: 1,
            reclaim_source: false,
            upgrade_scratch_runtime: false,
            move_to: None,
        },
        workspace.owner_id,
        1,
    )
}

pub(super) fn stopped_home_project() -> (Workspace, StorageShrinkOperation) {
    use crate::storage::{LocalProjectTarget, StorageMoveRequest};

    let mut workspace = workspace();
    workspace.state = WorkspaceState::Stopped;
    workspace.template.storage_policy.temporary_storage_gib = 10;
    let mut home = binding("root-home", 60);
    home.claim_uid = Uuid::now_v7().to_string();
    workspace.home_volume_binding = Some(home.clone());
    let mut shared = binding("shared", 20);
    shared.claim_uid = Uuid::now_v7().to_string();
    let mut op = operation(&workspace);
    op.request.move_to = Some(StorageMoveRequest {
        node_pool: "development".into(),
        node_name: "east".into(),
        local_project: Some(LocalProjectTarget {
            source_home_uid: home.claim_uid.clone(),
            source_temporary_uid: None,
            discard_temporary: true,
            claim_name: shared.claim_name.clone(),
            claim_uid: shared.claim_uid.clone(),
            pv_name: "local-target".into(),
            pv_uid: "local-uid".into(),
            path: "/projects/a".into(),
        }),
    });
    op.original_temporary_storage_gib = workspace.template.storage_policy.temporary_storage_gib;
    op.home.source = Some(home);
    op.home.destination = Some(shared.clone());
    op.temporary.destination = Some(shared);
    op.temporary.target_gib = op.home.target_gib;
    (workspace, op)
}

fn metadata(name: &str) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.to_owned()),
        namespace: Some(crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned()),
        labels: Some(BTreeMap::new()),
        ..Default::default()
    }
}

#[test]
fn root_mtime_policy_is_scoped_to_the_discovered_source_identity() {
    let workspace = workspace();
    let mut operation = operation(&workspace);
    let source = binding("source", 60);
    assert_eq!(mount_root_mtime_policy(&operation, &source), "strict");
    operation.home.source = Some(source.clone());
    operation.home.source_volume = Some(StorageVolumeIdentity {
        pv_name: "source-pv".to_owned(),
        pv_uid: "pv-uid".to_owned(),
        csi_driver: "driver.longhorn.io".to_owned(),
        csi_volume_handle: "backend-volume".to_owned(),
        storage_class_name: "longhorn".to_owned(),
        longhorn_namespace: Some("longhorn-system".to_owned()),
        longhorn_volume_uid: Some("longhorn-uid".to_owned()),
    });
    assert_eq!(
        mount_root_mtime_policy(&operation, &source),
        "longhorn-probe"
    );
    let pod = migration_pod(
        &operation,
        metadata("verify"),
        ShrinkPodStage::Verify,
        &source,
        Some(&binding("destination", 20)),
        "approved-image",
    )
    .unwrap();
    assert_eq!(
        pod.spec.unwrap().containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|variable| variable.name == "MOUNT_ROOT_MTIME_POLICY")
            .unwrap()
            .value
            .as_deref(),
        Some("longhorn-probe")
    );
    for change in ["namespace", "name", "uid"] {
        let mut unrelated = source.clone();
        match change {
            "namespace" => unrelated.namespace = "foreign".to_owned(),
            "name" => unrelated.claim_name = "foreign".to_owned(),
            _ => unrelated.claim_uid = "foreign".to_owned(),
        }
        assert_eq!(mount_root_mtime_policy(&operation, &unrelated), "strict");
    }
    for driver in ["topolvm.io", "unknown", ""] {
        operation.home.source_volume.as_mut().unwrap().csi_driver = driver.to_owned();
        assert_eq!(mount_root_mtime_policy(&operation, &source), "strict");
    }
    operation.temporary = operation.home.clone();
    operation.home.source = None;
    operation
        .temporary
        .source_volume
        .as_mut()
        .unwrap()
        .csi_driver = "driver.longhorn.io".to_owned();
    assert_eq!(
        mount_root_mtime_policy(&operation, &source),
        "longhorn-probe"
    );
}

#[test]
fn root_mtime_policy_cannot_be_injected_into_an_unrecognized_source_helper() {
    let workspace = workspace();
    let operation = operation(&workspace);
    for stage in [
        ShrinkPodStage::Preflight,
        ShrinkPodStage::Measure,
        ShrinkPodStage::Copy,
        ShrinkPodStage::Verify,
    ] {
        let desired = migration_pod(
            &operation,
            metadata(stage.name()),
            stage,
            &binding("source", 60),
            Some(&binding("destination", 20)),
            "approved-image",
        )
        .unwrap();
        let mut tampered = server_defaulted_helper(desired.clone());
        let policy = tampered.spec.as_mut().unwrap().containers[0]
            .env
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|variable| variable.name == "MOUNT_ROOT_MTIME_POLICY")
            .unwrap();
        assert_eq!(policy.value.as_deref(), Some("strict"));
        policy.value = Some("longhorn-probe".to_owned());
        assert!(validate_helper_spec(&tampered, &desired).is_err());
    }
}

#[test]
fn helper_has_read_only_source_and_no_workspace_credentials() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let pod = migration_pod(&operation, metadata("helper"), ShrinkPodStage::Copy, &binding("source", 60), Some(&binding("destination", 20)), "reviewed.example/helper@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    let spec = pod.spec.as_ref().unwrap();
    assert_eq!(spec.automount_service_account_token, Some(false));
    assert_eq!(spec.containers.len(), 1);
    assert!(
        !spec.containers[0]
            .image
            .as_ref()
            .unwrap()
            .contains("untrusted-workspace")
    );
    assert!(spec.containers[0].env_from.is_none());
    let source = spec
        .volumes
        .as_ref()
        .unwrap()
        .iter()
        .find(|volume| volume.name == "source")
        .unwrap();
    assert_eq!(
        source.persistent_volume_claim.as_ref().unwrap().read_only,
        Some(true)
    );
    assert!(
        spec.volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|volume| volume.secret.is_none()
                && volume.projected.is_none()
                && volume.host_path.is_none())
    );
    assert!(
        !spec.containers[0]
            .security_context
            .as_ref()
            .unwrap()
            .capabilities
            .as_ref()
            .unwrap()
            .add
            .as_ref()
            .unwrap()
            .contains(&"SYS_ADMIN".to_owned())
    );
    validate_helper_spec(&pod, &pod).unwrap();
    let mut tampered = pod.clone();
    tampered.spec.as_mut().unwrap().volumes.as_mut().unwrap()[0]
        .persistent_volume_claim
        .as_mut()
        .unwrap()
        .claim_name = "foreign-claim".to_owned();
    assert!(validate_helper_spec(&tampered, &pod).is_err());
}

fn server_defaulted_helper(mut pod: Pod) -> Pod {
    let spec = pod.spec.as_mut().unwrap();
    for variable in spec.containers[0].env.as_mut().unwrap() {
        if variable.value.as_deref() == Some("") {
            variable.value = None;
        }
    }
    for volume in spec.volumes.as_mut().unwrap() {
        if let Some(claim) = volume.persistent_volume_claim.as_mut()
            && claim.read_only == Some(false)
        {
            claim.read_only = None;
        }
    }
    for mount in spec.containers[0].volume_mounts.as_mut().unwrap() {
        if mount.read_only == Some(false) {
            mount.read_only = None;
        }
    }
    pod
}

#[test]
fn helper_manifests_survive_api_server_scalar_omission() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let source = binding("source", 60);
    let destination = binding("destination", 20);
    for stage in [
        ShrinkPodStage::Preflight,
        ShrinkPodStage::Measure,
        ShrinkPodStage::Copy,
        ShrinkPodStage::Verify,
    ] {
        let target =
            matches!(stage, ShrinkPodStage::Copy | ShrinkPodStage::Verify).then_some(&destination);
        let desired = migration_pod(
            &operation,
            metadata(stage.name()),
            stage,
            &source,
            target,
            "approved-image",
        )
        .unwrap();
        let expected_bytes = target.map_or_else(
            || "0".to_owned(),
            |binding| (binding.capacity_gib * (1 << 30)).to_string(),
        );
        let spec = desired.spec.as_ref().unwrap();
        assert_eq!(
            spec.containers[0].env.as_ref().unwrap()[0].value.as_deref(),
            Some(expected_bytes.as_str())
        );
        if target.is_some() {
            let expected_read_only = matches!(stage, ShrinkPodStage::Verify).then_some(true);
            let claim = spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|volume| volume.name == "destination")
                .unwrap()
                .persistent_volume_claim
                .as_ref()
                .unwrap();
            assert_eq!(claim.read_only, expected_read_only);
            let mount = spec.containers[0]
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .find(|mount| mount.name == "destination")
                .unwrap();
            assert_eq!(mount.read_only, expected_read_only);
        }
        validate_helper_spec(&server_defaulted_helper(desired.clone()), &desired).unwrap();
    }
}

#[test]
fn layout_helpers_mount_only_the_original_claim_read_write() {
    let workspace = workspace();
    let mut operation = operation(&workspace);
    operation.enable_scratch_layout_reuse().unwrap();
    let source = binding("original-tmp", 11);
    for (stage, action) in [
        (ShrinkPodStage::PrepareLayout, "prepare"),
        (ShrinkPodStage::RestoreLayout, "restore"),
    ] {
        let desired = migration_pod(
            &operation,
            metadata(stage.name()),
            stage,
            &source,
            Some(&source),
            "approved-image",
        )
        .unwrap();
        let defaulted = server_defaulted_helper(desired.clone());
        validate_helper_spec(&defaulted, &desired).unwrap();
        let spec = defaulted.spec.unwrap();
        let claims: Vec<_> = spec
            .volumes
            .unwrap()
            .into_iter()
            .filter_map(|volume| volume.persistent_volume_claim)
            .collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].claim_name, source.claim_name);
        assert_ne!(claims[0].read_only, Some(true));
        let container = &spec.containers[0];
        assert_eq!(container.args.as_ref().unwrap()[1], action);
        assert_eq!(
            container.volume_mounts.as_ref().unwrap()[0].mount_path,
            "/source"
        );
        assert_ne!(
            container.volume_mounts.as_ref().unwrap()[0].read_only,
            Some(true)
        );
    }
}

#[test]
fn canonical_helper_validation_rejects_command_env_and_security_drift() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let desired = migration_pod(
        &operation,
        metadata("copy"),
        ShrinkPodStage::Copy,
        &binding("source", 60),
        Some(&binding("destination", 20)),
        "approved-image",
    )
    .unwrap();
    validate_helper_spec(&server_defaulted_helper(desired.clone()), &desired).unwrap();
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().containers[0].command = Some(vec!["/bin/sh".to_owned()]);
    assert!(validate_helper_spec(&tampered, &desired).is_err());
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().containers[0]
        .env
        .as_mut()
        .unwrap()[0]
        .value = Some("1".to_owned());
    assert!(validate_helper_spec(&tampered, &desired).is_err());
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().containers[0]
        .security_context
        .as_mut()
        .unwrap()
        .privileged = Some(true);
    assert!(validate_helper_spec(&tampered, &desired).is_err());
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().containers[0]
        .volume_mounts
        .as_mut()
        .unwrap()[0]
        .read_only = None;
    assert!(validate_helper_spec(&tampered, &desired).is_err());
}

#[test]
fn rejects_api_mutable_image_and_container_injection() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let desired = migration_pod(
        &operation,
        metadata("copy"),
        ShrinkPodStage::Copy,
        &binding("source", 60),
        Some(&binding("destination", 20)),
        "approved-image",
    )
    .unwrap();
    validate_helper_spec(&server_defaulted_helper(desired.clone()), &desired).unwrap();
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().containers[0].image =
        Some("reviewed.example/helper:swapped".to_owned());
    assert!(validate_helper_spec(&tampered, &desired).is_err());
    let injected_init: k8s_openapi::api::core::v1::Container = serde_json::from_value(json!({
        "name": "injected-init",
        "image": "reviewed.example/helper:swapped"
    }))
    .unwrap();
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().init_containers = Some(vec![injected_init]);
    assert!(validate_helper_spec(&tampered, &desired).is_err());
    let injected_debug: k8s_openapi::api::core::v1::EphemeralContainer =
        serde_json::from_value(json!({
            "name": "injected-debug",
            "image": "reviewed.example/helper:swapped"
        }))
        .unwrap();
    let mut tampered = server_defaulted_helper(desired.clone());
    tampered.spec.as_mut().unwrap().ephemeral_containers = Some(vec![injected_debug]);
    assert!(validate_helper_spec(&tampered, &desired).is_err());
}

#[test]
fn preflight_has_no_persistent_mounts_and_verify_is_read_only() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let source = binding("source", 60);
    let destination = binding("destination", 20);
    let preflight = migration_pod(
        &operation,
        metadata("preflight"),
        ShrinkPodStage::Preflight,
        &source,
        None,
        "approved-image",
    )
    .unwrap();
    assert!(
        preflight
            .spec
            .unwrap()
            .volumes
            .unwrap()
            .iter()
            .all(|volume| volume.persistent_volume_claim.is_none())
    );
    let verify = migration_pod(
        &operation,
        metadata("verify"),
        ShrinkPodStage::Verify,
        &source,
        Some(&destination),
        "approved-image",
    )
    .unwrap();
    assert!(
        verify
            .spec
            .unwrap()
            .volumes
            .unwrap()
            .iter()
            .filter_map(|volume| volume.persistent_volume_claim.as_ref())
            .all(|claim| claim.read_only == Some(true))
    );
}

#[test]
fn rejects_allow_all_or_wrong_selector_helper_network_policy() {
    let workspace = workspace();
    let operation = operation(&workspace);
    let mut policy: NetworkPolicy = serde_json::from_value(json!({"metadata": {}, "spec": {"podSelector":{"matchLabels":{OPERATION_LABEL:operation.id.to_string()}}, "policyTypes":["Ingress","Egress"]}})).unwrap();
    validate_helper_policy(&policy, &operation).unwrap();
    policy.spec.as_mut().unwrap().egress = Some(vec![Default::default()]);
    assert!(validate_helper_policy(&policy, &operation).is_err());
    policy.spec.as_mut().unwrap().egress = None;
    policy
        .spec
        .as_mut()
        .unwrap()
        .pod_selector
        .as_mut()
        .unwrap()
        .match_labels = Some(BTreeMap::new());
    assert!(validate_helper_policy(&policy, &operation).is_err());
}

#[test]
fn reclamation_checks_pv_uid_claim_uid_and_csi_handle() {
    let binding = binding("source", 60);
    let identity = StorageVolumeIdentity {
        pv_name: "source-pv".to_owned(),
        pv_uid: "pv-uid".to_owned(),
        csi_driver: "driver.longhorn.io".to_owned(),
        csi_volume_handle: "backend-volume".to_owned(),
        storage_class_name: "longhorn".to_owned(),
        longhorn_namespace: None,
        longhorn_volume_uid: None,
    };
    let volume: PersistentVolume = serde_json::from_value(json!({"metadata":{"name":"source-pv","uid":"pv-uid"},"spec":{"storageClassName":"longhorn","claimRef":{"name":binding.claim_name,"namespace":binding.namespace,"uid":binding.claim_uid},"csi":{"driver":"driver.longhorn.io","volumeHandle":"backend-volume"}}})).unwrap();
    validate_pv_identity(&volume, &binding, &identity).unwrap();
    let mut wrong_uid = volume.clone();
    wrong_uid.metadata.uid = Some("replacement-pv".to_owned());
    assert!(validate_pv_identity(&wrong_uid, &binding, &identity).is_err());
    let mut wrong_claim = volume.clone();
    wrong_claim
        .spec
        .as_mut()
        .unwrap()
        .claim_ref
        .as_mut()
        .unwrap()
        .uid = Some("foreign-claim-uid".to_owned());
    assert!(validate_pv_identity(&wrong_claim, &binding, &identity).is_err());
    let mut wrong_backend = volume;
    wrong_backend
        .spec
        .as_mut()
        .unwrap()
        .csi
        .as_mut()
        .unwrap()
        .volume_handle = "foreign-backend".to_owned();
    assert!(validate_pv_identity(&wrong_backend, &binding, &identity).is_err());
}

#[test]
fn copy_and_verification_cover_sparse_metadata_checksum_and_hardlinks() {
    let copy = ShrinkPodStage::Copy.script();
    for required in [
        "pipefail",
        "--sparse",
        "--xattrs",
        "--acls",
        "--numeric-owner",
        "--one-file-system",
        "--same-permissions",
    ] {
        assert!(copy.contains(required), "{required}");
    }
    let verify = ShrinkPodStage::Verify.script();
    for required in [
        "python3 -I",
        "hashlib.sha256",
        "st_mtime_ns",
        "st_nlink",
        "source_links",
        "destination_links",
        "os.readlink",
        "os.getxattr",
        "directory entries mismatch",
    ] {
        assert!(verify.contains(required), "{required}");
    }
}

#[test]
fn copy_and_verify_preserve_offline_sockets_and_exact_metadata() {
    let result = std::process::Command::new("python3")
        .args(["-I", "-c", include_str!("copy_verify_regression.py")])
        .env("SHRINK_MEASURE_SCRIPT", ShrinkPodStage::Measure.script())
        .env("SHRINK_COPY_SCRIPT", ShrinkPodStage::Copy.script())
        .env("SHRINK_VERIFY_SCRIPT", ShrinkPodStage::Verify.script())
        .output()
        .expect("storage shrink regression requires the CI Python toolchain");
    assert!(
        result.status.success(),
        "storage shrink regression failed:\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}
