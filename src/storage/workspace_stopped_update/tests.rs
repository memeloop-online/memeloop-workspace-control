use super::*;
use crate::{
    quota::Resources, templates::WorkspaceTemplateSpec, workspace_runtime::workspace_short_id_for,
    workspaces::AccessMode,
};

async fn stopped() -> (Database, Workspace, sqlx::SqlitePool) {
    let db = Database::connect("sqlite::memory:", "stopped-test".parse().unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite {
        pool,
        installation_id,
    } = &db
    else {
        unreachable!()
    };
    let scope = installation_id.as_str();
    let id = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let org = Uuid::now_v7();
    let mut spec = WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1000,
            memory_mib: 2048,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    spec.storage_policy.temporary_storage_gib = 10;
    let yaml = WorkspaceTemplateDocument::new("test", spec)
        .to_yaml()
        .unwrap();
    sqlx::query("INSERT INTO users (id, installation_id, display_name, token_hash, system_admin, disabled, created_at) VALUES ($1, $2, 'owner', 'test', 0, 0, 1)")
        .bind(owner.to_string()).bind(scope).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO organizations (id, installation_id, name, created_at) VALUES ($1, $2, 'org', 1)")
        .bind(org.to_string()).bind(scope).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO workspaces (id, installation_id, short_id, organization_id, owner_id, name, image, access_mode, state, cpu_millis, memory_mib, gpu_count, disk_gib, temporary_storage_gib, node_pool, generation, created_at, updated_at, template_snapshot_yaml)
        VALUES ($1, $2, $3, $4, $5, 'test', 'registry.example/workspace:1', 'internal', 'stopped', 1000, 2048, 0, 20, 10, 'default', 1, 1, 1, $6)")
        .bind(id.to_string()).bind(scope).bind(workspace_short_id_for(id))
        .bind(org.to_string()).bind(owner.to_string()).bind(yaml).execute(pool).await.unwrap();
    let workspace = db.get_workspace(id).await.unwrap();
    let pool = pool.clone();
    (db, workspace, pool)
}

#[tokio::test]
async fn updates_snapshot_and_capacity_columns_with_one_job_and_audit_per_change() {
    let (db, ws, pool) = stopped().await;
    let actor = ws.owner_id;
    let cpu = db
        .update_stopped_workspace_cpu_overcommit(ws.id, 3, 1, actor, 12)
        .await
        .unwrap();
    assert_eq!(cpu.template.cpu_overcommit_ratio, Some(3));
    let home = db
        .correct_stopped_workspace_home_capacity(ws.id, 24, 2, actor, 13, "uid")
        .await
        .unwrap();
    assert_eq!(home.template.resources.disk_gib, 24);
    let scratch = db
        .update_stopped_workspace_temporary_storage(ws.id, 15, 3, actor, 14)
        .await
        .unwrap();
    assert_eq!(scratch.template.storage_policy.temporary_storage_gib, 15);
    assert_eq!(scratch, db.get_workspace(ws.id).await.unwrap());
    let sizes: (i64, i64) =
        sqlx::query_as("SELECT disk_gib, temporary_storage_gib FROM workspaces")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sizes, (24, 15));
    let jobs: Vec<String> = sqlx::query_scalar("SELECT payload_json FROM jobs ORDER BY created_at")
        .fetch_all(&pool)
        .await
        .unwrap();
    let audits: Vec<(String, String)> =
        sqlx::query_as("SELECT action, metadata_json FROM audit_log ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!((jobs.len(), audits.len()), (3, 3));
    for (i, (reason, metadata)) in [
        ("cpu_overcommit_updated", json!({"previous_cpu_overcommit_ratio": null, "cpu_overcommit_ratio": 3, "generation": 2})),
        ("home_capacity_corrected", json!({"previous_disk_gib": 20, "disk_gib": 24, "claim_uid": "uid", "claim_name": format!("workspace-data-w-{}-0", ws.short_id), "generation": 3})),
        ("temporary_storage_updated", json!({"previous_temporary_storage_gib": 10, "temporary_storage_gib": 15, "generation": 4})),
    ].into_iter().enumerate() {
        assert_eq!(serde_json::from_str::<Value>(&jobs[i]).unwrap(), json!({"reason": reason, "generation": i + 2}));
        assert_eq!(audits[i].0, format!("workspace.{reason}"));
        assert_eq!(serde_json::from_str::<Value>(&audits[i].1).unwrap(), metadata);
    }
    let events: Vec<i64> = sqlx::query_scalar("SELECT created_at FROM events")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(events, [12]);
}

#[tokio::test]
async fn stale_generation_and_running_state_keep_operation_specific_conflicts() {
    let (db, ws, pool) = stopped().await;
    for generation in [0, 1] {
        if generation == 1 {
            sqlx::query("UPDATE workspaces SET state = 'ready'")
                .execute(&pool)
                .await
                .unwrap();
        }
        assert!(matches!(
            db.update_stopped_workspace_cpu_overcommit(ws.id, 2, generation, ws.owner_id, 2)
                .await,
            Err(StorageError::WorkspaceCpuOvercommitUpdateConflict)
        ));
        assert!(matches!(
            db.correct_stopped_workspace_home_capacity(
                ws.id,
                22,
                generation,
                ws.owner_id,
                2,
                "uid"
            )
            .await,
            Err(StorageError::WorkspaceHomePvcUpdateConflict)
        ));
        assert!(matches!(
            db.update_stopped_workspace_temporary_storage(ws.id, 12, generation, ws.owner_id, 2)
                .await,
            Err(StorageError::WorkspaceTemporaryStorageUpdateConflict)
        ));
    }
}

#[tokio::test]
async fn pending_growth_blocks_only_capacity_changes() {
    let (db, ws, pool) = stopped().await;
    sqlx::query("INSERT INTO jobs (id, installation_id, kind, workspace_id, payload_json, status, available_at, attempts, created_at, updated_at)
        VALUES ($1, $2, 'workspace_storage_growth', $3, '{}', 'pending', 1, 0, 1, 1)")
        .bind(Uuid::now_v7().to_string())
        .bind(db.installation_id().as_str())
        .bind(ws.id.to_string())
        .execute(&pool).await.unwrap();
    assert!(matches!(
        db.correct_stopped_workspace_home_capacity(ws.id, 24, 1, ws.owner_id, 2, "uid")
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    assert!(matches!(
        db.update_stopped_workspace_temporary_storage(ws.id, 15, 1, ws.owner_id, 2)
            .await,
        Err(StorageError::WorkspaceStorageGrowthConflict)
    ));
    db.update_stopped_workspace_cpu_overcommit(ws.id, 2, 1, ws.owner_id, 2)
        .await
        .unwrap();
}

#[tokio::test]
async fn event_failure_rolls_back_workspace_job_and_audit() {
    let (db, ws, pool) = stopped().await;
    sqlx::query("CREATE TRIGGER reject_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'reject event'); END")
        .execute(&pool).await.unwrap();
    assert!(matches!(
        db.update_stopped_workspace_cpu_overcommit(ws.id, 2, 1, ws.owner_id, 2)
            .await,
        Err(StorageError::Database(error)) if error.to_string().contains("reject event")
    ));
    assert_eq!(db.get_workspace(ws.id).await.unwrap(), ws);
    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT COUNT(*) FROM jobs), (SELECT COUNT(*) FROM audit_log)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(counts, (0, 0));
}
