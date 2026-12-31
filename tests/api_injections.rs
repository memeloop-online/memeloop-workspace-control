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
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, router},
    auth::ApiKeyScope,
    config::AppConfig,
    crypto::EnvelopeCipher,
    storage::Database,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "injection-user-00000000000000000000000000";

fn test_cipher() -> EnvelopeCipher {
    EnvelopeCipher::from_base64(&STANDARD.encode([9_u8; 32])).unwrap()
}

async fn app(with_cipher: bool) -> (Router, Database, Uuid) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let installation_id = "injection-api".parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id)
        .await
        .unwrap();
    database.migrate().await.unwrap();
    let user = database
        .create_user_with_initial_key(
            "Injection User",
            TOKEN,
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            now + 24 * 60 * 60,
            now,
        )
        .await
        .unwrap();
    let config = AppConfig {
        installation_id: "injection-api".parse().unwrap(),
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
    let state = if with_cipher {
        AppState::with_cipher(config, database.clone(), test_cipher())
    } else {
        AppState::new(config, database.clone())
    };
    (router(Arc::new(state)), database, user.user_id)
}

fn request(method: Method, uri: &str, key: Option<&str>, body: Option<Value>) -> Request<Body> {
    request_as(TOKEN, method, uri, key, body)
}

fn request_as(
    token: &str,
    method: Method,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    if let Some(key) = key {
        builder = builder.header("Idempotency-Key", key);
    }
    if body.is_some() {
        builder = builder.header("Content-Type", "application/json");
    }
    builder
        .body(Body::from(
            body.map_or_else(String::new, |value| value.to_string()),
        ))
        .unwrap()
}

