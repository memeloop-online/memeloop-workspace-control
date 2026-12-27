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
                local_project: None,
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

fn project_operation() -> StorageShrinkOperation {
    let mut op = operation(true);
    op.project_idmap_max = Some(262143);
    op.request.move_to.as_mut().unwrap().local_project = Some(crate::storage::LocalProjectTarget {
        source_home_uid: "uid-home-source".into(),
        source_temporary_uid: Some("uid-temporary-source".into()),
        discard_temporary: false,
        claim_name: "shared".into(),
        claim_uid: "shared-uid".into(),
        pv_name: "local".into(),
        pv_uid: "pv-uid".into(),
        path: "/projects/a".into(),
    });
    for v in [&mut op.home, &mut op.temporary] {
        let dest = v.destination.as_mut().unwrap();
        dest.claim_name = "shared".into();
        dest.claim_uid = "shared-uid".into();
    }
    op
}

fn shared_project_operation() -> StorageShrinkOperation {
    let mut op = project_operation();
    let local = op
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap();
    local.discard_temporary = true;
    local.source_temporary_uid = Some(local.source_home_uid.clone());
    op.temporary.source = op.home.source.clone();
    op
}

fn online_project_operation() -> StorageShrinkOperation {
    use super::super::move_manifests::DeltaVolume;
    let mut op = project_operation();
    op.resume = true;
    for role in DeltaVolume::ALL {
        assert!(KubernetesCoordinator::seed_view(&op).is_err());
        let mut clone = role.binding(&op).source.clone().unwrap();
        clone.claim_name = format!("{}-clone", role.name());
        clone.claim_uid = format!("uid-{}", clone.claim_name);
        op.move_seeds.insert(role.name().into(), clone);
    }
    op
}

#[test]
fn seed_checkpoint_keeps_retry_pins_but_never_commits_clone_proofs() {
    let mut op = operation(true);
    let identity = |name: &str| StorageVolumeIdentity {
        pv_name: name.into(),
        pv_uid: format!("{name}-uid"),
        csi_driver: "topolvm.io".into(),
        csi_volume_handle: format!("{name}-lv"),
        storage_class_name: "local".into(),
        longhorn_volume_uid: None,
        longhorn_namespace: None,
    };
    for (role, volume) in [("home", &mut op.home), ("temporary", &mut op.temporary)] {
        let mut clone = volume.source.clone().unwrap();
        clone.claim_name = format!("{role}-seed");
        clone.claim_uid = format!("{role}-seed-uid");
        op.move_seeds.insert(role.into(), clone);
        volume.source_volume = Some(identity(role));
    }
    let mut expected = op.clone();
    let mut seed = KubernetesCoordinator::seed_view(&op).unwrap();
    seed.helper_pod_uids
        .insert("import".into(), "pinned".into());
    seed.home.destination_volume = Some(identity("new-home"));
    seed.home.verified = true;
    seed.home.digest = Some("a".repeat(64));
    // The first claim bound but the second observation failed.
    seed::checkpoint_seed(&mut op, seed.clone(), false);
    assert_eq!(op.helper_pod_uids, seed.helper_pod_uids);
    assert_eq!(op.home, expected.home);
    assert_eq!(op.temporary, expected.temporary);

    seed.temporary.destination_volume = Some(identity("new-tmp"));
    seed.helper_pod_uids
        .insert("export".into(), "second".into());
    expected.home.destination_volume = Some(identity("new-home"));
    expected.temporary.destination_volume = Some(identity("new-tmp"));
    let pins = seed.helper_pod_uids.clone();
    seed::checkpoint_seed(&mut op, seed, true);
    assert_eq!(op.helper_pod_uids, pins);
    assert_eq!(op.home, expected.home);
    assert_eq!(op.temporary, expected.temporary);
    assert!(!op.move_seed_complete);
}

#[test]
fn home_only_project_seed_needs_no_temporary_clone() {
    let mut op = online_project_operation();
    op.move_seeds.remove("temporary");
    assert!(!op.has_project_seed_clones());
    assert!(KubernetesCoordinator::seed_view(&op).is_err());
    op.request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap()
        .discard_temporary = true;
    assert!(op.has_project_seed_clones());
    let seed = KubernetesCoordinator::seed_view(&op).unwrap();
    assert_eq!(seed.home.source.as_ref(), op.move_seeds.get("home"));
    assert!(seed.temporary.source.is_none());
    assert!(op.temporary.source.is_some());
    op.move_seeds.remove("home");
    assert!(!op.has_project_seed_clones());
    assert!(KubernetesCoordinator::seed_view(&op).is_err());
}

