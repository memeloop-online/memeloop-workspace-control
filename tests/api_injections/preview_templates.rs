use super::*;
use memeloop_workspace_control::{
    crypto::CryptoError,
    injections::{InjectionItem, InjectionScope},
    quota::Resources,
    storage::{
        CreateOrganization, CreateWorkspaceTemplate, InjectionScopeRef, StorageError,
        WorkspaceTemplate,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspaces::AccessMode,
};

async fn fixture() -> (Router, Database, Uuid, Uuid, [WorkspaceTemplate; 2]) {
    let (app, database, user) = app(true).await;
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Preview selectors".to_owned(),
                owner_user_id: user,
            },
            2,
        )
        .await
        .unwrap();
    let mut templates = Vec::new();
    for name in ["A", "B"] {
        let template = database
            .create_workspace_template(
                CreateWorkspaceTemplate {
                    organization_id: Some(organization.id),
                    yaml: WorkspaceTemplateDocument::new(
                        name,
                        WorkspaceTemplateSpec::standard(
                            format!("registry.example/workspace:{name}"),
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
                    .unwrap(),
                },
                true,
                3,
            )
            .await
            .unwrap();
        templates.push(template);
    }
    let templates: [WorkspaceTemplate; 2] = templates.try_into().unwrap();
    seed_profiles(&database, user, organization.id, &templates).await;
    (app, database, user, organization.id, templates)
}

async fn seed_profiles(
    database: &Database,
    user: Uuid,
    organization: Uuid,
    templates: &[WorkspaceTemplate; 2],
) {
    let cipher = test_cipher();
    let mut items = Vec::new();
    for (index, template) in templates.iter().enumerate() {
        items.push((
            InjectionScope::Organization,
            organization,
            json!({
                "key": format!("docker-{index}"), "kind": "environment_variable", "target": "DOCKER_CONFIG",
                "value": {"encoding": "utf8", "value": "private-docker-path"},
                "sensitive": true, "locked": true, "version": 0,
                "template_selector": template.id.to_string(), "labels": {}
            }),
        ));
        items.push((
            InjectionScope::User,
            user,
            json!({
                "key": format!("image-{index}"), "kind": "environment_variable", "target": "IMAGE_CONFIG",
                "value": {"encoding": "utf8", "value": "private-image-path"},
                "sensitive": true, "locked": false, "version": 0,
                "labels": {"image": template.template.image, "access_mode": "internal"}
            }),
        ));
    }
    items.push((
        InjectionScope::User,
        user,
        json!({
            "key": "shell-skill", "kind": "config_file", "target": "/home/user/.codex/skills/proxy-imagegen/SKILL.md",
            "value": {"encoding": "utf8", "value": "private-skill-content"},
            "sensitive": false, "locked": false, "version": 0, "file_mode": 420,
            "owner": "user", "group": "user", "labels": {}
        }),
    ));
    for (scope, scope_id, value) in items {
        let item: InjectionItem = serde_json::from_value(value).unwrap();
        database
            .replace_injection(
                &cipher,
                InjectionScopeRef { scope, scope_id },
                item,
                user,
                4,
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn workspace_detail_and_list_resolve_injection_sources_without_decryption() {
    let (app, database, user, organization, [template, _]) = fixture().await;
    database
        .upsert_image_policy(&template.template.image, true, 5)
        .await
        .unwrap();
    let create = request(
        Method::POST,
        "/api/v1/workspaces",
        Some("metadata-only"),
        Some(json!({
            "organization_id": organization, "owner_id": user, "template_id": template.id,
            "name": "metadata-only", "organization_injection_refs": [], "user_injection_refs": ["image-0"],
            "inline_workspace_injections": [{
                "key": "inline", "kind": "environment_variable", "target": "WORKSPACE_ONLY",
                "value": {"encoding": "utf8", "value": "fixture-only"},
                "sensitive": true, "locked": false, "version": 0
            }]
        })),
    );
    let created = expect_json(&app, create, StatusCode::CREATED).await;
    let workspace: Uuid = serde_json::from_value(created["workspace"]["id"].clone()).unwrap();
    let sources = created["injection_sources"].as_array().unwrap();
    // Empty organization refs retain the locked item; user refs exclude shell-skill.
    assert_eq!(sources.len(), 3);
    let Database::Sqlite {
        pool,
        installation_id,
    } = &database
    else {
        unreachable!()
    };
    let cipher = test_cipher();
    for (scope, scope_id, key, locked) in [
        (InjectionScope::Organization, organization, "docker-0", true),
        (InjectionScope::User, user, "image-0", false),
        (InjectionScope::Workspace, workspace, "inline", false),
    ] {
        let item = sources.iter().find(|item| item["key"] == key).unwrap();
        assert_eq!(item["source"], scope.as_str());
        assert_eq!(item["locked"], locked);
        assert_eq!(item["sensitive"], true);
        assert!(item.get("value").is_none());

        // Valid base64, but too short to contain an authentication tag.
        let changed = sqlx::query(
            "UPDATE injection_items SET ciphertext = 'AA==' \
             WHERE installation_id = ?1 AND scope = ?2 AND scope_id = ?3 AND key = ?4",
        )
        .bind(installation_id.as_str())
        .bind(scope.as_str())
        .bind(scope_id.to_string())
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert!(matches!(
            database
                .load_injections(&cipher, InjectionScopeRef { scope, scope_id })
                .await,
            Err(StorageError::Crypto(CryptoError::Decryption))
        ));
    }

    let get = |uri: &str| expect_json(&app, request(Method::GET, uri, None, None), StatusCode::OK);
    let detail = get(&format!("/api/v1/workspaces/{workspace}")).await;
    let page = get(&format!(
        "/api/v1/workspaces?organization_id={organization}"
    ))
    .await;
    assert_eq!(detail["injection_sources"], created["injection_sources"]);
    assert_eq!(
        page["items"][0]["injection_sources"],
        created["injection_sources"]
    );
}

#[tokio::test]
async fn creation_preview_filters_template_and_image_before_resolving_targets_or_refs() {
    let (app, _, user, organization, templates) = fixture().await;
    for (index, template) in templates.iter().enumerate() {
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/injections/preview",
                None,
                Some(json!({
                    "organization_id": organization, "user_id": user, "template_id": template.id
                })),
            ))
            .await
            .unwrap();
        let (status, body) = response_body(response).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        let keys = rows
            .iter()
            .map(|row| row["key"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        let docker = format!("docker-{index}");
        let image = format!("image-{index}");
        assert_eq!(
            keys,
            [docker.as_str(), image.as_str(), "shell-skill"]
                .into_iter()
                .collect()
        );
        assert!(!String::from_utf8_lossy(&body).contains("private-"));
        let locked = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/injections/preview",
                None,
                Some(json!({
                    "organization_id": organization, "user_id": user, "template_id": template.id,
                    "organization_injection_refs": [], "user_injection_refs": []
                })),
            ))
            .await
            .unwrap();
        let (status, body) = response_body(locked).await;
        assert_eq!(status, StatusCode::OK);
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["key"], docker);
        let invalid = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/v1/injections/preview",
                None,
                Some(json!({
                    "organization_id": organization, "user_id": user, "template_id": template.id,
                    "organization_injection_refs": [format!("docker-{}", 1-index)]
                })),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }
    let missing = app
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": organization, "user_id": user
            })),
        ))
        .await
        .unwrap();
    let (status, body) = response_body(missing).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("template_id is required"));
}

