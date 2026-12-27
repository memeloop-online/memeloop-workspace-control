use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::STANDARD};
use memeloop_workspace_control::{
    config::InstallationId,
    crypto::EnvelopeCipher,
    injections::{InjectionItem, InjectionKind, InjectionScope, InjectionValue},
    quota::Resources,
    storage::{
        ConfirmPluginInstall, CreateOrganization, CreateWebhookSubscription, CreateWorkspace,
        CreateWorkspaceTemplate, Database, DatabaseSnapshot, InjectionScopeRef, PluginAssetBlob,
        PluginConfigurationWrite, StorageError, StorePluginInspection,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspace_runtime::WorkspaceRuntimeNames,
    workspaces::AccessMode,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const TOKEN: &str = "snapshot-user-token-00000000000000000000000000";

#[test]
fn export_help_and_success_warn_about_plaintext_keys() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&["--help"][..], &["--output", "snapshot.json"]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_memeloop-workspace-control"))
            .env_clear()
            .current_dir(dir.path())
            .args(["--installation-id", "snapshot-test"])
            .args(["--database-url", "sqlite::memory:"])
            .args(["database", "export"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "database export {args:?} failed");
        let message = String::from_utf8(output.stdout).unwrap();
        assert!(message.contains("unencrypted JSON"));
        assert!(message.contains("Retained API keys are plaintext"));
    }
}

#[tokio::test]
async fn sqlite_snapshot_preserves_plaintext_keys_and_field_encryption() {
    let database = Database::connect("sqlite::memory:", "snapshot-test".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    let user = database
        .create_user_with_initial_key(
            "Snapshot User",
            TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            31_536_000,
            100,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Snapshot Org".to_owned(),
                owner_user_id: user.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let workspace = create_snapshot_workspace(&database, organization.id, user.user_id).await;
    let cipher = EnvelopeCipher::from_base64(&STANDARD.encode([4_u8; 32])).unwrap();
    let secret_plaintext = "line one\nline two\n";
    database
        .replace_injection(
            &cipher,
            InjectionScopeRef {
                scope: InjectionScope::Organization,
                scope_id: organization.id,
            },
            InjectionItem {
                key: "private-config".to_owned(),
                kind: InjectionKind::SecretFile,
                target: "/run/private/config".to_owned(),
                value: InjectionValue::Utf8(secret_plaintext.to_owned()),
                sensitive: true,
                locked: false,
                version: 0,
                file_mode: Some(0o600),
                owner: None,
                group: None,
                template_selector: None,
                labels: BTreeMap::new(),
            },
            user.user_id,
            102,
        )
        .await
        .unwrap();

    let signing_secret = "snapshot-webhook-signing-secret-00000000";
    database
        .create_webhook_subscription(
            &cipher,
            CreateWebhookSubscription {
                organization_id: organization.id,
                url: "https://hooks.example/events".to_owned(),
                event_prefix: "workspace.".to_owned(),
                signing_secret: signing_secret.to_owned(),
            },
            user.user_id,
            102,
        )
        .await
        .unwrap();
    database
        .ensure_workspace_ssh_identity(&cipher, workspace.id, 102)
        .await
        .unwrap();

    let schema_digest = "a".repeat(64);
    database
        .put_plugin_configuration(PluginConfigurationWrite {
            plugin_id: "snapshot-policy",
            organization_id: Some(organization.id),
            value: &serde_json::json!({"maximum": 3}),
            schema_digest: &schema_digest,
            expected_version: 0,
            actor_user_id: user.user_id,
            now: 103,
        })
        .await
        .unwrap();
    install_snapshot_plugin(&database, user.user_id).await;

    database
        .patch_runtime_settings(Some(96), Some(25), 199)
        .await
        .unwrap();
    let snapshot = database.export_snapshot(200).await.unwrap();
    assert_eq!(
        snapshot.tables["installation_runtime_settings"][0]["cpu_overcommit_ratio"],
        25
    );
    assert_eq!(snapshot.format_version, 2);
    assert_eq!(snapshot.schema_version, 35);
    assert_eq!(snapshot.installation_id, "snapshot-test");
    for table in [
        "injection_items",
        "webhook_subscriptions",
        "workspace_ssh_identities",
    ] {
        let rows = &snapshot.tables[table];
        assert_eq!(rows.len(), 1);
        assert!(!rows[0]["ciphertext"].as_str().unwrap().is_empty());
    }
    assert!(snapshot.tables.contains_key("workspace_injection_refs"));
    assert_eq!(snapshot.tables["plugin_configurations"].len(), 1);
    assert_eq!(snapshot.tables["plugin_packages"].len(), 1);
    assert_eq!(snapshot.tables["plugin_assets"].len(), 1);
    assert_eq!(snapshot.tables["plugin_catalog_metadata"].len(), 1);
    assert!(snapshot.tables["workspace_runtime_incidents"].is_empty());
    let workspace_row = &snapshot.tables["workspaces"][0];
    for removed_field in [
        "runtime_namespace_scope",
        "runtime_namespace",
        "runtime_naming_scheme",
        "runtime_resource_prefix",
        "runtime_route_key",
        "arbitrary_unrecognized_workspace_snapshot_field",
    ] {
        assert!(workspace_row.get(removed_field).is_none());
    }
    let route_key = format!("snapshot-test-{}", workspace.short_id);
    assert_eq!(
        database
            .get_workspace_by_route_key(&route_key)
            .await
            .unwrap()
            .runtime,
        workspace.runtime
    );
    assert!(matches!(
        database
            .get_workspace_by_route_key(&workspace.short_id)
            .await,
        Err(StorageError::WorkspaceNotFound)
    ));
    assert!(matches!(
        database
            .get_workspace_by_route_key(&format!("other-installation-{}", workspace.short_id))
            .await,
        Err(StorageError::WorkspaceNotFound)
    ));
    let asset = &snapshot.tables["plugin_assets"][0];
    assert!(asset.get("content_bytes").is_none());
    assert_eq!(
        STANDARD
            .decode(asset["content_bytes_base64"].as_str().unwrap())
            .unwrap(),
        snapshot_asset()
    );
    assert_eq!(snapshot.tables["user_api_keys"].len(), 1);
    assert_eq!(snapshot.tables["user_api_keys"][0]["token"], TOKEN);
    assert!(snapshot.tables["user_api_keys"][0]["allowed_template_ids_json"].is_null());
    assert!(!snapshot.tables.contains_key("web_shell_tickets"));
    assert!(!snapshot.tables.contains_key("workspace_leases"));
    assert!(!snapshot.tables.contains_key("idempotency_keys"));
    let serialized = serde_json::to_string(&snapshot).unwrap();
    let roundtrip: DatabaseSnapshot = serde_json::from_str(&serialized).unwrap();
    assert_eq!(roundtrip.tables["plugin_packages"][0]["enabled"], 1);
    assert_eq!(roundtrip.tables["plugin_packages"][0]["version"], 1);
    assert_eq!(
        roundtrip.tables["plugin_packages"][0]["source_confirmation"],
        "administrator_confirmed"
    );
    assert_eq!(
        roundtrip.tables["plugin_packages"][0]["source_ref"],
        "https://plugins.example/snapshot-plugin.mwcpkg"
    );
    assert!(!serialized.contains(secret_plaintext));
    assert!(!serialized.contains("line one"));
    assert!(!serialized.contains(signing_secret));
    assert!(!serialized.contains("BEGIN OPENSSH PRIVATE KEY"));
    assert!(!serialized.contains("snapshot-secret-token"));
    assert!(serialized.contains(TOKEN));
    assert!(!serialized.contains(std::str::from_utf8(&snapshot_asset()).unwrap()));
}

#[tokio::test]
async fn postgres_import_restores_dynamic_plugin_package_and_assets_when_configured() {
    let Ok(database_url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL snapshot test: MWC_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("mwc_snapshot_{}", Uuid::now_v7().simple());
    let administration = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&administration)
        .await
        .unwrap();
    let mut scoped_url = url::Url::parse(&database_url).unwrap();
    scoped_url
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let installation: InstallationId = "snapshot-pg".parse().unwrap();
    let source = Database::connect("sqlite::memory:", installation.clone())
        .await
        .unwrap();
    source.migrate().await.unwrap();
    let user = source
        .create_user_with_initial_key(
            "Snapshot Plugin User",
            TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            31_536_000,
            100,
        )
        .await
        .unwrap();
    let organization = source
        .create_organization(
            CreateOrganization {
                name: "Snapshot workspace org".to_owned(),
                owner_user_id: user.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let workspace = create_snapshot_workspace(&source, organization.id, user.user_id).await;
    install_snapshot_plugin(&source, user.user_id).await;
    source
        .patch_runtime_settings(Some(96), Some(25), 199)
        .await
        .unwrap();
    let snapshot = source.export_snapshot(200).await.unwrap();

    let target = Database::connect(scoped_url.as_str(), installation.clone())
        .await
        .unwrap();
    target.migrate().await.unwrap();

    // Import is replacement-only. Even ephemeral state that is intentionally
    // reset by export proves the destination is not empty.
    let Database::Postgres { pool, .. } = &target else {
        unreachable!("the import target is PostgreSQL");
    };
    let existing_event_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO events \
         (id, installation_id, organization_id, workspace_id, kind, payload_json, created_at) \
         VALUES ($1, 'snapshot-pg', $2, NULL, 'snapshot.fixture', '{}', 1)",
    )
    .bind(&existing_event_id)
    .bind(Uuid::now_v7().to_string())
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        target.import_snapshot(&snapshot).await,
        Err(StorageError::ImportDestinationNotEmpty)
    ));
    sqlx::query("DELETE FROM events WHERE id = $1")
        .bind(existing_event_id)
        .execute(pool)
        .await
        .unwrap();

    // Import validates the canonical short identity rather than accepting a
    // syntactically-valid snapshot row that could target another resource.
    // Every failure must roll the whole import transaction back.
    let mut invalid_snapshot = snapshot.clone();
    let invalid_workspace_row = invalid_snapshot.tables.get_mut("workspaces").unwrap()[0]
        .as_object_mut()
        .unwrap();
    invalid_workspace_row.insert(
        "short_id".to_owned(),
        serde_json::Value::String("0000000000000000".to_owned()),
    );
    assert!(matches!(
        target.import_snapshot(&invalid_snapshot).await,
        Err(StorageError::InvalidWorkspace)
    ));
    let Database::Postgres { pool, .. } = &target else {
        unreachable!("the import target is PostgreSQL");
    };
    let workspace_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspaces")
        .fetch_one(pool)
        .await
        .unwrap();
    let organization_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM organizations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(workspace_count, 0);
    assert_eq!(organization_count, 0);

    // Admission sums the columns while the controller reads the template.
    for (column, value) in [
        ("cpu_millis", 500),
        ("memory_mib", 1024),
        ("gpu_count", 1),
        ("disk_gib", 19),
        ("disk_gib", 30),
    ] {
        let mut wrong_charge = snapshot.clone();
        wrong_charge.tables.get_mut("workspaces").unwrap()[0][column] = value.into();
        assert!(matches!(
            target.import_snapshot(&wrong_charge).await,
            Err(StorageError::InvalidWorkspace)
        ));
    }

    // A v2 snapshot is a single runtime model. Supplying a removed dual-model
    // field is untrusted input and must be rejected before INSERT.
    for removed_field in [
        "runtime_namespace_scope",
        "runtime_namespace",
        "runtime_naming_scheme",
        "runtime_resource_prefix",
        "runtime_route_key",
        "arbitrary_unrecognized_workspace_snapshot_field",
    ] {
        let mut rejected_runtime_snapshot = snapshot.clone();
        rejected_runtime_snapshot
            .tables
            .get_mut("workspaces")
            .unwrap()[0]
            .as_object_mut()
            .unwrap()
            .insert(
                removed_field.to_owned(),
                serde_json::Value::String("untrusted".to_owned()),
            );
        assert!(matches!(
            target.import_snapshot(&rejected_runtime_snapshot).await,
            Err(StorageError::InvalidWorkspace)
        ));
    }

    let mut foreign_row_snapshot = snapshot.clone();
    for row in foreign_row_snapshot.tables.get_mut("users").unwrap() {
        row.as_object_mut().unwrap().insert(
            "installation_id".to_owned(),
            serde_json::Value::String("other-installation".to_owned()),
        );
    }
    assert!(matches!(
        target.import_snapshot(&foreign_row_snapshot).await,
        Err(StorageError::SnapshotRowInstallationMismatch { .. })
    ));
    let Database::Postgres { pool, .. } = &target else {
        unreachable!("the import target is PostgreSQL");
    };
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(user_count, 0);

    // Template validation is independent of workspace decoding: an unused,
    // malformed template must not be imported merely because no workspace
    // references it yet.
    let mut invalid_template_snapshot = snapshot.clone();
    let mut invalid_unused_template = invalid_template_snapshot
        .tables
        .get("workspace_templates")
        .unwrap()[0]
        .clone();
    invalid_unused_template["id"] = serde_json::Value::String(Uuid::now_v7().to_string());
    invalid_unused_template["name"] =
        serde_json::Value::String("Invalid unused template".to_owned());
    invalid_unused_template["template_yaml"] =
        serde_json::Value::String("not a workspace template".to_owned());
    invalid_template_snapshot
        .tables
        .get_mut("workspace_templates")
        .unwrap()
        .push(invalid_unused_template);
    let invalid_template_error = target
        .import_snapshot(&invalid_template_snapshot)
        .await
        .expect_err("a malformed unused template must reject the snapshot");
    assert!(
        matches!(invalid_template_error, StorageError::InvalidTemplate),
        "unexpected snapshot import error: {invalid_template_error:?}"
    );
    let Database::Postgres { pool, .. } = &target else {
        unreachable!("the import target is PostgreSQL");
    };
    let template_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_templates")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(template_count, 0);
    // Only the live Home operation can explain charging 30 GiB for a
    // workspace that still has a 20 GiB filesystem.
    let mut reserved = snapshot.clone();
    let names = WorkspaceRuntimeNames::for_workspace(
        &installation,
        &workspace.runtime,
        &workspace.short_id,
    )
    .unwrap()
    .resources;
    let mut payload = serde_json::json!({
        "volume": "home", "previous_gib": 20, "requested_gib": 30,
        "claim": {"name": names.data_pvc_ordinal_zero(), "uid": "home-uid"}, "rejection": null
    });
    reserved
        .tables
        .get_mut("jobs")
        .unwrap()
        .push(serde_json::json!({
            "id": Uuid::now_v7(), "installation_id": "snapshot-pg",
            "kind": "workspace_storage_growth", "workspace_id": workspace.id,
            "status": "pending", "payload_json": payload.to_string(), "available_at": 199,
            "attempts": 0, "created_at": 199, "updated_at": 199
        }));
    assert!(matches!(
        target.import_snapshot(&reserved).await,
        Err(StorageError::InvalidWorkspace)
    ));
    let mut alias = reserved.clone();
    alias.tables.get_mut("jobs").unwrap().last_mut().unwrap()["workspace_id"] =
        workspace.id.simple().to_string().into();
    assert!(matches!(
        target.import_snapshot(&alias).await,
        Err(StorageError::InvalidWorkspace)
    ));
    let mut misdirected = reserved.clone();
    let mut scratch = payload.clone();
    scratch["volume"] = "temporary_storage".into();
    let row = &mut misdirected.tables.get_mut("workspaces").unwrap()[0];
    let mut template =
        WorkspaceTemplateDocument::parse(row["template_snapshot_yaml"].as_str().unwrap()).unwrap();
    template.spec.storage_policy.temporary_storage_gib = 20;
    row["template_snapshot_yaml"] = template.to_yaml().unwrap().into();
    row["temporary_storage_gib"] = 20.into();
    row["scratch_volume_binding_json"] = serde_json::json!({
        "namespace":workspace.runtime.namespace(), "claim_name": names.data_pvc_ordinal_zero(),
        "claim_uid":"home-uid", "capacity_gib":20
    })
    .to_string()
    .into();
    misdirected
        .tables
        .get_mut("jobs")
        .unwrap()
        .last_mut()
        .unwrap()["payload_json"] = scratch.to_string().into();
    assert!(matches!(
        target.import_snapshot(&misdirected).await,
        Err(StorageError::InvalidWorkspace)
    ));
    let mut separate = misdirected;
    scratch["claim"] = serde_json::json!({"name":names.scratch_pvc(), "uid":"scratch-uid"});
    separate.tables.get_mut("workspaces").unwrap()[0]["scratch_volume_binding_json"] =
        serde_json::Value::Null;
    separate.tables.get_mut("jobs").unwrap().last_mut().unwrap()["payload_json"] =
        scratch.to_string().into();
    assert_imported_disk(&administration, &database_url, &separate, 20).await;
    reserved.tables.get_mut("workspaces").unwrap()[0]["disk_gib"] = 30.into();
    for status in ["failed", "completed"] {
        let mut finished = reserved.clone();
        finished.tables.get_mut("jobs").unwrap().last_mut().unwrap()["status"] = status.into();
        assert!(matches!(
            target.import_snapshot(&finished).await,
            Err(StorageError::InvalidWorkspace)
        ));
    }
    payload["rejection"] = "claim changed".into();
    let mut rejected = reserved.clone();
    rejected.tables.get_mut("jobs").unwrap().last_mut().unwrap()["payload_json"] =
        payload.to_string().into();
    assert!(matches!(
        target.import_snapshot(&rejected).await,
        Err(StorageError::InvalidWorkspace)
    ));
    rejected.tables.get_mut("workspaces").unwrap()[0]["disk_gib"] = 20.into();
    let mut applied = reserved.clone();
    let row = &mut applied.tables.get_mut("workspaces").unwrap()[0];
    let mut template =
        WorkspaceTemplateDocument::parse(row["template_snapshot_yaml"].as_str().unwrap()).unwrap();
    template.spec.resources.disk_gib = 30;
    row["template_snapshot_yaml"] = template.to_yaml().unwrap().into();
    for (case, expected) in [(reserved, 30), (rejected, 20), (applied, 30)] {
        assert_imported_disk(&administration, &database_url, &case, expected).await;
    }
    target.import_snapshot(&snapshot).await.unwrap();
    assert_eq!(target.cpu_overcommit_ratio().await.unwrap(), 25);
    assert_eq!(target.job_worker_concurrency().await.unwrap(), 96);
    let packages = target.list_plugin_packages().await.unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].plugin_id, "snapshot-plugin");
    assert!(packages[0].enabled);
    assert_eq!(packages[0].version, 1);
    assert_eq!(
        packages[0].approved_contributions,
        ["configuration", "ui_surfaces"]
    );
    assert_eq!(packages[0].source_kind, "url");
    assert_eq!(
        packages[0].source_ref,
        "https://plugins.example/snapshot-plugin.mwcpkg"
    );
    let assets = target.plugin_assets("snapshot-plugin").await.unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].content, snapshot_asset());
    assert!(target.plugin_catalog_revision().await.unwrap() >= 1);
    assert_eq!(
        target
            .get_workspace_by_route_key(&format!("snapshot-pg-{}", workspace.short_id))
            .await
            .unwrap()
            .runtime,
        workspace.runtime
    );

    drop(target);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&administration)
        .await
        .unwrap();
    administration.close().await;
}