#[test]
fn online_project_seed_uses_clones_and_only_pinned_shifted_importers() {
    use super::super::{
        local_project::project_consumer_allowed,
        move_manifests::{DeltaVolume, delta_move_pod},
    };
    use crate::storage::StorageShrinkPhase;
    let mut op = online_project_operation();
    let seed = KubernetesCoordinator::seed_view(&op).unwrap();
    for role in DeltaVolume::ALL {
        let clone = &seed.move_seeds[role.name()];
        for side in Side::ALL {
            let mut plan = MovePod {
                side,
                node: "chenhouse",
                peer_ip: Some("10.0.0.1".parse().unwrap()),
                image: "pin",
                seed: true,
            };
            let mut pod = delta_move_pod(&seed, ObjectMeta::default(), &plan, role, true).unwrap();
            let enabled = |pod: &Pod, name: &str| {
                pod.spec.as_ref().unwrap().containers[0]
                    .env
                    .iter()
                    .flatten()
                    .any(|v| v.name == name && v.value.as_deref() == Some("1"))
            };
            assert!(enabled(&pod, "MWC_MOVE_SEED"));
            assert!(!enabled(&pod, "MWC_DELTA_QUICK"));
            plan.seed = false;
            let mut copying = op.clone();
            copying.phase = StorageShrinkPhase::Copying;
            let full = delta_move_pod(&copying, ObjectMeta::default(), &plan, role, true).unwrap();
            assert!(!enabled(&full, "MWC_MOVE_SEED"));
            assert!(!enabled(&full, "MWC_DELTA_QUICK"));
            copying.move_seed_complete = true;
            let final_pod =
                delta_move_pod(&copying, ObjectMeta::default(), &plan, role, true).unwrap();
            assert!(!enabled(&final_pod, "MWC_MOVE_SEED"));
            assert!(enabled(&final_pod, "MWC_DELTA_QUICK"));
            let plain =
                delta_move_pod(&copying, ObjectMeta::default(), &plan, role, false).unwrap();
            let snapshot = |pod: &Pod| {
                pod.spec
                    .as_ref()
                    .unwrap()
                    .volumes
                    .iter()
                    .flatten()
                    .any(|v| v.name == "seed")
            };
            assert!(!snapshot(&pod) && !snapshot(&full) && !snapshot(&plain));
            assert_eq!(snapshot(&final_pod), side == Side::Export);
            assert_eq!(
                validate_helper_spec(&plain, &final_pod).is_ok(),
                side == Side::Import
            );
            let final_spec = final_pod.spec.as_ref().unwrap();
            let final_helper = &final_spec.containers[0];
            let source = role.binding(&op).source.as_ref().unwrap();
            assert_eq!(final_helper.args.as_ref().unwrap()[3], source.claim_uid);
            if side == Side::Export {
                let volumes = final_spec.volumes.as_ref().unwrap();
                let pvc = volumes
                    .iter()
                    .find(|v| v.name == "seed")
                    .unwrap()
                    .persistent_volume_claim
                    .as_ref()
                    .unwrap();
                assert_eq!(pvc.claim_name, clone.claim_name);
                assert_eq!(pvc.read_only, Some(true));
                let mount = final_helper
                    .volume_mounts
                    .iter()
                    .flatten()
                    .find(|m| m.name == "seed")
                    .unwrap();
                assert_eq!(mount.mount_path, "/seed-volume");
                assert_eq!(mount.read_only, Some(true));
                assert!(mount.sub_path.is_none());
            }
            let spec = pod.spec.as_ref().unwrap();
            let resources = spec.containers[0].resources.as_ref().unwrap();
            assert!(resources.requests.is_some());
            assert!(resources.limits.is_none());
            let args = spec.containers[0].args.as_ref().unwrap();
            assert_eq!(args[3], clone.claim_uid);
            assert_eq!(args[4], "shared-uid");
            assert!(validate_helper_spec(&pod, &full).is_err());
            if side == Side::Export {
                let claim = spec
                    .volumes
                    .iter()
                    .flatten()
                    .find_map(|v| v.persistent_volume_claim.as_ref())
                    .unwrap();
                assert_eq!(claim.claim_name, clone.claim_name);
                assert_eq!(claim.read_only, Some(true));
                assert_eq!(spec.host_users, Some(true));
                continue;
            }
            let name = role.resource_name(&op, side);
            pod.metadata.uid = Some("pinned".into());
            assert!(!project_consumer_allowed(&op, &pod));
            op.helper_pod_uids.insert(name, "pinned".into());
            assert!(project_consumer_allowed(&op, &pod));
            let mut stopping = op.clone();
            stopping.move_seed_complete = true;
            assert!(!project_consumer_allowed(&stopping, &pod));
            stopping.phase = StorageShrinkPhase::Stopping;
            assert!(!project_consumer_allowed(&stopping, &pod));
            pod.metadata.uid = Some("replacement".into());
            assert!(!project_consumer_allowed(&op, &pod));
            pod.metadata.uid = Some("pinned".into());
            pod.spec.as_mut().unwrap().host_users = Some(true);
            assert!(!project_consumer_allowed(&op, &pod));
        }
    }
}

