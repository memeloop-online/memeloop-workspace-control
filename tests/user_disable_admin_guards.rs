use memeloop_workspace_control::{
    auth::{ApiKeyScope, Role},
    config::InstallationId,
    storage::{CreateOrganization, Database, StorageError},
};
use uuid::Uuid;

async fn database(name: &str) -> Database {
    let installation_id: InstallationId = name.parse().unwrap();
    let database = Database::connect("sqlite::memory:", installation_id)
        .await
        .unwrap();
    database.migrate().await.unwrap();
    database
}

#[tokio::test]
async fn sqlite_initial_owner_must_remain_active() {
    check_initial_owner(&database("initial-owner").await).await;
}

async fn check_initial_owner(database: &Database) {
    let owner = database
        .create_user_with_initial_key(
            "Owner",
            "initial-owner-guard-token-000000000000000",
            false,
            ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let command = CreateOrganization {
        name: "Initial owner".to_owned(),
        owner_user_id: owner.user_id,
    };
    database
        .update_user(owner.user_id, None, None, Some(true))
        .await
        .unwrap();
    assert!(matches!(
        database.create_organization(command.clone(), 2).await,
        Err(StorageError::UserNotFound)
    ));
    assert!(
        database
            .list_organizations_for(owner.user_id, true)
            .await
            .unwrap()
            .is_empty()
    );

    database
        .update_user(owner.user_id, None, None, Some(false))
        .await
        .unwrap();
    let (create, disable) = tokio::join!(
        database.create_organization(command, 3),
        database.update_user(owner.user_id, None, None, Some(true)),
    );
    let organizations = database
        .list_organizations_for(owner.user_id, true)
        .await
        .unwrap();
    match (create, disable) {
        (Ok(org), Err(StorageError::LastOrganizationAdmin)) => {
            assert_eq!(organizations, vec![org]);
            database.get_user_profile(owner.user_id).await.unwrap();
        }
        (Err(StorageError::UserNotFound), Ok(user)) => {
            assert!(user.disabled);
            assert!(organizations.is_empty());
        }
        result => panic!("unexpected create/disable outcomes: {result:?}"),
    }
}

#[tokio::test]
async fn disabling_the_last_active_organization_admin_is_rejected() {
    let database = database("disable-last-org").await;
    let owner = database
        .create_user_with_initial_key(
            "Owner",
            "owner-disable-org-admin-token-000000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let inactive_admin = database
        .create_user_with_initial_key(
            "Inactive administrator",
            "inactive-disable-org-admin-token-000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            2,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Guarded organization".to_owned(),
                owner_user_id: owner.user_id,
            },
            3,
        )
        .await
        .unwrap();
    database
        .upsert_membership(
            organization.id,
            inactive_admin.user_id,
            Role::OrganizationAdmin,
            4,
        )
        .await
        .unwrap();
    database
        .update_user(inactive_admin.user_id, None, None, Some(true))
        .await
        .unwrap();

    assert!(matches!(
        database
            .update_user(owner.user_id, None, None, Some(true))
            .await,
        Err(StorageError::LastOrganizationAdmin)
    ));
}

#[tokio::test]
async fn concurrent_disables_leave_an_active_organization_admin() {
    let database = database("disable-org-race").await;
    let first = database
        .create_user_with_initial_key(
            "First",
            "first-disable-org-admin-token-000000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let second = database
        .create_user_with_initial_key(
            "Second",
            "second-disable-org-admin-token-00000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            2,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Concurrent organization".to_owned(),
                owner_user_id: first.user_id,
            },
            3,
        )
        .await
        .unwrap();
    database
        .upsert_membership(organization.id, second.user_id, Role::OrganizationAdmin, 4)
        .await
        .unwrap();

    let (first_result, second_result) = tokio::join!(
        database.update_user(first.user_id, None, None, Some(true)),
        database.update_user(second.user_id, None, None, Some(true)),
    );
    assert!(matches!(
        [first_result, second_result],
        [Ok(_), Err(StorageError::LastOrganizationAdmin)]
            | [Err(StorageError::LastOrganizationAdmin), Ok(_)]
    ));

    let members = database
        .list_members_page(organization.id, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        members
            .items
            .iter()
            .filter(|member| member.role == Role::OrganizationAdmin && !member.user.disabled)
            .count(),
        1
    );
}

#[tokio::test]
async fn disabled_administrators_do_not_allow_removing_the_only_active_administrator() {
    let database = database("active-admin-member").await;
    let active = database
        .create_user_with_initial_key(
            "Active",
            "active-org-admin-token-000000000000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let first_disabled = database
        .create_user_with_initial_key(
            "First disabled",
            "first-disabled-org-admin-token-000000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            2,
        )
        .await
        .unwrap();
    let second_disabled = database
        .create_user_with_initial_key(
            "Second disabled",
            "second-disabled-org-admin-token-00000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            3,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "Active administrator guard".to_owned(),
                owner_user_id: active.user_id,
            },
            4,
        )
        .await
        .unwrap();
    for (user_id, now) in [(first_disabled.user_id, 5), (second_disabled.user_id, 6)] {
        database
            .upsert_membership(organization.id, user_id, Role::OrganizationAdmin, now)
            .await
            .unwrap();
        database
            .update_user(user_id, None, None, Some(true))
            .await
            .unwrap();
    }

    assert!(matches!(
        database
            .upsert_membership(organization.id, active.user_id, Role::Member, 7)
            .await,
        Err(StorageError::LastOrganizationAdmin)
    ));
    assert!(matches!(
        database
            .remove_membership(organization.id, active.user_id)
            .await,
        Err(StorageError::LastOrganizationAdmin)
    ));
    database
        .upsert_membership(organization.id, first_disabled.user_id, Role::Member, 8)
        .await
        .unwrap();
    database
        .remove_membership(organization.id, second_disabled.user_id)
        .await
        .unwrap();
}

async fn blocked_backend(pool: &sqlx::PgPool, blocker: i32) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
                 AND wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                return pid;
            }
        }
    })
    .await
    .expect("expected a PostgreSQL backend to wait for the blocker")
}

