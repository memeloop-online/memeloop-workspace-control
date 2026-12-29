use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, router},
    auth::ApiKeyScope,
    config::AppConfig,
    quota::Resources,
    storage::{CreateOrganization, CreateWorkspace, Database, IdempotencyDecision},
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::AccessMode,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "create-idempotency-admin-0000000000000000";
const MEMBER: &str = "create-idempotency-member-00000000000000";

async fn post(
    app: &Router,
    uri: &str,
    token: &str,
    key: &str,
    body: &Value,
) -> (StatusCode, Vec<u8>) {
    let request = Request::post(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    (
        response.status(),
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn counts(pool: &sqlx::SqlitePool, tables: &[&str]) -> Vec<i64> {
    let mut counts = Vec::new();
    for table in tables {
        counts.push(
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    counts
}

async fn verify_rollback(
    app: &Router,
    pool: &sqlx::SqlitePool,
    uri: &str,
    token: &str,
    body: &Value,
    tables: &[&str],
) -> Vec<i64> {
    let before = counts(pool, tables).await;
    // Simulate losing the reservation after all business and audit writes.
    sqlx::query("CREATE TRIGGER lose_finish BEFORE UPDATE OF status_code ON idempotency_keys BEGIN SELECT RAISE(IGNORE); END")
        .execute(pool).await.unwrap();
    let failed = post(app, uri, token, "retry", body).await;
    assert!(failed.0.is_server_error(), "{uri}: {failed:?}");
    sqlx::query("DROP TRIGGER lose_finish")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(counts(pool, tables).await, before, "{uri}");
    before
}

async fn verify_create(
    app: &Router,
    pool: &sqlx::SqlitePool,
    uri: &str,
    body: Value,
    tables: &[&str],
) -> Uuid {
    let before = verify_rollback(app, pool, uri, ADMIN, &body, tables).await;
    let (first, concurrent) = tokio::join!(
        post(app, uri, ADMIN, "retry", &body),
        post(app, uri, ADMIN, "retry", &body),
    );
    assert_eq!(first.0, StatusCode::CREATED, "{uri}: {first:?}");
    assert_eq!(concurrent, first, "{uri}");
    assert_eq!(post(app, uri, ADMIN, "retry", &body).await, first);
    assert_eq!(
        counts(pool, tables).await,
        before.iter().map(|n| n + 1).collect::<Vec<_>>(),
        "{uri}"
    );
    let response: Value = serde_json::from_slice(&first.1).unwrap();
    assert!(!response.to_string().contains(MEMBER));
    response["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn abandoned_conflict_is_claimed_again() {
    let db = Database::connect("sqlite::memory:", "claim-retry".parse().unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite { pool, .. } = &db else {
        unreachable!()
    };
    db.begin_idempotency("test", "key", "first", 1, 100)
        .await
        .unwrap();
    // Simulate zero inserted rows and the winner abandoning just before the lookup.
    sqlx::query(
        "CREATE TRIGGER abandon_once BEFORE INSERT ON idempotency_keys
        WHEN EXISTS (SELECT 1 FROM idempotency_keys WHERE request_hash = 'first')
        BEGIN DELETE FROM idempotency_keys WHERE request_hash = 'first'; SELECT RAISE(IGNORE); END",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        db.begin_idempotency("test", "key", "second", 2, 100)
            .await
            .unwrap(),
        IdempotencyDecision::Reserved
    );
    assert_eq!(
        db.begin_idempotency("test", "key", "second", 3, 100)
            .await
            .unwrap(),
        IdempotencyDecision::InProgress
    );
}

#[tokio::test]
async fn create_rolls_back_on_lost_reservation_and_replays_the_committed_response() {
    let db = Database::connect("sqlite::memory:", "create-retry".parse().unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite { pool, .. } = &db else {
        unreachable!()
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let admin = db
        .create_user_with_initial_key(
            "Admin",
            ADMIN,
            true,
            ApiKeyScope::initial_key_defaults(true),
            now + 3600,
            now,
        )
        .await
        .unwrap();
    let config = AppConfig {
        installation_id: db.installation_id().clone(),
        listen_address: "127.0.0.1:0".parse().unwrap(),
        database_url: "sqlite::memory:".into(),
        replica_count: 1,
        instance_id: "create-retry".into(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: Some("example.test".into()),
        prometheus_url: None,
        plugin_dir: None,
    };
    let app = router(Arc::new(AppState::new(config.clone(), db.clone())));
    let organization_id = verify_create(
        &app,
        pool,
        "/api/v1/organizations",
        json!({"name":"First", "owner_user_id":Uuid::nil()}),
        &[
            "organizations",
            "organization_memberships",
            "audit_log",
            "idempotency_keys",
        ],
    )
    .await;
    let member = verify_create(
        &app,
        pool,
        "/api/v1/admin/users",
        json!({
            "display_name": "Member",
            "token": MEMBER,
            "organization_id": organization_id,
            "organization_role": "member"
        }),
        &[
            "users",
            "user_api_keys",
            "organization_memberships",
            "audit_log",
            "idempotency_keys",
        ],
    )
    .await;
    let image = "registry.example/workspace:1";
    db.upsert_image_policy(image, true, now).await.unwrap();
    let mut document = WorkspaceTemplateDocument::new(
        "Retry",
        WorkspaceTemplateSpec::standard(
            image,
            AccessMode::Internal,
            Resources {
                cpu_millis: 500,
                memory_mib: 512,
                gpu_count: 0,
                disk_gib: 5,
            },
        ),
    );
    let yaml = document.to_yaml().unwrap();
    let template = json!({"organization_id":organization_id,"yaml":yaml});
    let template_id = verify_create(
        &app,
        pool,
        "/api/v1/templates",
        template.clone(),
        &["workspace_templates", "audit_log", "idempotency_keys"],
    )
    .await;
    assert_eq!(
        post(&app, "/api/v1/templates", MEMBER, "retry", &template)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    document.metadata.name = "Privileged".into();
    document.spec.cluster_access = true;
    let privileged = json!({"organization_id":organization_id,"yaml":document.to_yaml().unwrap()});
    let path = "/api/v1/templates";
    let original = post(&app, path, ADMIN, "privileged", &privileged).await;
    assert_eq!(original.0, StatusCode::CREATED);
    let mut restricted = AppState::new(config, db.clone());
    restricted.set_workspace_cluster_access(false);
    let restricted = router(Arc::new(restricted));
    assert_eq!(
        post(&restricted, path, ADMIN, "privileged", &privileged).await,
        original
    );
    assert_eq!(
        post(&restricted, path, ADMIN, "new", &privileged).await.0,
        StatusCode::BAD_REQUEST
    );
    let workspace = db
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: admin.user_id,
                name: "retry".into(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            now,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE workspaces SET state = 'ready' WHERE id = ?1")
        .bind(workspace.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    let uri = format!("/api/v1/workspaces/{}/port-mappings", workspace.id);
    let mapping = json!({"internal_port":3000});
    let id = verify_create(
        &app,
        pool,
        &uri,
        mapping.clone(),
        &[
            "workspace_port_mappings",
            "workspace_port_subdomain_claims",
            "jobs",
            "audit_log",
            "idempotency_keys",
        ],
    )
    .await;
    let tables = [
        "workspace_port_mappings",
        "workspace_port_subdomain_claims",
        "jobs",
        "audit_log",
        "idempotency_keys",
    ];
    let mut expected = verify_rollback(&app, pool, &uri, MEMBER, &mapping, &tables).await;
    let existing = post(&app, &uri, MEMBER, "retry", &mapping).await;
    assert_eq!(existing.0, StatusCode::CREATED);
    assert_eq!(
        serde_json::from_slice::<Value>(&existing.1).unwrap()["id"],
        json!(id)
    );
    assert_eq!(post(&app, &uri, MEMBER, "retry", &mapping).await, existing);
    // A distinct actor gets one audit and replay entry, not a second route job.
    expected[3] += 1;
    expected[4] += 1;
    assert_eq!(counts(pool, &tables).await, expected);
    assert_eq!(
        post(&app, &uri, ADMIN, "retry", &json!({"internal_port":3001}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE workspaces SET state = 'stopped' WHERE id = ?1")
        .bind(workspace.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(post(&app, &uri, MEMBER, "retry", &mapping).await, existing);
    // Changing the organization changes the request hash for the same system admin.
    let other = db
        .create_organization(
            CreateOrganization {
                name: "Other".into(),
                owner_user_id: member,
            },
            now,
        )
        .await
        .unwrap();
    let other_template = json!({"organization_id":other.id, "yaml":yaml});
    assert_eq!(
        post(&app, "/api/v1/templates", ADMIN, "retry", &other_template)
            .await
            .0,
        StatusCode::CONFLICT
    );
    // Admin membership in Other cannot authorize replay after losing access to First.
    sqlx::query("DELETE FROM organization_memberships WHERE user_id = ?1 AND organization_id = ?2")
        .bind(member.to_string())
        .bind(organization_id.to_string())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        post(&app, &uri, MEMBER, "retry", &mapping).await.0,
        StatusCode::FORBIDDEN
    );
}
