use sqlx::Row;

use crate::{
    quota::Resources,
    storage::{CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, PutNodePool},
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::{AccessMode, ResolvedPlacement, WorkspaceAction, WorkspaceObservation},
};

use super::*;

const OLD_IMAGE: &str = "registry.example/workspace@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_IMAGE: &str = "registry.example/workspace@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NEW_POOL: &str = "haixia";

#[test]
fn live_pool_requires_actual_labels_and_preserves_manual_selection() {
    let labels = BTreeMap::from([
        ("kubernetes.io/hostname".into(), "node-a".into()),
        ("zone".into(), "east".into()),
    ]);
    let mut placement = ResolvedPlacement {
        required_hosts: vec!["node-a".into(), "node-b".into()],
        preferred_hosts: vec!["node-b".into()],
        selector: BTreeMap::from([("zone".into(), "west".into())]),
    };
    let manual = ["node-a".to_owned()];
    let mut choice = WorkspacePlacementChoice {
        node_pool: Some(NEW_POOL),
        node_name: Some("node-a"),
        manual_only_nodes: &manual,
    };
    let check =
        |pool: &ResolvedPlacement, choice| ensure_compatible(pool, choice, &[], Some(&labels));
    assert!(matches!(
        check(&placement, choice),
        Err(StorageError::WorkspaceNodeNotAllowed)
    ));
    placement.selector.insert("zone".into(), "east".into());
    check(&placement, choice).unwrap();
    choice.node_name = Some("node-b");
    assert!(check(&placement, choice).is_err());
    choice.node_name = None;
    assert!(check(&placement, choice).is_err());
    choice.manual_only_nodes = &[];
    check(&placement, choice).unwrap();
    placement.required_hosts.remove(0);
    assert!(check(&placement, choice).is_err());
}