async fn while_disabling<T>(
    database: &Database,
    organization: Uuid,
    user: Uuid,
    mutation: impl Future<Output = T>,
) -> T {
    let Database::Postgres {
        pool,
        installation_id,
    } = database
    else {
        unreachable!()
    };
    // Pause the real disable after it locks the user and enumerates memberships.
    // The competing mutation targets a different organization, so it must wait
    // for the user row, not this advisory lock.
    let mut gate = pool.begin().await.unwrap();
    let gate_pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM pg_advisory_xact_lock(hashtextextended($1, 0))",
    )
    .bind(format!(
        "mwc:organization-membership:{}:{organization}",
        installation_id.as_str()
    ))
    .fetch_one(&mut *gate)
    .await
    .unwrap();
    let (disabled, result) =
        tokio::join!(database.update_user(user, None, None, Some(true)), async {
            let disable_pid = blocked_backend(pool, gate_pid).await;
            let (result, ()) = tokio::join!(mutation, async {
                blocked_backend(pool, disable_pid).await;
                gate.commit().await.unwrap();
            });
            result
        });
    assert!(disabled.unwrap().disabled);
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_serializes_disable_with_admin_creation_promotion_and_demotion() {
    let Ok(database_url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL administrator guard test: MWC_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("mwc_admin_guard_{}", Uuid::now_v7().simple());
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
    let database = Database::connect(scoped_url.as_str(), "pg-admin-guard".parse().unwrap())
        .await
        .unwrap();
    database.migrate().await.unwrap();
    check_initial_owner(&database).await;

    let first = database
        .create_user_with_initial_key(
            "First",
            "first-postgres-admin-guard-token-000000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            1,
        )
        .await
        .unwrap();
    let second = database
        .create_user_with_initial_key(
            "Second",
            "second-postgres-admin-guard-token-00000000000",
            false,
            memeloop_workspace_control::auth::ApiKeyScope::initial_key_defaults(false),
            31_536_000,
            2,
        )
        .await
        .unwrap();
    let organization = database
        .create_organization(
            CreateOrganization {
                name: "PostgreSQL administrator guard".to_owned(),
                owner_user_id: first.user_id,
            },
            3,
        )
        .await
        .unwrap();
    database
        .upsert_membership(organization.id, second.user_id, Role::OrganizationAdmin, 4)
        .await
        .unwrap();

    let writer = Database::connect(scoped_url.as_str(), database.installation_id().clone())
        .await
        .unwrap();
    let other = writer
        .create_organization(
            CreateOrganization {
                name: "Promotion target".into(),
                owner_user_id: second.user_id,
            },
            4,
        )
        .await
        .unwrap();
    writer
        .upsert_membership(other.id, first.user_id, Role::Member, 4)
        .await
        .unwrap();
    while_disabling(
        &database,
        organization.id,
        first.user_id,
        writer.upsert_membership(other.id, first.user_id, Role::OrganizationAdmin, 5),
    )
    .await
    .unwrap();
    // Promotion retains the disabled account's role but it cannot count as a backup.
    let members = writer
        .list_members_page(other.id, None, None, None)
        .await
        .unwrap();
    assert!(members.items.iter().any(|member| {
        member.user.id == first.user_id
            && member.user.disabled
            && member.role == Role::OrganizationAdmin
    }));
    assert!(matches!(
        writer.remove_membership(other.id, second.user_id).await,
        Err(StorageError::LastOrganizationAdmin)
    ));
    writer
        .upsert_membership(other.id, first.user_id, Role::Member, 6)
        .await
        .unwrap();
    database
        .update_user(first.user_id, None, None, Some(false))
        .await
        .unwrap();

    let before = writer
        .list_organizations_for(first.user_id, true)
        .await
        .unwrap();
    let created = while_disabling(
        &database,
        organization.id,
        first.user_id,
        writer.create_organization(
            CreateOrganization {
                name: "Concurrent initial owner".into(),
                owner_user_id: first.user_id,
            },
            7,
        ),
    )
    .await;
    assert!(matches!(created, Err(StorageError::UserNotFound)));
    assert_eq!(
        writer
            .list_organizations_for(first.user_id, true)
            .await
            .unwrap(),
        before
    );
    database
        .update_user(first.user_id, None, None, Some(false))
        .await
        .unwrap();
    drop(writer);

    let (disable, demote) = tokio::join!(
        database.update_user(first.user_id, None, None, Some(true)),
        database.upsert_membership(organization.id, second.user_id, Role::Member, 5),
    );
    assert!(
        (disable.is_ok() && matches!(demote, Err(StorageError::LastOrganizationAdmin)))
            || (matches!(disable, Err(StorageError::LastOrganizationAdmin)) && demote.is_ok()),
        "unexpected PostgreSQL disable/demotion outcomes: disable={disable:?}, demote={demote:?}"
    );
    let members = database
        .list_members_page(organization.id, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        members
            .items
            .iter()
            .filter(|member| member.role == Role::OrganizationAdmin && !member.user.disabled)
            .count(),
        1
    );

    drop(database);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&administration)
        .await
        .unwrap();
    administration.close().await;
}
