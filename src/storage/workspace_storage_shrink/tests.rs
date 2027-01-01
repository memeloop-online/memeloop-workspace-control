use crate::{
    quota::Resources,
    storage::{
        CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, PutNodePool,
        WorkspaceImageUpdate,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::{AccessMode, ResolvedPlacement, WorkspaceAction, WorkspaceObservation},
};

use super::*;

#[path = "job_regressions.rs"]
mod job_regressions;

const WORKSPACE_IMAGE: &str = "registry.example/workspace@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHRINK_ACCESS: StorageMaintenanceAccess = StorageMaintenanceAccess {
    shrink: true,
    move_node: false,
};
const MOVE_ACCESS: StorageMaintenanceAccess = StorageMaintenanceAccess {
    shrink: false,
    move_node: true,
};
const REPLACEMENT_IMAGE: &str = "registry.example/workspace@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn stopped_workspace() -> (Database, Workspace, Uuid) {
    let database = Database::connect("sqlite::memory:", "storage-shrink-test".parse().unwrap())
        .await
        .unwrap();
    stopped_workspace_in(database).await
}

async fn stopped_workspace_in(database: Database) -> (Database, Workspace, Uuid) {
    stopped_workspace_with_manual_nodes(database, &[]).await
}

async fn stopped_workspace_with_manual_nodes(
    database: Database,
    manual_nodes: &[String],
) -> (Database, Workspace, Uuid) {
    stopped_with_storage(database, manual_nodes, None).await
}

#[tokio::test]
async fn native_shared_layout_survives_reload_and_rejects_root_home_adoption() {
    let database = Database::connect("sqlite::memory:", "shared-test".parse().unwrap())
        .await
        .unwrap();
    let (db, ws, admin) = stopped_with_storage(database, &[], Some(0)).await;
    let current = db.get_workspace(ws.id).await.unwrap();
    assert_eq!(current.template.storage_policy.temporary_storage_gib, 0);
    assert!(matches!(
        db.bind_workspace_home_volume(
            ws.id,
            &binding("root-home", 60),
            current.generation,
            admin,
            9,
            false
        )
        .await,
        Err(StorageError::WorkspaceHomePvcUpdateConflict)
    ));
    assert!(
        db.get_workspace(ws.id)
            .await
            .unwrap()
            .home_volume_binding
            .is_none()
    );
}

async fn stopped_with_storage(
    database: Database,
    manual_nodes: &[String],
    temporary_storage_gib: Option<u64>,
) -> (Database, Workspace, Uuid) {
    database.migrate().await.unwrap();
    database
        .upsert_image_policy(WORKSPACE_IMAGE, true, 1)
        .await
        .unwrap();
    database
        .upsert_image_policy(REPLACEMENT_IMAGE, true, 2)
        .await
        .unwrap();
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            "image-update-admin-000000000000000000000",
            true,
            crate::auth::ApiKeyScope::initial_key_defaults(true),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Storage shrink".to_owned(),
                owner_user_id: admin.user_id,
            },
            2,
        )
        .await
        .unwrap();
    let yaml = WorkspaceTemplateDocument::new(
        "Storage shrink",
        WorkspaceTemplateSpec::standard(
            WORKSPACE_IMAGE,
            AccessMode::Internal,
            Resources {
                cpu_millis: 1_000,
                memory_mib: 2_048,
                gpu_count: 0,
                disk_gib: 60,
            },
        ),
    )
    .to_yaml()
    .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml,
            },
            true,
            3,
        )
        .await
        .unwrap();
    let workspace = database
        .create_workspace_with_admitted_template(crate::storage::AdmittedWorkspaceCreation {
            command: CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "Stopped storage shrink".to_owned(),
                template_id: template.id,
                resources: None,
                temporary_storage_gib,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            placement: WorkspacePlacementChoice {
                manual_only_nodes: manual_nodes,
                ..Default::default()
            },
            inline_injections: None,
            admitted_template_yaml: &template.yaml,
            cpu_overcommit_ratio: 10,
            allow_cluster_access: true,
            actor_user_id: admin.user_id,
            now: 4,
        })
        .await
        .unwrap();
    let stopping = database
        .request_workspace_action(workspace.id, WorkspaceAction::Stop, admin.user_id, 5)
        .await
        .unwrap();
    let stopped = database
        .record_workspace_observation(
            stopping.id,
            stopping.generation,
            WorkspaceObservation::Stopped,
            admin.user_id,
            6,
        )
        .await
        .unwrap()
        .unwrap();
    (database, stopped, admin.user_id)
}

fn request(workspace: &Workspace) -> StorageShrinkRequest {
    StorageShrinkRequest {
        home_gib: Some(20),
        temporary_storage_gib: Some(8),
        expected_generation: workspace.generation,
        reclaim_source: false,
        move_to: None,
        upgrade_scratch_runtime: false,
    }
}

