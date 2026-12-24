use memeloop_workspace_control::{
    auth::Role,
    crypto::EnvelopeCipher,
    injections::{InjectionItem, InjectionKind, InjectionScope, InjectionValue},
    quota::{QuotaResources, Resources},
    storage::{
        AdmittedWorkspaceCreation, CreateOrganization, CreateWorkspace, CreateWorkspaceTemplate,
        Database, IdempotencyDecision, InjectionScopeRef, StorageError,
    },
    templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec},
    workspace_runtime::{WORKSPACE_NAMESPACE, WorkspaceRuntimeNames},
    workspaces::{AccessMode, WorkspaceAction, WorkspaceObservation, WorkspaceState},
};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const ADMIN_TOKEN: &str = "admin-token-0000000000000000000000000000";

async fn database() -> Database {
    let database = Database::connect("sqlite::memory:", "business-test".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
        .upsert_image_policy("registry.example/workspace:1", true, 1)
        .await
        .unwrap();
    database
}

async fn create_template(
    database: &Database,
    organization_id: Uuid,
    name: &str,
    image: &str,
    access_mode: AccessMode,
    resources: Resources,
    now: i64,
) -> Uuid {
    let yaml = WorkspaceTemplateDocument::new(
        name,
        WorkspaceTemplateSpec::standard(image, access_mode, resources),
    )
    .to_yaml()
    .unwrap();
    database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization_id),
                yaml,
            },
            true,
            now,
        )
        .await
        .unwrap()
        .id
}

async fn assert_conditional_template_save(database: Database) {
    database.migrate().await.unwrap();
    let spec = WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    let yaml = |name| {
        WorkspaceTemplateDocument::new(name, spec.clone())
            .to_yaml()
            .unwrap()
    };
    let baseline = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: None,
                yaml: yaml("Original"),
            },
            true,
            100,
        )
        .await
        .unwrap();
    let first = yaml("First edit");
    let second = yaml("Second edit");
    assert!(matches!(
        database
            .replace_workspace_template(
                baseline.id,
                baseline.yaml.trim_end_matches('\n'),
                &first,
                true,
                101,
            )
            .await,
        Err(StorageError::TemplateUpdateConflict)
    ));

    // Both writers save against the same original text and timestamp.
    let (first_result, second_result) = tokio::join!(
        database.replace_workspace_template(baseline.id, &baseline.yaml, &first, true, 101),
        database.replace_workspace_template(baseline.id, &baseline.yaml, &second, true, 101),
    );
    let winning_yaml = match (first_result, second_result) {
        (Ok(saved), Err(StorageError::TemplateUpdateConflict)) => {
            assert_eq!(saved.yaml, first);
            first
        }
        (Err(StorageError::TemplateUpdateConflict), Ok(saved)) => {
            assert_eq!(saved.yaml, second);
            second
        }
        results => panic!("expected exactly one template save and one conflict, got {results:?}"),
    };
    assert_eq!(
        database
            .get_workspace_template(baseline.id)
            .await
            .unwrap()
            .yaml,
        winning_yaml
    );
}

#[tokio::test]
async fn sqlite_template_save_rejects_a_stale_baseline() {
    let database = Database::connect("sqlite::memory:", "templates-sqlite".parse().unwrap())
        .await
        .unwrap();
    assert_conditional_template_save(database).await;
}

#[tokio::test]
async fn postgres_template_save_rejects_a_stale_baseline() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL template save test: MWC_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("mwc_templates_{}", Uuid::now_v7().simple());
    let administration = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&administration)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let database = Database::connect(scoped.as_str(), "templates-pg".parse().unwrap())
        .await
        .unwrap();
    let result = tokio::spawn(assert_conditional_template_save(database)).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&administration)
        .await
        .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn unconfigured_image_allowlist_defaults_to_deny() {
    let database = Database::connect("sqlite::memory:", "default-deny".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Default deny".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Unconfigured image",
        "registry.example/workspace:unconfigured",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
        101,
    )
    .await;
    let result = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "must-be-rejected".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            102,
        )
        .await;
    assert!(matches!(result, Err(StorageError::ImageNotAllowed)));
}