#[test]
fn project_delta_mounts_only_the_role_subdirectory_on_import() {
    use super::super::move_manifests::{DeltaVolume, delta_move_pod, quick_delta};
    let project = project_operation();
    let (_, mut stopped) = super::super::tests::stopped_home_project();
    stopped.phase = crate::storage::StorageShrinkPhase::Copying;
    stopped.project_idmap_max = project.project_idmap_max;
    assert!(!quick_delta(&stopped));
    assert_eq!(stopped.copy_roles(), &["home"]);
    for (op, role, source) in [
        (&project, DeltaVolume::Home, "home-source"),
        (&project, DeltaVolume::Temporary, "temporary-source"),
        (&stopped, DeltaVolume::Home, "root-home"),
    ] {
        for side in [Side::Import, Side::Export] {
            let plan = MovePod {
                side,
                node: "chenhouse",
                peer_ip: Some("10.0.0.1".parse().unwrap()),
                image: "pin",
                seed: false,
            };
            let pod = delta_move_pod(op, ObjectMeta::default(), &plan, role, false).unwrap();
            let spec = pod.spec.as_ref().unwrap();
            assert_eq!(spec.host_users, Some(side == Side::Export));
            assert_eq!(
                spec.containers[0].command.as_ref().unwrap().last().unwrap(),
                "262143"
            );
            if side == Side::Import {
                validate_helper_spec(&pod, &pod).unwrap();
                for host_users in [None, Some(true)] {
                    let mut changed = pod.clone();
                    changed.spec.as_mut().unwrap().host_users = host_users;
                    assert!(validate_helper_spec(&changed, &pod).is_err());
                }
            }
            let mounts = spec.containers[0].volume_mounts.as_ref().unwrap();
            let mount = mounts.iter().find(|m| m.name == role.name()).unwrap();
            assert_eq!(mount.mount_path, format!("/{}-volume", role.name()));
            let claims: Vec<_> = spec
                .volumes
                .iter()
                .flatten()
                .filter_map(|v| v.persistent_volume_claim.as_ref())
                .collect();
            assert_eq!(claims.len(), 1);
            if side == Side::Import {
                assert_eq!(claims[0].claim_name, "shared");
                assert_eq!(mount.sub_path.as_deref(), Some(role.name()));
            } else {
                assert_eq!(claims[0].claim_name, source);
                assert_eq!(claims[0].read_only, Some(true));
                assert_eq!(mount.read_only, Some(true));
                assert!(mount.sub_path.is_none());
            }
        }
    }
}

#[test]
fn shared_project_delta_exports_only_the_home_subdirectory() {
    use super::super::move_manifests::{DeltaVolume, delta_move_pod};
    let mut op = shared_project_operation();
    assert_eq!(
        op.temporary.source.as_ref(),
        op.home.source.as_ref(),
        "the fixture must model one PVC shared by both workspace bindings"
    );
    let mut home_seed = op.home.source.clone().unwrap();
    home_seed.claim_name = format!("{}-clone", home_seed.claim_name);
    home_seed.claim_uid = format!("uid-{}", home_seed.claim_name);
    op.move_seeds.insert("home".into(), home_seed.clone());
    let seed = KubernetesCoordinator::seed_view(&op).unwrap();
    assert!(seed.temporary.source.is_none());

    op.resume = true;
    op.move_seed_complete = true;
    op.phase = crate::storage::StorageShrinkPhase::Copying;
    for (operation, source_claim) in [(&seed, home_seed.claim_name.as_str()), (&op, "home-source")]
    {
        let pod = delta_move_pod(
            operation,
            ObjectMeta::default(),
            &MovePod {
                side: Side::Export,
                node: "chenhouse",
                peer_ip: Some("10.0.0.1".parse().unwrap()),
                image: "pin",
                seed: false,
            },
            DeltaVolume::Home,
            true,
        )
        .unwrap();
        validate_helper_spec(&pod, &pod).unwrap();
        let spec = pod.spec.as_ref().unwrap();
        assert_eq!(spec.host_users, Some(true));
        let claims: Vec<_> = spec
            .volumes
            .iter()
            .flatten()
            .filter_map(|volume| volume.persistent_volume_claim.as_ref())
            .collect();
        assert_eq!(claims.len(), if operation.resume { 2 } else { 1 });
        assert_eq!(claims[0].claim_name, source_claim);
        assert_eq!(claims[0].read_only, Some(true));
        let mount = spec.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|mount| mount.name == "home")
            .unwrap();
        assert_eq!(mount.mount_path, "/home-volume");
        assert_eq!(mount.read_only, Some(true));
        assert_eq!(mount.sub_path.as_deref(), Some("home"));
        if operation.resume {
            assert_eq!(claims[1].claim_name, home_seed.claim_name);
            let snapshot = spec.containers[0]
                .volume_mounts
                .iter()
                .flatten()
                .find(|mount| mount.name == "seed")
                .unwrap();
            assert_eq!(snapshot.sub_path.as_deref(), Some("home"));
        }
    }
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
            seed: false,
        };
        let pod = move_pod(&operation, ObjectMeta::default(), &plan).unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.host_users, None);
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