async fn assert_imported_disk(
    admin: &sqlx::PgPool,
    url: &str,
    snapshot: &DatabaseSnapshot,
    expected: i64,
) {
    let schema = format!("mwc_growth_{}", Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let db = Database::connect(scoped.as_str(), snapshot.installation_id.parse().unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    db.import_snapshot(snapshot).await.unwrap();
    let Database::Postgres { pool, .. } = &db else {
        unreachable!()
    };
    let charged: i64 = sqlx::query_scalar("SELECT disk_gib FROM workspaces")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(charged, expected);
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin)
        .await
        .unwrap();
}

async fn create_snapshot_workspace(
    database: &Database,
    organization_id: Uuid,
    user_id: Uuid,
) -> memeloop_workspace_control::workspaces::Workspace {
    const IMAGE: &str = "registry.example/snapshot-workspace:1";
    database
        .upsert_image_policy(IMAGE, true, 102)
        .await
        .unwrap();
    let resources = Resources {
        cpu_millis: 1_000,
        memory_mib: 2_048,
        gpu_count: 0,
        disk_gib: 20,
    };
    let yaml = WorkspaceTemplateDocument::new(
        "Snapshot workspace",
        WorkspaceTemplateSpec::standard(IMAGE, AccessMode::Internal, resources),
    )
    .to_yaml()
    .unwrap();
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml,
            },
            true,
            103,
        )
        .await
        .unwrap();
    database
        .create_workspace(
            CreateWorkspace {
                organization_id,
                owner_id: user_id,
                name: "snapshot-workspace".to_owned(),
                template_id: template.id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            user_id,
            104,
        )
        .await
        .unwrap()
}