#[tokio::test]
async fn inline_injection_failure_rolls_back_workspace_and_first_job() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Atomic inline".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Atomic inline",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
        101,
    )
    .await;
    let result = database
        .create_workspace_with_inline_injections(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "must-roll-back".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            &cipher,
            &[InjectionItem {
                key: "invalid-binary".to_owned(),
                kind: InjectionKind::SecretFile,
                target: "/run/secrets/invalid".to_owned(),
                value: InjectionValue::Base64("not base64!".to_owned()),
                sensitive: true,
                locked: false,
                version: 0,
                file_mode: Some(0o600),
                owner: None,
                group: None,
                template_selector: None,
                labels: BTreeMap::new(),
            }],
            true,
            admin.user_id,
            102,
        )
        .await;
    assert!(matches!(
        result,
        Err(StorageError::InvalidEncryptedInjection)
    ));
    assert!(
        database
            .list_workspaces(organization.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(database.job_counts().await.unwrap().pending, 0);
}

#[tokio::test]
async fn admitted_template_must_match_the_transactional_workspace_snapshot() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Admission snapshot".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let resources = Resources {
        cpu_millis: 1_000,
        memory_mib: 2_048,
        gpu_count: 0,
        disk_gib: 20,
    };
    let template_id = create_template(
        &database,
        organization.id,
        "Original",
        "registry.example/workspace:1",
        AccessMode::Internal,
        resources,
        102,
    )
    .await;
    let admitted_yaml = database
        .get_workspace_template(template_id)
        .await
        .unwrap()
        .yaml;
    database
        .replace_workspace_template(
            template_id,
            &admitted_yaml,
            &WorkspaceTemplateDocument::new(
                "Changed",
                WorkspaceTemplateSpec::standard(
                    "registry.example/workspace:1",
                    AccessMode::Internal,
                    resources,
                ),
            )
            .to_yaml()
            .unwrap(),
            true,
            103,
        )
        .await
        .unwrap();
    let result = database
        .create_workspace_with_admitted_template(AdmittedWorkspaceCreation {
            command: CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "rejected-race".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            placement: Default::default(),
            inline_injections: None,
            admitted_template_yaml: &admitted_yaml,
            cpu_overcommit_ratio: 10,
            allow_cluster_access: true,
            actor_user_id: admin.user_id,
            now: 104,
        })
        .await;
    assert!(matches!(result, Err(StorageError::TemplateNotFound)));
    assert!(
        database
            .list_workspaces(organization.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn workspace_runtime_identity_uses_the_product_namespace() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Shared runtime".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Shared runtime",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
        102,
    )
    .await;
    let admitted_yaml = database
        .get_workspace_template(template_id)
        .await
        .unwrap()
        .yaml;
    let workspace = database
        .create_workspace_with_admitted_template(AdmittedWorkspaceCreation {
            command: CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "shared-runtime".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            placement: Default::default(),
            inline_injections: None,
            admitted_template_yaml: &admitted_yaml,
            cpu_overcommit_ratio: 10,
            allow_cluster_access: true,
            actor_user_id: admin.user_id,
            now: 103,
        })
        .await
        .unwrap();

    assert_eq!(workspace.runtime.namespace(), WORKSPACE_NAMESPACE);
    let runtime_names = WorkspaceRuntimeNames::for_workspace(
        &"business-test".parse().unwrap(),
        &workspace.runtime,
        &workspace.short_id,
    )
    .unwrap();
    assert_eq!(
        runtime_names.resource_prefix,
        format!("w-{}", workspace.short_id)
    );
    assert_eq!(
        runtime_names.route_key,
        format!("business-test-{}", workspace.short_id)
    );
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap().runtime,
        workspace.runtime
    );
    assert_eq!(
        database
            .get_workspace_by_route_key(&runtime_names.route_key)
            .await
            .unwrap()
            .id,
        workspace.id
    );
}

