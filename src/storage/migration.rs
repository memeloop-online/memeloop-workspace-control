use crate::config::InstallationId;
use sqlx::{PgConnection, PgPool, SqliteConnection, SqlitePool};

use super::{Database, StorageError, schema};

pub(super) async fn migrate(database: &Database) -> Result<(), StorageError> {
    let applied_at = unix_timestamp()?;
    match database {
        Database::Sqlite { pool, .. } => migrate_sqlite(pool, applied_at).await?,
        Database::Postgres {
            pool,
            installation_id,
        } => migrate_postgres(pool, installation_id, applied_at).await?,
    }
    database.ensure_installation_identity().await
}

async fn migrate_sqlite(pool: &SqlitePool, applied_at: i64) -> Result<(), StorageError> {
    let mut transaction = pool.begin().await?;
    let has_application_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
         AND name NOT IN ('schema_migrations', 'sqlite_sequence')",
    )
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query(schema::MIGRATION_TABLE)
        .execute(&mut *transaction)
        .await?;
    let version: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
        .fetch_one(&mut *transaction)
        .await?;
    prepare_sqlite_schema(&mut transaction, version, has_application_tables).await?;
    if matches!(version, None | Some(31 | 32)) {
        for statement in schema::OIDC_SCHEMA {
            sqlx::query(statement).execute(&mut *transaction).await?;
        }
    }
    if matches!(version, Some(31..=33)) {
        sqlx::query("ALTER TABLE workspaces ADD COLUMN node_name TEXT")
            .execute(&mut *transaction)
            .await?;
    }
    if matches!(version, Some(31..=34)) {
        for statement in [
            "ALTER TABLE installation_runtime_settings RENAME TO installation_runtime_settings_v34",
            schema::RUNTIME_SETTINGS_TABLE,
            "INSERT INTO installation_runtime_settings (installation_id, job_worker_concurrency, updated_at, cpu_overcommit_ratio) \
             SELECT installation_id, job_worker_concurrency, updated_at, cpu_overcommit_ratio FROM installation_runtime_settings_v34",
            "DROP TABLE installation_runtime_settings_v34",
        ] {
            sqlx::query(statement).execute(&mut *transaction).await?;
        }
    }
    if version != Some(schema::SCHEMA_VERSION) {
        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)")
            .bind(schema::SCHEMA_VERSION)
            .bind(applied_at)
            .execute(&mut *transaction)
            .await?;
    }
    sqlx::query(schema::MEMORY_RESIZE_EVENT_INDEX)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

async fn prepare_sqlite_schema(
    connection: &mut SqliteConnection,
    version: Option<i64>,
    has_application_tables: i64,
) -> Result<(), StorageError> {
    match version {
        Some(schema::SCHEMA_VERSION) | Some(32..=34) => {}
        Some(31) => {
            sqlx::query(
                "ALTER TABLE workspace_port_mappings ADD COLUMN subdomain TEXT NOT NULL DEFAULT ''",
            )
            .execute(&mut *connection)
            .await?;
            sqlx::query("UPDATE workspace_port_mappings SET subdomain = replace(id, '-', '')")
                .execute(&mut *connection)
                .await?;
            sqlx::query("CREATE UNIQUE INDEX workspace_port_mappings_subdomain_idx ON workspace_port_mappings (subdomain)")
                .execute(&mut *connection).await?;
            sqlx::query("CREATE TABLE workspace_port_subdomain_claims (subdomain TEXT PRIMARY KEY, installation_id TEXT NOT NULL, workspace_id TEXT NOT NULL)")
                .execute(&mut *connection).await?;
            sqlx::query("INSERT INTO workspace_port_subdomain_claims (subdomain, installation_id, workspace_id) SELECT subdomain, installation_id, workspace_id FROM workspace_port_mappings")
                .execute(&mut *connection).await?;
        }
        None if has_application_tables == 0 => {
            for statement in schema::BASELINE {
                sqlx::query(statement).execute(&mut *connection).await?;
            }
        }
        _ => return Err(StorageError::UnsupportedDatabaseVersion),
    }
    Ok(())
}

