use super::*;
use crate::storage::{StorageMoveRequest, StorageShrinkRequest};

#[path = "move_observation_tests.rs"]
mod observation;

fn operation(with_tmp: bool) -> StorageShrinkOperation {
    let mut operation = StorageShrinkOperation::new(
        uuid::Uuid::now_v7(),
        StorageShrinkRequest {
            home_gib: None,
            temporary_storage_gib: None,
            expected_generation: 1,
            reclaim_source: false,
            upgrade_scratch_runtime: false,
            move_to: Some(StorageMoveRequest {
                node_pool: "development".to_owned(),
                node_name: "chenhouse".to_owned(),
            }),
        },
        uuid::Uuid::now_v7(),
        1,
    );
    for (role, volume) in [
        ("home", &mut operation.home),
        ("temporary", &mut operation.temporary),
    ] {
        if role == "home" || with_tmp {
            let binding = |side| WorkspaceHomeVolumeBinding {
                namespace: crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned(),
                claim_name: format!("{role}-{side}"),
                claim_uid: format!("uid-{role}-{side}"),
                capacity_gib: 10,
            };
            volume.source = Some(binding("source"));
            volume.destination = Some(binding("destination"));
        }
    }
    operation
}

#[test]
fn topology_move_mounts_exact_claims_and_scopes_transfer_to_its_peer() {
    let mut operation = operation(true);
    operation
        .move_node_selector
        .insert("mwc-role".to_owned(), "development".to_owned());
    for (side, node) in [(Side::Import, "chenhouse"), (Side::Export, "westlake")] {
        let importing = side == Side::Import;
        let plan = MovePod {
            side,
            node,
            peer_ip: (!importing).then_some("10.10.0.11".parse().unwrap()),
            image: "pin",
        };
        let pod = move_pod(&operation, ObjectMeta::default(), &plan).unwrap();
        let spec = pod.spec.unwrap();
        assert!(
            spec.node_name.is_none(),
            "must schedule before provisioning a WFFC claim"
        );
        let selector = spec.node_selector.unwrap();
        assert_eq!(selector["kubernetes.io/hostname"], node);
        assert_eq!(selector.contains_key("mwc-role"), importing);
        assert_eq!(spec.automount_service_account_token, Some(false));
        for mount in spec
            .volumes
            .unwrap()
            .iter()
            .filter_map(|volume| volume.persistent_volume_claim.as_ref())
        {
            assert!(
                mount
                    .claim_name
                    .ends_with(if importing { "-destination" } else { "-source" })
            );
            assert_eq!(mount.read_only.unwrap_or(false), !importing);
        }
        let policy = move_policy(&operation, side, ObjectMeta::default()).unwrap();
        let spec = serde_json::to_value(policy.spec.as_ref().unwrap()).unwrap();
        let allowed = if importing {
            &spec["ingress"][0]["from"][0]
        } else {
            &spec["egress"][0]["to"][0]
        };
        assert_eq!(
            allowed["podSelector"]["matchLabels"][OPERATION_LABEL],
            operation.id.to_string()
        );
        assert_eq!(
            allowed["podSelector"]["matchLabels"][MOVE_ROLE_LABEL],
            if importing { "export" } else { "import" }
        );
        assert_eq!(
            spec[if importing { "egress" } else { "ingress" }],
            json!([])
        );
    }
}