#[tokio::test]
async fn enabled_template_can_be_deleted_only_when_unreferenced() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Template lifecycle".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let resources = Resources {
        cpu_millis: 1_000,
        memory_mib: 2_048,
        gpu_count: 0,
        disk_gib: 20,
    };
    let template_id = create_template(
        &database,
        organization.id,
        "Referenced",
        "registry.example/workspace:1",
        AccessMode::Internal,
        resources,
        102,
    )
    .await;
    database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "keeps-snapshot".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            103,
        )
        .await
        .unwrap();
    assert!(matches!(
        database.delete_workspace_template(template_id, true).await,
        Err(StorageError::TemplateInUse)
    ));

    let unused_id = create_template(
        &database,
        organization.id,
        "Unused",
        "registry.example/workspace:1",
        AccessMode::Internal,
        resources,
        105,
    )
    .await;
    let deleted = database
        .delete_workspace_template(unused_id, true)
        .await
        .unwrap();
    assert!(deleted.enabled);
    assert!(matches!(
        database.get_workspace_template(unused_id).await,
        Err(StorageError::TemplateNotFound)
    ));
}

#[tokio::test]
async fn workspace_resource_override_is_validated_and_snapshotted() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Resource override".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Resource defaults",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
        102,
    )
    .await;
    let overridden = Resources {
        cpu_millis: 10_000,
        memory_mib: 10_240,
        gpu_count: 0,
        disk_gib: 100,
    };
    let template = database.get_workspace_template(template_id).await.unwrap();
    let command = |name: &str, temporary_storage_gib| CreateWorkspace {
        organization_id: organization.id,
        owner_id: admin.user_id,
        name: name.to_owned(),
        template_id,
        resources: None,
        temporary_storage_gib,
        use_longhorn: false,
        organization_injection_refs: None,
        user_injection_refs: None,
    };
    let default_workspace = database
        .create_workspace(command("template-defaults", None), true, admin.user_id, 103)
        .await
        .unwrap();
    assert_eq!(
        default_workspace.template.storage_policy,
        template.template.storage_policy
    );
    let workspace = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "large-workspace".to_owned(),
                template_id,
                resources: Some(overridden),
                temporary_storage_gib: Some(64),
                use_longhorn: true,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            103,
        )
        .await
        .unwrap();
    assert_eq!(workspace.template.resources, overridden);
    assert_eq!(workspace.template.storage_policy.temporary_storage_gib, 64);
    assert!(workspace.template.storage_policy.use_longhorn);
    assert!(!default_workspace.template.storage_policy.use_longhorn);
    assert_eq!(
        database.get_workspace(workspace.id).await.unwrap(),
        workspace
    );
    assert_eq!(
        database
            .get_workspace(workspace.id)
            .await
            .unwrap()
            .template
            .resources,
        overridden
    );

    let invalid = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "below-pod-request".to_owned(),
                template_id,
                resources: Some(Resources {
                    cpu_millis: 500,
                    memory_mib: 1_024,
                    gpu_count: 0,
                    disk_gib: 20,
                }),
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            104,
        )
        .await;
    assert!(matches!(invalid, Err(StorageError::InvalidWorkspace)));

    let jobs_before_invalid = database.job_counts().await.unwrap();
    for capacity in [8_589_934_592_u64, u64::MAX] {
        let invalid = database
            .create_workspace(
                command(&format!("invalid-scratch-{capacity}"), Some(capacity)),
                true,
                admin.user_id,
                104,
            )
            .await;
        assert!(matches!(invalid, Err(StorageError::InvalidWorkspace)));
    }
    assert_eq!(
        database.job_counts().await.unwrap().pending,
        jobs_before_invalid.pending
    );
    assert_eq!(
        database
            .get_workspace_template(template_id)
            .await
            .unwrap()
            .yaml,
        template.yaml
    );
    assert_eq!(
        database.get_workspace(default_workspace.id).await.unwrap(),
        default_workspace
    );

    database
        .set_organization_quota(
            organization.id,
            QuotaResources {
                cpu_millis: 11_000,
                memory_mib: 12_288,
                gpu_count: 0,
                disk_gib: 120,
                ..QuotaResources::default()
            },
            105,
        )
        .await
        .unwrap();
    let quota_rejected = database
        .create_workspace(
            command("scratch-does-not-bypass-quota", Some(1)),
            true,
            admin.user_id,
            106,
        )
        .await;
    assert!(matches!(quota_rejected, Err(StorageError::Quota(_))));
}