async fn response_body(response: axum::response::Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

async fn expect_json(app: &Router, req: Request<Body>, expected: StatusCode) -> Value {
    let (status, bytes) = response_body(app.clone().oneshot(req).await.unwrap()).await;
    assert_eq!(status, expected);
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn public_openapi_keeps_the_injection_value_schema() {
    let (app, _, _) = app(false).await;
    let req = Request::get("/api/v1/openapi.json")
        .body(Body::empty())
        .unwrap();
    let schema = expect_json(&app, req, StatusCode::OK).await;
    assert_eq!(
        schema["components"]["schemas"]["InjectionItem"]["properties"]["value"]["$ref"],
        "#/components/schemas/InjectionValue"
    );
}

#[tokio::test]
async fn user_injection_writes_require_a_workspace_write_scope() {
    let (app, database, user_id) = app(true).await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let expiry = now + 24 * 60 * 60;
    let read_only = database
        .create_api_key(
            user_id,
            "Read-only injection key",
            vec![ApiKeyScope::ReadWorkspace],
            Some(expiry),
            None,
            now,
        )
        .await
        .unwrap();
    let writer = database
        .create_api_key(
            user_id,
            "Workspace injection writer",
            vec![ApiKeyScope::ChangeWorkspaceState],
            Some(expiry),
            None,
            now,
        )
        .await
        .unwrap();

    let item = |key: &str| {
        json!({
            "key": key,
            "kind": "environment_variable",
            "target": key.replace('-', "_").to_ascii_uppercase(),
            "value": {"encoding": "utf8", "value": "not-returned"},
            "sensitive": true,
            "locked": false,
            "version": 0,
            "file_mode": null,
            "owner": null,
            "group": null,
            "template_selector": null,
            "labels": {}
        })
    };

    let denied = app
        .clone()
        .oneshot(request_as(
            &read_only.token,
            Method::PUT,
            &format!("/api/v1/injections/user/{user_id}/read-only"),
            Some("read-only-write"),
            Some(item("read-only")),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let allowed = app
        .clone()
        .oneshot(request_as(
            &writer.token,
            Method::PUT,
            &format!("/api/v1/injections/user/{user_id}/writer"),
            Some("writer-write"),
            Some(item("writer")),
        ))
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);

    let listed = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(body_json_array_length(listed).await, 1);
}

#[tokio::test]
async fn sensitive_injection_api_is_write_only_versioned_and_idempotent() {
    let (app, _, user_id) = app(true).await;
    let secret = "line one\n\n  line two\n";
    let item = json!({
        "key": "credentials",
        "kind": "secret_file",
        "target": "/workspace/.config/credentials",
        "value": {"encoding": "utf8", "value": secret},
        "sensitive": true,
        "locked": false,
        "version": 999,
        "file_mode": 384,
        "owner": "workspace",
        "group": "workspace",
        "template_selector": null,
        "labels": {"environment": "test"}
    });
    let uri = format!("/api/v1/injections/user/{user_id}/credentials");
    let first = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &uri,
            Some("injection-request-1"),
            Some(item.clone()),
        ))
        .await
        .unwrap();
    let (first_status, first_body) = response_body(first).await;
    assert_eq!(first_status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&first_body).contains(secret));
    let summary: Value = serde_json::from_slice(&first_body).unwrap();
    assert_eq!(summary["version"], 1);

    let replay = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &uri,
            Some("injection-request-1"),
            Some(item),
        ))
        .await
        .unwrap();
    let (replay_status, replay_body) = response_body(replay).await;
    assert_eq!(replay_status, first_status);
    assert_eq!(replay_body, first_body);

    let list = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    let (list_status, list_body) = response_body(list).await;
    assert_eq!(list_status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&list_body).contains(secret));
    let summaries: Value = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(summaries.as_array().unwrap().len(), 1);

    let explicitly_empty = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": null,
                "user_id": user_id,
                "workspace_id": null,
                "organization_injection_refs": [],
                "user_injection_refs": [],
                "inline_workspace_injections": []
            })),
        ))
        .await
        .unwrap();
    let (empty_status, empty_body) = response_body(explicitly_empty).await;
    assert_eq!(empty_status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&empty_body).unwrap(),
        json!([])
    );

    let missing_reference = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": null,
                "user_id": user_id,
                "workspace_id": null,
                "user_injection_refs": ["missing"],
                "inline_workspace_injections": []
            })),
        ))
        .await
        .unwrap();
    assert_eq!(missing_reference.status(), StatusCode::BAD_REQUEST);

    let preview = app
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": null,
                "user_id": user_id,
                "workspace_id": null,
                "inline_workspace_injections": [{
                    "key": "credentials",
                    "kind": "secret_file",
                    "target": "/workspace/.config/credentials",
                    "value": {"encoding": "utf8", "value": "inline-secret"},
                    "sensitive": true,
                    "locked": false,
                    "version": 0,
                    "file_mode": 384,
                    "owner": "workspace",
                    "group": "workspace",
                    "template_selector": null,
                    "labels": {}
                }]
            })),
        ))
        .await
        .unwrap();
    let (preview_status, preview_body) = response_body(preview).await;
    assert_eq!(preview_status, StatusCode::OK);
    let preview_json: Value = serde_json::from_slice(&preview_body).unwrap();
    assert_eq!(preview_json[0]["source"], "workspace");
    assert!(!String::from_utf8_lossy(&preview_body).contains("inline-secret"));
}

#[tokio::test]
async fn non_sensitive_configuration_can_be_read_and_copied() {
    let (app, _, user_id) = app(true).await;
    let value = "model = \"kimi-k3-256k\"\n";
    let item = json!({
        "key": "personal-codex-agent-kimi",
        "kind": "config_file",
        "target": "/home/user/.codex/agents/kimi.toml",
        "value": {"encoding": "utf8", "value": value},
        "sensitive": false,
        "locked": false,
        "version": 0,
        "file_mode": 420,
        "owner": "user",
        "group": "user",
        "template_selector": null,
        "labels": {}
    });
    let uri = format!("/api/v1/injections/user/{user_id}/personal-codex-agent-kimi");
    let replaced = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &uri,
            Some("visible-configuration-write"),
            Some(item),
        ))
        .await
        .unwrap();
    let (status, body) = response_body(replaced).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["value"]["encoding"], "utf8");
    assert_eq!(response["value"]["value"], value);

    let listed = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, body) = response_body(listed).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert!(response[0].get("value").is_none());

    let readable = app
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}/personal-codex-agent-kimi/value"),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, body) = response_body(readable).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["encoding"], "utf8");
    assert_eq!(response["value"], value);
}