#[tokio::test]
async fn growth_reserves_home_and_commits_the_applied_size_without_a_new_revision() {
    use crate::{
        kubernetes::storage_growth::{GrowthClaim, GrowthVolume},
        quota::QuotaResources,
        storage::{StorageError, workspace_storage_growth::StorageGrowth},
    };
    let (database, stopped, admin) = stopped_workspace().await;
    let starting = database
        .request_workspace_action(stopped.id, WorkspaceAction::Start, admin, 7)
        .await
        .unwrap();
    let ready = database
        .record_workspace_observation(
            starting.id,
            starting.generation,
            WorkspaceObservation::Ready,
            admin,
            8,
        )
        .await
        .unwrap()
        .unwrap();
    let growth = || StorageGrowth {
        claim: GrowthClaim {
            name: "data".to_owned(),
            uid: "claim-uid".to_owned(),
            adopt_applied: false,
        },
        volume: GrowthVolume::Home,
        previous_gib: 60,
        requested_gib: 80,
        rejection: None,
    };
    let quota = |disk_gib| QuotaResources {
        disk_gib,
        cpu_millis: 1_000,
        memory_mib: 2_048,
        ..QuotaResources::default()
    };
    database
        .set_organization_quota(ready.organization_id, quota(79), 9)
        .await
        .unwrap();
    assert!(matches!(
        database
            .enqueue_storage_growth(ready.id, ready.generation, admin, growth(), 9)
            .await,
        Err(StorageError::Quota(_))
    ));
    database
        .set_organization_quota(ready.organization_id, quota(90), 9)
        .await
        .unwrap();
    let operation = database
        .enqueue_storage_growth(ready.id, ready.generation, admin, growth(), 9)
        .await
        .unwrap();
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    let reserved: i64 = sqlx::query_scalar("SELECT disk_gib FROM workspaces WHERE id = ?1")
        .bind(ready.id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(reserved, 80);
    assert_eq!(
        database
            .get_workspace(ready.id)
            .await
            .unwrap()
            .template
            .resources
            .disk_gib,
        60
    );
    assert!(matches!(
        database
            .enqueue_storage_growth(ready.id, ready.generation, admin, growth(), 10)
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    assert!(matches!(
        database
            .enqueue_storage_shrink(ready.id, request(&ready), admin, 10)
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    assert!(matches!(
        database
            .update_workspace_image(
                ready.id,
                WorkspaceImageUpdate {
                    image: REPLACEMENT_IMAGE,
                    expected_generation: ready.generation,
                    restart: true,
                    codex_daemon_uid: None
                },
                admin,
                10
            )
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    database
        .apply_storage_growth(ready.id, &growth(), 11)
        .await
        .unwrap();
    database
        .apply_storage_growth(ready.id, &growth(), 12)
        .await
        .unwrap();
    let finished = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(finished.template.resources.disk_gib, 80);
    assert_eq!(
        finished.template.storage_policy.temporary_storage_gib,
        ready.template.storage_policy.temporary_storage_gib
    );
    assert_eq!(finished.generation, ready.generation);
    assert_eq!(finished.state, WorkspaceState::Ready);
    assert_eq!(finished.updated_at, 11);
    // A later admission refusal releases exactly its reservation and records
    // the terminal reason durably before the runner changes the job status.
    sqlx::query("UPDATE jobs SET status = 'completed' WHERE id = ?1")
        .bind(operation.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    let mut rejected = StorageGrowth {
        previous_gib: 80,
        requested_gib: 88,
        ..growth()
    };
    let job = database
        .enqueue_storage_growth(
            ready.id,
            ready.generation,
            admin,
            StorageGrowth {
                previous_gib: 80,
                requested_gib: 88,
                ..growth()
            },
            13,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET status = 'running' WHERE id = ?1")
        .bind(job.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    database
        .reject_storage_growth(ready.id, job.id, &mut rejected, "admission refused")
        .await
        .unwrap();
    let reserved: i64 = sqlx::query_scalar("SELECT disk_gib FROM workspaces WHERE id = ?1")
        .bind(ready.id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(reserved, 80);
    assert_eq!(
        database
            .latest_storage_growth(ready.id)
            .await
            .unwrap()
            .unwrap()
            .rejection
            .as_deref(),
        Some("admission refused")
    );
}

fn binding(name: &str, capacity_gib: u64) -> WorkspaceHomeVolumeBinding {
    WorkspaceHomeVolumeBinding {
        namespace: crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned(),
        claim_name: name.to_owned(),
        claim_uid: format!("uid-{name}"),
        capacity_gib,
    }
}

fn identity(name: &str) -> StorageVolumeIdentity {
    StorageVolumeIdentity {
        pv_name: name.to_owned(),
        pv_uid: format!("pv-uid-{name}"),
        csi_driver: "driver.longhorn.io".to_owned(),
        csi_volume_handle: format!("handle-{name}"),
        storage_class_name: "longhorn".to_owned(),
        longhorn_namespace: Some("longhorn-system".to_owned()),
        longhorn_volume_uid: Some(format!("backend-{name}")),
    }
}

fn verified(operation: &mut StorageShrinkOperation) {
    for (selected, role, old_size, new_size) in [
        (&mut operation.home, "home", 60, 20),
        (&mut operation.temporary, "temporary", 10, 8),
    ] {
        selected.source = Some(binding(&format!("old-{role}"), old_size));
        selected.destination = Some(binding(&format!("new-{role}"), new_size));
        selected.source_volume = Some(identity(&format!("old-{role}")));
        selected.destination_volume = Some(identity(&format!("new-{role}")));
        selected.used_bytes = Some(2 << 30);
        selected.used_inodes = Some(500);
        selected.verified = true;
    }
}

async fn set_move_test_generation(database: &Database, workspace_id: Uuid, generation: u64) {
    let query = "UPDATE workspaces SET generation = $1 WHERE id = $2";
    match database {
        Database::Sqlite { pool, .. } => {
            sqlx::query(query)
                .bind(generation as i64)
                .bind(workspace_id.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
        Database::Postgres { pool, .. } => {
            sqlx::query(query)
                .bind(generation as i64)
                .bind(workspace_id.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

fn move_volume_bindings(workspace: &Workspace, operation: &mut StorageShrinkOperation) {
    let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", workspace.short_id));
    for (role, volume, claim_name, gib) in [
        (
            "home",
            &mut operation.home,
            names.data_pvc_ordinal_zero(),
            workspace.template.resources.disk_gib,
        ),
        (
            "temporary",
            &mut operation.temporary,
            names.scratch_pvc(),
            workspace.template.storage_policy.temporary_storage_gib,
        ),
    ] {
        let replacement = format!("shrink-{}-{role}", operation.id.simple());
        volume.target_gib = Some(gib);
        volume.source = Some(binding(&claim_name, gib));
        volume.destination = Some(binding(&replacement, gib));
        let local = |name| StorageVolumeIdentity {
            csi_driver: "topolvm.io".to_owned(),
            storage_class_name: format!("local-{role}"),
            longhorn_namespace: None,
            longhorn_volume_uid: None,
            ..identity(name)
        };
        volume.source_volume = Some(local(&claim_name));
        volume.destination_volume = Some(local(&replacement));
    }
}

async fn authorize_move_target(
    database: &Database,
    workspace: &Workspace,
) -> (StorageMoveRequest, PutNodePool, WorkspacePlacement) {
    let target = StorageMoveRequest {
        local_project: None,
        node_pool: "east".to_owned(),
        node_name: "east-one".to_owned(),
    };
    let pool = PutNodePool {
        display_name: "East".to_owned(),
        placement: ResolvedPlacement {
            required_hosts: vec![target.node_name.clone()],
            ..Default::default()
        },
        enabled: true,
    };
    database
        .put_node_pool(&target.node_pool, &pool, 7)
        .await
        .unwrap();
    let template_id = workspace.template_id.unwrap();
    let template = database.get_workspace_template(template_id).await.unwrap();
    let mut document = WorkspaceTemplateDocument::parse(&template.yaml).unwrap();
    document
        .spec
        .placement
        .allowed_node_pools
        .push(target.node_pool.clone());
    document.spec.image = REPLACEMENT_IMAGE.to_owned();
    database
        .replace_workspace_template(
            template_id,
            &template.yaml,
            &document.to_yaml().unwrap(),
            true,
            7,
        )
        .await
        .unwrap();
    (target, pool, document.spec.placement)
}

async fn project_move_fixture(
    temporary_storage_gib: Option<u64>,
    online: bool,
) -> (Database, Workspace, StorageShrinkOperation) {
    let database = Database::connect("sqlite::memory:", "project-move".parse().unwrap())
        .await
        .unwrap();
    let (database, stopped, actor) =
        stopped_with_storage(database, &["east-one".into()], temporary_storage_gib).await;
    let workspace = if online {
        let starting = database
            .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 7)
            .await
            .unwrap();
        database
            .record_workspace_observation(
                starting.id,
                starting.generation,
                WorkspaceObservation::Ready,
                actor,
                8,
            )
            .await
            .unwrap()
            .unwrap()
    } else {
        stopped
    };
    let (mut target, _, _) = authorize_move_target(&database, &workspace).await;
    let dynamic_single = workspace.template.storage_policy.temporary_storage_gib == 0;
    let home_uid = Uuid::now_v7().to_string();
    let temporary_uid = if dynamic_single {
        home_uid.clone()
    } else {
        Uuid::now_v7().to_string()
    };
    let mut resources = workspace.template.resources;
    resources.disk_gib = 80;
    let limit = crate::quota::QuotaResources::for_workspace(resources, 0);
    database
        .set_organization_quota(workspace.organization_id, limit, 7)
        .await
        .unwrap();
    database
        .set_user_quota(workspace.owner_id, limit, 7)
        .await
        .unwrap();
    let mut shared = binding("shared", 80);
    shared.claim_uid = Uuid::now_v7().to_string();
    target.local_project = Some(LocalProjectTarget {
        source_home_uid: home_uid.clone(),
        source_temporary_uid: Some(temporary_uid.clone()),
        discard_temporary: dynamic_single,
        claim_name: shared.claim_name.clone(),
        claim_uid: shared.claim_uid.clone(),
        pv_name: "local".into(),
        pv_uid: "local-uid".into(),
        path: "/projects/a".into(),
    });
    let request = StorageShrinkRequest {
        home_gib: Some(80),
        temporary_storage_gib: None,
        expected_generation: workspace.generation,
        reclaim_source: false,
        move_to: Some(target),
        upgrade_scratch_runtime: false,
    };
    let mut over = request.clone();
    over.home_gib = Some(81);
    assert!(matches!(
        database
            .enqueue_storage_shrink(workspace.id, over, actor, 9)
            .await,
        Err(StorageError::Quota(crate::quota::QuotaError::Exceeded {
            resource: "disk_gib",
            ..
        }))
    ));
    let mut op = database
        .enqueue_storage_shrink(workspace.id, request, actor, 9)
        .await
        .unwrap();
    assert_eq!(op.resume, online);
    move_volume_bindings(&workspace, &mut op);
    op.home.source.as_mut().unwrap().claim_uid = home_uid;
    if dynamic_single {
        op.temporary.source = op.home.source.clone();
        op.temporary.source_volume = op.home.source_volume.clone();
    } else {
        op.temporary.source.as_mut().unwrap().claim_uid = temporary_uid;
    }
    for v in [&mut op.home, &mut op.temporary] {
        v.target_gib = Some(80);
        v.destination = Some(shared.clone());
        v.destination_volume = None;
    }
    (database, workspace, op)
}

#[tokio::test]
async fn shared_volumes_require_a_home_only_project_move_for_copying() {
    let (_, dynamic, op) = project_move_fixture(Some(0), false).await;
    let mut explicit = dynamic.clone();
    explicit.template.storage_policy.temporary_storage_gib = op.original_home_gib;
    explicit.home_volume_binding = op.home.source.clone();
    explicit.scratch_volume_binding = op.temporary.source.clone();
    let mut separate = explicit.clone();
    separate.scratch_volume_binding = Some(binding("separate-scratch", op.original_home_gib));

    let mut node_move = op.request.clone();
    let mut target = node_move
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .take()
        .unwrap();
    let mut home = request(&separate);
    home.temporary_storage_gib = None;
    home.reclaim_source = true;
    let mut scratch = request(&separate);
    scratch.home_gib = None;
    for ordinary in [node_move, home, scratch, request(&separate)] {
        ordinary.validate(&separate).unwrap();
        for shared in [&dynamic, &explicit] {
            assert!(matches!(
                ordinary.validate(shared),
                Err(StorageError::WorkspaceStorageShrinkConflict)
            ));
        }
    }

    let mut keep_temporary = op.request.clone();
    target.discard_temporary = false;
    keep_temporary.move_to.as_mut().unwrap().local_project = Some(target.clone());
    let mut different_uids = op.request.clone();
    target.discard_temporary = true;
    target.source_temporary_uid = Some(Uuid::now_v7().to_string());
    different_uids.move_to.as_mut().unwrap().local_project = Some(target);
    for shared in [&dynamic, &explicit] {
        op.request.validate(shared).unwrap();
        assert!(keep_temporary.validate(shared).is_err());
        assert!(different_uids.validate(shared).is_err());
    }
    let upgrade = scratch_upgrade_request(&explicit);
    upgrade.validate(&explicit).unwrap();
    assert!(upgrade.validate(&dynamic).is_err());
}

#[tokio::test]
async fn missing_scratch_requires_stopped_root_home_and_explicit_discard() {
    let (_, mut workspace, op) = project_move_fixture(Some(10), false).await;
    let mut request = op.request;
    let mut target = request.local_project().unwrap().clone();
    target.source_temporary_uid = None;
    assert!(!target.valid());
    target.discard_temporary = true;
    request.move_to.as_mut().unwrap().local_project = Some(target.clone());
    request.validate(&workspace).unwrap();
    workspace.state = WorkspaceState::Ready;
    assert!(request.validate(&workspace).is_err());
    workspace.state = WorkspaceState::Stopped;
    workspace.scratch_volume_binding = op.temporary.source;
    assert!(request.validate(&workspace).is_err());
    workspace.scratch_volume_binding = None;
    workspace.template.storage_policy.temporary_storage_gib = 0;
    assert!(request.validate(&workspace).is_err());
    workspace.template.storage_policy.temporary_storage_gib = 10;
    target.source_temporary_uid = Some(target.source_home_uid.clone());
    request.move_to.as_mut().unwrap().local_project = Some(target);
    assert!(request.validate(&workspace).is_err());
}

async fn stopped_root_home_project() -> (Database, Workspace, StorageShrinkOperation) {
    let (db, stopped, actor) = stopped_workspace().await;
    let mut home = binding("root-home", 20);
    home.claim_uid = Uuid::now_v7().to_string();
    let workspace = db
        .bind_workspace_home_volume(stopped.id, &home, stopped.generation, actor, 7, false)
        .await
        .unwrap();
    let (mut target, _, _) = authorize_move_target(&db, &workspace).await;
    let mut shared = binding("shared", 30);
    shared.claim_uid = Uuid::now_v7().to_string();
    target.local_project = Some(LocalProjectTarget {
        source_home_uid: home.claim_uid,
        source_temporary_uid: None,
        discard_temporary: true,
        claim_name: shared.claim_name.clone(),
        claim_uid: shared.claim_uid.clone(),
        pv_name: "local".into(),
        pv_uid: "local-uid".into(),
        path: "/projects/a".into(),
    });
    let request = StorageShrinkRequest {
        home_gib: Some(30),
        temporary_storage_gib: None,
        move_to: Some(target),
        ..request(&workspace)
    };
    let mut op = db
        .enqueue_storage_shrink(workspace.id, request, actor, 8)
        .await
        .unwrap();
    assert!(!op.resume);
    assert_eq!(op.home.source, workspace.home_volume_binding);
    assert_eq!(op.original_temporary_storage_gib, 10);
    assert!(op.temporary.source.is_none() && op.temporary.source_volume.is_none());
    op.home.source_volume = Some(StorageVolumeIdentity {
        csi_driver: "topolvm.io".into(),
        storage_class_name: "local-home".into(),
        longhorn_namespace: None,
        longhorn_volume_uid: None,
        ..identity("root-home")
    });
    op.home.destination = Some(shared.clone());
    op.temporary.destination = Some(shared);
    op.temporary.target_gib = Some(30);
    op.project_idmap_max = Some(262143);
    (db, workspace, op)
}

#[tokio::test]
async fn absent_scratch_never_becomes_a_source_and_rollback_keeps_root_home() {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    let (db, original, mut op) = stopped_root_home_project().await;
    op.validate_project_bindings().unwrap();
    assert_eq!(op.source_bindings().count(), 1);
    assert_eq!(op.copy_roles(), &["home"]);
    let mut fake_claim = op.clone();
    fake_claim.temporary.source = op.home.source.clone();
    let mut fake_pv = op.clone();
    fake_pv.temporary.source_volume = op.home.source_volume.clone();
    for invalid in [fake_claim, fake_pv] {
        assert!(invalid.validate_project_bindings().is_err());
        assert!(
            db.save_storage_shrink(&invalid, Update::None)
                .await
                .is_err()
        );
    }
    let mut wrong = op.clone();
    wrong.temporary.target_gib = None;
    assert!(wrong.validate_project_bindings().is_err());
    wrong = op.clone();
    wrong.temporary.destination = None;
    assert!(wrong.validate_project_bindings().is_err());
    assert!(validate_move_pair(&op).is_err());
    db.save_storage_shrink(&op, Update::None).await.unwrap();
    op.phase = Phase::Copying;
    db.save_storage_shrink(&op, Update::Stopped).await.unwrap();
    complete_fixture_jobs(&db, 10).await;
    db.pause_storage_move(&op, "copy failed".into(), false, 11)
        .await
        .unwrap();
    let op = db
        .recover_storage_move(original.id, op.id, op.actor_user_id, MOVE_ACCESS, true, 12)
        .await
        .unwrap();
    assert_eq!(op.phase, Phase::RollingBack);
    let paused = db.get_workspace(original.id).await.unwrap();
    assert_eq!(paused.state, WorkspaceState::Stopped);
    assert_eq!(paused.home_volume_binding, original.home_volume_binding);
    db.save_storage_shrink(&op, Update::Rollback).await.unwrap();
    let restored = db.get_workspace(original.id).await.unwrap();
    assert_eq!(restored.state, WorkspaceState::Stopped);
    assert_eq!(restored.home_volume_binding, original.home_volume_binding);
    assert_eq!(restored.template.resources.disk_gib, 20);
    assert_eq!(restored.template.storage_policy.temporary_storage_gib, 10);
    assert!(restored.scratch_volume_binding.is_none());
}

#[tokio::test]
async fn stopped_root_home_cutover_charges_one_disk_and_retains_home_until_confirmation() {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    let (db, original, mut op) = stopped_root_home_project().await;
    let id = original.id;
    db.save_storage_shrink(&op, Update::None).await.unwrap();
    op.phase = Phase::Copying;
    db.save_storage_shrink(&op, Update::Stopped).await.unwrap();
    let before = db.get_workspace(id).await.unwrap();
    assert_eq!(before.state, WorkspaceState::Stopped);
    assert_eq!(before.home_volume_binding, original.home_volume_binding);
    assert!(before.scratch_volume_binding.is_none());
    op.home.verified = true;
    op.home.digest = Some("a".repeat(64));
    op.phase = Phase::Switching;
    db.save_storage_shrink(&op, Update::None).await.unwrap();
    op.switched = true;
    op.phase = Phase::Resuming;

    let mut limit = crate::quota::QuotaResources::for_workspace(original.template.resources, 0);
    limit.disk_gib = 29;
    db.set_organization_quota(original.organization_id, limit, 9)
        .await
        .unwrap();
    assert!(matches!(
        db.save_storage_shrink(&op, Update::Switch).await,
        Err(StorageError::Quota(_))
    ));
    assert_eq!(db.get_workspace(id).await.unwrap(), before);
    limit.disk_gib = 30;
    db.set_organization_quota(original.organization_id, limit, 10)
        .await
        .unwrap();
    db.save_storage_shrink(&op, Update::Switch).await.unwrap();
    let moved = db.get_workspace(id).await.unwrap();
    assert_eq!(moved.state, WorkspaceState::Stopped);
    assert_eq!(moved.home_volume_binding, op.home.destination);
    assert_eq!(moved.scratch_volume_binding, moved.home_volume_binding);
    assert_eq!(moved.template.resources.disk_gib, 30);
    assert_eq!(moved.template.storage_policy.temporary_storage_gib, 30);
    assert!(db.save_storage_shrink(&op, Update::Resume).await.is_err());
    op.reclaimable = true;
    op.phase = Phase::Reclaiming;
    assert!(db.save_storage_shrink(&op, Update::None).await.is_err());
    op.phase = Phase::Completed;
    db.save_storage_shrink(&op, Update::None).await.unwrap();
    let saved = db.latest_storage_shrink(id).await.unwrap().unwrap();
    assert!(saved.switched && saved.sources_retained && saved.reclaimable && !saved.resume);
    assert_eq!(saved.home.source, original.home_volume_binding);
    assert_eq!(saved.home.source_volume, op.home.source_volume);
    assert!(saved.temporary.source.is_none() && saved.temporary.source_volume.is_none());
    let mut confirmed = db
        .confirm_storage_shrink(id, op.id, op.actor_user_id, MOVE_ACCESS, 11)
        .await
        .unwrap();
    assert_eq!(confirmed.phase, Phase::Reclaiming);
    confirmed.validate_project_bindings().unwrap();
    assert_eq!(confirmed.source_bindings().count(), 1);
    confirmed.phase = Phase::Reclaimed;
    confirmed.sources_retained = false;
    confirmed.reclaimable = false;
    db.save_storage_shrink(&confirmed, Update::None)
        .await
        .unwrap();
    assert!(!db.storage_shrink_active(id).await.unwrap());
    let current = db.get_workspace(id).await.unwrap();
    assert_eq!(current.state, WorkspaceState::Stopped);
    assert_eq!(current.home_volume_binding, moved.home_volume_binding);
    assert_eq!(current.scratch_volume_binding, moved.scratch_volume_binding);
}

#[tokio::test]
async fn stopped_project_cutover_pins_local_source_without_authorizing_reclaim() {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    let (db, original, mut op) = project_move_fixture(Some(0), false).await;
    // First cutover creates explicit shared bindings. The second moves that
    // retained project again on the same node, without changing workspace ID.
    for round in 0..2 {
        if round == 1 {
            let moved = db.get_workspace(original.id).await.unwrap();
            let mut request = op.request.clone();
            request.expected_generation = moved.generation;
            let target = request
                .move_to
                .as_mut()
                .unwrap()
                .local_project
                .as_mut()
                .unwrap();
            target.source_home_uid = target.claim_uid.clone();
            target.source_temporary_uid = Some(target.claim_uid.clone());
            target.claim_uid = Uuid::now_v7().to_string();
            target.claim_name = "xfs".into();
            target.pv_name = "pv-xfs".into();
            target.pv_uid = "xfs-uid".into();
            target.path = "/data4/volume".into();
            let mut dest = binding("xfs", 80);
            dest.claim_uid = target.claim_uid.clone();
            complete_fixture_jobs(&db, 12).await;
            op = db
                .enqueue_storage_shrink(original.id, request, op.actor_user_id, 13)
                .await
                .unwrap();
            assert_eq!(op.home.source, moved.home_volume_binding);
            assert_eq!(op.temporary.source, op.home.source);
            op.home.destination = Some(dest.clone());
            op.temporary.destination = Some(dest);
            op.temporary.target_gib = Some(80);
        }
        op.home.source_volume = None;
        op.temporary.source_volume = None;
        op.local_source = Some(LocalProjectSource {
            pv_name: if round == 0 { "old" } else { "local" }.into(),
            pv_uid: if round == 0 { "old-uid" } else { "local-uid" }.into(),
            node: "east-one".into(),
            path: if round == 0 {
                "/old/volume"
            } else {
                "/projects/a"
            }
            .into(),
            fs_type: Some("ext4".into()),
            storage_class: None,
        });
        op.project_idmap_max = Some(65535);
        op.validate_project_bindings().unwrap();
        let mut alias = op.clone();
        alias.local_source.as_mut().unwrap().path =
            op.request.local_project().unwrap().path.clone();
        assert!(alias.validate_project_bindings().is_err());
        db.save_storage_shrink(&op, Update::None).await.unwrap();
        let mut drift = op.clone();
        drift.local_source.as_mut().unwrap().pv_uid = "changed".into();
        assert!(db.save_storage_shrink(&drift, Update::None).await.is_err());
        op.phase = Phase::Copying;
        db.save_storage_shrink(&op, Update::Stopped).await.unwrap();
        op.home.verified = true;
        op.home.digest = Some("a".repeat(64));
        op.phase = Phase::Switching;
        db.save_storage_shrink(&op, Update::None).await.unwrap();
        op.switched = true;
        op.phase = Phase::Resuming;
        db.save_storage_shrink(&op, Update::Switch).await.unwrap();
        op.phase = Phase::Completed;
        db.save_storage_shrink(&op, Update::None).await.unwrap();
        let saved = db
            .latest_storage_shrink(original.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.local_source, op.local_source);
        assert!(saved.sources_retained && !saved.reclaimable);
        assert!(
            db.confirm_storage_shrink(original.id, op.id, op.actor_user_id, MOVE_ACCESS, 15)
                .await
                .is_err()
        );
        let moved = db.get_workspace(original.id).await.unwrap();
        assert_eq!(moved.state, WorkspaceState::Stopped);
        assert_eq!(moved.home_volume_binding, op.home.destination);
        assert_eq!(moved.scratch_volume_binding, moved.home_volume_binding);
    }
}

#[tokio::test]
async fn dynamic_project_move_keeps_scratch_implicit_until_verified_cutover() {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    for (online, rollback) in [(false, false), (false, true), (true, false)] {
        let (db, original, mut op) = project_move_fixture(Some(0), online).await;
        let id = original.id;
        assert!(
            original.home_volume_binding.is_none() && original.scratch_volume_binding.is_none()
        );
        if online {
            assert_eq!(original.state, WorkspaceState::Ready);
            assert_eq!(op.copy_roles(), &["home"]);
            assert!(!op.has_project_seed_clones());
            op.move_seeds
                .insert("home".into(), binding("home-clone", op.original_home_gib));
            assert!(op.has_project_seed_clones());
            op.move_seed_complete = true;
        }
        op.project_idmap_max = Some(262143);
        db.save_storage_shrink(&op, Update::None).await.unwrap();
        if online {
            op = db.latest_storage_shrink(id).await.unwrap().unwrap();
            assert_eq!(op.move_seeds.len(), 1);
            assert!(op.move_seeds.contains_key("home"));
            op.move_cutover_deadline = Some(op.updated_at + 600);
        }
        op.phase = Phase::Stopping;
        db.save_storage_shrink(&op, Update::Stopping).await.unwrap();
        let stopping = db.get_workspace(id).await.unwrap();
        assert!(stopping.scratch_volume_binding.is_none());
        op.phase = Phase::Copying;
        db.save_storage_shrink(&op, Update::Stopped).await.unwrap();
        let stopped = db.get_workspace(id).await.unwrap();
        assert_eq!(stopped.state, WorkspaceState::Stopped);
        if rollback {
            op.phase = Phase::RollingBack;
            db.save_storage_shrink(&op, Update::Rollback).await.unwrap();
            let restored = db.get_workspace(id).await.unwrap();
            assert_eq!(restored.home_volume_binding, op.home.source);
            assert!(restored.scratch_volume_binding.is_none());
            assert_eq!(restored.template.storage_policy.temporary_storage_gib, 0);
            continue;
        }
        op.home.verified = true;
        op.home.digest = Some("a".repeat(64));
        op.phase = Phase::Switching;
        db.save_storage_shrink(&op, Update::None).await.unwrap();
        op.switched = true;
        op.phase = Phase::Resuming;
        db.save_storage_shrink(&op, Update::Switch).await.unwrap();
        let moved = db.get_workspace(id).await.unwrap();
        assert_eq!(moved.home_volume_binding, op.home.destination);
        assert_eq!(moved.scratch_volume_binding, moved.home_volume_binding);
        assert_eq!(moved.template.storage_policy.temporary_storage_gib, 80);
        assert_eq!(moved.state, WorkspaceState::Stopped);
        if online {
            op = db.latest_storage_shrink(id).await.unwrap().unwrap();
            db.save_storage_shrink(&op, Update::Resume).await.unwrap();
            let starting = db.get_workspace(id).await.unwrap();
            assert_eq!(starting.state, WorkspaceState::Starting);
            let ready = db
                .record_workspace_observation(
                    id,
                    starting.generation,
                    WorkspaceObservation::Ready,
                    op.actor_user_id,
                    10,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ready.state, WorkspaceState::Ready);
            assert_eq!(ready.home_volume_binding, op.home.destination);
            assert_eq!(ready.scratch_volume_binding, ready.home_volume_binding);
            op.phase = Phase::Completed;
            op.reclaimable = true;
            db.save_storage_shrink(&op, Update::None).await.unwrap();
            assert!(!db.storage_shrink_active(id).await.unwrap());
        }
    }
}

#[tokio::test]
async fn shared_source_moves_only_home_and_requires_one_exact_source_identity() {
    let (_, _, mut op) = project_move_fixture(None, false).await;
    let target = op
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap();
    target.source_temporary_uid = Some(target.source_home_uid.clone());
    assert!(!target.valid());
    target.discard_temporary = true;
    assert!(target.valid());
    op.temporary.source = op.home.source.clone();
    assert!(op.validate_project_bindings().is_err());
    op.temporary.source_volume = op.home.source_volume.clone();
    op.validate_project_bindings().unwrap();
    assert_eq!(op.source_bindings().count(), 1);
    assert_eq!(op.copy_roles(), &["home"]);
    let mut wrong = op.clone();
    wrong.temporary.source.as_mut().unwrap().claim_name = "other".into();
    assert!(wrong.validate_project_bindings().is_err());
    let pv = op.home.source_volume.as_ref().unwrap();
    op.request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap()
        .pv_uid = pv.pv_uid.clone();
    assert!(op.validate_project_bindings().is_err());
}

#[tokio::test]
async fn resume_failed_project_probe_keeps_the_seed_and_allows_fresh_probe_pins() {
    let (db, ws, mut op) = project_move_fixture(Some(0), true).await;
    let name = format!("move-{}-ids-target", op.id.simple());
    op.move_seeds
        .insert("home".into(), binding("home-clone", op.original_home_gib));
    op.helper_pod_uids.insert(name.clone(), "failed".into());
    db.save_storage_shrink(&op, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    complete_fixture_jobs(&db, 10).await;
    db.pause_storage_move(&op, "probe failed".into(), false, 11)
        .await
        .unwrap();
    let mut retry = db
        .recover_storage_move(ws.id, op.id, op.actor_user_id, MOVE_ACCESS, false, 12)
        .await
        .unwrap();
    assert!(!retry.move_paused());
    assert_eq!(retry.helper_pod_uids, op.helper_pod_uids);
    let job = db
        .claim_job("retry", 12, std::time::Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.payload, serde_json::json!({"operation_id": op.id}));

    // Mirror the two durable saves: cleanup observed, then replacement pinned.
    retry.helper_pod_uids.clear();
    db.save_storage_shrink(&retry, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    retry.helper_pod_uids.insert(name.clone(), "fresh".into());
    db.save_storage_shrink(&retry, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let saved = db.latest_storage_shrink(ws.id).await.unwrap().unwrap();
    assert_eq!(saved.id, op.id);
    assert_eq!(saved.helper_pod_uids[&name], "fresh");
    assert_eq!(saved.move_seeds, op.move_seeds);
    assert_eq!(saved.home.source, op.home.source);
    assert_eq!(saved.home.destination, op.home.destination);
    assert_eq!(saved.phase, StorageShrinkPhase::Queued);
    assert_eq!(
        db.get_workspace(ws.id).await.unwrap().state,
        WorkspaceState::Ready
    );
}

#[tokio::test]
async fn online_project_stop_requires_both_recorded_clones_and_completed_seed() {
    let (database, workspace, mut queued) = project_move_fixture(None, true).await;
    let ready = database.get_workspace(workspace.id).await.unwrap();
    queued.project_idmap_max = Some(262143);
    let can_stop = |previous: &StorageShrinkOperation| {
        let mut stopping = previous.clone();
        stopping.phase = StorageShrinkPhase::Stopping;
        stopping.move_cutover_deadline = Some(stopping.updated_at + 600);
        stopping
            .prepare_save(&ready, previous, ShrinkWorkspaceUpdate::Stopping)
            .is_ok()
    };
    queued.move_seed_complete = true; // Earlier controllers marked the ID probe as a seed.
    assert!(!can_stop(&queued));
    queued
        .move_seeds
        .insert("home".into(), binding("home-clone", 10));
    assert!(!can_stop(&queued));
    queued
        .move_seeds
        .insert("temporary".into(), binding("tmp-clone", 10));
    queued.move_seed_complete = false;
    assert!(!can_stop(&queued));
    queued.move_seed_complete = true;
    assert!(can_stop(&queued));
    assert!(validate_move_pair(&queued).is_err());
}

#[tokio::test]
async fn project_switch_pins_two_sources_and_commits_one_binding() {
    let (database, stopped, mut op) = project_move_fixture(None, false).await;
    let shared = op.home.destination.clone().unwrap();
    let mut unprobed = op.clone();
    unprobed.phase = StorageShrinkPhase::Stopping;
    assert!(
        database
            .save_storage_shrink(&unprobed, ShrinkWorkspaceUpdate::Stopping)
            .await
            .is_err()
    );
    op.project_idmap_max = Some(262143);
    database
        .save_storage_shrink(&op, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let mut changed = op.clone();
    changed.project_idmap_max = Some(524287);
    assert!(
        database
            .save_storage_shrink(&changed, ShrinkWorkspaceUpdate::None)
            .await
            .is_err()
    );
    changed = op.clone();
    changed
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap()
        .pv_uid = "other".into();
    assert!(
        database
            .save_storage_shrink(&changed, ShrinkWorkspaceUpdate::None)
            .await
            .is_err()
    );
    op.phase = StorageShrinkPhase::Stopping;
    database
        .save_storage_shrink(&op, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    op.phase = StorageShrinkPhase::Copying;
    database
        .save_storage_shrink(&op, ShrinkWorkspaceUpdate::Stopped)
        .await
        .unwrap();
    op.home.verified = true;
    op.home.digest = Some("a".repeat(64));
    assert!(validate_move_pair(&op).is_err());
    let mut home_only = op.clone();
    home_only
        .request
        .move_to
        .as_mut()
        .unwrap()
        .local_project
        .as_mut()
        .unwrap()
        .discard_temporary = true;
    assert!(validate_move_pair(&home_only).is_ok());
    home_only.home.verified = false;
    assert!(validate_move_pair(&home_only).is_err());
    home_only.home.verified = true;
    home_only.temporary.source = home_only.home.source.clone();
    assert!(validate_move_pair(&home_only).is_err());
    op.temporary.verified = true;
    op.temporary.digest = Some("b".repeat(64));
    let mut wrong = op.clone();
    wrong.temporary.source = wrong.home.source.clone();
    assert!(validate_move_pair(&wrong).is_err());
    wrong = op.clone();
    wrong.temporary.destination = Some(binding("other", 80));
    assert!(validate_move_pair(&wrong).is_err());
    wrong = op.clone();
    wrong.temporary.target_gib = Some(79);
    assert!(validate_move_pair(&wrong).is_err());
    op.phase = StorageShrinkPhase::Switching;
    database
        .save_storage_shrink(&op, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    op.switched = true;
    op.phase = StorageShrinkPhase::Resuming;
    database
        .save_storage_shrink(&op, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let current = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(current.template.resources.disk_gib, 80);
    assert_eq!(current.template.storage_policy.temporary_storage_gib, 80);
    assert_eq!(current.home_volume_binding, Some(shared.clone()));
    assert_eq!(current.scratch_volume_binding, Some(shared.clone()));
    assert!(
        database
            .save_storage_shrink(&op, ShrinkWorkspaceUpdate::Switch)
            .await
            .is_err()
    );
    use crate::{
        kubernetes::storage_growth::{GrowthClaim, GrowthVolume},
        storage::workspace_storage_growth::StorageGrowth,
    };
    let mut growth = StorageGrowth {
        claim: GrowthClaim {
            name: shared.claim_name,
            uid: shared.claim_uid,
            adopt_applied: false,
        },
        volume: GrowthVolume::TemporaryStorage,
        previous_gib: 80,
        requested_gib: 90,
        rejection: None,
    };
    assert!(matches!(
        database
            .apply_storage_growth(current.id, &growth, 100)
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    growth.volume = GrowthVolume::Home;
    growth.claim.adopt_applied = true;
    database
        .apply_storage_growth(current.id, &growth, 101)
        .await
        .unwrap();
    let grown = database.get_workspace(current.id).await.unwrap();
    assert_eq!(grown.template.resources.disk_gib, 90);
    assert_eq!(grown.template.storage_policy.temporary_storage_gib, 90);
    assert_eq!(grown.home_volume_binding, grown.scratch_volume_binding);
    assert_eq!(grown.home_volume_binding.unwrap().capacity_gib, 90);
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    let charged: i64 = sqlx::query_scalar("SELECT disk_gib FROM workspaces WHERE id = ?1")
        .bind(current.id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(charged, 90);
}

async fn assert_atomic_node_move(database: Database) -> Database {
    let manual_nodes = ["east-one".to_owned()];
    let (database, stopped, actor) =
        stopped_workspace_with_manual_nodes(database, &manual_nodes).await;
    let (target, mut pool, target_placement) = authorize_move_target(&database, &stopped).await;
    let home_target = stopped.template.resources.disk_gib - 1;
    let temporary_source_gib = stopped.template.storage_policy.temporary_storage_gib + 1;
    let move_request = StorageShrinkRequest {
        home_gib: Some(home_target),
        temporary_storage_gib: None,
        expected_generation: stopped.generation,
        reclaim_source: false,
        move_to: Some(target.clone()),
        upgrade_scratch_runtime: false,
    };
    let mut outside_directory = move_request.clone();
    outside_directory.move_to.as_mut().unwrap().node_name = "outside".to_owned();
    assert!(matches!(
        database
            .enqueue_storage_shrink(stopped.id, outside_directory, actor, 8)
            .await,
        Err(StorageError::WorkspaceNodeNotAllowed)
    ));
    let mut unlisted_pool = move_request.clone();
    unlisted_pool.move_to.as_mut().unwrap().node_pool = "unlisted".to_owned();
    assert!(matches!(
        database
            .enqueue_storage_shrink(stopped.id, unlisted_pool, actor, 8)
            .await,
        Err(StorageError::NodePoolNotAllowed)
    ));
    pool.enabled = false;
    database
        .put_node_pool(&target.node_pool, &pool, 8)
        .await
        .unwrap();
    assert!(matches!(
        database
            .enqueue_storage_shrink(stopped.id, move_request.clone(), actor, 8)
            .await,
        Err(StorageError::NodePoolUnavailable)
    ));
    pool.enabled = true;
    database
        .put_node_pool(&target.node_pool, &pool, 8)
        .await
        .unwrap();
    database
        .set_organization_quota(
            stopped.organization_id,
            crate::quota::QuotaResources::for_workspace(stopped.template.resources, 0),
            8,
        )
        .await
        .unwrap();
    assert!(matches!(
        database
            .enqueue_storage_shrink(
                stopped.id,
                StorageShrinkRequest {
                    home_gib: Some(stopped.template.resources.disk_gib + 1),
                    ..move_request.clone()
                },
                actor,
                8,
            )
            .await,
        Err(StorageError::Quota(crate::quota::QuotaError::Exceeded {
            resource: "disk_gib",
            ..
        }))
    ));
    assert!(
        database
            .latest_storage_shrink(stopped.id)
            .await
            .unwrap()
            .is_none()
    );
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, move_request, actor, 8)
        .await
        .unwrap();
    move_volume_bindings(&stopped, &mut operation);
    operation.home.target_gib = Some(home_target);
    operation.home.destination.as_mut().unwrap().capacity_gib = home_target;
    operation.temporary.source.as_mut().unwrap().capacity_gib = temporary_source_gib;
    operation.original_temporary_storage_gib = temporary_source_gib;
    operation.temporary.target_gib = Some(temporary_source_gib);
    operation
        .temporary
        .destination
        .as_mut()
        .unwrap()
        .capacity_gib = temporary_source_gib;
    operation.home.verified = true;
    operation.home.digest = Some("a".repeat(64));
    operation.phase = StorageShrinkPhase::Stopping;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    operation.phase = StorageShrinkPhase::Copying;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopped)
        .await
        .unwrap();
    operation.phase = StorageShrinkPhase::Switching;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let source_workspace = database.get_workspace(stopped.id).await.unwrap();
    let mut cutover = operation.clone();
    cutover.phase = StorageShrinkPhase::Resuming;
    cutover.switched = true;
    assert!(matches!(
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::InvalidWorkspaceStorageMove)
    ));
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap(),
        source_workspace
    );
    let recorded = database
        .latest_storage_shrink(stopped.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recorded.phase, StorageShrinkPhase::Switching);
    assert!(!recorded.switched);
    assert!(
        !database
            .list_audit(stopped.organization_id, 30)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.action == "workspace.storage_move_switched")
    );

    operation.temporary.verified = true;
    operation.temporary.digest = Some("b".repeat(64));
    cutover.temporary = operation.temporary.clone();
    // The commit must consume the proof in the durable Switching phase.
    assert!(matches!(
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();

    // Disabling the destination during copy cannot change either binding.
    pool.enabled = false;
    database
        .put_node_pool(&target.node_pool, &pool, 9)
        .await
        .unwrap();
    assert!(matches!(
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::NodePoolUnavailable)
    ));
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap(),
        source_workspace
    );
    pool.enabled = true;
    database
        .put_node_pool(&target.node_pool, &pool, 10)
        .await
        .unwrap();

    let mut newer_workspace = source_workspace.clone();
    newer_workspace.generation += 1;
    set_move_test_generation(&database, stopped.id, newer_workspace.generation).await;
    assert!(matches!(
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap(),
        newer_workspace
    );
    set_move_test_generation(&database, stopped.id, source_workspace.generation).await;

    database
        .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let moved = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(moved.home_volume_binding, cutover.home.destination);
    assert_eq!(moved.scratch_volume_binding, cutover.temporary.destination);
    assert_eq!(
        (moved.node_pool, moved.node_name),
        (target.node_pool, Some(target.node_name))
    );
    assert_eq!(moved.template.placement, target_placement);
    assert_eq!(moved.template.automatic_excluded_hosts, manual_nodes);
    assert_eq!(moved.template.image, stopped.template.image);
    assert_eq!(moved.template.resources.disk_gib, home_target);
    assert_eq!(
        moved.template.storage_policy.temporary_storage_gib,
        temporary_source_gib
    );
    assert_eq!(moved.generation, source_workspace.generation + 1);
    assert_eq!(moved.state, WorkspaceState::Stopped);
    let recorded = database
        .latest_storage_shrink(stopped.id)
        .await
        .unwrap()
        .unwrap();
    assert!(recorded.sources_retained && recorded.switched);
    assert_eq!(recorded.phase, StorageShrinkPhase::Resuming);
    assert_eq!(recorded.request.home_gib, Some(home_target));
    assert_eq!(recorded.request.temporary_storage_gib, None);
    assert_eq!(
        recorded.home.source.as_ref().unwrap().capacity_gib,
        stopped.template.resources.disk_gib
    );
    assert_eq!(recorded.home.source, operation.home.source);
    assert_eq!(recorded.temporary.source, operation.temporary.source);
    assert!(
        database
            .list_audit(stopped.organization_id, 30)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.action == "workspace.storage_move_switched")
    );
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    complete_fixture_jobs(&database, 10).await;
    database
        .pause_storage_move(&recorded, "interrupted".into(), false, 10)
        .await
        .unwrap();
    let switched = database.get_workspace(stopped.id).await.unwrap();
    assert!(matches!(
        database
            .recover_storage_move(stopped.id, recorded.id, actor, MOVE_ACCESS, true, 11)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    let resumed = database
        .recover_storage_move(stopped.id, recorded.id, actor, SHRINK_ACCESS, false, 11)
        .await
        .unwrap();
    assert!(resumed.switched && resumed.error.is_none());
    assert_eq!(resumed.phase, StorageShrinkPhase::Resuming);
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), switched);
    cutover.phase = StorageShrinkPhase::Completed;
    cutover.reclaimable = true;
    database
        .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    assert!(matches!(
        database
            .confirm_storage_shrink(stopped.id, cutover.id, actor, SHRINK_ACCESS, 11)
            .await,
        Err(StorageError::WorkspaceStorageMaintenanceForbidden)
    ));
    database
}

#[tokio::test]
async fn sqlite_moves_both_verified_volumes_and_placement_atomically() {
    let database = Database::connect("sqlite::memory:", "move-sqlite".parse().unwrap())
        .await
        .unwrap();
    assert_atomic_node_move(database).await;
}

#[tokio::test]
async fn postgres_moves_both_verified_volumes_and_placement_atomically_when_configured() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("mwc_storage_move_{}", Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let database = Database::connect(scoped.as_str(), "move-postgres".parse().unwrap())
        .await
        .unwrap();
    let Database::Postgres { pool, .. } = assert_atomic_node_move(database).await else {
        unreachable!();
    };
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}

async fn move_cutover_fixture(online: bool) -> (Database, Workspace, StorageShrinkOperation) {
    let (database, stopped, actor) = stopped_workspace().await;
    let (target, _, _) = authorize_move_target(&database, &stopped).await;
    let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", stopped.short_id));
    let stopped = database
        .bind_workspace_home_volume(
            stopped.id,
            &binding(
                &names.data_pvc_ordinal_zero(),
                stopped.template.resources.disk_gib,
            ),
            stopped.generation,
            actor,
            8,
            false,
        )
        .await
        .unwrap();
    let workspace = if online {
        let starting = database
            .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 9)
            .await
            .unwrap();
        database
            .record_workspace_observation(
                starting.id,
                starting.generation,
                WorkspaceObservation::Ready,
                actor,
                10,
            )
            .await
            .unwrap()
            .unwrap()
    } else {
        stopped
    };
    let mut operation = database
        .enqueue_storage_shrink(
            workspace.id,
            StorageShrinkRequest {
                home_gib: None,
                temporary_storage_gib: None,
                expected_generation: workspace.generation,
                reclaim_source: false,
                move_to: Some(target),
                upgrade_scratch_runtime: false,
            },
            actor,
            11,
        )
        .await
        .unwrap();
    move_volume_bindings(&workspace, &mut operation);
    assert_eq!(operation.resume, online);
    (database, workspace, operation)
}

async fn starting_move(switched: bool, now: i64) -> (Database, Workspace, StorageShrinkOperation) {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    let (database, ready, mut op) = move_cutover_fixture(true).await;
    op.updated_at = now;
    op.move_seed_complete = true;
    database
        .save_storage_shrink(&op, Update::None)
        .await
        .unwrap();
    op.move_cutover_deadline = Some(now + 600);
    op.phase = Phase::Stopping;
    database
        .save_storage_shrink(&op, Update::Stopping)
        .await
        .unwrap();
    op.phase = Phase::Copying;
    database
        .save_storage_shrink(&op, Update::Stopped)
        .await
        .unwrap();
    if switched {
        op.phase = Phase::Switching;
        for volume in [&mut op.home, &mut op.temporary] {
            volume.verified = true;
            volume.digest = Some("a".repeat(64));
        }
        database
            .save_storage_shrink(&op, Update::None)
            .await
            .unwrap();
        op.switched = true;
        op.phase = Phase::Resuming;
        database
            .save_storage_shrink(&op, Update::Switch)
            .await
            .unwrap();
        op = database
            .latest_storage_shrink(ready.id)
            .await
            .unwrap()
            .unwrap();
        database
            .save_storage_shrink(&op, Update::Resume)
            .await
            .unwrap();
    } else {
        op.phase = Phase::RollingBack;
        database
            .save_storage_shrink(&op, Update::Rollback)
            .await
            .unwrap();
    }
    let workspace = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(workspace.state, WorkspaceState::Starting);
    let recorded = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    (database, workspace, recorded)
}

#[tokio::test]
async fn online_move_readiness_disconnect_keeps_resume_and_rollback_checkpoint() {
    use crate::{
        crypto::EnvelopeCipher,
        jobs::{JobHandler, JobHandlerError, WorkspaceReconcileHandler},
        kubernetes::{KubernetesCoordinator, ResourceBuilder},
        storage::ClaimedJob,
    };
    use axum::{
        body::Body,
        http::{Request, Response},
    };
    use std::time::SystemTime;

    for switched in [true, false] {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let (database, workspace, op) = starting_move(switched, now).await;
        let service = tower::service_fn(|request: Request<kube::client::Body>| async move {
            assert_eq!(request.method(), "GET");
            Err::<Response<Body>, _>(std::io::Error::other("client error (SendRequest)"))
        });
        let builder = ResourceBuilder {
            installation_id: "storage-shrink-test".parse().unwrap(),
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
            scratch_storage_class_name: "local-nvme-scratch".into(),
            web_shell_domain: None,
            port_mapping_domain: None,
            higress_gateway_name: "higress".into(),
            higress_https_section_name: "https".into(),
            internal_ssh_node_port_enabled: false,
            internal_ssh_via_jump: false,
        };
        let coordinator =
            KubernetesCoordinator::new(kube::Client::new(service, "default"), builder.clone());
        let handler = WorkspaceReconcileHandler::new(
            database.clone(),
            EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap(),
            builder,
            coordinator,
        );
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: "workspace_storage_shrink".into(),
            workspace_id: Some(workspace.id),
            payload: serde_json::json!({
                "operation_id": op.id,
                "reconciled_generation": workspace.generation,
                "reconciled_at": now - 27,
            }),
            attempts: 1,
            lease_expires_at: now + 60,
        };
        for _ in 0..2 {
            let Err(JobHandlerError::PendingCutover {
                checkpoint: Some(payload),
                ..
            }) = handler.handle(&job).await
            else {
                panic!("expected parked migration")
            };
            assert_eq!(payload, job.payload);
        }
        assert_eq!(
            database.get_workspace(workspace.id).await.unwrap(),
            workspace
        );
        let after = database
            .latest_storage_shrink(workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(op).unwrap()
        );
    }
}

async fn rollback_reconcile_job(
    database: &Database,
    workspace_id: Uuid,
    at: i64,
) -> Option<serde_json::Value> {
    let Database::Sqlite { pool, .. } = database else {
        unreachable!()
    };
    let payload: Option<String> = sqlx::query_scalar(
        "SELECT payload_json FROM jobs WHERE workspace_id = ?1 AND kind = 'reconcile_workspace' AND status = 'pending' AND available_at = ?2",
    )
    .bind(workspace_id.to_string())
    .bind(at)
    .fetch_optional(pool)
    .await
    .unwrap();
    payload.map(|payload| serde_json::from_str(&payload).unwrap())
}

#[tokio::test]
async fn online_cutover_marker_is_recorded_once_at_durable_stop() {
    let (database, ready, mut queued) = move_cutover_fixture(true).await;
    let mut stopping = queued.clone();
    stopping.phase = StorageShrinkPhase::Stopping;
    stopping.move_seed_complete = true;
    stopping.move_cutover_deadline = Some(600);
    assert!(matches!(
        database
            .save_storage_shrink(&stopping, ShrinkWorkspaceUpdate::Stopping)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    queued.move_seed_complete = true;
    database
        .save_storage_shrink(&queued, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let mut missing_deadline = stopping.clone();
    missing_deadline.move_cutover_deadline = None;
    assert!(matches!(
        database
            .save_storage_shrink(&missing_deadline, ShrinkWorkspaceUpdate::Stopping)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    let mut premature = queued.clone();
    premature.move_cutover_deadline = stopping.move_cutover_deadline;
    assert!(matches!(
        database
            .save_storage_shrink(&premature, ShrinkWorkspaceUpdate::None)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.get_workspace(ready.id).await.unwrap().state,
        WorkspaceState::Ready
    );

    database
        .save_storage_shrink(&stopping, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    let mut reloaded = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.phase, StorageShrinkPhase::Stopping);
    assert!(reloaded.move_seed_complete);
    assert_eq!(reloaded.move_cutover_deadline, Some(600));
    reloaded.phase = StorageShrinkPhase::Copying;
    reloaded.move_cutover_deadline = Some(1_200);
    assert!(matches!(
        database
            .save_storage_shrink(&reloaded, ShrinkWorkspaceUpdate::Stopped)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.get_workspace(ready.id).await.unwrap().state,
        WorkspaceState::Stopping
    );
    let stored = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.phase, StorageShrinkPhase::Stopping);
    assert_eq!(stored.move_cutover_deadline, Some(600));
}

#[tokio::test]
async fn block_transfer_selection_survives_restart_and_cannot_change_engines() {
    for external in [false, true] {
        let (database, ready, mut op) = move_cutover_fixture(true).await;
        let transfer = BlockTransfer {
            name: format!("mwc-block-{}", Uuid::now_v7()),
            uid: "secret-uid".to_owned(),
            expires_at: 600,
        };
        for volume in [&mut op.home, &mut op.temporary] {
            volume.destination = None;
            volume.destination_volume = None;
        }
        op.block_transfer = external.then(|| transfer.clone());
        database
            .save_storage_shrink(&op, ShrinkWorkspaceUpdate::None)
            .await
            .unwrap();
        let mut saved = database
            .latest_storage_shrink(ready.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.block_transfer, op.block_transfer);
        let public = serde_json::to_value(saved.clone().public_status()).unwrap();
        assert!(public.get("block_transfer").is_none());
        saved.block_transfer = (!external).then_some(transfer);
        assert!(matches!(
            database
                .save_storage_shrink(&saved, ShrinkWorkspaceUpdate::None)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
    }
}

async fn switching_move(expires_at: Option<i64>) -> (Database, Workspace, StorageShrinkOperation) {
    let (database, ready, mut operation) = move_cutover_fixture(true).await;
    if let Some(expires_at) = expires_at {
        operation.block_transfer = Some(BlockTransfer {
            name: format!("mwc-block-{}", Uuid::now_v7()),
            uid: "secret-uid".to_owned(),
            expires_at,
        });
        let mut selected = operation.clone();
        for volume in [&mut selected.home, &mut selected.temporary] {
            volume.destination = None;
            volume.destination_volume = None;
        }
        database
            .save_storage_shrink(&selected, ShrinkWorkspaceUpdate::None)
            .await
            .unwrap();
    }
    operation.move_seed_complete = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    operation.phase = StorageShrinkPhase::Stopping;
    operation.move_cutover_deadline = Some(600);
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    assert!(operation.block_transfer_challenge.is_none());
    operation.phase = StorageShrinkPhase::Copying;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopped)
        .await
        .unwrap();

    operation = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    let challenge = operation.block_transfer_challenge;
    assert_eq!(challenge.is_some(), expires_at.is_some());
    assert_eq!(
        operation
            .clone()
            .status_for_storage_reader(true)
            .block_transfer_challenge,
        challenge
    );
    assert!(
        operation
            .clone()
            .public_status()
            .block_transfer_challenge
            .is_none()
    );
    if expires_at.is_some() {
        let mut stale = operation.clone();
        stale.block_transfer_challenge = Some(Uuid::now_v7());
        assert!(matches!(
            database
                .save_storage_shrink(&stale, ShrinkWorkspaceUpdate::None)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
    }
    operation.phase = StorageShrinkPhase::Switching;
    assert!(
        operation
            .clone()
            .status_for_storage_reader(true)
            .block_transfer_challenge
            .is_none()
    );
    for volume in [&mut operation.home, &mut operation.temporary] {
        volume.verified = true;
        volume.digest = Some("a".repeat(64));
    }
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let original = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(original.home_volume_binding, operation.home.source);
    assert_eq!(original.scratch_volume_binding, operation.temporary.source);
    let recorded = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    complete_fixture_jobs(&database, 20).await;
    (database, original, recorded)
}

#[tokio::test]
async fn paused_move_rejects_stale_saves_then_continues_past_its_cutover_marker() {
    for expires_at in [None, Some(i64::MAX)] {
        let (database, original, operation) = switching_move(expires_at).await;
        let mut interrupted = operation.clone();
        interrupted
            .helper_pod_uids
            .insert("copy".into(), "unsaved".into());
        interrupted.home.destination = None;
        interrupted.block_transfer_challenge = None;
        database
            .pause_storage_move(&interrupted, "disconnect".into(), false, 601)
            .await
            .unwrap();
        let paused = database
            .latest_storage_shrink(original.id)
            .await
            .unwrap()
            .unwrap();
        let mut expected = operation.clone();
        expected.error = Some("disconnect".into());
        expected.updated_at = 601;
        assert_eq!(
            serde_json::to_value(&paused).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert!(paused.move_paused());
        assert!(database.storage_shrink_active(original.id).await.unwrap());
        assert_eq!(database.get_workspace(original.id).await.unwrap(), original);
        let mut cutover = operation.clone();
        cutover.phase = StorageShrinkPhase::Resuming;
        cutover.switched = true;
        cutover.updated_at = 603;
        for (stale, update) in [
            (&operation, ShrinkWorkspaceUpdate::None),
            (&cutover, ShrinkWorkspaceUpdate::Switch),
        ] {
            assert!(matches!(
                database.save_storage_shrink(stale, update).await,
                Err(StorageError::WorkspaceStorageShrinkConflict)
            ));
        }
        let actor = Uuid::now_v7();
        let resumed = database
            .recover_storage_move(original.id, operation.id, actor, MOVE_ACCESS, false, 602)
            .await
            .unwrap();
        expected.error = None;
        expected.updated_at = 602;
        assert_eq!(
            serde_json::to_value(resumed).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(database.get_workspace(original.id).await.unwrap(), original);
        let audit = database
            .list_audit(original.organization_id, 30)
            .await
            .unwrap();
        let event = audit
            .iter()
            .find(|e| e.action == "workspace.storage_move_continued")
            .unwrap();
        assert_eq!(event.actor_user_id, Some(actor));
        assert_eq!(event.metadata["prior_error"], "disconnect");
        assert_eq!(event.metadata["phase"], "switching");
        let job = database
            .claim_job("move", 602, std::time::Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            job.payload,
            serde_json::json!({"operation_id": operation.id})
        );
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await
            .unwrap();
        let moved = database.get_workspace(original.id).await.unwrap();
        assert_eq!(moved.home_volume_binding, cutover.home.destination);
        assert_eq!(moved.scratch_volume_binding, cutover.temporary.destination);
    }
}

#[tokio::test]
async fn expired_external_authorization_blocks_cutover_even_with_a_stale_worker_timestamp() {
    let (database, _, mut operation) = switching_move(Some(600)).await;
    let before = database.export_snapshot(601).await.unwrap();
    operation.phase = StorageShrinkPhase::Resuming;
    operation.switched = true;
    operation.updated_at = 599;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.export_snapshot(602).await.unwrap().tables,
        before.tables
    );
}

#[tokio::test]
async fn continuing_a_paused_move_hands_pending_delta_cleanup_to_the_new_job() {
    let (database, ready, mut operation) = move_cutover_fixture(true).await;
    operation
        .helper_pod_uids
        .insert("copy".into(), "helper-uid".into());
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    complete_fixture_jobs(&database, 20).await;
    database
        .pause_storage_move(&operation, "unmount failed".into(), true, 21)
        .await
        .unwrap();
    let paused = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    assert!(paused.reset_delta);
    for operator in [false, true] {
        let public =
            serde_json::to_value(paused.clone().status_for_storage_reader(operator)).unwrap();
        assert_eq!(public["paused"], true);
        assert!(public.get("recovery_only").is_none());
        assert!(public.get("reset_delta").is_none());
    }
    let resumed = database
        .recover_storage_move(
            ready.id,
            operation.id,
            operation.actor_user_id,
            MOVE_ACCESS,
            false,
            22,
        )
        .await
        .unwrap();
    assert!(!resumed.reset_delta);
    assert_eq!(resumed.helper_pod_uids, operation.helper_pod_uids);
    assert!(
        !database
            .latest_storage_shrink(ready.id)
            .await
            .unwrap()
            .unwrap()
            .reset_delta
    );
    let job = database
        .claim_job("cleanup", 22, std::time::Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        job.payload,
        serde_json::json!({"operation_id": operation.id, "reset_delta": true})
    );
}

#[tokio::test]
async fn manual_rollback_stops_before_restarting_on_the_original_volumes() {
    let (database, original, operation) = switching_move(None).await;
    database
        .pause_storage_move(&operation, "copy failed".into(), false, 601)
        .await
        .unwrap();
    let mut reloaded = database
        .recover_storage_move(
            original.id,
            operation.id,
            operation.actor_user_id,
            MOVE_ACCESS,
            true,
            602,
        )
        .await
        .unwrap();
    assert_eq!(reloaded.phase, StorageShrinkPhase::RollingBack);
    assert_eq!(reloaded.error.as_deref(), Some("copy failed"));
    assert_eq!(reloaded.move_cutover_deadline, Some(600));
    let stopping = database.get_workspace(original.id).await.unwrap();
    assert_eq!(stopping.state, WorkspaceState::Stopping);
    assert_eq!(stopping.generation, original.generation + 1);
    assert_eq!(reloaded.move_generation, Some(stopping.generation));
    assert!(!reloaded.move_paused());
    reloaded.updated_at = 603;
    database
        .save_storage_shrink(&reloaded, ShrinkWorkspaceUpdate::Rollback)
        .await
        .unwrap();
    let recovering = database.get_workspace(original.id).await.unwrap();
    assert_eq!(recovering.state, WorkspaceState::Starting);
    assert_eq!(recovering.home_volume_binding, original.home_volume_binding);
    assert_eq!(
        recovering.scratch_volume_binding,
        original.scratch_volume_binding
    );
    assert_eq!(recovering.node_pool, original.node_pool);
    assert_eq!(recovering.node_name, original.node_name);
    assert_eq!(
        rollback_reconcile_job(&database, original.id, reloaded.updated_at).await,
        None // The active storage job reconciles the original workspace itself.
    );
}

#[tokio::test]
async fn queued_move_requires_an_explicit_cleanup_job_and_can_report_cleanup_failure() {
    let (database, ready, operation) = move_cutover_fixture(true).await;
    let workspace = database.get_workspace(ready.id).await.unwrap();
    complete_fixture_jobs(&database, 20).await;
    database
        .pause_storage_move(&operation, "preflight failed".into(), true, 21)
        .await
        .unwrap();
    let mut stale = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    stale.phase = StorageShrinkPhase::Failed;
    assert!(matches!(
        database
            .save_storage_shrink(&stale, ShrinkWorkspaceUpdate::None)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    for (now, error) in [(22, "preflight failed"), (24, "cleanup failed")] {
        let mut rollback = database
            .recover_storage_move(
                ready.id,
                operation.id,
                operation.actor_user_id,
                MOVE_ACCESS,
                true,
                now,
            )
            .await
            .unwrap();
        assert_eq!(rollback.phase, StorageShrinkPhase::Queued);
        assert_eq!(rollback.error.as_deref(), Some(error));
        assert_eq!(database.get_workspace(ready.id).await.unwrap(), workspace);
        let job = database
            .claim_job("cleanup", now, std::time::Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.kind, "workspace_storage_shrink");
        assert_eq!(
            job.payload,
            serde_json::json!({"operation_id": operation.id, "manual_rollback": true})
        );
        assert!(matches!(
            database
                .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        if now == 22 {
            database
                .pause_storage_move(&rollback, "cleanup failed".into(), false, now + 1)
                .await
                .unwrap();
            database.fail_job(job.id, "cleanup", now + 1).await.unwrap();
        } else {
            rollback.home.destination = operation.home.destination.clone();
            database
                .save_storage_shrink(&rollback, ShrinkWorkspaceUpdate::None)
                .await
                .unwrap();
            rollback.phase = StorageShrinkPhase::Failed;
            database
                .save_storage_shrink(&rollback, ShrinkWorkspaceUpdate::None)
                .await
                .unwrap();
            database
                .complete_job(job.id, "cleanup", now + 1)
                .await
                .unwrap();
        }
    }
    assert!(!database.storage_shrink_active(ready.id).await.unwrap());
    assert_eq!(database.get_workspace(ready.id).await.unwrap(), workspace);
    let audit = database
        .list_audit(ready.organization_id, 30)
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.action == "workspace.storage_move_rollback_requested"
                && e.metadata["prior_error"] == "cleanup failed")
    );
}

#[tokio::test]
async fn move_pause_and_recovery_require_the_current_faulted_move_and_idle_workspace() {
    let (database, ready, operation) = move_cutover_fixture(true).await;
    let actor = operation.actor_user_id;
    let mut wrong_id = operation.clone();
    wrong_id.id = Uuid::now_v7();
    let mut wrong_phase = operation.clone();
    wrong_phase.phase = StorageShrinkPhase::Stopping;
    let mut switched = operation.clone();
    switched.switched = true;
    for stale in [wrong_id, wrong_phase, switched] {
        assert!(matches!(
            database
                .pause_storage_move(&stale, "stale".into(), false, 20)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
    }
    complete_fixture_jobs(&database, 20).await;
    let recover =
        |id, access| database.recover_storage_move(ready.id, id, actor, access, false, 22);
    assert!(matches!(
        recover(operation.id, MOVE_ACCESS).await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    database
        .pause_storage_move(&operation, "failed".into(), false, 21)
        .await
        .unwrap();
    assert!(matches!(
        recover(Uuid::now_v7(), MOVE_ACCESS).await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert!(matches!(
        recover(operation.id, SHRINK_ACCESS).await,
        Err(StorageError::WorkspaceStorageMaintenanceForbidden)
    ));
    database
        .enqueue_job(
            crate::storage::NewJob {
                kind: "reconcile_workspace".into(),
                workspace_id: Some(ready.id),
                payload: serde_json::json!({}),
                available_at: 21,
            },
            21,
        )
        .await
        .unwrap();
    for running in [false, true] {
        if running {
            database
                .claim_job("other", 21, std::time::Duration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
        }
        let before = database.export_snapshot(21).await.unwrap();
        assert!(matches!(
            recover(operation.id, MOVE_ACCESS).await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        assert_eq!(
            database.export_snapshot(22).await.unwrap().tables,
            before.tables
        );
    }
}

#[tokio::test]
async fn pause_cannot_write_an_active_move_behind_a_newer_record() {
    let (database, workspace, mut latest) = move_cutover_fixture(false).await;
    latest.phase = StorageShrinkPhase::Failed;
    database
        .save_storage_shrink(&latest, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let mut request = latest.request.clone();
    request.expected_generation = database
        .get_workspace(workspace.id)
        .await
        .unwrap()
        .generation;
    let older = database
        .enqueue_storage_shrink(
            workspace.id,
            request,
            latest.actor_user_id,
            latest.created_at - 1,
        )
        .await
        .unwrap();
    assert!(database.storage_shrink_active(workspace.id).await.unwrap());
    let before = database.export_snapshot(20).await.unwrap();
    assert!(matches!(
        database
            .pause_storage_move(&older, "stale".into(), false, 21)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.export_snapshot(22).await.unwrap().tables,
        before.tables
    );
}

#[tokio::test]
async fn rollback_enqueue_failure_preserves_the_pause_workspace_and_audit() {
    let (database, original, operation) = switching_move(None).await;
    database
        .pause_storage_move(&operation, "failed".into(), false, 21)
        .await
        .unwrap();
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    sqlx::query("CREATE TRIGGER reject_rollback BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT, 'injected enqueue failure'); END")
        .execute(pool).await.unwrap();
    let before = database.export_snapshot(21).await.unwrap();
    assert!(matches!(
        database
            .recover_storage_move(
                original.id,
                operation.id,
                operation.actor_user_id,
                MOVE_ACCESS,
                true,
                22
            )
            .await,
        Err(StorageError::Database(_))
    ));
    assert_eq!(
        database.export_snapshot(22).await.unwrap().tables,
        before.tables
    );
}

#[tokio::test]
async fn rollback_of_an_offline_move_leaves_the_original_workspace_stopped() {
    let (database, stopped, mut operation) = move_cutover_fixture(false).await;
    operation.phase = StorageShrinkPhase::RollingBack;
    operation.updated_at = 12;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
        .await
        .unwrap();
    let workspace = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(workspace.state, WorkspaceState::Stopped);
    assert_eq!(workspace.home_volume_binding, operation.home.source);
    assert_eq!(workspace.scratch_volume_binding, operation.temporary.source);
    assert_eq!(workspace.node_pool, stopped.node_pool);
    assert_eq!(workspace.node_name, stopped.node_name);
    assert_eq!(
        rollback_reconcile_job(&database, stopped.id, operation.updated_at).await,
        None
    );
}

fn scratch_upgrade_request(workspace: &Workspace) -> StorageShrinkRequest {
    StorageShrinkRequest {
        home_gib: None,
        temporary_storage_gib: None,
        expected_generation: workspace.generation,
        reclaim_source: false,
        move_to: None,
        upgrade_scratch_runtime: true,
    }
}

#[tokio::test]
async fn scratch_runtime_upgrade_requires_a_supported_workspace_and_an_unmixed_request() {
    let (_, mut stopped, _) = stopped_workspace().await;
    let upgrade = scratch_upgrade_request(&stopped);
    assert!(upgrade.validate(&stopped).is_ok());
    let old_request = r#"{"home_gib":20,"temporary_storage_gib":8,"expected_generation":1,"reclaim_source":false}"#;
    let old: StorageShrinkRequest = serde_json::from_str(old_request).unwrap();
    assert!(!old.upgrade_scratch_runtime);
    assert_eq!(serde_json::to_string(&old).unwrap(), old_request);
    for invalid in [
        StorageShrinkRequest {
            home_gib: Some(20),
            ..upgrade.clone()
        },
        StorageShrinkRequest {
            temporary_storage_gib: Some(5),
            ..upgrade.clone()
        },
        StorageShrinkRequest {
            reclaim_source: true,
            ..upgrade.clone()
        },
        StorageShrinkRequest {
            move_to: Some(StorageMoveRequest {
                local_project: None,
                node_pool: "east".to_owned(),
                node_name: "east".to_owned(),
            }),
            ..upgrade.clone()
        },
    ] {
        assert!(matches!(
            invalid.validate(&stopped),
            Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
        ));
    }
    stopped.state = WorkspaceState::Ready;
    assert!(upgrade.validate(&stopped).is_ok());
    stopped.state = WorkspaceState::Stopping;
    assert!(matches!(
        upgrade.validate(&stopped),
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    stopped.state = WorkspaceState::Stopped;
    stopped.template.runtime_class_name = Some("custom-sandbox".to_owned());
    assert!(matches!(
        upgrade.validate(&stopped),
        Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
    ));
}

fn scratch_identity(name: &str, class: &str) -> StorageVolumeIdentity {
    StorageVolumeIdentity {
        csi_driver: "topolvm.io".to_owned(),
        storage_class_name: class.to_owned(),
        longhorn_namespace: None,
        longhorn_volume_uid: None,
        ..identity(name)
    }
}

async fn ready_scratch_upgrade() -> (Database, Workspace, StorageShrinkOperation) {
    let (database, stopped, actor) = stopped_workspace().await;
    let starting = database
        .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 7)
        .await
        .unwrap();
    let ready = database
        .record_workspace_observation(
            starting.id,
            starting.generation,
            WorkspaceObservation::Ready,
            actor,
            8,
        )
        .await
        .unwrap()
        .unwrap();
    let mut operation = database
        .enqueue_storage_shrink(ready.id, scratch_upgrade_request(&ready), actor, 9)
        .await
        .unwrap();
    assert!(operation.resume);
    assert!(ready.scratch_volume_binding.is_none());
    operation.phase = StorageShrinkPhase::Stopping;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.get_workspace(ready.id).await.unwrap().state,
        WorkspaceState::Ready
    );
    let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", ready.short_id));
    let claim = names.scratch_pvc();
    let configured = ready.template.storage_policy.temporary_storage_gib;
    operation.temporary.source_volume = Some(scratch_identity(&claim, "managed-scratch"));
    operation.temporary.source = Some(binding(&claim, configured + 2));
    operation.temporary.target_gib = Some(configured + 2);
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
            .await,
        Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
    ));
    let untouched = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(untouched.state, WorkspaceState::Ready);
    assert!(untouched.scratch_volume_binding.is_none());
    operation.temporary.source = Some(binding(&claim, configured));
    operation.temporary.target_gib = Some(configured);
    operation.enable_scratch_layout_reuse().unwrap();
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    let stopping = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(stopping.state, WorkspaceState::Stopping);
    assert_eq!(stopping.scratch_volume_binding, operation.temporary.source);
    assert_eq!(stopping.home_volume_binding, ready.home_volume_binding);
    operation.phase = StorageShrinkPhase::Measuring;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopped)
        .await
        .unwrap();
    (database, ready, operation)
}

#[tokio::test]
async fn ready_scratch_runtime_upgrade_resumes_on_verified_original_scratch() {
    use StorageShrinkPhase as Phase;
    let (database, ready, mut operation) = ready_scratch_upgrade().await;
    let recorded = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    let token = operation.scratch_layout_token.as_deref().unwrap();
    assert_eq!(token.len(), 32);
    assert!(
        token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(Uuid::parse_str(token).unwrap().get_version_num(), 4);
    assert_eq!(recorded.scratch_layout_token.as_deref(), Some(token));
    assert!(
        serde_json::to_value(recorded.public_status())
            .unwrap()
            .get("scratch_layout_token")
            .is_none()
    );

    let mut changed_token = operation.clone();
    changed_token.scratch_layout_token = None;
    assert!(matches!(
        database
            .save_storage_shrink(&changed_token, ShrinkWorkspaceUpdate::None)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));

    operation.temporary.destination = operation.temporary.source.clone();
    operation.temporary.destination_volume = operation.temporary.source_volume.clone();
    operation.phase = Phase::Switching;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
            .await,
        Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
    ));
    operation.temporary.verified = true;
    let mut wrong_claim = operation.clone();
    wrong_claim
        .temporary
        .destination
        .as_mut()
        .unwrap()
        .claim_uid
        .push_str("-wrong");
    let mut wrong_pv = operation.clone();
    wrong_pv
        .temporary
        .destination_volume
        .as_mut()
        .unwrap()
        .pv_uid
        .push_str("-wrong");
    let mut wrong_handle = operation.clone();
    wrong_handle
        .temporary
        .destination_volume
        .as_mut()
        .unwrap()
        .csi_volume_handle
        .push_str("-wrong");
    for wrong in [wrong_claim, wrong_pv, wrong_handle] {
        assert!(matches!(
            database
                .save_storage_shrink(&wrong, ShrinkWorkspaceUpdate::None)
                .await,
            Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
        ));
    }
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    operation.phase = Phase::Resuming;
    operation.switched = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let switched = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(switched.state, WorkspaceState::Stopped);
    assert_eq!(
        switched.scratch_volume_binding,
        operation.temporary.destination
    );
    assert_eq!(switched.home_volume_binding, ready.home_volume_binding);
    assert_eq!(
        switched.template.runtime_class_name.as_deref(),
        Some("mwc-native")
    );
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Resume)
        .await
        .unwrap();
    let starting = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(starting.state, WorkspaceState::Starting);
    operation.phase = Phase::Completed;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    let ready_again = database
        .record_workspace_observation(
            ready.id,
            starting.generation,
            WorkspaceObservation::Ready,
            ready.owner_id,
            10,
        )
        .await
        .unwrap()
        .unwrap();
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    assert_eq!(
        ready_again.scratch_volume_binding,
        operation.temporary.destination
    );
    assert!(operation.sources_retained && !operation.reclaimable);
    assert!(!database.storage_shrink_active(ready.id).await.unwrap());
}

#[tokio::test]
async fn failed_ready_scratch_runtime_upgrade_restarts_the_original_runtime_and_claim() {
    let (database, ready, mut operation) = ready_scratch_upgrade().await;
    operation.phase = StorageShrinkPhase::RollingBack;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    let mut failed = operation.clone();
    failed.phase = StorageShrinkPhase::Failed;
    assert!(matches!(
        database
            .save_storage_shrink(&failed, ShrinkWorkspaceUpdate::Rollback)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    operation.scratch_layout_restored = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let recorded = database
        .latest_storage_shrink(ready.id)
        .await
        .unwrap()
        .unwrap();
    assert!(recorded.scratch_layout_restored);
    assert!(
        serde_json::to_value(recorded.public_status())
            .unwrap()
            .get("scratch_layout_restored")
            .is_none()
    );
    operation.phase = StorageShrinkPhase::Failed;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
        .await
        .unwrap();
    let recovery = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(recovery.state, WorkspaceState::Starting);
    assert_eq!(recovery.template, ready.template);
    assert_eq!(recovery.scratch_volume_binding, operation.temporary.source);
    assert_eq!(recovery.home_volume_binding, ready.home_volume_binding);
    let snapshot = database.export_snapshot(10).await.unwrap();
    assert!(snapshot.tables["jobs"].iter().any(|job| {
        job["status"] == "pending"
            && job["kind"] == "reconcile_workspace"
            && serde_json::from_str::<serde_json::Value>(job["payload_json"].as_str().unwrap())
                .unwrap()["generation"]
                == recovery.generation
    }));
    assert!(!database.storage_shrink_active(ready.id).await.unwrap());
}

#[tokio::test]
async fn failed_resume_keeps_the_managed_runtime_and_original_scratch_stopped() {
    use ShrinkWorkspaceUpdate as Update;
    use StorageShrinkPhase as Phase;

    let (database, ready, mut operation) = ready_scratch_upgrade().await;
    operation.temporary.destination = operation.temporary.source.clone();
    operation.temporary.destination_volume = operation.temporary.source_volume.clone();
    operation.temporary.verified = true;
    operation.phase = Phase::Switching;
    database
        .save_storage_shrink(&operation, Update::None)
        .await
        .unwrap();
    operation.switched = true;
    operation.phase = Phase::Resuming;
    database
        .save_storage_shrink(&operation, Update::Switch)
        .await
        .unwrap();
    database
        .save_storage_shrink(&operation, Update::Resume)
        .await
        .unwrap();
    operation.phase = Phase::RollingBack;
    database
        .save_storage_shrink(&operation, Update::Stopping)
        .await
        .unwrap();
    operation.phase = Phase::Failed;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, Update::Rollback)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    database
        .save_storage_shrink(&operation, Update::Stopped)
        .await
        .unwrap();

    let stopped = database.get_workspace(ready.id).await.unwrap();
    assert_eq!(stopped.state, WorkspaceState::Stopped);
    assert_eq!(
        stopped.template.runtime_class_name.as_deref(),
        Some("mwc-native")
    );
    assert_eq!(stopped.scratch_volume_binding, operation.temporary.source);
    assert_eq!(stopped.home_volume_binding, ready.home_volume_binding);
    assert!(!database.storage_shrink_active(ready.id).await.unwrap());
}

#[tokio::test]
async fn scratch_runtime_cutover_updates_only_runtime_and_verified_scratch_while_stopped() {
    for (runtime, destination_runtime) in [(None, "mwc-native"), (Some("gvisor"), "mwc-runsc")] {
        let (database, stopped, actor) = stopped_workspace().await;
        let scratch = runtime.map(|_| binding("retained-scratch", 10));
        let home = runtime.map(|_| binding("retained-home", 60));
        let mut template = stopped.template.clone();
        template.runtime_class_name = runtime.map(str::to_owned);
        let yaml = WorkspaceTemplateDocument::new("Storage shrink", template)
            .to_yaml()
            .unwrap();
        let Database::Sqlite { pool, .. } = &database else {
            unreachable!()
        };
        sqlx::query("UPDATE workspaces SET node_name = 'original-node', home_pvc_namespace = $1, home_pvc_name = $2, home_pvc_uid = $3, home_pvc_capacity_gib = $4, scratch_volume_binding_json = $5, template_snapshot_yaml = $6 WHERE id = $7")
            .bind(home.as_ref().map(|v| v.namespace.as_str()))
            .bind(home.as_ref().map(|v| v.claim_name.as_str()))
            .bind(home.as_ref().map(|v| v.claim_uid.as_str()))
            .bind(home.as_ref().map(|v| v.capacity_gib as i64))
            .bind(scratch.as_ref().map(|v| serde_json::to_string(v).unwrap()))
            .bind(yaml).bind(stopped.id.to_string()).execute(pool).await.unwrap();
        let stopped = database.get_workspace(stopped.id).await.unwrap();
        let request = scratch_upgrade_request(&stopped);
        let mut operation = database
            .enqueue_storage_shrink(stopped.id, request, actor, 7)
            .await
            .unwrap();
        assert!(!SHRINK_ACCESS.allows(&operation));
        assert_eq!(operation.home.source, home);
        assert_eq!(operation.temporary.source, scratch);
        let before = database.get_workspace(stopped.id).await.unwrap();

        if let Some(scratch) = scratch.as_ref() {
            let mut lost_source = operation.clone();
            lost_source.temporary = StorageShrinkVolume::new(None);
            lost_source.phase = StorageShrinkPhase::Switching;
            assert!(matches!(
                database
                    .save_storage_shrink(&lost_source, ShrinkWorkspaceUpdate::None)
                    .await,
                Err(StorageError::WorkspaceStorageShrinkConflict)
            ));
            let temporary = &mut operation.temporary;
            let destination = format!("shrink-{}-temporary", operation.id.simple());
            temporary.destination = Some(binding(&destination, scratch.capacity_gib));
            temporary.source_volume = Some(scratch_identity(&scratch.claim_name, "old-scratch"));
            temporary.destination_volume = Some(scratch_identity(&destination, "managed-scratch"));
            temporary.used_bytes = Some(2 << 30);
            temporary.used_inodes = Some(500);
            // A matching, persisted journal with no verified copy still cannot be switched.
            operation.phase = StorageShrinkPhase::Switching;
            database
                .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
                .await
                .unwrap();
            let mut cutover = operation.clone();
            cutover.phase = StorageShrinkPhase::Completed;
            cutover.switched = true;
            assert!(matches!(
                database
                    .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
                    .await,
                Err(StorageError::InvalidWorkspaceScratchRuntimeUpgrade)
            ));
            operation.temporary.verified = true;
        }
        operation.phase = StorageShrinkPhase::Switching;
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
            .await
            .unwrap();
        let mut cutover = operation.clone();
        cutover.phase = StorageShrinkPhase::Completed;
        cutover.switched = true;
        let mut different = cutover.clone();
        different.temporary.used_inodes = Some(999);
        assert!(matches!(
            database
                .save_storage_shrink(&different, ShrinkWorkspaceUpdate::Switch)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        set_move_test_generation(&database, stopped.id, before.generation + 1).await;
        assert!(matches!(
            database
                .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        set_move_test_generation(&database, stopped.id, before.generation).await;
        let unchanged = database.get_workspace(stopped.id).await.unwrap();
        assert_eq!(
            unchanged.scratch_volume_binding,
            before.scratch_volume_binding
        );
        assert_eq!(
            unchanged.template.runtime_class_name,
            before.template.runtime_class_name
        );
        assert_eq!(unchanged.generation, before.generation);
        assert!(database.storage_shrink_active(stopped.id).await.unwrap());

        cutover.updated_at = 9;
        database
            .save_storage_shrink(&cutover, ShrinkWorkspaceUpdate::Switch)
            .await
            .unwrap();
        let upgraded = database.get_workspace(stopped.id).await.unwrap();
        let mut expected_template = before.template;
        expected_template.runtime_class_name = Some(destination_runtime.to_owned());
        assert_eq!(upgraded.template, expected_template);
        assert_eq!(upgraded.home_volume_binding, home);
        assert_eq!(
            upgraded.scratch_volume_binding,
            operation.temporary.destination
        );
        assert_eq!(
            (upgraded.node_pool, upgraded.node_name),
            (before.node_pool, before.node_name)
        );
        assert_eq!(upgraded.state, WorkspaceState::Stopped);
        assert_eq!(upgraded.generation, before.generation + 1);
        assert_eq!(upgraded.updated_at, 9);
        let journal = database
            .latest_storage_shrink(stopped.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(journal.phase, StorageShrinkPhase::Completed);
        assert!(
            journal.switched && journal.sources_retained && !journal.reclaimable && !journal.resume
        );
        assert_eq!(journal.temporary.source, scratch);
        assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
        assert!(
            database
                .list_audit(stopped.organization_id, 30)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.action == "workspace.scratch_runtime_upgrade_completed")
        );
    }
}

#[tokio::test]
async fn scratch_runtime_upgrade_failure_leaves_implicit_scratch_unbound() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, scratch_upgrade_request(&stopped), actor, 7)
        .await
        .unwrap();
    let names = WorkspaceResourceNames::for_prefix(&format!("w-{}", stopped.short_id));
    operation.temporary.source = Some(binding(&names.scratch_pvc(), 10));
    operation.temporary.target_gib = Some(10);
    operation.phase = StorageShrinkPhase::RollingBack;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    operation.phase = StorageShrinkPhase::Failed;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    let unchanged = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(unchanged.state, WorkspaceState::Stopped);
    assert_eq!(unchanged.generation, stopped.generation + 1);
    assert_eq!(unchanged.template, stopped.template);
    assert_eq!(unchanged.home_volume_binding, stopped.home_volume_binding);
    assert!(unchanged.scratch_volume_binding.is_none());
    let journal = database
        .latest_storage_shrink(stopped.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!journal.switched && journal.sources_retained && !journal.reclaimable);
    assert_eq!(journal.temporary.source, operation.temporary.source);
}

#[tokio::test]
async fn validates_targets_and_generation_without_changing_workspace() {
    let (database, stopped, _) = stopped_workspace().await;
    for target in [0, 60, 61, u64::MAX] {
        let mut invalid = request(&stopped);
        invalid.home_gib = Some(target);
        assert!(matches!(
            invalid.validate(&stopped),
            Err(StorageError::InvalidWorkspaceStorageShrink)
        ));
    }
    let mut invalid = request(&stopped);
    invalid.expected_generation += 1;
    assert!(matches!(
        invalid.validate(&stopped),
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap().generation,
        stopped.generation
    );
}

#[tokio::test]
async fn existing_resize_rejects_bound_scratch_capacity_changes_without_mutation() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut shrink_request = request(&stopped);
    shrink_request.temporary_storage_gib = Some(5);
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, shrink_request, actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.temporary.destination = Some(binding("new-temporary", 5));
    operation.phase = StorageShrinkPhase::Completed;
    operation.switched = true;
    operation.reclaimable = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let bound = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(bound.state, WorkspaceState::Stopped);
    assert_eq!(
        bound.scratch_volume_binding.as_ref().unwrap().capacity_gib,
        5
    );
    let before = database.export_snapshot(8).await.unwrap();
    for target in [8, 3] {
        assert!(matches!(
            database
                .update_stopped_workspace_temporary_storage(
                    stopped.id,
                    target,
                    bound.generation,
                    actor,
                    9
                )
                .await,
            Err(StorageError::WorkspaceTemporaryStorageUpdateConflict)
        ));
        let unchanged = database.get_workspace(stopped.id).await.unwrap();
        assert_eq!(unchanged.state, bound.state);
        assert_eq!(unchanged.generation, bound.generation);
        assert_eq!(unchanged.updated_at, bound.updated_at);
        assert_eq!(
            unchanged.scratch_volume_binding,
            bound.scratch_volume_binding
        );
        assert_eq!(unchanged.template.storage_policy.temporary_storage_gib, 5);
        let after = database.export_snapshot(10).await.unwrap();
        assert_eq!(after.tables, before.tables);
    }
    let same_size = database
        .update_stopped_workspace_temporary_storage(stopped.id, 5, bound.generation, actor, 11)
        .await
        .unwrap();
    assert_eq!(same_size.state, WorkspaceState::Stopped);
    assert_eq!(same_size.generation, bound.generation + 1);
    assert_eq!(
        same_size.scratch_volume_binding,
        bound.scratch_volume_binding
    );
    assert_eq!(same_size.template.storage_policy.temporary_storage_gib, 5);
}

#[tokio::test]
async fn existing_resize_preserves_capacity_changes_for_unbound_scratch() {
    let (database, mut stopped, actor) = stopped_workspace().await;
    assert!(stopped.scratch_volume_binding.is_none());
    for target in [8, 3] {
        let previous_generation = stopped.generation;
        stopped = database
            .update_stopped_workspace_temporary_storage(
                stopped.id,
                target,
                previous_generation,
                actor,
                8,
            )
            .await
            .unwrap();
        assert_eq!(stopped.state, WorkspaceState::Stopped);
        assert_eq!(stopped.generation, previous_generation + 1);
        assert!(stopped.scratch_volume_binding.is_none());
        assert_eq!(
            stopped.template.storage_policy.temporary_storage_gib,
            target
        );
        let persisted = database.get_workspace(stopped.id).await.unwrap();
        assert_eq!(
            persisted.template.storage_policy.temporary_storage_gib,
            target
        );
        let snapshot = database.export_snapshot(9).await.unwrap();
        let yaml = snapshot.tables["workspaces"][0]["template_snapshot_yaml"]
            .as_str()
            .unwrap();
        let document = WorkspaceTemplateDocument::parse(yaml).unwrap();
        assert_eq!(document.spec.storage_policy.temporary_storage_gib, target);
    }
}

#[tokio::test]
async fn reserves_job_atomically_and_replays_identical_requests() {
    let (database, stopped, actor) = stopped_workspace().await;
    let operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    let replay = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 8)
        .await
        .unwrap();
    assert_eq!(operation.id, replay.id);
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap().generation,
        stopped.generation + 1
    );
    assert!(database.storage_shrink_active(stopped.id).await.unwrap());
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'workspace_storage_shrink'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    let mut conflict = request(&stopped);
    conflict.home_gib = Some(19);
    assert!(matches!(
        database
            .enqueue_storage_shrink(stopped.id, conflict, actor, 9)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
}

#[tokio::test]
async fn active_operation_blocks_lifecycle_and_all_storage_mutations() {
    let (database, stopped, actor) = stopped_workspace().await;
    database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    let current = database.get_workspace(stopped.id).await.unwrap();
    for action in [
        WorkspaceAction::Start,
        WorkspaceAction::Stop,
        WorkspaceAction::Restart,
        WorkspaceAction::Delete,
    ] {
        assert!(matches!(
            database
                .request_workspace_action(stopped.id, action, actor, 8)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
    }
    assert!(matches!(
        database
            .update_stopped_workspace_temporary_storage(stopped.id, 8, current.generation, actor, 8)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert!(matches!(
        database
            .bind_workspace_home_volume(
                stopped.id,
                &binding("new-home", 20),
                current.generation,
                actor,
                8,
                false
            )
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert!(matches!(
        database
            .update_workspace_image(
                stopped.id,
                WorkspaceImageUpdate {
                    image: REPLACEMENT_IMAGE,
                    expected_generation: current.generation,
                    restart: false,
                    codex_daemon_uid: None
                },
                actor,
                8
            )
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
}

#[tokio::test]
async fn verified_swap_updates_both_bindings_and_sizes_in_one_transaction() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.home.verified = false;
    assert!(matches!(
        database
            .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
            .await,
        Err(StorageError::InvalidWorkspaceStorageShrink)
    ));
    assert_eq!(
        database
            .get_workspace(stopped.id)
            .await
            .unwrap()
            .template
            .resources
            .disk_gib,
        60
    );
    operation.home.verified = true;
    operation.phase = StorageShrinkPhase::Resuming;
    operation.switched = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let updated = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(updated.template.resources.disk_gib, 20);
    assert_eq!(updated.template.storage_policy.temporary_storage_gib, 8);
    assert_eq!(updated.home_volume_binding, operation.home.destination);
    assert_eq!(
        updated.scratch_volume_binding,
        operation.temporary.destination
    );
    assert_eq!(updated.state, WorkspaceState::Stopped);
    assert!(database.storage_shrink_active(stopped.id).await.unwrap());
}

#[tokio::test]
async fn failed_offline_copy_restores_source_bindings_and_releases_guard() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.phase = StorageShrinkPhase::Failed;
    operation.error = Some("checksum mismatch".to_owned());
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
        .await
        .unwrap();
    let restored = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(restored.home_volume_binding, operation.home.source);
    assert_eq!(restored.scratch_volume_binding, operation.temporary.source);
    assert_eq!(restored.template.resources.disk_gib, 60);
    assert_eq!(restored.state, WorkspaceState::Stopped);
    assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
    database
        .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 8)
        .await
        .unwrap();
}

#[tokio::test]
async fn confirmation_is_idempotent_and_reclaimed_state_releases_guard() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.phase = StorageShrinkPhase::Completed;
    operation.switched = true;
    operation.reclaimable = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let confirmed = database
        .confirm_storage_shrink(stopped.id, operation.id, actor, SHRINK_ACCESS, 8)
        .await
        .unwrap();
    assert_eq!(confirmed.phase, StorageShrinkPhase::Reclaiming);
    assert!(database.storage_shrink_active(stopped.id).await.unwrap());
    let replay = database
        .confirm_storage_shrink(stopped.id, operation.id, actor, SHRINK_ACCESS, 9)
        .await
        .unwrap();
    assert_eq!(replay.id, confirmed.id);
    operation.phase = StorageShrinkPhase::Reclaimed;
    operation.sources_retained = false;
    operation.reclaimable = false;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
    let reclaimed_replay = database
        .confirm_storage_shrink(stopped.id, operation.id, actor, SHRINK_ACCESS, 10)
        .await
        .unwrap();
    assert_eq!(reclaimed_replay.phase, StorageShrinkPhase::Reclaimed);
    database
        .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 10)
        .await
        .unwrap();
}

// A reclaimable operation recorded `resume` from the workspace state at
// enqueue time. After completion the user may have started or stopped the
// workspace, so confirmation must accept the current stable state instead of
// the recorded one.
async fn confirm_reclaim_follows_current_stable_state(
    database: Database,
    started_after_completion: bool,
) -> Database {
    let (database, stopped, actor) = stopped_workspace_in(database).await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    assert!(!operation.resume);
    // Mirror the persisted journal of an operation recorded while Ready.
    operation.resume = !started_after_completion;
    verified(&mut operation);
    operation.phase = StorageShrinkPhase::Completed;
    operation.switched = true;
    operation.reclaimable = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let expected_state = if started_after_completion {
        let starting = database
            .request_workspace_action(stopped.id, WorkspaceAction::Start, actor, 8)
            .await
            .unwrap();
        assert_eq!(starting.state, WorkspaceState::Starting);
        // A transitional state still conflicts and leaves the operation untouched.
        assert!(matches!(
            database
                .confirm_storage_shrink(stopped.id, operation.id, actor, SHRINK_ACCESS, 8)
                .await,
            Err(StorageError::WorkspaceStorageShrinkConflict)
        ));
        let blocked = database
            .latest_storage_shrink(stopped.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.phase, StorageShrinkPhase::Completed);
        assert!(blocked.reclaimable);
        assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
        let ready = database
            .record_workspace_observation(
                stopped.id,
                starting.generation,
                WorkspaceObservation::Ready,
                actor,
                9,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.state, WorkspaceState::Ready);
        WorkspaceState::Ready
    } else {
        WorkspaceState::Stopped
    };
    let confirmed = database
        .confirm_storage_shrink(stopped.id, operation.id, actor, SHRINK_ACCESS, 10)
        .await
        .unwrap();
    assert_eq!(confirmed.phase, StorageShrinkPhase::Reclaiming);
    assert_eq!(confirmed.resume, !started_after_completion);
    assert!(database.storage_shrink_active(stopped.id).await.unwrap());
    let before_reclaim = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(before_reclaim.state, expected_state);
    let mut reclaimed = confirmed.clone();
    reclaimed.phase = StorageShrinkPhase::Reclaimed;
    reclaimed.sources_retained = false;
    reclaimed.reclaimable = false;
    database
        .save_storage_shrink(&reclaimed, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    // Reclaiming the sources does not change the current workspace state.
    assert_eq!(
        database.get_workspace(stopped.id).await.unwrap(),
        before_reclaim
    );
    assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
    database
}

#[tokio::test]
async fn sqlite_confirm_reclaim_follows_current_stable_state() {
    for started_after_completion in [true, false] {
        let database = Database::connect("sqlite::memory:", "reclaim-sqlite".parse().unwrap())
            .await
            .unwrap();
        confirm_reclaim_follows_current_stable_state(database, started_after_completion).await;
    }
}

#[tokio::test]
async fn postgres_confirm_reclaim_follows_current_stable_state_when_configured() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    for started_after_completion in [true, false] {
        let schema = format!("mwc_reclaim_confirm_{}", Uuid::now_v7().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let mut scoped = url::Url::parse(&url).unwrap();
        scoped
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        let database = Database::connect(scoped.as_str(), "reclaim-pg".parse().unwrap())
            .await
            .unwrap();
        let Database::Postgres { pool, .. } =
            confirm_reclaim_follows_current_stable_state(database, started_after_completion).await
        else {
            unreachable!();
        };
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn snapshots_preserve_operation_and_explicit_scratch_binding() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.phase = StorageShrinkPhase::Stopping;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    let snapshot = database.export_snapshot(8).await.unwrap();
    assert_eq!(snapshot.tables["workspace_storage_shrinks"].len(), 1);
    assert!(snapshot.tables["workspaces"][0]["scratch_volume_binding_json"].is_string());
}

#[tokio::test]
async fn retained_backup_must_be_reclaimed_before_another_shrink() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.phase = StorageShrinkPhase::Completed;
    operation.switched = true;
    operation.reclaimable = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let current = database.get_workspace(stopped.id).await.unwrap();
    let next = StorageShrinkRequest {
        home_gib: Some(15),
        temporary_storage_gib: None,
        expected_generation: current.generation,
        reclaim_source: true,
        move_to: None,
        upgrade_scratch_runtime: false,
    };
    assert!(matches!(
        database
            .enqueue_storage_shrink(stopped.id, next, actor, 8)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
}

#[tokio::test]
async fn home_only_swap_preserves_retained_scratch_contents_and_capacity() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut home_only = request(&stopped);
    home_only.temporary_storage_gib = None;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, home_only, actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    operation.temporary.destination = None;
    operation.temporary.destination_volume = None;
    operation.temporary.verified = false;
    operation.phase = StorageShrinkPhase::Stopping;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Stopping)
        .await
        .unwrap();
    let stopping = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(stopping.scratch_volume_binding, operation.temporary.source);
    operation.phase = StorageShrinkPhase::Resuming;
    operation.switched = true;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    let switched = database.get_workspace(stopped.id).await.unwrap();
    assert_eq!(switched.scratch_volume_binding, operation.temporary.source);
    assert_eq!(switched.template.storage_policy.temporary_storage_gib, 10);
    assert_eq!(switched.home_volume_binding, operation.home.destination);
}

#[tokio::test]
async fn deletion_persists_missing_pv_identity_without_mutating_operation_state() {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, request(&stopped), actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    let captured_identity = operation.home.destination_volume.take().unwrap();
    operation.phase = StorageShrinkPhase::Failed;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Rollback)
        .await
        .unwrap();
    operation.home.destination_volume = Some(captured_identity.clone());
    assert!(matches!(
        database
            .save_storage_shrink_cleanup_identity(&operation)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    database
        .request_workspace_action(stopped.id, WorkspaceAction::Delete, actor, 8)
        .await
        .unwrap();
    database
        .save_storage_shrink_cleanup_identity(&operation)
        .await
        .unwrap();
    let persisted = database
        .latest_storage_shrink(stopped.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.home.destination_volume, Some(captured_identity));
    assert_eq!(persisted.phase, StorageShrinkPhase::Failed);
    assert!(!database.storage_shrink_active(stopped.id).await.unwrap());
    operation.home.destination.as_mut().unwrap().claim_uid = "foreign-uid".to_owned();
    assert!(matches!(
        database
            .save_storage_shrink_cleanup_identity(&operation)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
}

async fn retry_fixture(
    home: bool,
    temporary: bool,
    mutate: impl FnOnce(&mut StorageShrinkOperation),
) -> (Database, Workspace, StorageShrinkOperation, Uuid) {
    let (database, stopped, actor) = stopped_workspace().await;
    let mut selected = request(&stopped);
    if !home {
        selected.home_gib = None;
    }
    if !temporary {
        selected.temporary_storage_gib = None;
    }
    let mut operation = database
        .enqueue_storage_shrink(stopped.id, selected, actor, 7)
        .await
        .unwrap();
    verified(&mut operation);
    for volume in [&mut operation.home, &mut operation.temporary] {
        if volume.target_gib.is_none() {
            volume.destination = None;
            volume.destination_volume = None;
            volume.verified = false;
        }
    }
    operation.resume = true;
    operation.switched = true;
    operation.phase = StorageShrinkPhase::Resuming;
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Switch)
        .await
        .unwrap();
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::Resume)
        .await
        .unwrap();
    let ready = database
        .record_workspace_observation(
            stopped.id,
            database.get_workspace(stopped.id).await.unwrap().generation,
            WorkspaceObservation::Ready,
            actor,
            8,
        )
        .await
        .unwrap()
        .unwrap();
    operation.phase = StorageShrinkPhase::Failed;
    operation.error = Some("Kubernetes SendRequest during resume".to_owned());
    mutate(&mut operation);
    database
        .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
        .await
        .unwrap();
    complete_fixture_jobs(&database, 10).await;
    (database, ready, operation, actor)
}

async fn complete_fixture_jobs(database: &Database, now: i64) {
    while let Some(job) = database
        .claim_job("fixture", now, std::time::Duration::from_secs(60))
        .await
        .unwrap()
    {
        database.complete_job(job.id, "fixture", now).await.unwrap();
    }
}

async fn assert_retry_conflict_unchanged(
    database: &Database,
    workspace_id: Uuid,
    operation_id: Uuid,
    actor: Uuid,
) {
    let before = database.export_snapshot(20).await.unwrap();
    assert!(matches!(
        database
            .retry_storage_shrink_resume(workspace_id, operation_id, actor, SHRINK_ACCESS, 21)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    let after = database.export_snapshot(22).await.unwrap();
    assert_eq!(before.tables, after.tables);
}

#[tokio::test]
async fn retry_resumes_same_operation_without_rebinding_or_reclaiming() {
    for (home, temporary) in [(true, true), (true, false), (false, true)] {
        let (database, ready, operation, actor) = retry_fixture(home, temporary, |_| {}).await;
        let retried = database
            .retry_storage_shrink_resume(ready.id, operation.id, actor, SHRINK_ACCESS, 20)
            .await
            .unwrap();
        let mut expected = operation.clone();
        expected.phase = StorageShrinkPhase::Resuming;
        expected.error = None;
        expected.updated_at = 20;
        assert_eq!(
            serde_json::to_value(&retried).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        let mut expected_workspace = ready.clone();
        expected_workspace.generation += 1;
        expected_workspace.updated_at = 20;
        assert_eq!(
            database.get_workspace(ready.id).await.unwrap(),
            expected_workspace
        );
        assert!(database.storage_shrink_active(ready.id).await.unwrap());
        let snapshot = database.export_snapshot(20).await.unwrap();
        let pending: Vec<_> = snapshot.tables["jobs"]
            .iter()
            .filter(|job| job["status"] == "pending")
            .collect();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["kind"], "workspace_storage_shrink");
        let payload: serde_json::Value =
            serde_json::from_str(pending[0]["payload_json"].as_str().unwrap()).unwrap();
        assert_eq!(payload, serde_json::json!({"operation_id": operation.id}));
        let audit = snapshot.tables["audit_log"]
            .iter()
            .find(|entry| entry["action"] == "workspace.storage_shrink_resume_retried")
            .unwrap();
        assert_eq!(audit["actor_user_id"], actor.to_string());
        let metadata: serde_json::Value =
            serde_json::from_str(audit["metadata_json"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["operation_id"], operation.id.to_string());
        assert_eq!(metadata["prior_error"], operation.error.unwrap());
        assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
    }
}

#[tokio::test]
async fn retry_rejects_every_other_phase_and_wrong_operation_id() {
    for phase in [
        StorageShrinkPhase::Queued,
        StorageShrinkPhase::Stopping,
        StorageShrinkPhase::Measuring,
        StorageShrinkPhase::Copying,
        StorageShrinkPhase::Verifying,
        StorageShrinkPhase::Switching,
        StorageShrinkPhase::Resuming,
        StorageShrinkPhase::RollingBack,
        StorageShrinkPhase::Completed,
        StorageShrinkPhase::Reclaiming,
        StorageShrinkPhase::Reclaimed,
    ] {
        let (database, ready, operation, actor) =
            retry_fixture(true, true, |operation| operation.phase = phase).await;
        assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
    }
    let (database, ready, _, actor) = retry_fixture(true, true, |_| {}).await;
    assert_retry_conflict_unchanged(&database, ready.id, Uuid::now_v7(), actor).await;
}

#[tokio::test]
async fn retry_rejects_unsafe_flags_bindings_verification_and_volume_identities() {
    let mutations: &[fn(&mut StorageShrinkOperation)] = &[
        |operation| operation.switched = false,
        |operation| operation.sources_retained = false,
        |operation| operation.reclaimable = true,
        |operation| operation.resume = false,
        |operation| operation.request.reclaim_source = true,
        |operation| operation.home.verified = false,
        |operation| operation.temporary.verified = false,
        |operation| operation.home.source = None,
        |operation| operation.temporary.destination = None,
        |operation| operation.home.source.as_mut().unwrap().claim_uid.clear(),
        |operation| {
            operation.temporary.source.as_mut().unwrap().claim_uid = operation
                .temporary
                .destination
                .as_ref()
                .unwrap()
                .claim_uid
                .clone();
        },
        |operation| {
            operation.home.destination.as_mut().unwrap().claim_uid = "foreign-uid".to_owned();
        },
        |operation| {
            operation.home.destination.as_mut().unwrap().claim_name = "foreign-claim".to_owned();
        },
        |operation| {
            operation
                .temporary
                .destination
                .as_mut()
                .unwrap()
                .capacity_gib += 1
        },
        |operation| operation.home.source.as_mut().unwrap().namespace = "foreign".to_owned(),
        |operation| operation.home.destination.as_mut().unwrap().namespace = "foreign".to_owned(),
        |operation| operation.home.target_gib = Some(19),
        |operation| operation.request.temporary_storage_gib = None,
        |operation| operation.original_home_gib += 1,
        |operation| operation.home.source_volume = None,
        |operation| operation.temporary.destination_volume = None,
        |operation| {
            operation
                .home
                .source_volume
                .as_mut()
                .unwrap()
                .pv_uid
                .clear()
        },
        |operation| {
            operation
                .home
                .destination_volume
                .as_mut()
                .unwrap()
                .pv_name
                .clear()
        },
        |operation| {
            operation
                .home
                .source_volume
                .as_mut()
                .unwrap()
                .csi_driver
                .clear()
        },
        |operation| {
            operation
                .home
                .destination_volume
                .as_mut()
                .unwrap()
                .csi_volume_handle
                .clear()
        },
        |operation| {
            operation
                .home
                .source_volume
                .as_mut()
                .unwrap()
                .storage_class_name
                .clear()
        },
        |operation| {
            operation.home.source_volume.as_mut().unwrap().pv_uid = operation
                .home
                .destination_volume
                .as_ref()
                .unwrap()
                .pv_uid
                .clone();
        },
        |operation| {
            operation.home.source_volume.as_mut().unwrap().pv_name = operation
                .home
                .destination_volume
                .as_ref()
                .unwrap()
                .pv_name
                .clone();
        },
        |operation| {
            operation
                .home
                .source_volume
                .as_mut()
                .unwrap()
                .csi_volume_handle = operation
                .home
                .destination_volume
                .as_ref()
                .unwrap()
                .csi_volume_handle
                .clone();
        },
    ];
    for mutate in mutations {
        let (database, ready, operation, actor) = retry_fixture(true, true, mutate).await;
        assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
    }
}

#[tokio::test]
async fn retry_rejects_changes_to_unselected_volumes() {
    for home in [false, true] {
        for change_binding in [false, true] {
            let (database, ready, operation, actor) = retry_fixture(home, !home, |operation| {
                let unselected = if home {
                    &mut operation.temporary
                } else {
                    &mut operation.home
                };
                if change_binding {
                    unselected.source.as_mut().unwrap().claim_uid = "foreign-uid".to_owned();
                } else {
                    unselected.destination = Some(binding("unexpected-destination", 5));
                }
            })
            .await;
            assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
        }
    }
}

#[tokio::test]
async fn retry_rejects_not_ready_and_latest_or_active_competition() {
    let (database, ready, operation, actor) = retry_fixture(true, true, |_| {}).await;
    let stopping = database
        .request_workspace_action(ready.id, WorkspaceAction::Stop, actor, 11)
        .await
        .unwrap();
    assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
    database
        .record_workspace_observation(
            ready.id,
            stopping.generation,
            WorkspaceObservation::Stopped,
            actor,
            12,
        )
        .await
        .unwrap()
        .unwrap();
    assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;

    for created_at in [1, 11] {
        let (database, ready, operation, actor) = retry_fixture(true, true, |_| {}).await;
        database
            .enqueue_storage_shrink(
                ready.id,
                StorageShrinkRequest {
                    home_gib: Some(15),
                    temporary_storage_gib: None,
                    expected_generation: ready.generation,
                    reclaim_source: false,
                    move_to: None,
                    upgrade_scratch_runtime: false,
                },
                actor,
                created_at,
            )
            .await
            .unwrap();
        assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
    }
}

#[tokio::test]
async fn retry_rejects_pending_and_running_workspace_jobs() {
    for kind in ["workspace_storage_shrink", "reconcile_workspace"] {
        for running in [false, true] {
            let (database, ready, operation, actor) = retry_fixture(true, true, |_| {}).await;
            let job_id = database
                .enqueue_job(
                    crate::storage::NewJob {
                        kind: kind.to_owned(),
                        workspace_id: Some(ready.id),
                        payload: serde_json::json!({"operation_id": operation.id}),
                        available_at: 11,
                    },
                    11,
                )
                .await
                .unwrap();
            if running {
                let claimed = database
                    .claim_job("competitor", 11, std::time::Duration::from_secs(60))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(claimed.id, job_id);
            }
            assert_retry_conflict_unchanged(&database, ready.id, operation.id, actor).await;
        }
    }
}

#[tokio::test]
async fn retry_rolls_back_operation_activation_when_job_insert_fails() {
    let (database, ready, operation, actor) = retry_fixture(false, true, |_| {}).await;
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    sqlx::query("CREATE TRIGGER reject_retry_job BEFORE INSERT ON jobs WHEN NEW.kind = 'workspace_storage_shrink' BEGIN SELECT RAISE(ABORT, 'injected enqueue failure'); END")
        .execute(pool)
        .await
        .unwrap();
    let before = database.export_snapshot(20).await.unwrap();
    assert!(
        database
            .retry_storage_shrink_resume(ready.id, operation.id, actor, SHRINK_ACCESS, 21)
            .await
            .is_err()
    );
    assert_eq!(
        before.tables,
        database.export_snapshot(22).await.unwrap().tables
    );
}

#[tokio::test]
async fn failed_operation_still_cannot_confirm_and_retry_replays_by_idempotency() {
    let (database, ready, operation, actor) = retry_fixture(false, true, |_| {}).await;
    let before = database.export_snapshot(20).await.unwrap();
    assert!(matches!(
        database
            .confirm_storage_shrink(ready.id, operation.id, actor, SHRINK_ACCESS, 20)
            .await,
        Err(StorageError::WorkspaceStorageShrinkConflict)
    ));
    assert_eq!(
        before.tables,
        database.export_snapshot(20).await.unwrap().tables
    );
    let scope = format!("{actor}:workspace-storage-shrink-retry");
    assert_eq!(
        database
            .begin_idempotency(&scope, "retry-key", "retry-hash", 20, 100)
            .await
            .unwrap(),
        crate::storage::IdempotencyDecision::Reserved
    );
    let retried = database
        .retry_storage_shrink_resume(ready.id, operation.id, actor, SHRINK_ACCESS, 20)
        .await
        .unwrap();
    let json = serde_json::to_string(&retried).unwrap();
    database
        .finish_idempotency(&scope, "retry-key", "retry-hash", 202, &json)
        .await
        .unwrap();
    let before_replay = database.export_snapshot(21).await.unwrap();
    let replay = database
        .begin_idempotency(&scope, "retry-key", "retry-hash", 21, 100)
        .await
        .unwrap();
    assert_eq!(
        replay,
        crate::storage::IdempotencyDecision::Replay(crate::storage::IdempotencyReplay {
            status_code: 202,
            response_json: json,
        })
    );
    assert_eq!(
        before_replay.tables,
        database.export_snapshot(22).await.unwrap().tables
    );
    for other in [
        "workspace-storage-shrink",
        "workspace-storage-shrink-confirm",
    ] {
        assert_eq!(
            database
                .begin_idempotency(
                    &format!("{actor}:{other}"),
                    "retry-key",
                    "retry-hash",
                    22,
                    100
                )
                .await
                .unwrap(),
            crate::storage::IdempotencyDecision::Reserved
        );
    }
}