#[tokio::test]
async fn image_allowlist_and_template_contract_are_admitted_atomically() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Catalog Org".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let image = "registry.example/workspace@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    database
        .upsert_image_policy(image, true, 102)
        .await
        .unwrap();
    let resources = Resources {
        cpu_millis: 2_000,
        memory_mib: 4_096,
        gpu_count: 0,
        disk_gib: 50,
    };
    let mut template_spec = WorkspaceTemplateSpec::standard(image, AccessMode::Internal, resources);
    template_spec.workspace_user = "rust-dev".to_owned();
    template_spec.workspace_home = "/home/rust-dev".to_owned();
    let mut privileged_spec = template_spec.clone();
    privileged_spec.cluster_access = true;
    assert!(matches!(
        database
            .create_workspace_template(
                CreateWorkspaceTemplate {
                    organization_id: Some(organization.id),
                    yaml: WorkspaceTemplateDocument::new("Privileged", privileged_spec)
                        .to_yaml()
                        .unwrap(),
                },
                false,
                103,
            )
            .await,
        Err(StorageError::PrivilegedTemplateForbidden)
    ));
    let template = database
        .create_workspace_template(
            CreateWorkspaceTemplate {
                organization_id: Some(organization.id),
                yaml: WorkspaceTemplateDocument::new("Rust", template_spec.clone())
                    .to_yaml()
                    .unwrap(),
            },
            true,
            103,
        )
        .await
        .unwrap();
    let command = CreateWorkspace {
        organization_id: organization.id,
        owner_id: admin.user_id,
        name: "contract-ok".to_owned(),
        template_id: template.id,
        resources: None,
        temporary_storage_gib: None,
        use_longhorn: false,
        organization_injection_refs: Some(vec!["org-key".to_owned()]),
        user_injection_refs: Some(Vec::new()),
    };
    let created = database
        .create_workspace(command.clone(), true, admin.user_id, 104)
        .await
        .unwrap();
    template_spec.cpu_overcommit_ratio = Some(10);
    assert_eq!(created.template, template_spec);
    assert_eq!(
        database.get_workspace(created.id).await.unwrap().template,
        template_spec
    );
    let refs = database.workspace_injection_refs(created.id).await.unwrap();
    assert_eq!(refs.organization, Some(vec!["org-key".to_owned()]));
    assert_eq!(refs.user, Some(Vec::new()));
    let metrics = database.workspace_metrics().await.unwrap();
    assert_eq!(metrics.states.get("provisioning"), Some(&1));
    assert_eq!(metrics.users.len(), 1);
    assert_eq!(metrics.users[0].user_id, admin.user_id);
    assert_eq!(
        metrics.users[0].resources,
        QuotaResources::for_workspace(
            resources,
            template_spec.storage_policy.temporary_storage_gib,
        )
    );
    let mut changed_template_spec = template_spec.clone();
    changed_template_spec.resources.cpu_millis = 3_000;
    changed_template_spec.pod_requests.cpu_millis = 3_000;
    database
        .replace_workspace_template(
            template.id,
            &template.yaml,
            &WorkspaceTemplateDocument::new("Rust expanded", changed_template_spec)
                .to_yaml()
                .unwrap(),
            true,
            105,
        )
        .await
        .unwrap();
    assert_eq!(
        database.get_workspace(created.id).await.unwrap().template,
        template_spec
    );
    let mut missing_template = command;
    missing_template.name = "contract-changed".to_owned();
    missing_template.template_id = Uuid::now_v7();
    assert!(matches!(
        database
            .create_workspace(missing_template, true, admin.user_id, 105)
            .await,
        Err(StorageError::TemplateNotFound)
    ));
    let unapproved_template = create_template(
        &database,
        organization.id,
        "Unapproved",
        "registry.example/unapproved:latest",
        AccessMode::Internal,
        resources,
        105,
    )
    .await;
    let not_allowed = CreateWorkspace {
        organization_id: organization.id,
        owner_id: admin.user_id,
        name: "image-rejected".to_owned(),
        template_id: unapproved_template,
        resources: None,
        temporary_storage_gib: None,
        use_longhorn: false,
        organization_injection_refs: None,
        user_injection_refs: None,
    };
    assert!(matches!(
        database
            .create_workspace(not_allowed, true, admin.user_id, 106)
            .await,
        Err(StorageError::ImageNotAllowed)
    ));
}