#[test]
fn live_pool_change_cannot_be_applied_by_an_older_reconcile() {
    ensure_no_pending_apply(vec![
        r#"{"runtime_observation":true}"#.into(),
        r#"{"reason":"injection_changed"}"#.into(),
    ])
    .unwrap();
    assert!(matches!(
        ensure_no_pending_apply(vec![r#"{"generation":1}"#.into()]),
        Err(StorageError::WorkspacePlacementUpdateConflict)
    ));
}

fn update(
    expected_generation: u64,
    actor_user_id: Uuid,
    now: i64,
) -> WorkspacePlacementUpdate<'static> {
    WorkspacePlacementUpdate {
        node_pool: Some(NEW_POOL),
        node_name: None,
        expected_generation,
        actor_user_id,
        now,
        storage_affinities: &[],
    }
}

async fn stopped_workspace() -> (Database, Workspace, Uuid) {
    stopped_workspace_with_manual_nodes(&[]).await
}

async fn stopped_workspace_with_manual_nodes(
    manual_nodes: &[String],
) -> (Database, Workspace, Uuid) {
    let database = Database::connect("sqlite::memory:", "placement-update".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy(OLD_IMAGE, true, 1)
        .await
        .unwrap();
    database
        .put_node_pool(
            NEW_POOL,
            &PutNodePool {
                display_name: "Haixia".to_owned(),
                placement: ResolvedPlacement {
                    required_hosts: vec!["haixia".to_owned()],
                    ..Default::default()
                },
                enabled: true,
            },
            1,
        )
        .await
        .unwrap();
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            "placement-update-admin-000000000000000000",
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
                name: "Placement update".to_owned(),
                owner_user_id: admin.user_id,
            },
            2,
        )
        .await
        .unwrap();
    let yaml = WorkspaceTemplateDocument::new(
        "Placement update",
        WorkspaceTemplateSpec::standard(
            OLD_IMAGE,
            AccessMode::Internal,
            Resources {
                cpu_millis: 1_000,
                memory_mib: 2_048,
                gpu_count: 0,
                disk_gib: 20,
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
                name: "Stopped placement update".to_owned(),
                template_id: template.id,
                resources: None,
                temporary_storage_gib: None,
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

async fn allow_new_pool(database: &Database, workspace: &Workspace) {
    let template = database
        .get_workspace_template(workspace.template_id.unwrap())
        .await
        .unwrap();
    let mut document = WorkspaceTemplateDocument::parse(&template.yaml).unwrap();
    document
        .spec
        .placement
        .allowed_node_pools
        .push(NEW_POOL.to_owned());
    document.spec.image = NEW_IMAGE.to_owned();
    document.spec.resources.disk_gib = 40;
    database
        .replace_workspace_template(
            template.id,
            &template.yaml,
            &document.to_yaml().unwrap(),
            true,
            7,
        )
        .await
        .unwrap();
}

async fn snapshot(database: &Database, workspace: &Workspace) -> WorkspaceTemplateDocument {
    let Database::Sqlite {
        pool,
        installation_id,
    } = database
    else {
        unreachable!();
    };
    let yaml: String = sqlx::query_scalar(
        "SELECT template_snapshot_yaml FROM workspaces WHERE installation_id = ?1 AND id = ?2",
    )
    .bind(installation_id.as_str())
    .bind(workspace.id.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    WorkspaceTemplateDocument::parse(&yaml).unwrap()
}

#[tokio::test]
async fn newly_allowed_pool_updates_snapshot_policy_only_and_records_side_effects() {
    let (database, stopped, admin) = stopped_workspace().await;
    let original = snapshot(&database, &stopped).await;
    assert_eq!(original.spec.placement.allowed_node_pools, vec!["default"]);
    allow_new_pool(&database, &stopped).await;
    let updated = database
        .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 8))
        .await
        .unwrap();
    assert_eq!(updated.node_pool, NEW_POOL);
    assert_eq!(updated.generation, stopped.generation + 1);
    assert_eq!(updated.state, WorkspaceState::Stopped);
    assert!(
        updated
            .template
            .placement
            .allowed_node_pools
            .contains(&NEW_POOL.to_owned())
    );
    let persisted = snapshot(&database, &updated).await;
    assert_eq!(persisted.spec.placement, updated.template.placement);
    let mut expected = original;
    expected.spec.placement = persisted.spec.placement.clone();
    assert_eq!(persisted, expected);
    assert_eq!(updated.template.image, OLD_IMAGE);
    assert_eq!(updated.template.resources.disk_gib, 20);

    let Database::Sqlite {
        pool,
        installation_id,
    } = &database
    else {
        unreachable!();
    };
    let row = sqlx::query(
        "SELECT node_pool, generation FROM workspaces WHERE installation_id = ?1 AND id = ?2",
    )
    .bind(installation_id.as_str())
    .bind(updated.id.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("node_pool").unwrap(), NEW_POOL);
    assert_eq!(
        row.try_get::<i64, _>("generation").unwrap(),
        updated.generation as i64
    );
    let events = database
        .list_events(updated.organization_id, Some(updated.id), 20)
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "workspace.placement_updated")
    );
    let job_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM jobs WHERE installation_id = ?1 AND workspace_id = ?2 AND kind = 'reconcile_workspace' ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(installation_id.as_str())
    .bind(updated.id.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&job_payload).unwrap()["reason"],
        "placement_updated"
    );
    let audit_action: String = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE installation_id = ?1 AND workspace_id = ?2 ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(installation_id.as_str())
    .bind(updated.id.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(audit_action, "workspace.placement_updated");
}

#[tokio::test]
async fn rejects_not_allowed_disabled_and_stale_without_snapshot_change() {
    let (database, stopped, admin) = stopped_workspace().await;
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 8))
            .await,
        Err(StorageError::NodePoolNotAllowed)
    ));
    allow_new_pool(&database, &stopped).await;
    let template_id = stopped.template_id.unwrap();
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!("SQLite test fixture");
    };
    sqlx::query("UPDATE workspace_templates SET enabled = 0 WHERE id = ?1")
        .bind(template_id.to_string())
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 9))
            .await,
        Err(StorageError::TemplateNotFound)
    ));
    sqlx::query("UPDATE workspace_templates SET enabled = 1 WHERE id = ?1")
        .bind(template_id.to_string())
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(
        database
            .update_stopped_workspace_placement(
                stopped.id,
                update(stopped.generation + 1, admin, 11),
            )
            .await,
        Err(StorageError::WorkspacePlacementUpdateConflict)
    ));
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), stopped);
    assert_eq!(
        snapshot(&database, &stopped)
            .await
            .spec
            .placement
            .allowed_node_pools,
        vec!["default"]
    );
}