async fn migrate_postgres(
    pool: &PgPool,
    installation_id: &InstallationId,
    applied_at: i64,
) -> Result<(), StorageError> {
    let mut transaction = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("mwc:migrate:{installation_id}"))
        .execute(&mut *transaction)
        .await?;
    let has_application_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.tables \
         WHERE table_schema = current_schema() \
         AND table_name <> 'schema_migrations'",
    )
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query(schema::MIGRATION_TABLE)
        .execute(&mut *transaction)
        .await?;
    let version: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations")
        .fetch_one(&mut *transaction)
        .await?;
    prepare_postgres_schema(&mut transaction, version, has_application_tables).await?;
    if matches!(version, None | Some(31 | 32)) {
        for statement in schema::OIDC_SCHEMA {
            sqlx::query(statement).execute(&mut *transaction).await?;
        }
    }
    if matches!(version, Some(31..=33)) {
        sqlx::query("ALTER TABLE workspaces ADD COLUMN node_name TEXT")
            .execute(&mut *transaction)
            .await?;
    }
    if matches!(version, Some(31..=34)) {
        sqlx::query(
            "ALTER TABLE installation_runtime_settings \
             DROP CONSTRAINT installation_runtime_settings_job_worker_concurrency_check, \
             DROP CONSTRAINT installation_runtime_settings_cpu_overcommit_ratio_check, \
             ADD CONSTRAINT installation_runtime_settings_job_worker_concurrency_check CHECK (job_worker_concurrency BETWEEN 1 AND 65535), \
             ADD CONSTRAINT installation_runtime_settings_cpu_overcommit_ratio_check CHECK (cpu_overcommit_ratio BETWEEN 1 AND 65535)",
        )
        .execute(&mut *transaction)
        .await?;
    }
    if version != Some(schema::SCHEMA_VERSION) {
        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES ($1, $2)")
            .bind(schema::SCHEMA_VERSION)
            .bind(applied_at)
            .execute(&mut *transaction)
            .await?;
    }
    sqlx::query(schema::MEMORY_RESIZE_EVENT_INDEX)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

async fn prepare_postgres_schema(
    connection: &mut PgConnection,
    version: Option<i64>,
    has_application_tables: i64,
) -> Result<(), StorageError> {
    match version {
        Some(schema::SCHEMA_VERSION) | Some(32..=34) => {}
        Some(31) => {
            sqlx::query("ALTER TABLE workspace_port_mappings ADD COLUMN subdomain TEXT")
                .execute(&mut *connection)
                .await?;
            sqlx::query("UPDATE workspace_port_mappings SET subdomain = replace(id, '-', '')")
                .execute(&mut *connection)
                .await?;
            sqlx::query("ALTER TABLE workspace_port_mappings ALTER COLUMN subdomain SET NOT NULL")
                .execute(&mut *connection)
                .await?;
            sqlx::query("CREATE UNIQUE INDEX workspace_port_mappings_subdomain_idx ON workspace_port_mappings (subdomain)")
                .execute(&mut *connection).await?;
            sqlx::query("CREATE TABLE workspace_port_subdomain_claims (subdomain TEXT PRIMARY KEY, installation_id TEXT NOT NULL, workspace_id TEXT NOT NULL)")
                .execute(&mut *connection).await?;
            sqlx::query("INSERT INTO workspace_port_subdomain_claims (subdomain, installation_id, workspace_id) SELECT subdomain, installation_id, workspace_id FROM workspace_port_mappings")
                .execute(&mut *connection).await?;
        }
        None if has_application_tables == 0 => {
            for statement in schema::BASELINE {
                sqlx::query(statement).execute(&mut *connection).await?;
            }
        }
        _ => return Err(StorageError::UnsupportedDatabaseVersion),
    }
    Ok(())
}

pub(super) fn unix_timestamp() -> Result<i64, StorageError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).map_err(|_| StorageError::Clock))
        .map_err(|_| StorageError::Clock)?
}

#[cfg(test)]
#[path = "migration_tests.rs"]
mod current_tests;