#[tokio::test]
async fn authentication_and_organization_membership_are_persisted() {
    let database = database().await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let expiry = now + 24 * 60 * 60;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            expiry,
            now,
        )
        .await
        .unwrap();
    assert!(database.authenticate("wrong").await.unwrap().is_none());
    let authenticated = database.authenticate(ADMIN_TOKEN).await.unwrap().unwrap();
    assert_eq!(authenticated.user_id, admin.user_id);
    assert!(authenticated.system_admin);

    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Example".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let authenticated = database.authenticate(ADMIN_TOKEN).await.unwrap().unwrap();
    assert_eq!(authenticated.memberships.len(), 1);
    assert_eq!(
        authenticated.memberships[0].organization_id,
        organization.id
    );
}

#[tokio::test]
async fn workspace_creation_enforces_quota_and_enqueues_lifecycle_actions() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Quota Org".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    database
        .set_organization_quota(
            organization.id,
            QuotaResources {
                cpu_millis: 1_000,
                memory_mib: 2_048,
                gpu_count: 0,
                disk_gib: 20,
                temporary_storage_gib: 100,
            },
            102,
        )
        .await
        .unwrap();
    database
        .set_user_quota(
            admin.user_id,
            QuotaResources {
                cpu_millis: 700,
                memory_mib: 2_048,
                gpu_count: 0,
                disk_gib: 20,
                temporary_storage_gib: 10,
            },
            102,
        )
        .await
        .unwrap();

    let first_template = create_template(
        &database,
        organization.id,
        "First",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 600,
            memory_mib: 512,
            gpu_count: 0,
            disk_gib: 5,
        },
        102,
    )
    .await;
    let second_template = create_template(
        &database,
        organization.id,
        "Second",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 50,
            memory_mib: 512,
            gpu_count: 0,
            disk_gib: 5,
        },
        102,
    )
    .await;
    let command = |name: &str, template_id| CreateWorkspace {
        organization_id: organization.id,
        owner_id: admin.user_id,
        name: name.to_owned(),
        template_id,
        resources: None,
        temporary_storage_gib: None,
        use_longhorn: false,
        organization_injection_refs: None,
        user_injection_refs: None,
    };
    let workspace = database
        .create_workspace(command("first", first_template), true, admin.user_id, 103)
        .await
        .unwrap();
    assert_eq!(workspace.state, WorkspaceState::Provisioning);
    assert_eq!(workspace.template.resources.cpu_millis, 600);
    let created_events = database
        .list_events(organization.id, None, 100)
        .await
        .unwrap();
    assert_eq!(created_events.len(), 1);
    assert_eq!(created_events[0].kind, "workspace.state_changed");
    assert_eq!(created_events[0].workspace_id, Some(workspace.id));
    assert_eq!(created_events[0].payload["state"], "provisioning");
    let second_workspace = database
        .create_workspace(command("second", second_template), true, admin.user_id, 104)
        .await
        .unwrap();
    assert_eq!(second_workspace.state, WorkspaceState::Provisioning);
    assert_eq!(
        database
            .list_workspaces(organization.id)
            .await
            .unwrap()
            .len(),
        2
    );

    let ready = database
        .record_workspace_observation(
            workspace.id,
            workspace.generation,
            WorkspaceObservation::Ready,
            admin.user_id,
            105,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.state, WorkspaceState::Ready);
    let stopping = database
        .request_workspace_action(workspace.id, WorkspaceAction::Stop, admin.user_id, 106)
        .await
        .unwrap();
    assert_eq!(stopping.state, WorkspaceState::Stopping);
    assert_eq!(ready.generation, 1);
    assert_eq!(stopping.generation, 2);
    let events = database
        .list_events(organization.id, None, 100)
        .await
        .unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[3].payload["action"], "stop");
    assert_eq!(events[3].payload["state"], "stopping");
}