#[tokio::test]
async fn rejects_template_from_another_organization() {
    let (database, stopped, admin) = stopped_workspace().await;
    allow_new_pool(&database, &stopped).await;
    let other = database
        .create_organization(
            CreateOrganization {
                name: "Other organization".to_owned(),
                owner_user_id: admin,
            },
            8,
        )
        .await
        .unwrap();
    let Database::Sqlite {
        pool,
        installation_id,
    } = &database
    else {
        unreachable!();
    };
    sqlx::query("UPDATE workspace_templates SET organization_id = ?1 WHERE installation_id = ?2 AND id = ?3")
        .bind(other.id.to_string())
        .bind(installation_id.as_str())
        .bind(stopped.template_id.unwrap().to_string())
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 9))
            .await,
        Err(StorageError::TemplateNotFound)
    ));
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), stopped);
}

#[tokio::test]
async fn rejects_missing_template_reference_and_disabled_target_pool() {
    let (database, stopped, admin) = stopped_workspace().await;
    allow_new_pool(&database, &stopped).await;
    database
        .put_node_pool(
            NEW_POOL,
            &PutNodePool {
                display_name: "Haixia".to_owned(),
                placement: ResolvedPlacement::default(),
                enabled: false,
            },
            8,
        )
        .await
        .unwrap();
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 9))
            .await,
        Err(StorageError::NodePoolUnavailable)
    ));
    let Database::Sqlite {
        pool,
        installation_id,
    } = &database
    else {
        unreachable!();
    };
    sqlx::query("UPDATE workspaces SET template_id = NULL WHERE installation_id = ?1 AND id = ?2")
        .bind(installation_id.as_str())
        .bind(stopped.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, update(stopped.generation, admin, 10))
            .await,
        Err(StorageError::TemplateNotFound)
    ));
    assert_eq!(
        snapshot(&database, &stopped)
            .await
            .spec
            .placement
            .allowed_node_pools,
        vec!["default"]
    );
}

#[tokio::test]
async fn bound_storage_requires_a_compatible_pool_or_explicit_node() {
    let manual_nodes = ["haixia".to_owned()];
    let (database, stopped, admin) = stopped_workspace_with_manual_nodes(&manual_nodes).await;
    allow_new_pool(&database, &stopped).await;
    let affinities = [serde_json::from_value(serde_json::json!({
        "nodeSelectorTerms": [{"matchExpressions": [
            {"key": "topology.topolvm.io/node", "operator": "In", "values": ["haixia"]}
        ]}]
    }))
    .unwrap()];
    let mut edit = update(stopped.generation, admin, 8);
    edit.storage_affinities = &affinities;
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, edit)
            .await,
        Err(StorageError::WorkspaceNodeSelectionRequired)
    ));
    edit.node_name = Some("haixia");
    let updated = database
        .update_stopped_workspace_placement(stopped.id, edit)
        .await
        .unwrap();
    assert_eq!(updated.node_name.as_deref(), Some("haixia"));
    assert_eq!(updated.template.automatic_excluded_hosts, manual_nodes);
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), updated);

    let mut automatic = update(updated.generation, admin, 9);
    automatic.node_pool = None;
    automatic.storage_affinities = &affinities;
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, automatic)
            .await,
        Err(StorageError::WorkspaceStoragePlacementConflict)
    ));
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), updated);
}