fn evidence(
    operation: &StorageShrinkOperation,
    side: Side,
    scratch_hash: &str,
) -> MoveEvidence<'static> {
    MoveEvidence {
        operation_id: operation.id,
        role: side.name().to_owned(),
        message: "",
        proof_kind: ProofKind::Full,
        volumes: selected_volumes(operation)
            .map(|(role, volume)| {
                (
                    role.to_owned(),
                    VolumeEvidence {
                        claim_uid: side_binding(side, volume).unwrap().claim_uid.clone(),
                        sha256: Some(if role == "home" {
                            "a".repeat(64)
                        } else {
                            scratch_hash.to_owned()
                        }),
                        seed_metadata_sha256: None,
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
fn seed_evidence_cannot_record_final_verification() {
    let mut operation = operation(false);
    let seed_message = |side: Side, digest: &str| {
        let binding = side_binding(side, &operation.home).unwrap();
        json!({
            "operation_id": operation.id,
            "role": side.name(),
            "proof_kind": "seed_metadata",
            "volumes": {"home": {
                "claim_uid": binding.claim_uid,
                "seed_metadata_sha256": digest.repeat(64),
                "entries": 1,
                "proof_categories": {
                    "paths": "a".repeat(64),
                    "metadata": digest.repeat(64),
                    "mtime": digest.repeat(64),
                    "sizes": "a".repeat(64),
                },
            }},
        })
        .to_string()
    };
    let import_message = seed_message(Side::Import, "a");
    let export_message = seed_message(Side::Export, "a");
    let different_mtime = seed_message(Side::Import, "b");
    let import = MoveEvidence::parse(&import_message).unwrap();
    let export = MoveEvidence::parse(&export_message).unwrap();
    let seed = CopyPass::Seed {
        source_node: "westlake",
    };
    seed.finish(&mut operation, &import, &export).unwrap();
    assert!(!operation.home.verified && operation.home.digest.is_none());
    assert!(
        CopyPass::Final
            .finish(&mut operation, &import, &export)
            .is_err()
    );
    assert!(!operation.home.verified && operation.home.digest.is_none());
    let import = MoveEvidence::parse(&different_mtime).unwrap();
    assert_eq!(
        seed.finish(&mut operation, &import, &export).unwrap_err(),
        "home storage move seed checksums differ (file metadata: modification times)"
    );
}

#[test]
fn mismatched_tmp_proof_does_not_mark_either_volume_verified() {
    let mut operation = operation(true);
    let import = evidence(&operation, Side::Import, &"b".repeat(64));
    let export = evidence(&operation, Side::Export, &"c".repeat(64));
    assert_eq!(
        CopyPass::Final
            .finish(&mut operation, &import, &export)
            .unwrap_err(),
        "temporary storage move metadata or content checksums differ with matching entry counts"
    );
    assert!(!operation.home.verified && !operation.temporary.verified);

    let mut export = evidence(&operation, Side::Export, &"b".repeat(64));
    export.volumes.get_mut("temporary").unwrap().entries = 2;
    assert_eq!(
        CopyPass::Final
            .finish(&mut operation, &import, &export)
            .unwrap_err(),
        "temporary storage move entry counts differ (source 2, replacement 1)"
    );
    assert!(!operation.home.verified && !operation.temporary.verified);
    assert!(operation.home.digest.is_none() && operation.temporary.digest.is_none());

    export.volumes.get_mut("temporary").unwrap().entries = 1;
    CopyPass::Final
        .finish(&mut operation, &import, &export)
        .unwrap();
    assert!(operation.home.verified && operation.temporary.verified);
}

#[test]
fn failed_move_reports_the_mismatch_category_without_verifying_either_volume() {
    let mut operation = operation(true);
    let receipt = |side: Side, scratch_hash: &str, categories: &serde_json::Value| {
        let mut volumes = serde_json::Map::new();
        for (role, volume) in selected_volumes(&operation) {
            let mut proof = json!({
                "claim_uid": side_binding(side, volume).unwrap().claim_uid,
                "sha256": if role == "home" { "a".repeat(64) } else { scratch_hash.to_owned() },
                "entries": 2,
            });
            if role == "temporary" {
                proof["proof_categories"] = categories.clone();
            }
            volumes.insert(role.to_owned(), proof);
        }
        json!({"operation_id": operation.id, "role": side.name(), "volumes": volumes}).to_string()
    };
    let source = json!({"paths": "a".repeat(64), "metadata": "b".repeat(64),
        "content": "c".repeat(64), "mtime": "e".repeat(64)});
    let export_message = receipt(Side::Export, &"e".repeat(64), &source);
    let changed = |key: &str| {
        let mut categories = source.clone();
        categories[key] = json!("d".repeat(64));
        categories
    };
    let mut malformed = changed("metadata");
    malformed["content"] = json!(1);
    let mut changed_mtime = changed("metadata");
    changed_mtime["mtime"] = json!("d".repeat(64));
    let unspecified =
        "temporary storage move metadata or content checksums differ with matching entry counts";
    let cases = [
        (
            changed("paths"),
            "temporary storage move checksums differ (file paths or types)",
        ),
        (
            changed("metadata"),
            "temporary storage move checksums differ (file metadata)",
        ),
        (
            changed_mtime,
            "temporary storage move checksums differ (file metadata: modification times)",
        ),
        (
            changed("content"),
            "temporary storage move checksums differ (file content)",
        ),
        (malformed, unspecified),
        (source, unspecified),
    ]
    .map(|(categories, expected)| {
        (
            receipt(Side::Import, &"f".repeat(64), &categories),
            expected,
        )
    });
    let export = MoveEvidence::parse(&export_message).unwrap();
    for (message, expected) in cases {
        let import = MoveEvidence::parse(&message).unwrap();
        assert_eq!(
            CopyPass::Final
                .finish(&mut operation, &import, &export)
                .unwrap_err(),
            expected
        );
        assert!(!operation.home.verified && !operation.temporary.verified);
        assert!(operation.home.digest.is_none() && operation.temporary.digest.is_none());
    }
}

#[test]
fn proof_categories_are_optional_and_cannot_change_the_canonical_comparison() {
    let mut operation = operation(false);
    let message = |side: Side, extra: &str| {
        let binding = side_binding(side, &operation.home).unwrap();
        json!({"operation_id": operation.id, "role": side.name(), "volumes": {"home": {
            "claim_uid": binding.claim_uid, "entries": 1, "sha256": "f".repeat(64), "extra": 0,
        }}})
        .to_string()
        .replace("\"extra\":0", extra)
    };
    let source =
        json!({"paths": "a".repeat(64), "metadata": "b".repeat(64), "content": "c".repeat(64)});
    let destination = json!({"paths": "a".repeat(64), "metadata": "d".repeat(64), "content": 1});
    assert_eq!(
        proof_category_differs(&source, &destination, "paths"),
        Some(false)
    );
    assert_eq!(
        proof_category_differs(&source, &destination, "metadata"),
        Some(true)
    );
    assert_eq!(
        proof_category_differs(&source, &destination, "content"),
        None
    );
    let export_message = message(Side::Export, &format!("\"proof_categories\":{source}"));
    let import_message = message(
        Side::Import,
        &format!("\"proof_categories\":null,\"proof_categories\":{destination}"),
    );
    let import = MoveEvidence::parse(&import_message).unwrap();
    let export = MoveEvidence::parse(&export_message).unwrap();
    CopyPass::Final
        .finish(&mut operation, &import, &export)
        .unwrap();
    assert!(operation.home.verified);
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
            seed: false,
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
    CopyPass::Final
        .finish(&mut operation, &import, &export)
        .unwrap();
    let pod = move_pod(
        &operation,
        ObjectMeta::default(),
        &MovePod {
            side: Side::Import,
            node: "chenhouse",
            image: "pin",
            peer_ip: None,
            seed: false,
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
