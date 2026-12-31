use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::BodyExt;
use memeloop_workspace_control::{
    api::{AppState, internal_router},
    auth::{ApiKeyScope, Role},
    config::{AppConfig, InstallationId},
    crypto::EnvelopeCipher,
    injections::{InjectionItem, InjectionKind, InjectionScope, InjectionValue},
    quota::Resources,
    storage::{
        CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate, Database, InjectionScopeRef,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspace_runtime::WorkspaceRuntimeNames,
    workspaces::{AccessMode, WorkspaceObservation},
};
use tower::ServiceExt;
use uuid::Uuid;

const USER_TOKEN: &str = "ssh-user-token-000000000000000000000000000000";
const INTERNAL_TOKEN: &str = "ssh-internal-token-00000000000000000000000000";

#[tokio::test]
async fn authorized_keys_command_returns_only_restricted_workspace_target() {
    let url = "sqlite::memory:";
    check_jump_authorization(url, AccessMode::Public, false, true).await;
    check_jump_authorization(url, AccessMode::Public, true, true).await;
    check_jump_authorization(url, AccessMode::Internal, false, false).await;
    check_jump_authorization(url, AccessMode::Internal, true, true).await;
}

#[tokio::test]
async fn postgres_jump_authorization_tracks_eligible_key_holders() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = format!("mwc_ssh_auth_{}", Uuid::now_v7().simple());
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let result = tokio::spawn(async move {
        check_jump_authorization(scoped.as_str(), AccessMode::Internal, true, true).await;
    })
    .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    result.unwrap();
}