#[tokio::test]
async fn idempotency_key_conflicts_and_replays_exact_response() {
    let database = database().await;
    assert_eq!(
        database
            .begin_idempotency("user:create-workspace", "request-1", "hash-a", 10, 100)
            .await
            .unwrap(),
        IdempotencyDecision::Reserved
    );
    assert_eq!(
        database
            .begin_idempotency("user:create-workspace", "request-1", "hash-a", 11, 100)
            .await
            .unwrap(),
        IdempotencyDecision::InProgress
    );
    assert_eq!(
        database
            .begin_idempotency("user:create-workspace", "request-1", "hash-b", 11, 100)
            .await
            .unwrap(),
        IdempotencyDecision::Conflict
    );
    database
        .finish_idempotency(
            "user:create-workspace",
            "request-1",
            "hash-a",
            201,
            r#"{"id":"one"}"#,
        )
        .await
        .unwrap();
    let IdempotencyDecision::Replay(replay) = database
        .begin_idempotency("user:create-workspace", "request-1", "hash-a", 12, 100)
        .await
        .unwrap()
    else {
        panic!("expected replay");
    };
    assert_eq!(replay.status_code, 201);
    assert_eq!(replay.response_json, r#"{"id":"one"}"#);

    assert_eq!(
        database
            .begin_idempotency("user:create-workspace", "request-1", "hash-c", 101, 200)
            .await
            .unwrap(),
        IdempotencyDecision::Reserved
    );
}

#[tokio::test]
async fn confirmed_deletion_scrubs_sensitive_workspace_state_and_keeps_a_tombstone() {
    let database = database().await;
    let cipher =
        EnvelopeCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "Deletion Org".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Deletion",
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
        101,
    )
    .await;
    let workspace = database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "sensitive-name".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            102,
        )
        .await
        .unwrap();
    let scope = InjectionScopeRef {
        scope: InjectionScope::Workspace,
        scope_id: workspace.id,
    };
    database
        .replace_injection(
            &cipher,
            scope,
            InjectionItem {
                key: "secret".to_owned(),
                kind: InjectionKind::SecretFile,
                target: "/home/workspace/secret".to_owned(),
                value: InjectionValue::Utf8("delete-me".to_owned()),
                sensitive: true,
                locked: false,
                version: 0,
                file_mode: Some(0o600),
                owner: Some("workspace".to_owned()),
                group: Some("workspace".to_owned()),
                template_selector: None,
                labels: BTreeMap::new(),
            },
            admin.user_id,
            103,
        )
        .await
        .unwrap();
    database
        .ensure_workspace_ssh_identity(&cipher, workspace.id, 104)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            workspace.id,
            workspace.generation,
            WorkspaceObservation::Ready,
            admin.user_id,
            105,
        )
        .await
        .unwrap()
        .unwrap();
    let ticket = database
        .issue_web_shell_ticket(organization.id, workspace.id, admin.user_id, 106, 60)
        .await
        .unwrap();
    let deleting = database
        .request_workspace_action(workspace.id, WorkspaceAction::Delete, admin.user_id, 107)
        .await
        .unwrap();
    database
        .record_workspace_observation(
            workspace.id,
            deleting.generation,
            WorkspaceObservation::Deleted,
            admin.user_id,
            108,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        database.get_workspace(workspace.id).await,
        Err(StorageError::WorkspaceNotFound)
    ));
    assert!(
        database
            .list_injection_summaries(scope)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        database
            .workspace_ssh_public_identity(workspace.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        database
            .consume_web_shell_ticket(&ticket.ticket, workspace.id, 109)
            .await
            .unwrap()
            .is_none()
    );
    let snapshot = serde_json::to_string(&database.export_snapshot(110).await.unwrap()).unwrap();
    assert!(snapshot.contains("workspace_tombstones"));
    assert!(!snapshot.contains("delete-me"));
    assert!(!snapshot.contains("sensitive-name"));
    assert!(!snapshot.contains("sensitive-image"));
}

