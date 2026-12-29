use std::{
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, router},
    auth::{ApiKeyScope, Role},
    config::{AppConfig, InstallationId},
    storage::{CreateOrganization, Database, StorageError},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const PRIMARY_TOKEN: &str = "settings-primary-token-0000000000000000000000";
const OTHER_TOKEN: &str = "settings-other-token-000000000000000000000000";
const PNG_AVATAR: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

async fn app() -> (Router, Database) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let installation_id: InstallationId = "settings-api".parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id.clone())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .create_user_with_initial_key(
            "Primary User",
            PRIMARY_TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            now + 3_600,
            now,
        )
        .await
        .unwrap();
    database
        .create_user_with_initial_key(
            "Other User",
            OTHER_TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            now + 3_600,
            now,
        )
        .await
        .unwrap();
    (app_for(database.clone(), installation_id), database)
}

fn app_for(database: Database, installation_id: InstallationId) -> Router {
    let config = AppConfig {
        installation_id,
        listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 1,
        instance_id: "test".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url: None,
        plugin_dir: None,
    };
    router(Arc::new(AppState::new(config, database)))
}

#[tokio::test]
async fn profile_and_admin_share_unicode_name_limits_and_avatar_edits_preserve_names() {
    let (app, db) = app().await;
    let now = unix_timestamp();
    let name = "🦀".repeat(120);
    let token = "profile-unicode-token-0000000000000000000000";
    let user = db
        .create_user_with_initial_key(
            &format!("  {name}  "),
            token,
            false,
            ApiKeyScope::initial_key_defaults(false),
            now + 3600,
            now,
        )
        .await
        .unwrap();
    assert_eq!(user.display_name, name);
    let update = |body| {
        app.clone().oneshot(request(
            Method::PUT,
            "/api/v1/me/profile",
            token,
            Some(body),
        ))
    };
    // Another editor renames the account after the avatar editor loads it.
    let renamed_by_admin = "名".repeat(120);
    db.update_user(user.user_id, Some(&renamed_by_admin), None, None)
        .await
        .unwrap();
    let uploaded = json_response(
        update(json!({"avatar_url": PNG_AVATAR})).await.unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(uploaded["display_name"], renamed_by_admin);
    assert_eq!(uploaded["avatar_url"], PNG_AVATAR);
    for invalid in [" ".to_owned(), "a\nb".to_owned(), "界".repeat(121)] {
        assert!(matches!(
            db.create_user_with_initial_key(
                &invalid,
                "invalid-profile-token-0000000000000000000000",
                false,
                ApiKeyScope::initial_key_defaults(false),
                now + 3600,
                now,
            )
            .await,
            Err(StorageError::InvalidUserProfile)
        ));
        assert!(matches!(
            db.update_user(user.user_id, Some(&invalid), None, None)
                .await,
            Err(StorageError::InvalidUserProfile)
        ));
        assert_eq!(
            update(json!({"display_name": invalid}))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let renamed = json_response(
        update(json!({"display_name": "界".repeat(120)}))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(renamed["avatar_url"], PNG_AVATAR);
    let cleared = json_response(
        update(json!({"avatar_url": null})).await.unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(cleared["display_name"], "界".repeat(120));
    assert!(
        cleared["avatar_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/svg+xml;base64,")
    );
}

#[tokio::test]
async fn member_management_requires_target_role_scope_and_unrestricted_key() {
    let (app, db) = app().await;
    let now = unix_timestamp();
    let actor = db.authenticate(PRIMARY_TOKEN).await.unwrap().unwrap();
    let other = db.authenticate(OTHER_TOKEN).await.unwrap().unwrap();
    let create = |name: &str, owner_user_id| {
        db.create_organization(
            CreateOrganization {
                name: name.to_owned(),
                owner_user_id,
            },
            now,
        )
    };
    let managed = create("Managed", actor.user_id).await.unwrap();
    let joined = create("Joined", other.user_id).await.unwrap();
    let outside = create("Outside", other.user_id).await.unwrap();
    db.upsert_membership(joined.id, actor.user_id, Role::Member, now)
        .await
        .unwrap();
    let issue = |templates| {
        db.create_api_key(
            actor.user_id,
            "Members",
            vec![ApiKeyScope::ManageMembers],
            Some(now + 3600),
            templates,
            now,
        )
    };
    let full = issue(None).await.unwrap();
    let restricted = issue(Some(vec![uuid::Uuid::now_v7()])).await.unwrap();
    for (org, token, expected) in [
        (managed.id, full.token.as_str(), StatusCode::OK),
        (joined.id, full.token.as_str(), StatusCode::FORBIDDEN),
        (outside.id, full.token.as_str(), StatusCode::FORBIDDEN),
        (managed.id, PRIMARY_TOKEN, StatusCode::FORBIDDEN),
        (managed.id, restricted.token.as_str(), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/api/v1/organizations/{org}/members"),
                token,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let page = json_response(
        app.oneshot(request(
            Method::GET,
            "/api/v1/organizations",
            PRIMARY_TOKEN,
            None,
        ))
        .await
        .unwrap(),
        StatusCode::OK,
    )
    .await;
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for id in [managed.id, joined.id] {
        assert!(items.iter().any(|item| item["id"] == id.to_string()));
    }
}

#[tokio::test]
async fn profile_is_self_scoped_persistent_and_uses_a_stable_generated_avatar() {
    let (app, _) = app().await;
    let initial = json_response(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/api/v1/me/profile",
                PRIMARY_TOKEN,
                None,
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(initial["display_name"], "Primary User");
    let generated = initial["avatar_url"].as_str().unwrap();
    assert!(generated.starts_with("data:image/svg+xml;base64,"));

    let updated = json_response(
        app.clone()
            .oneshot(request(
                Method::PUT,
                "/api/v1/me/profile",
                PRIMARY_TOKEN,
                Some(json!({
                    "display_name": "  主要用户  ",
                    "avatar_url": generated
                })),
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(updated["display_name"], "主要用户");
    assert_eq!(updated["avatar_url"], generated);

    let custom = json_response(
        app.clone()
            .oneshot(request(
                Method::PUT,
                "/api/v1/me/profile",
                PRIMARY_TOKEN,
                Some(json!({
                    "display_name": "主要用户",
                    "avatar_url": PNG_AVATAR
                })),
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(custom["avatar_url"], PNG_AVATAR);

    let invalid = app
        .clone()
        .oneshot(request(
            Method::PUT,
            "/api/v1/me/profile",
            PRIMARY_TOKEN,
            Some(json!({
                "display_name": "主要用户",
                "avatar_url": "https://remote.example.test/avatar.png"
            })),
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let other = json_response(
        app.clone()
            .oneshot(request(
                Method::PUT,
                "/api/v1/me/profile",
                OTHER_TOKEN,
                Some(json!({"display_name": "Other Updated", "avatar_url": null})),
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(other["display_name"], "Other Updated");

    let primary_again = json_response(
        app.oneshot(request(
            Method::GET,
            "/api/v1/me/profile",
            PRIMARY_TOKEN,
            None,
        ))
        .await
        .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(primary_again["display_name"], "主要用户");
}

#[tokio::test]
async fn api_keys_rotate_without_exposing_tokens_in_self_service_lists() {
    let (app, database) = app().await;
    let initial = json_response(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/api/v1/me/api-keys",
                PRIMARY_TOKEN,
                None,
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(initial.as_array().unwrap().len(), 1);
    let initial_key_id = initial[0]["id"].as_str().unwrap();
    let initial_expiry = initial[0]["expires_at"].as_i64().unwrap();
    assert!(initial[0].get("token").is_none());

    let exceeds_parent = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/me/api-keys",
            PRIMARY_TOKEN,
            Some(json!({
                "name": "Exceeds parent expiry",
                "scopes": ["read_workspace", "manage_api_keys"],
                "expires_at": initial_expiry + 1
            })),
        ))
        .await
        .unwrap();
    assert_eq!(exceeds_parent.status(), StatusCode::FORBIDDEN);

    let rotated_expiry = initial_expiry - 1;

    let created = json_response(
        app.clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/me/api-keys",
                PRIMARY_TOKEN,
                Some(json!({
                    "name": "Windows workstation",
                    "scopes": ["read_workspace", "manage_api_keys"],
                    "expires_at": rotated_expiry
                })),
            ))
            .await
            .unwrap(),
        StatusCode::CREATED,
    )
    .await;
    let rotated_token = created["token"].as_str().unwrap().to_owned();
    assert!(rotated_token.starts_with("mwc_"));
    assert_eq!(created["name"], "Windows workstation");
    assert_eq!(
        created["scopes"],
        json!(["manage_api_keys", "read_workspace"])
    );
    assert_eq!(created["expires_at"], rotated_expiry);
    assert!(created["prefix"].as_str().unwrap().ends_with('…'));

    let listed = json_response(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/api/v1/me/api-keys",
                &rotated_token,
                None,
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let serialized_list = serde_json::to_string(&listed).unwrap();
    assert!(!serialized_list.contains(&rotated_token));
    assert!(!serialized_list.contains(PRIMARY_TOKEN));

    let first_last_used = key_last_used(&database, created["id"].as_str().unwrap()).await;
    let repeated_login = json_response(
        app.clone()
            .oneshot(request(Method::GET, "/api/v1/me", &rotated_token, None))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        repeated_login["api_key_scopes"],
        json!(["manage_api_keys", "read_workspace"])
    );
    assert_eq!(repeated_login["api_key_expires_at"], rotated_expiry);
    assert_eq!(
        key_last_used(&database, created["id"].as_str().unwrap()).await,
        first_last_used,
        "authentication inside the throttle window must not update last_used_at"
    );

    let revoked = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("/api/v1/me/api-keys/{initial_key_id}"),
            &rotated_token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);

    let old_login = app
        .clone()
        .oneshot(request(Method::GET, "/api/v1/me", PRIMARY_TOKEN, None))
        .await
        .unwrap();
    assert_eq!(old_login.status(), StatusCode::UNAUTHORIZED);

    let last_key = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("/api/v1/me/api-keys/{}", created["id"].as_str().unwrap()),
            &rotated_token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(last_key.status(), StatusCode::CONFLICT);

    let missing_key = app
        .oneshot(request(
            Method::DELETE,
            &format!("/api/v1/me/api-keys/{}", uuid::Uuid::now_v7()),
            &rotated_token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(missing_key.status(), StatusCode::NOT_FOUND);

    let snapshot = database.export_snapshot(100).await.unwrap();
    let snapshot_json = serde_json::to_string(&snapshot).unwrap();
    assert!(snapshot_json.contains(&rotated_token));
    assert!(snapshot_json.contains(PRIMARY_TOKEN));
    assert!(snapshot_json.contains("user.api_key.create"));
    assert!(snapshot_json.contains("user.api_key.revoke"));
}

#[tokio::test]
async fn api_key_token_requires_owner_permission_and_active_copyable_key() {
    let (app, database) = app().await;
    let primary = database.authenticate(PRIMARY_TOKEN).await.unwrap().unwrap();
    let other = database.authenticate(OTHER_TOKEN).await.unwrap().unwrap();
    let primary_key = database.list_api_keys(primary.user_id).await.unwrap()[0].id;
    let other_key = database.list_api_keys(other.user_id).await.unwrap()[0].id;
    let path = format!("/api/v1/me/api-keys/{primary_key}/token");

    let response = app
        .clone()
        .oneshot(request(Method::GET, &path, PRIMARY_TOKEN, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        json_response(response, StatusCode::OK).await,
        json!({"token": PRIMARY_TOKEN})
    );

    let reloaded = app_for(database.clone(), "settings-api".parse().unwrap());
    let again = reloaded
        .clone()
        .oneshot(request(Method::GET, &path, PRIMARY_TOKEN, None))
        .await
        .unwrap();
    assert_eq!(again.headers()["cache-control"], "no-store");
    assert_eq!(
        json_response(again, StatusCode::OK).await,
        json!({"token": PRIMARY_TOKEN})
    );

    let snapshot = database.export_snapshot(unix_timestamp()).await.unwrap();
    let reads: Vec<_> = snapshot.tables["audit_log"]
        .iter()
        .filter(|row| row["action"] == "user.api_key.token_read")
        .collect();
    assert_eq!(reads.len(), 2);
    for row in reads {
        let metadata: Value = serde_json::from_str(row["metadata_json"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["api_key_id"], primary_key.to_string());
        assert!(!row.to_string().contains(PRIMARY_TOKEN));
    }

    let no_auth = reloaded
        .clone()
        .oneshot(
            Request::builder()
                .uri(path.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
    let wrong_owner = reloaded
        .clone()
        .oneshot(request(Method::GET, &path, OTHER_TOKEN, None))
        .await
        .unwrap();
    assert_eq!(wrong_owner.status(), StatusCode::NOT_FOUND);
    let other_path = format!("/api/v1/me/api-keys/{other_key}/token");
    let reverse_owner = reloaded
        .clone()
        .oneshot(request(Method::GET, &other_path, PRIMARY_TOKEN, None))
        .await
        .unwrap();
    assert_eq!(reverse_owner.status(), StatusCode::NOT_FOUND);

    let now = unix_timestamp();
    let read_only = json_response(
        reloaded
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/me/api-keys",
                PRIMARY_TOKEN,
                Some(json!({
                    "name": "read only",
                    "scopes": ["read_workspace"],
                    "expires_at": now + 300
                })),
            ))
            .await
            .unwrap(),
        StatusCode::CREATED,
    )
    .await;
    let read_only_token = read_only["token"].as_str().unwrap();
    let usable = reloaded
        .clone()
        .oneshot(request(Method::GET, "/api/v1/me", read_only_token, None))
        .await
        .unwrap();
    assert_eq!(usable.status(), StatusCode::OK);
    let forbidden = reloaded
        .clone()
        .oneshot(request(Method::GET, &path, read_only_token, None))
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let expiring = database
        .create_api_key(
            primary.user_id,
            "expiring",
            vec![ApiKeyScope::ReadWorkspace],
            Some(now + 300),
            None,
            now,
        )
        .await
        .unwrap();
    let revoked = database
        .create_api_key(
            primary.user_id,
            "revoked",
            vec![ApiKeyScope::ReadWorkspace],
            Some(now + 300),
            None,
            now,
        )
        .await
        .unwrap();
    let hash_only = database
        .create_api_key(
            primary.user_id,
            "historical",
            vec![ApiKeyScope::ReadWorkspace],
            Some(now + 300),
            None,
            now,
        )
        .await
        .unwrap();
    if let Database::Sqlite { pool, .. } = &database {
        sqlx::query("UPDATE user_api_keys SET expires_at = ?1 WHERE id = ?2")
            .bind(now - 1)
            .bind(expiring.summary.id.to_string())
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE user_api_keys SET token = NULL WHERE id = ?1")
            .bind(hash_only.summary.id.to_string())
            .execute(pool)
            .await
            .unwrap();
    }
    database
        .revoke_api_key(primary.user_id, revoked.summary.id, now)
        .await
        .unwrap();
    for key_id in [expiring.summary.id, revoked.summary.id] {
        let response = reloaded
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/api/v1/me/api-keys/{key_id}/token"),
                PRIMARY_TOKEN,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = reloaded
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/me/api-keys/{}/token", hash_only.summary.id),
            PRIMARY_TOKEN,
            None,
        ))
        .await
        .unwrap();
    let error = json_response(response, StatusCode::CONFLICT).await;
    assert_eq!(error["error"]["code"], "api_key_token_unavailable");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot be recovered")
    );
    let still_usable = reloaded
        .clone()
        .oneshot(request(Method::GET, "/api/v1/me", &hash_only.token, None))
        .await
        .unwrap();
    assert_eq!(still_usable.status(), StatusCode::OK);

    let isolated = match &database {
        Database::Sqlite { pool, .. } => Database::Sqlite {
            pool: pool.clone(),
            installation_id: "other-installation".parse().unwrap(),
        },
        _ => unreachable!(),
    };
    assert!(matches!(
        isolated
            .get_api_key_token(primary.user_id, primary_key, now)
            .await,
        Err(memeloop_workspace_control::storage::StorageError::ApiKeyNotFound)
    ));

    let openapi = json_response(
        reloaded
            .oneshot(request(
                Method::GET,
                "/api/v1/openapi.json",
                PRIMARY_TOKEN,
                None,
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    let operation = &openapi["paths"]["/api/v1/me/api-keys/{key_id}/token"]["get"];
    assert!(operation["responses"]["200"]["headers"]["Cache-Control"].is_object());
    assert!(operation["responses"]["409"].is_object());
}

#[tokio::test]
async fn self_service_cannot_revoke_the_last_api_key_management_or_system_recovery_scope() {
    const API_KEY_MANAGER_TOKEN: &str = "settings-last-manager-token-00000000000000000000";
    const SYSTEM_ADMIN_TOKEN: &str = "settings-last-system-token-000000000000000000000";
    let now = unix_timestamp();
    let expiry = now + 24 * 60 * 60;
    let installation_id: InstallationId = "settings-key-guard".parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id.clone())
        .await
        .unwrap();
    database.migrate().await.unwrap();

    let key_manager = database
        .create_user_with_initial_key(
            "API key manager",
            API_KEY_MANAGER_TOKEN,
            false,
            vec![ApiKeyScope::ManageApiKeys],
            expiry,
            now,
        )
        .await
        .unwrap();
    let key_manager_id = database.list_api_keys(key_manager.user_id).await.unwrap()[0].id;
    // A second usable key proves this is a recovery-scope guard, not merely
    // a rule that a user must retain any key at all.
    database
        .create_api_key(
            key_manager.user_id,
            "Read-only fallback",
            vec![ApiKeyScope::ReadWorkspace],
            Some(expiry),
            None,
            now,
        )
        .await
        .unwrap();

    let system_admin = database
        .create_user_with_initial_key(
            "System administrator",
            SYSTEM_ADMIN_TOKEN,
            true,
            vec![ApiKeyScope::ManageSystem],
            expiry,
            now,
        )
        .await
        .unwrap();
    let system_admin_id = database.list_api_keys(system_admin.user_id).await.unwrap()[0].id;
    let system_admin_api_key = database
        .create_api_key(
            system_admin.user_id,
            "API key management fallback",
            vec![ApiKeyScope::ManageApiKeys],
            Some(expiry),
            None,
            now,
        )
        .await
        .unwrap();

    let config = AppConfig {
        installation_id,
        listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
        database_url: "sqlite::memory:".to_owned(),
        replica_count: 1,
        instance_id: "test".to_owned(),
        ssh_public_host: None,
        internal_ssh_via_jump: false,
        internal_ssh_host: None,
        web_shell_public_origin: None,
        port_mapping_public_domain: None,
        prometheus_url: None,
        plugin_dir: None,
    };
    let app = router(Arc::new(AppState::new(config, database.clone())));
    let audit_before = database.export_snapshot(now).await.unwrap().tables["audit_log"].len();

    let last_manager = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("/api/v1/me/api-keys/{key_manager_id}"),
            API_KEY_MANAGER_TOKEN,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(last_manager.status(), StatusCode::CONFLICT);

    // Authenticate with the fallback manage-api-keys credential so that the
    // attempted revocation is the only manage-system credential, not the key
    // that authenticated this request.
    let last_system = app
        .oneshot(request(
            Method::DELETE,
            &format!("/api/v1/me/api-keys/{system_admin_id}"),
            &system_admin_api_key.token,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(last_system.status(), StatusCode::CONFLICT);

    assert_eq!(
        database.export_snapshot(now).await.unwrap().tables["audit_log"].len(),
        audit_before,
        "recovery-guard rejections must not create revoke audit records"
    );
}

async fn key_last_used(database: &Database, key_id: &str) -> Value {
    database.export_snapshot(100).await.unwrap().tables["user_api_keys"]
        .iter()
        .find(|row| row["id"] == key_id)
        .unwrap()["last_used_at"]
        .clone()
}

fn request(method: Method, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(
            body.map_or_else(String::new, |value| value.to_string()),
        ))
        .unwrap()
}

async fn json_response(response: axum::response::Response, expected: StatusCode) -> Value {
    assert_eq!(response.status(), expected);
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .try_into()
        .unwrap()
}