async fn check_jump_authorization(
    url: &str,
    mode: AccessMode,
    internal_ssh_via_jump: bool,
    allowed: bool,
) {
    let installation_id = "ssh-test".parse::<InstallationId>().unwrap();
    let database = Database::connect(url, installation_id.clone())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("registry.example/workspace:1", true, 99)
        .await
        .unwrap();
    let owner = database
        .create_user_with_initial_key(
            "SSH Owner",
            USER_TOKEN,
            false,
            ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            100,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "SSH Org".to_owned(),
                owner_user_id: owner.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml: WorkspaceTemplateDocument::new(
                    "SSH",
                    WorkspaceTemplateSpec::standard(
                        "registry.example/workspace:1",
                        mode,
                        Resources {
                            cpu_millis: 500,
                            memory_mib: 512,
                            gpu_count: 0,
                            disk_gib: 5,
                        },
                    ),
                )
                .to_yaml()
                .unwrap(),
            },
            false,
            101,
        )
        .await
        .unwrap();
    let workspace = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: owner.user_id,
                name: "ssh".to_owned(),
                template_id: template.id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            false,
            owner.user_id,
            102,
        )
        .await
        .unwrap();
    let user = database
        .create_user_with_initial_key(
            "SSH Member",
            "ssh-member-token-0000000000000000000000000000",
            false,
            ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            102,
        )
        .await
        .unwrap();
    database
        .upsert_membership(organization.id, user.user_id, Role::Member, 102)
        .await
        .unwrap();
    let cipher = EnvelopeCipher::from_base64(&STANDARD.encode([9_u8; 32])).unwrap();
    let user_scope = |scope_id| InjectionScopeRef {
        scope: InjectionScope::User,
        scope_id,
    };
    database
        .replace_injection(
            &cipher,
            user_scope(user.user_id),
            ssh_key("ssh-ed25519 AQIDBA== laptop"),
            user.user_id,
            103,
        )
        .await
        .unwrap();

    let mut state = AppState::with_cipher(
        AppConfig {
            installation_id: installation_id.clone(),
            listen_address: SocketAddr::from(([127, 0, 0, 1], 0)),
            database_url: url.to_owned(),
            replica_count: 1,
            instance_id: "test".to_owned(),
            ssh_public_host: Some("jump.example.com".into()),
            internal_ssh_via_jump,
            internal_ssh_host: None,
            web_shell_public_origin: None,
            port_mapping_public_domain: None,
            prometheus_url: None,
            plugin_dir: None,
        },
        database.clone(),
        cipher.clone(),
    );
    state.set_internal_auth_token(INTERNAL_TOKEN);
    let app = internal_router(Arc::new(state));
    let uri = format!(
        "/api/v1/internal/ssh/authorized-key?login=access%2B{}&key_type=ssh-ed25519&key_base64=AQIDBA%3D%3D",
        workspace.short_id
    );

    let logins = app
        .clone()
        .oneshot(internal_request(
            "/api/v1/internal/ssh/login-users",
            INTERNAL_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(logins.status(), StatusCode::OK);
    let body = logins.into_body().collect().await.unwrap().to_bytes();
    let expected = if allowed {
        format!("access+{}\n", workspace.short_id)
    } else {
        String::new()
    };
    assert_eq!(body.as_ref(), expected.as_bytes());
    let pending = app
        .clone()
        .oneshot(internal_request(&uri, INTERNAL_TOKEN))
        .await
        .unwrap();
    assert_eq!(pending.status(), StatusCode::UNAUTHORIZED);
    database
        .record_workspace_observation(
            workspace.id,
            workspace.generation,
            WorkspaceObservation::Ready,
            owner.user_id,
            104,
        )
        .await
        .unwrap()
        .unwrap();

    if !allowed {
        let forged = format!("{uri}&access_mode=public&internal_ssh_via_jump=true");
        for path in [&uri, &forged] {
            let response = app
                .clone()
                .oneshot(internal_request(path, INTERNAL_TOKEN))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        return;
    }

    let response = app
        .clone()
        .oneshot(internal_request(&uri, INTERNAL_TOKEN))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let line = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let runtime_names = WorkspaceRuntimeNames::for_workspace(
        &installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .unwrap();
    assert_eq!(
        line,
        format!(
            "restrict,port-forwarding,permitopen=\"{}.{}.svc.cluster.local:2222\" ssh-ed25519 AQIDBA== mwc-user-{}\n",
            runtime_names.resources.service,
            workspace.runtime.namespace(),
            user.user_id,
        )
    );

    let unauthenticated = app
        .clone()
        .oneshot(internal_request(
            &uri,
            "wrong-wrong-wrong-wrong-wrong-wrong",
        ))
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    database
        .replace_injection(
            &cipher,
            user_scope(user.user_id),
            ssh_key("ssh-ed25519 BQYHCA== replacement"),
            user.user_id,
            105,
        )
        .await
        .unwrap();
    assert_key_holder(&app, &uri, None).await;

    let replacement = uri.replace("AQIDBA", "BQYHCA");
    assert_key_holder(&app, &replacement, Some(user.user_id)).await;
    database
        .update_user(user.user_id, None, None, Some(true))
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, None).await;
    database
        .update_user(user.user_id, None, None, Some(false))
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, Some(user.user_id)).await;

    // A membership in another organization must not authorize this workspace.
    database
        .create_organization(
            CreateOrganization {
                name: "Other SSH Org".to_owned(),
                owner_user_id: user.user_id,
            },
            106,
        )
        .await
        .unwrap();
    database
        .remove_membership(organization.id, user.user_id)
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, None).await;

    let shared_key = ssh_key("ssh-ed25519 BQYHCA== owner");
    database
        .replace_injection(
            &cipher,
            user_scope(owner.user_id),
            InjectionItem {
                kind: InjectionKind::EnvironmentVariable,
                target: "KEY_COPY".to_owned(),
                ..shared_key.clone()
            },
            owner.user_id,
            107,
        )
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, None).await;

    // System administrators need no membership in the workspace organization.
    database
        .update_user(user.user_id, None, Some(true), None)
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, Some(user.user_id)).await;
    database
        .replace_injection(
            &cipher,
            user_scope(owner.user_id),
            shared_key,
            owner.user_id,
            108,
        )
        .await
        .unwrap();
    let first = owner.user_id.min(user.user_id);
    let second = owner.user_id.max(user.user_id);
    assert_key_holder(&app, &replacement, Some(first)).await;
    database
        .delete_injection(user_scope(first), "primary-ssh-key", false, first, 109)
        .await
        .unwrap();
    assert_key_holder(&app, &replacement, Some(second)).await;
}

async fn assert_key_holder(app: &Router, uri: &str, expected: Option<Uuid>) {
    let response = app
        .clone()
        .oneshot(internal_request(uri, INTERNAL_TOKEN))
        .await
        .unwrap();
    if let Some(id) = expected {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-mwc-user-id"], id.to_string());
    } else {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

fn ssh_key(value: &str) -> InjectionItem {
    InjectionItem {
        key: "primary-ssh-key".to_owned(),
        kind: InjectionKind::SshPublicKey,
        target: "authorized_keys".to_owned(),
        value: InjectionValue::Utf8(value.to_owned()),
        sensitive: false,
        locked: false,
        version: 0,
        file_mode: None,
        owner: None,
        group: None,
        template_selector: None,
        labels: BTreeMap::new(),
    }
}

fn internal_request(uri: &str, token: &str) -> Request<Body> {
    Request::get(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}
