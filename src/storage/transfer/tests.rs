use std::time::Duration;

use super::{
    Database, DatabaseSnapshot, validate_snapshot_row_installations, workspace_rows::validate,
};
use crate::{config::InstallationId, storage::NewJob, workspace_runtime::workspace_short_id_for};
use uuid::Uuid;

async fn job_snapshot() -> DatabaseSnapshot {
    let db = Database::connect("sqlite::memory:", "snapshot-test".parse().unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    for (kind, available_at) in [
        ("failed", 1),
        ("completed", 2),
        ("running", 3),
        ("pending", 4),
    ] {
        db.enqueue_job(
            NewJob {
                kind: kind.into(),
                workspace_id: None,
                payload: serde_json::json!({"original": kind}),
                available_at,
            },
            1,
        )
        .await
        .unwrap();
    }
    let lease = Duration::from_secs(60);
    let failed = db.claim_job("source", 3, lease).await.unwrap().unwrap();
    db.fail_job(failed.id, "source", 3).await.unwrap();
    let completed = db.claim_job("source", 3, lease).await.unwrap().unwrap();
    db.complete_job(completed.id, "source", 3).await.unwrap();
    db.claim_job("source", 3, lease).await.unwrap().unwrap();
    db.export_snapshot(3).await.unwrap()
}

#[tokio::test]
async fn sqlite_snapshot_requeues_only_running_jobs_and_preserves_failures() {
    let snapshot = job_snapshot().await;
    let jobs = &snapshot.tables["jobs"];
    assert_eq!(jobs.len(), 3);
    for (kind, status, attempts) in [
        ("pending", "pending", 0),
        ("running", "pending", 1),
        ("failed", "failed", 1),
    ] {
        let job = jobs.iter().find(|job| job["kind"] == kind).unwrap();
        assert_eq!(job["status"], status);
        assert_eq!(job["attempts"], attempts);
        assert!(job["lease_owner"].is_null());
        assert!(job["lease_expires_at"].is_null());
    }
}

#[tokio::test]
async fn postgres_import_preserves_failed_jobs_without_making_them_claimable() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL snapshot test: MWC_TEST_POSTGRES_URL is not set");
        return;
    };
    let snapshot = job_snapshot().await;
    let schema = format!("mwc_snapshot_jobs_{}", Uuid::now_v7().simple());
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let db = Database::connect(scoped.as_str(), snapshot.installation_id.parse().unwrap())
        .await
        .unwrap();
    let Database::Postgres { pool, .. } = &db else {
        unreachable!()
    };
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    db.import_snapshot(&snapshot).await.unwrap();
    let failed: (String, i64) =
        sqlx::query_as("SELECT status, attempts FROM jobs WHERE kind = 'failed'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(failed, ("failed".to_owned(), 1));
    let lease = Duration::from_secs(60);
    for (now, kind) in [(3, "running"), (4, "pending")] {
        let job = db.claim_job("target", now, lease).await.unwrap().unwrap();
        assert_eq!(job.payload["original"], kind);
        assert!(db.claim_job("target", now, lease).await.unwrap().is_none());
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool)
        .await
        .unwrap();
}

#[test]
fn workspace_short_identity_is_validated_before_import() {
    let installation: InstallationId = "snapshot-test".parse().unwrap();
    let id = Uuid::parse_str("018f0000-0000-7000-8000-000000000001").unwrap();
    let short_id = workspace_short_id_for(id);
    let mut rows = vec![serde_json::json!({
        "id": id, "installation_id": installation.as_str(), "short_id": short_id,
        "organization_id": id, "owner_id": id, "name": "test", "template_id": id,
        "image": "example/dev:1", "access_mode": "internal", "state": "stopped",
        "cpu_millis": 1000, "memory_mib": 1024, "gpu_count": 0, "disk_gib": 10,
        "temporary_storage_gib": 22, "node_pool": "default", "node_name": null,
        "generation": 1, "created_at": 1, "updated_at": 1, "deleted_at": null,
        "template_snapshot_yaml": "", "home_pvc_name": null,
        "home_pvc_uid": null, "home_pvc_capacity_gib": null, "home_pvc_namespace": null, "scratch_volume_binding_json": null
    })];
    assert!(validate(&rows, &installation).is_ok());
    rows[0]["short_id"] = serde_json::json!(format!("{short_id}0"));
    assert!(validate(&rows, &installation).is_err());
}

#[test]
fn imported_rows_must_belong_to_the_snapshot_installation() {
    let installation: InstallationId = "snapshot-test".parse().unwrap();
    let rows = vec![serde_json::json!({"installation_id": "other-installation"})];
    assert!(validate_snapshot_row_installations("users", &rows, &installation).is_err());
}