async fn install_snapshot_plugin(database: &Database, user_id: Uuid) {
    let asset = snapshot_asset();
    let asset_digest = format!("{:x}", Sha256::digest(&asset));
    let manifest = serde_json::json!({
        "id": "snapshot-plugin",
        "name": "Snapshot plugin",
        "version": "1.2.3",
        "description": "Snapshot transfer fixture",
        "wit_version": "0.2.0",
        "wasm": null,
        "workspace_create_policy": false,
        "denial_codes": [],
        "configuration": {
            "schema": {
                "type": "object",
                "properties": {"label": {"type": "string"}},
                "additionalProperties": false
            },
            "default": {"label": "snapshot"}
        },
        "assets": [{
            "path": "index.html",
            "media_type": "text/html",
            "sha256": asset_digest,
            "size_bytes": asset.len()
        }],
        "ui_surfaces": [{
            "id": "snapshot-panel",
            "title": "Snapshot panel",
            "placement": "admin_tab",
            "entrypoint": "index.html",
            "allowed_bridge_methods": ["theme.read"]
        }],
        "api_routes": [],
        "api_middleware": []
    })
    .to_string();
    let package_digest = format!("{:x}", Sha256::digest(b"snapshot-plugin-package"));
    let contributions = vec!["configuration".to_owned(), "ui_surfaces".to_owned()];
    let inspection = database
        .store_plugin_inspection(StorePluginInspection {
            plugin_id: "snapshot-plugin".to_owned(),
            manifest_json: manifest,
            component_bytes: None,
            package_digest: package_digest.clone(),
            size_bytes: asset.len() as u64,
            source_kind: "url".to_owned(),
            source_ref:
                "https://plugins.example/snapshot-plugin.mwcpkg?token=snapshot-secret-token"
                    .to_owned(),
            source_confirmation: "administrator_confirmed".to_owned(),
            declared_contributions: contributions.clone(),
            assets: vec![PluginAssetBlob {
                path: "index.html".to_owned(),
                media_type: "text/html".to_owned(),
                content: asset,
                digest: asset_digest,
            }],
            created_by: user_id,
            now: 104,
            expires_at: 1_004,
        })
        .await
        .unwrap();
    assert_eq!(
        inspection.source_ref,
        "https://plugins.example/snapshot-plugin.mwcpkg"
    );
    database
        .confirm_plugin_install(ConfirmPluginInstall {
            inspection_id: inspection.id,
            expected_digest: &package_digest,
            expected_package_version: 0,
            approved_contributions: &contributions,
            enabled: true,
            actor_user_id: user_id,
            now: 105,
        })
        .await
        .unwrap();
}

fn snapshot_asset() -> Vec<u8> {
    b"<!doctype html><title>Snapshot plugin</title>".to_vec()
}