#[tokio::test]
async fn user_injection_change_reconciles_every_workspace_the_user_can_access() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
            true,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(true),
            31_536_000,
            100,
        )
        .await
        .unwrap();
    let member = database
        .create_user_with_initial_key(
            "Member",
            "member-token-000000000000000000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            101,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Reconcile Org".to_owned(),
                owner_user_id: admin.user_id,
            },
            102,
        )
        .await
        .unwrap();
    database
        .upsert_membership(organization.id, member.user_id, Role::Member, 103)
        .await
        .unwrap();
    let template_id = create_template(
        &database,
        organization.id,
        "Shared",
        "registry.example/workspace:1",
        AccessMode::Public,
        Resources {
            cpu_millis: 500,
            memory_mib: 512,
            gpu_count: 0,
            disk_gib: 5,
        },
        103,
    )
    .await;
    database
        .create_workspace(
            CreateWorkspace {
                organization_id: organization.id,
                owner_id: admin.user_id,
                name: "shared".to_owned(),
                template_id,
                resources: None,
                temporary_storage_gib: None,
                use_longhorn: false,
                organization_injection_refs: None,
                user_injection_refs: None,
            },
            true,
            admin.user_id,
            104,
        )
        .await
        .unwrap();

    let affected = database
        .enqueue_injection_reconciles(
            InjectionScopeRef {
                scope: InjectionScope::User,
                scope_id: member.user_id,
            },
            105,
        )
        .await
        .unwrap();
    assert_eq!(affected, 1);
    assert_eq!(database.job_counts().await.unwrap().pending, 2);
}