#[tokio::test]
async fn creation_preview_rejects_disabled_foreign_and_token_restricted_templates() {
    let (app, database, user, organization, templates) = fixture().await;
    let other = database
        .create_organization(
            CreateOrganization {
                name: "Other organization".to_owned(),
                owner_user_id: user,
            },
            5,
        )
        .await
        .unwrap();
    let foreign = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": other.id, "user_id": user, "template_id": templates[0].id
            })),
        ))
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!("SQLite test fixture");
    };
    sqlx::query("UPDATE workspace_templates SET enabled = 0 WHERE id = ?1")
        .bind(templates[1].id.to_string())
        .execute(pool)
        .await
        .unwrap();
    let catalog = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/api/v1/templates?organization_id={organization}"),
            None,
            None,
        ))
        .await
        .unwrap();
    let (status, body) = response_body(catalog).await;
    assert_eq!(status, StatusCode::OK);
    let catalog: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let catalog = catalog.as_array().unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0]["id"], templates[0].id.to_string());
    let disabled = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/v1/injections/preview",
            None,
            Some(json!({
                "organization_id": organization, "user_id": user, "template_id": templates[1].id
            })),
        ))
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let restricted = database
        .create_api_key(
            user,
            "Preview A only",
            vec![ApiKeyScope::ReadWorkspace],
            Some(now + 3600),
            Some(vec![templates[0].id]),
            now,
        )
        .await
        .unwrap();
    for (index, status) in [(0, StatusCode::OK), (1, StatusCode::FORBIDDEN)] {
        let response = app.clone().oneshot(request_as(&restricted.token, Method::POST, "/api/v1/injections/preview", None, Some(json!({
            "organization_id": organization, "user_id": user, "template_id": templates[index].id
        })))).await.unwrap();
        assert_eq!(response.status(), status);
    }
}
