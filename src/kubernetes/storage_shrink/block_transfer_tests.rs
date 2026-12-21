use super::*;
use crate::storage::{StorageMoveRequest, StorageShrinkRequest};
use k8s_openapi::ByteString;
use serde_json::Value;

fn put(secret: &mut Secret, key: &str, value: &Value) {
    secret.data.get_or_insert_default().insert(
        key.to_owned(),
        ByteString(serde_json::to_vec(value).unwrap()),
    );
}

fn fixture() -> (StorageShrinkOperation, Secret, Value) {
    let mut op = StorageShrinkOperation::new(
        Uuid::now_v7(),
        StorageShrinkRequest {
            expected_generation: 42,
            reclaim_source: false,
            upgrade_scratch_runtime: false,
            home_gib: None,
            temporary_storage_gib: None,
            move_to: Some(StorageMoveRequest {
                local_project: None,
                node_pool: "dev".into(),
                node_name: "east".into(),
            }),
        },
        Uuid::now_v7(),
        1,
    );
    op.resume = true;
    let mut proof = json!({"operation_id":op.id, "stage":"seed"});
    for (role, volume) in [("home", &mut op.home), ("temporary", &mut op.temporary)] {
        volume.target_gib = Some(30);
        proof[role] = json!({"source_sha256":"a".repeat(64), "readback_sha256":"a".repeat(64), "closed":true});
        for (side, binding, pv) in [
            ("source", &mut volume.source, &mut volume.source_volume),
            (
                "target",
                &mut volume.destination,
                &mut volume.destination_volume,
            ),
        ] {
            let name = format!("{side}-{role}");
            *binding = Some(WorkspaceHomeVolumeBinding {
                namespace: "test".into(),
                claim_name: name.clone(),
                claim_uid: format!("uid-{name}"),
                capacity_gib: 30,
            });
            *pv = Some(StorageVolumeIdentity {
                pv_name: name.clone(),
                pv_uid: format!("pv-{name}"),
                csi_volume_handle: format!("lv-{name}"),
                csi_driver: "topolvm.io".into(),
                storage_class_name: "local".into(),
                longhorn_namespace: None,
                longhorn_volume_uid: None,
            });
            proof[role][side] = json!({
                "pvc_uid": format!("uid-{name}"), "pv_uid":format!("pv-{name}"),
                "csi_handle":format!("lv-{name}")
            });
        }
    }
    let mut secret = Secret {
        metadata: ObjectMeta {
            name: Some(format!("mwc-block-{}", Uuid::now_v7())),
            uid: Some("admin-secret-uid".into()),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    put(
        &mut secret,
        "authorization",
        &json!({
            "workspace_id":op.workspace_id, "actor_user_id":op.actor_user_id,
            "expected_generation":42, "target_node":"east",
            "source_home_uid":"uid-source-home", "source_temporary_uid":"uid-source-temporary",
            "expires_at":500
        }),
    );
    (op, secret, proof)
}

#[test]
fn authorization_is_bound_to_the_original_online_move_and_secret() {
    let (mut op, mut secret, _) = fixture();
    op.block_transfer = Some(authorize(&secret, &op, 499).unwrap());
    assert!(authorize(&secret, &op, 500).is_err());
    let auth: Value =
        serde_json::from_slice(&secret.data.as_ref().unwrap()["authorization"].0).unwrap();
    let mut missing_actor = auth.clone();
    missing_actor
        .as_object_mut()
        .unwrap()
        .remove("actor_user_id");
    put(&mut secret, "authorization", &missing_actor);
    assert!(authorize(&secret, &op, 10).is_err());
    for (key, value) in [
        ("workspace_id", json!(Uuid::now_v7())),
        ("actor_user_id", json!(Uuid::now_v7())),
        ("expected_generation", json!(43)),
        ("source_home_uid", json!("other")),
        ("source_temporary_uid", json!("other")),
        ("target_node", json!("west")),
        ("expires_at", json!(501)),
    ] {
        let mut changed = auth.clone();
        changed[key] = value;
        put(&mut secret, "authorization", &changed);
        assert!(authorize(&secret, &op, 10).is_err(), "{key}");
    }
    put(&mut secret, "authorization", &auth);
    assert!(authorize(&secret, &op, 10).is_ok());
    let mut other_initiator = op.clone();
    other_initiator.block_transfer = None;
    other_initiator.actor_user_id = Uuid::now_v7();
    assert!(authorize(&secret, &other_initiator, 10).is_err());
    let changes: [fn(&mut StorageShrinkOperation); 4] = [
        |op| op.resume = false,
        |op| op.request.reclaim_source = true,
        |op| op.home.target_gib = Some(31),
        |op| op.temporary.target_gib = Some(29),
    ];
    for change in changes {
        let mut changed = op.clone();
        change(&mut changed);
        assert!(authorize(&secret, &changed, 10).is_err());
    }
    secret.metadata.uid = Some("replaced".into());
    assert!(authorize(&secret, &op, 10).is_err());
}

#[test]
fn receipt_requires_both_closed_verified_pairs_and_correct_operation() {
    let (op, _, proof) = fixture();
    let valid = |value| {
        serde_json::from_value::<Receipt>(value).is_ok_and(|receipt| receipt.validate(&op).is_ok())
    };
    assert!(valid(proof.clone()));
    for pointer in [
        "/operation_id",
        "/home/source/pvc_uid",
        "/temporary/source/pv_uid",
        "/home/target/csi_handle",
        "/temporary/target/pvc_uid",
        "/home/readback_sha256",
        "/temporary/source_sha256",
    ] {
        let mut changed = proof.clone();
        *changed.pointer_mut(pointer).unwrap() = json!(Uuid::now_v7());
        assert!(!valid(changed), "{pointer}");
    }
    let mut open = proof.clone();
    open["temporary"]["closed"] = json!(false);
    assert!(!valid(open));
    let mut malformed = proof.clone();
    malformed["home"]["source_sha256"] = json!("x".repeat(64));
    malformed["home"]["readback_sha256"] = json!("x".repeat(64));
    assert!(!valid(malformed));
    let mut partial = proof;
    partial.as_object_mut().unwrap().remove("temporary");
    assert!(!valid(partial));
}

#[test]
fn only_pinned_retries_can_adopt_a_seed_published_during_provisioning() {
    let (mut op, mut secret, proof) = fixture();
    let pinned = authorize(&secret, &op, 10).unwrap();
    put(&mut secret, "seed", &proof);
    assert!(authorize(&secret, &op, 11).is_err());
    op.block_transfer = Some(pinned.clone());
    let mut resumed = op.clone();
    resumed.home.destination = None;
    resumed.temporary.destination = None;
    assert_eq!(authorize(&secret, &resumed, 11).unwrap(), pinned);
    let seed = current_receipt(&secret, &op).unwrap().unwrap();
    seed.validate(&op).unwrap();
    op.home.destination.as_mut().unwrap().claim_uid = "other".into();
    assert!(seed.validate(&op).is_err());
}

#[test]
fn final_is_not_a_seed_and_cannot_disappear_after_copying() {
    let (mut op, mut secret, proof) = fixture();
    assert!(current_receipt(&secret, &op).unwrap().is_none());
    put(&mut secret, "seed", &proof);
    assert!(current_receipt(&secret, &op).unwrap().is_some());
    op.move_seed_complete = true;
    put(&mut secret, "final", &proof);
    assert!(current_receipt(&secret, &op).is_err());
    op.phase = StorageShrinkPhase::Stopping;
    assert!(current_receipt(&secret, &op).is_err());
    secret.data.as_mut().unwrap().remove("final");
    op.phase = StorageShrinkPhase::Copying;
    let challenge = Uuid::now_v7();
    op.block_transfer_challenge = Some(challenge);
    assert!(current_receipt(&secret, &op).unwrap().is_none());
    let mut final_proof = proof;
    put(&mut secret, "final", &final_proof);
    assert!(current_receipt(&secret, &op).is_err());
    final_proof["stage"] = json!("final");
    put(&mut secret, "final", &final_proof);
    assert!(current_receipt(&secret, &op).is_err());
    final_proof["challenge"] = json!(Uuid::now_v7());
    put(&mut secret, "final", &final_proof);
    assert!(current_receipt(&secret, &op).is_err());
    // No writes since the snapshot: identical data digests are legitimate.
    final_proof["challenge"] = json!(challenge);
    put(&mut secret, "final", &final_proof);
    current_receipt(&secret, &op)
        .unwrap()
        .unwrap()
        .validate(&op)
        .unwrap();
    op.phase = StorageShrinkPhase::Switching;
    assert!(current_receipt(&secret, &op).unwrap().is_some());
    secret.data.as_mut().unwrap().remove("final");
    assert!(current_receipt(&secret, &op).is_err());
}