fn evidence(operation: &StorageShrinkOperation, side: Side, scratch_hash: &str) -> MoveEvidence {
    MoveEvidence {
        operation_id: operation.id,
        role: side.name().to_owned(),
        volumes: selected_volumes(operation)
            .map(|(role, volume)| {
                (
                    role.to_owned(),
                    VolumeEvidence {
                        claim_uid: side_binding(side, volume).unwrap().claim_uid.clone(),
                        sha256: if role == "home" {
                            "a".repeat(64)
                        } else {
                            scratch_hash.to_owned()
                        },
                        entries: 1,
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn source_node_compatibility_adds_only_a_single_import_peer() {
    let mut operation = operation(true);
    let baseline_import = move_policy(&operation, Side::Import, ObjectMeta::default()).unwrap();
    let baseline_export = move_policy(&operation, Side::Export, ObjectMeta::default()).unwrap();

    for (address, cidr) in [
        ("192.0.2.25", "192.0.2.25/32"),
        ("2001:db8::25", "2001:db8::25/128"),
    ] {
        operation.move_source_node_ip = Some(address.parse().unwrap());
        let mut compatible_import =
            move_policy(&operation, Side::Import, ObjectMeta::default()).unwrap();
        let additional_peer = compatible_import
            .spec
            .as_mut()
            .unwrap()
            .ingress
            .as_mut()
            .unwrap()[0]
            .from
            .as_mut()
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            serde_json::to_value(additional_peer).unwrap(),
            json!({"ipBlock": {"cidr": cidr}}),
        );
        assert_eq!(compatible_import, baseline_import);
        let export = move_policy(&operation, Side::Export, ObjectMeta::default()).unwrap();
        assert_eq!(export, baseline_export);
    }
    let recorded: StorageShrinkOperation =
        serde_json::from_value(serde_json::to_value(&operation).unwrap()).unwrap();
    assert_eq!(recorded.move_source_node_ip, operation.move_source_node_ip);
    assert!(recorded.public_status().move_source_node_ip.is_none());
}

#[test]
fn mismatched_tmp_proof_does_not_mark_either_volume_verified() {
    let mut operation = operation(true);
    let import = evidence(&operation, Side::Import, &"b".repeat(64));
    let export = evidence(&operation, Side::Export, &"c".repeat(64));
    assert_eq!(
        record_move_evidence(&mut operation, &import, &export).unwrap_err(),
        "temporary storage move metadata or content checksums differ with matching entry counts"
    );
    assert!(!operation.home.verified && !operation.temporary.verified);

    let mut export = evidence(&operation, Side::Export, &"b".repeat(64));
    export.volumes.get_mut("temporary").unwrap().entries = 2;
    assert_eq!(
        record_move_evidence(&mut operation, &import, &export).unwrap_err(),
        "temporary storage move entry counts differ (source 2, replacement 1)"
    );
    assert!(!operation.home.verified && !operation.temporary.verified);
    assert!(operation.home.digest.is_none() && operation.temporary.digest.is_none());

    export.volumes.get_mut("temporary").unwrap().entries = 1;
    record_move_evidence(&mut operation, &import, &export).unwrap();
    assert!(operation.home.verified && operation.temporary.verified);
}

#[test]
fn completed_importer_does_not_need_to_keep_its_pod_ip() {
    let importer = Pod {
        status: Some(PodStatus {
            phase: Some("Succeeded".to_owned()),
            ..PodStatus::default()
        }),
        ..Pod::default()
    };
    let operation = operation(false);
    let peer_ip = "10.10.0.11".parse().unwrap();
    let exporter = move_pod(
        &operation,
        ObjectMeta::default(),
        &MovePod {
            side: Side::Export,
            node: "westlake",
            image: "pin",
            peer_ip: Some(peer_ip),
        },
    )
    .unwrap();
    assert_eq!(select_move_peer(&importer, Some(&exporter)), Ok(peer_ip));
    assert!(select_move_peer(&importer, None).is_err());
}

#[test]
fn no_tmp_on_stopped_workspace_means_home_only() {
    let mut operation = operation(false);
    let import = evidence(&operation, Side::Import, "");
    let export = evidence(&operation, Side::Export, "");
    record_move_evidence(&mut operation, &import, &export).unwrap();
    let pod = move_pod(
        &operation,
        ObjectMeta::default(),
        &MovePod {
            side: Side::Import,
            node: "chenhouse",
            image: "pin",
            peer_ip: None,
        },
    )
    .unwrap();
    let claims = pod
        .spec
        .unwrap()
        .volumes
        .unwrap()
        .into_iter()
        .filter_map(|volume| volume.persistent_volume_claim.map(|claim| claim.claim_name))
        .collect::<Vec<_>>();
    assert_eq!(claims, ["home-destination"]);
    assert!(operation.home.verified && operation.temporary.destination.is_none());
}