#[tokio::test]
async fn secret_files_remain_write_only_even_when_marked_non_sensitive() {
    let (app, _, user_id) = app(true).await;
    let item = json!({
        "key": "protected-file",
        "kind": "secret_file",
        "target": "/run/secrets/protected-file",
        "value": {"encoding": "utf8", "value": "protected-content"},
        "sensitive": false,
        "locked": false,
        "version": 0,
        "file_mode": 384,
        "owner": "user",
        "group": "user",
        "template_selector": null,
        "labels": {}
    });
    let uri = format!("/api/v1/injections/user/{user_id}/protected-file");
    let replaced = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &uri,
            Some("protected-file-write"),
            Some(item),
        ))
        .await
        .unwrap();
    let (status, body) = response_body(replaced).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert!(response.get("value").is_none());
    assert_eq!(response["sensitive"], true);

    let listed = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, body) = response_body(listed).await;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body).unwrap();
    let stored = response
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == "protected-file")
        .unwrap();
    assert!(stored.get("value").is_none());

    let readable = app
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}/protected-file/value"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(readable.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn injection_write_requires_configured_encryption_key() {
    let (app, _, user_id) = app(false).await;
    let response = app
        .oneshot(request(
            Method::PUT,
            &format!("/api/v1/injections/user/{user_id}/key"),
            Some("request-1"),
            Some(json!({
                "key": "key",
                "kind": "environment_variable",
                "target": "TOKEN",
                "value": {"encoding": "utf8", "value": "secret"},
                "sensitive": true,
                "locked": false,
                "version": 0,
                "file_mode": null,
                "owner": null,
                "group": null,
                "template_selector": null,
                "labels": {}
            })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn injection_delete_is_idempotent_and_removes_the_summary() {
    let (app, _, user_id) = app(true).await;
    let uri = format!("/api/v1/injections/user/{user_id}/temporary-token");
    let item = json!({
        "key": "temporary-token",
        "kind": "environment_variable",
        "target": "TEMPORARY_TOKEN",
        "value": {"encoding": "utf8", "value": "delete-me"},
        "sensitive": true,
        "locked": false,
        "version": 0,
        "file_mode": null,
        "owner": null,
        "group": null,
        "template_selector": null,
        "labels": {}
    });
    let created = app
        .clone()
        .oneshot(request(
            Method::PUT,
            &uri,
            Some("create-temporary-token"),
            Some(item),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);

    let deleted = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &uri,
            Some("delete-temporary-token"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let replay = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &uri,
            Some("delete-temporary-token"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::NO_CONTENT);

    let list = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(body_json_array_length(list).await, 0);

    let missing = app
        .oneshot(request(
            Method::DELETE,
            &uri,
            Some("delete-already-missing-token"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn injection_batch_delete_validates_once_and_is_idempotent() {
    let (app, _, user_id) = app(true).await;
    for (key, target) in [("first", "FIRST_VALUE"), ("second", "SECOND_VALUE")] {
        let response = app
            .clone()
            .oneshot(request(
                Method::PUT,
                &format!("/api/v1/injections/user/{user_id}/{key}"),
                Some(&format!("create-{key}")),
                Some(json!({
                    "key": key,
                    "kind": "environment_variable",
                    "target": target,
                    "value": {"encoding": "utf8", "value": "not-returned"},
                    "sensitive": true,
                    "locked": false,
                    "version": 0,
                    "file_mode": null,
                    "owner": null,
                    "group": null,
                    "template_selector": null,
                    "labels": {}
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    let uri = format!("/api/v1/injections/user/{user_id}/batch-delete");
    let duplicate = app
        .clone()
        .oneshot(request(
            Method::POST,
            &uri,
            Some("duplicate-batch"),
            Some(json!({"keys": ["first", "first"]})),
        ))
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);

    let still_present = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(body_json_array_length(still_present).await, 2);

    let body = json!({"keys": ["second", "missing", "first"]});
    let deleted = app
        .clone()
        .oneshot(request(
            Method::POST,
            &uri,
            Some("delete-batch"),
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let replay = app
        .clone()
        .oneshot(request(
            Method::POST,
            &uri,
            Some("delete-batch"),
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::NO_CONTENT);

    let empty = app
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/injections/user/{user_id}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(body_json_array_length(empty).await, 0);
}

async fn body_json_array_length(response: axum::response::Response) -> usize {
    let (status, body) = response_body(response).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice::<Value>(&body)
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

#[path = "api_injections/preview_templates.rs"]
mod preview_templates;