#[tokio::test]
async fn cpu_overcommit_is_frozen_for_all_creation_paths_and_existing_snapshots_stay_unscaled() {
    let database = database().await;
    let admin = database
        .create_user_with_initial_key(
            "Admin",
            ADMIN_TOKEN,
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
                name: "CPU snapshots".to_owned(),
                owner_user_id: admin.user_id,
            },
            101,
        )
        .await
        .unwrap();
    let resources = Resources {
        cpu_millis: 1_000,
        memory_mib: 2_048,
        gpu_count: 0,
        disk_gib: 20,
    };
    let template_id = create_template(
        &database,
        organization.id,
        "CPU",
        "registry.example/workspace:1",
        AccessMode::Internal,
        resources,
        102,
    )
    .await;
    let template = database.get_workspace_template(template_id).await.unwrap();
    let command = |name: &str, resources| CreateWorkspace {
        organization_id: organization.id,
        owner_id: admin.user_id,
        name: name.to_owned(),
        template_id,
        resources,
        temporary_storage_gib: None,
        use_longhorn: false,
        organization_injection_refs: None,
        user_injection_refs: None,
    };
    let fresh = database
        .create_workspace(command("fresh", None), true, admin.user_id, 103)
        .await
        .unwrap();
    assert_eq!(fresh.template.cpu_overcommit_ratio, Some(10));
    let cipher =
        EnvelopeCipher::from_base64(&EnvelopeCipher::generate_base64_key().unwrap()).unwrap();
    let inline = database
        .create_workspace_with_inline_injections(
            command("inline", None),
            &cipher,
            &[],
            true,
            admin.user_id,
            103,
        )
        .await
        .unwrap();
    assert_eq!(inline.template.cpu_overcommit_ratio, Some(10));
    let overridden = database
        .create_workspace(
            command(
                "override",
                Some(Resources {
                    cpu_millis: 2_000,
                    ..resources
                }),
            ),
            true,
            admin.user_id,
            104,
        )
        .await
        .unwrap();
    assert_eq!(overridden.template.cpu_overcommit_ratio, Some(10));
    assert_eq!(overridden.template.resources.cpu_millis, 2_000);
    let jobs_before_settings = database.job_counts().await.unwrap();
    database
        .patch_runtime_settings(None, Some(20), 105)
        .await
        .unwrap();
    assert_eq!(
        database.job_counts().await.unwrap().pending,
        jobs_before_settings.pending
    );
    assert_eq!(database.get_workspace(fresh.id).await.unwrap(), fresh);
    let admitted = database
        .create_workspace_with_admitted_template(AdmittedWorkspaceCreation {
            command: command("admitted-before-settings-change", None),
            placement: Default::default(),
            inline_injections: None,
            admitted_template_yaml: &template.yaml,
            cpu_overcommit_ratio: 10,
            allow_cluster_access: true,
            actor_user_id: admin.user_id,
            now: 106,
        })
        .await
        .unwrap();
    assert_eq!(admitted.template.cpu_overcommit_ratio, Some(10));
    assert_eq!(
        database.get_workspace(fresh.id).await.unwrap().template,
        fresh.template
    );
    assert_eq!(
        database
            .get_workspace(overridden.id)
            .await
            .unwrap()
            .template,
        overridden.template
    );
    assert_eq!(
        database.get_workspace(admitted.id).await.unwrap().template,
        admitted.template
    );
    let future = database
        .create_workspace(command("future", None), true, admin.user_id, 107)
        .await
        .unwrap();
    assert_eq!(future.template.cpu_overcommit_ratio, Some(20));
    let mut explicit = template.template.clone();
    explicit.cpu_overcommit_ratio = Some(1);
    database
        .replace_workspace_template(
            template_id,
            &template.yaml,
            &WorkspaceTemplateDocument::new("Explicit no overcommit", explicit)
                .to_yaml()
                .unwrap(),
            true,
            108,
        )
        .await
        .unwrap();
    let no_overcommit = database
        .create_workspace(command("explicit-one", None), true, admin.user_id, 109)
        .await
        .unwrap();
    assert_eq!(no_overcommit.template.cpu_overcommit_ratio, Some(1));
    let Database::Sqlite { pool, .. } = &database else {
        unreachable!()
    };
    sqlx::query("UPDATE workspaces SET template_snapshot_yaml = ?1 WHERE id = ?2")
        .bind(&template.yaml)
        .bind(fresh.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    database
        .patch_runtime_settings(None, Some(50), 110)
        .await
        .unwrap();
    let existing = database.get_workspace(fresh.id).await.unwrap();
    assert_eq!(existing.template.cpu_overcommit_ratio, None);
    assert_eq!(existing.template.cpu_request_millis(1_000), 1_000);
}