#[tokio::test]
async fn placement_must_match_a_bound_volume_topology_term() {
    let (database, stopped, admin) = stopped_workspace().await;
    allow_new_pool(&database, &stopped).await;
    database
        .put_node_pool(
            NEW_POOL,
            &PutNodePool {
                display_name: "Haixia".to_owned(),
                placement: ResolvedPlacement {
                    selector: BTreeMap::from([(
                        "topology.kubernetes.io/zone".to_owned(),
                        "west".to_owned(),
                    )]),
                    required_hosts: vec!["haixia".to_owned()],
                    ..Default::default()
                },
                enabled: true,
            },
            8,
        )
        .await
        .unwrap();
    let mut affinities = [serde_json::from_value::<NodeSelector>(serde_json::json!({
        "nodeSelectorTerms": [{"matchExpressions": [
            {"key": "topology.kubernetes.io/zone", "operator": "In", "values": ["east"]}
        ]}]
    }))
    .unwrap()];
    let mut rejected = update(stopped.generation, admin, 9);
    rejected.storage_affinities = &affinities;
    assert!(matches!(
        database
            .update_stopped_workspace_placement(stopped.id, rejected)
            .await,
        Err(StorageError::WorkspaceStoragePlacementConflict)
    ));
    assert_eq!(database.get_workspace(stopped.id).await.unwrap(), stopped);

    // A different OR term without a conflicting exact label remains possible.
    affinities[0].node_selector_terms.push(
        serde_json::from_value(serde_json::json!({
            "matchExpressions": [
                {"key": "topology.topolvm.io/node", "operator": "In", "values": ["haixia"]},
                {"key": "storage.example/disk", "operator": "In", "values": ["fast"]}
            ]
        }))
        .unwrap(),
    );
    let mut accepted = update(stopped.generation, admin, 10);
    accepted.storage_affinities = &affinities;
    assert_eq!(
        database
            .update_stopped_workspace_placement(stopped.id, accepted)
            .await
            .unwrap()
            .node_pool,
        NEW_POOL
    );
}

#[test]
fn bound_storage_exclusion_respects_an_explicit_hostname() {
    let placement = ResolvedPlacement {
        required_hosts: vec!["haixia".to_owned(), "chenhouse".to_owned()],
        ..Default::default()
    };
    let affinities = [serde_json::from_value(serde_json::json!({
        "nodeSelectorTerms": [
            {"matchExpressions": [
                {"key": "kubernetes.io/hostname", "operator": "NotIn", "values": ["haixia"]}
            ]},
            {"matchExpressions": [
                {"key": "kubernetes.io/hostname", "operator": "In", "values": ["chenhouse"]}
            ]}
        ]
    }))
    .unwrap()];
    let mut choice = WorkspacePlacementChoice {
        node_name: Some("haixia"),
        ..Default::default()
    };
    assert!(matches!(
        ensure_storage_can_follow(&placement, choice, &affinities),
        Err(StorageError::WorkspaceStoragePlacementConflict)
    ));
    for node in [Some("chenhouse"), None] {
        choice.node_name = node;
        assert!(ensure_storage_can_follow(&placement, choice, &affinities).is_ok());
    }
}

#[test]
fn automatic_node_must_be_compatible_with_all_bound_volumes() {
    let placement = ResolvedPlacement {
        required_hosts: vec!["haixia".to_owned(), "chenhouse".to_owned()],
        ..Default::default()
    };
    let excludes = |host: &str| {
        serde_json::from_value(serde_json::json!({
            "nodeSelectorTerms": [{"matchExpressions": [
                {"key": "kubernetes.io/hostname", "operator": "NotIn", "values": [host]}
            ]}]
        }))
        .unwrap()
    };
    let volumes = [excludes("haixia"), excludes("chenhouse")];
    let manual = ["chenhouse".to_owned()];
    let mut choice = WorkspacePlacementChoice {
        manual_only_nodes: &manual,
        ..Default::default()
    };
    assert!(matches!(
        ensure_storage_can_follow(&placement, choice, &volumes[..1]),
        Err(StorageError::WorkspaceStoragePlacementConflict)
    ));
    choice.manual_only_nodes = &[];
    assert!(ensure_storage_can_follow(&placement, choice, &volumes[..1]).is_ok());

    assert!(matches!(
        ensure_storage_can_follow(&placement, choice, &volumes),
        Err(StorageError::WorkspaceStoragePlacementConflict)
    ));
    assert!(ensure_storage_can_follow(&ResolvedPlacement::default(), choice, &volumes).is_ok());
}
