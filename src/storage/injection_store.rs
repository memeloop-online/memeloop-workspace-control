use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sqlx::{Row, postgres::PgRow, sqlite::SqliteRow};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    crypto::EnvelopeCipher,
    injections::{InjectionItem, InjectionKind, InjectionScope, InjectionValue},
};

use super::{Database, StorageError};

mod deletion;
mod persistence;
mod write;

use persistence::{
    decode_summary_postgres, decode_summary_sqlite, decrypt_postgres, decrypt_sqlite,
    encrypted_sql, metadata_item, readable_item_sql, ssh_public_keys_sql, summary, summary_sql,
    workspace_scopes_sql,
};
pub(super) use write::{
    insert_initial_workspace_injection_postgres, insert_initial_workspace_injection_sqlite,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, IntoParams, ToSchema)]
pub struct InjectionScopeRef {
    pub scope: InjectionScope,
    pub scope_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StoredInjectionSummary {
    pub key: String,
    pub kind: InjectionKind,
    pub target: String,
    pub scope: InjectionScope,
    pub scope_id: Uuid,
    pub sensitive: bool,
    pub locked: bool,
    pub version: u64,
    pub file_mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub template_selector: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub updated_at: i64,
    /// Plaintext is returned only for entries explicitly marked non-sensitive.
    /// Sensitive values remain write-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<InjectionValue>,
}

impl Database {
    pub async fn replace_injection(
        &self,
        cipher: &EnvelopeCipher,
        scope_ref: InjectionScopeRef,
        mut item: InjectionItem,
        actor_user_id: Uuid,
        now: i64,
    ) -> Result<StoredInjectionSummary, StorageError> {
        if item.locked && scope_ref.scope != InjectionScope::Organization {
            return Err(StorageError::InvalidInjectionLock);
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let version = write::next_version_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    scope_ref,
                    &item.key,
                )
                .await?;
                item.version = version;
                let envelope =
                    write::encrypt_item(cipher, installation_id.as_str(), scope_ref, &item)?;
                write::save_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    scope_ref,
                    &item,
                    &envelope,
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let version = write::next_version_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    scope_ref,
                    &item.key,
                )
                .await?;
                item.version = version;
                let envelope =
                    write::encrypt_item(cipher, installation_id.as_str(), scope_ref, &item)?;
                write::save_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    scope_ref,
                    &item,
                    &envelope,
                    actor_user_id,
                    now,
                )
                .await?;
                transaction.commit().await?;
            }
        }
        Ok(summary(scope_ref, item, now, Some))
    }

    pub async fn list_injection_summaries(
        &self,
        scope_ref: InjectionScopeRef,
    ) -> Result<Vec<StoredInjectionSummary>, StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => sqlx::query(&summary_sql("?1", "?2", "?3"))
                .bind(installation_id.as_str())
                .bind(scope_ref.scope.as_str())
                .bind(scope_ref.scope_id.to_string())
                .fetch_all(pool)
                .await?
                .into_iter()
                .map(decode_summary_sqlite)
                .collect(),
            Self::Postgres {
                pool,
                installation_id,
            } => sqlx::query(&summary_sql("$1", "$2", "$3"))
                .bind(installation_id.as_str())
                .bind(scope_ref.scope.as_str())
                .bind(scope_ref.scope_id.to_string())
                .fetch_all(pool)
                .await?
                .into_iter()
                .map(decode_summary_postgres)
                .collect(),
        }
    }

    pub async fn load_injections(
        &self,
        cipher: &EnvelopeCipher,
        scope_ref: InjectionScopeRef,
    ) -> Result<Vec<InjectionItem>, StorageError> {
        let started = Instant::now();
        let (mut acquire_ms, mut query_ms, mut decode_ms) = (0.0, 0.0, 0.0);
        let result = async {
            match self {
                Self::Sqlite {
                    pool,
                    installation_id,
                } => {
                    let acquire_started = Instant::now();
                    let acquired = pool.acquire().await;
                    acquire_ms = acquire_started.elapsed().as_secs_f64() * 1000.0;
                    let mut connection = acquired?;
                    let query_started = Instant::now();
                    let fetched = sqlx::query(&encrypted_sql("?1", "?2", "?3"))
                        .bind(installation_id.as_str())
                        .bind(scope_ref.scope.as_str())
                        .bind(scope_ref.scope_id.to_string())
                        .fetch_all(&mut *connection)
                        .await;
                    query_ms = query_started.elapsed().as_secs_f64() * 1000.0;
                    drop(connection);
                    let rows = fetched?;
                    let decode_started = Instant::now();
                    let decoded: Result<Vec<InjectionItem>, StorageError> = rows
                        .into_iter()
                        .map(|row| decrypt_sqlite(cipher, installation_id.as_str(), scope_ref, row))
                        .collect();
                    decode_ms = decode_started.elapsed().as_secs_f64() * 1000.0;
                    decoded
                }
                Self::Postgres {
                    pool,
                    installation_id,
                } => {
                    let acquire_started = Instant::now();
                    let acquired = pool.acquire().await;
                    acquire_ms = acquire_started.elapsed().as_secs_f64() * 1000.0;
                    let mut connection = acquired?;
                    let query_started = Instant::now();
                    let fetched = sqlx::query(&encrypted_sql("$1", "$2", "$3"))
                        .bind(installation_id.as_str())
                        .bind(scope_ref.scope.as_str())
                        .bind(scope_ref.scope_id.to_string())
                        .fetch_all(&mut *connection)
                        .await;
                    query_ms = query_started.elapsed().as_secs_f64() * 1000.0;
                    drop(connection);
                    let rows = fetched?;
                    let decode_started = Instant::now();
                    let decoded: Result<Vec<InjectionItem>, StorageError> = rows
                        .into_iter()
                        .map(|row| {
                            decrypt_postgres(cipher, installation_id.as_str(), scope_ref, row)
                        })
                        .collect();
                    decode_ms = decode_started.elapsed().as_secs_f64() * 1000.0;
                    decoded
                }
            }
        }
        .await;
        if started.elapsed() >= Duration::from_secs(1) || result.is_err() {
            tracing::info!(
                operation = "load_injections",
                scope_kind = scope_ref.scope.as_str(),
                acquire_ms,
                query_ms,
                decode_ms,
                success = result.is_ok(),
                "workspace response storage read",
            );
        }
        result
    }

    pub(crate) async fn matching_ssh_user(
        &self,
        cipher: &EnvelopeCipher,
        organization_id: Uuid,
        matches: impl Fn(&InjectionItem) -> bool,
    ) -> Result<Option<Uuid>, StorageError> {
        macro_rules! lookup {
            ($pool:expr, $installation:expr, $decrypt:ident, $i:literal, $org:literal) => {{
                let installation = $installation.as_str();
                // Release the connection before decrypting only up to the first match.
                let rows = sqlx::query(&ssh_public_keys_sql($i, $org))
                    .bind(installation)
                    .bind(organization_id.to_string())
                    .fetch_all($pool)
                    .await?;
                for row in rows {
                    let scope_ref = InjectionScopeRef {
                        scope: InjectionScope::User,
                        scope_id: Uuid::parse_str(&row.try_get::<String, _>("scope_id")?)?,
                    };
                    let item = $decrypt(cipher, installation, scope_ref, row)?;
                    if matches(&item) {
                        return Ok(Some(scope_ref.scope_id));
                    }
                }
                Ok(None)
            }};
        }
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => lookup!(pool, installation_id, decrypt_sqlite, "?1", "?2"),
            Self::Postgres {
                pool,
                installation_id,
            } => lookup!(pool, installation_id, decrypt_postgres, "$1", "$2"),
        }
    }

    /// Returns organization, user and workspace items in precedence order.
    pub(crate) async fn load_workspace_injection_scopes(
        &self,
        cipher: &EnvelopeCipher,
        organization_id: Uuid,
        user_id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<[Vec<InjectionItem>; 3], StorageError> {
        self.read_workspace_scopes(
            organization_id,
            user_id,
            workspace_id,
            true,
            |installation, scope, row| decrypt_sqlite(cipher, installation, scope, row),
            |installation, scope, row| decrypt_postgres(cipher, installation, scope, row),
        )
        .await
    }

    /// A response needs the same selection and precedence rules, but never the values.
    pub(crate) async fn workspace_injection_metadata(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        workspace_id: Uuid,
    ) -> Result<[Vec<InjectionItem<()>>; 3], StorageError> {
        self.read_workspace_scopes(
            organization_id,
            user_id,
            Some(workspace_id),
            false,
            |_, _, row| metadata_item(&row),
            |_, _, row| metadata_item(&row),
        )
        .await
    }

    async fn read_workspace_scopes<V>(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        workspace_id: Option<Uuid>,
        include_values: bool,
        sqlite: impl Fn(&str, InjectionScopeRef, SqliteRow) -> Result<InjectionItem<V>, StorageError>,
        postgres: impl Fn(&str, InjectionScopeRef, PgRow) -> Result<InjectionItem<V>, StorageError>,
    ) -> Result<[Vec<InjectionItem<V>>; 3], StorageError> {
        let started = Instant::now();
        let (mut acquire, mut query, mut decode) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        macro_rules! load {
            ($pool:expr, $installation:expr, $decode:ident, $params:expr) => {{
                let acquire_started = Instant::now();
                let acquired = $pool.acquire().await;
                acquire = acquire_started.elapsed();
                let mut connection = acquired?;
                let query_started = Instant::now();
                let fetched = sqlx::query(&workspace_scopes_sql($params, include_values))
                    .bind($installation.as_str())
                    .bind(organization_id.to_string())
                    .bind(user_id.to_string())
                    .bind(workspace_id.map(|id| id.to_string()))
                    .fetch_all(&mut *connection)
                    .await;
                query = query_started.elapsed();
                drop(connection);
                let rows = fetched?;
                let decode_started = Instant::now();
                let decoded = rows.into_iter().try_fold(
                    [Vec::new(), Vec::new(), Vec::new()],
                    |mut items, row| {
                        let scope: String = row.try_get("scope")?;
                        let scope = InjectionScope::from_database(&scope)
                            .ok_or(StorageError::UnknownInjectionScope(scope))?;
                        let slot = match scope {
                            InjectionScope::Organization => 0,
                            InjectionScope::User => 1,
                            InjectionScope::Workspace => 2,
                        };
                        let scope_id: String = row.try_get("scope_id")?;
                        let scope_id = Uuid::parse_str(&scope_id)?;
                        items[slot].push($decode(
                            $installation.as_str(),
                            InjectionScopeRef { scope, scope_id },
                            row,
                        )?);
                        Ok(items)
                    },
                );
                decode = decode_started.elapsed();
                decoded
            }};
        }
        let result = async {
            match self {
                Self::Sqlite {
                    pool,
                    installation_id,
                } => {
                    load!(pool, installation_id, sqlite, ["?1", "?2", "?3", "?4"])
                }
                Self::Postgres {
                    pool,
                    installation_id,
                } => {
                    load!(pool, installation_id, postgres, ["$1", "$2", "$3", "$4"])
                }
            }
        }
        .await;
        if started.elapsed() >= Duration::from_secs(1) || result.is_err() {
            tracing::info!(
                operation = "load_injections",
                scope_kind = if workspace_id.is_some() {
                    "organization_user_workspace"
                } else {
                    "organization_user"
                },
                acquire_ms = acquire.as_secs_f64() * 1000.0,
                query_ms = query.as_secs_f64() * 1000.0,
                decode_ms = decode.as_secs_f64() * 1000.0,
                success = result.is_ok(),
                "workspace response storage read",
            );
        }
        result
    }

    pub async fn load_readable_injection(
        &self,
        cipher: &EnvelopeCipher,
        scope_ref: InjectionScopeRef,
        key: &str,
    ) -> Result<Option<InjectionValue>, StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let row = sqlx::query(&readable_item_sql("?1", "?2", "?3", "?4"))
                    .bind(installation_id.as_str())
                    .bind(scope_ref.scope.as_str())
                    .bind(scope_ref.scope_id.to_string())
                    .bind(key)
                    .fetch_optional(pool)
                    .await?;
                row.map(|row| {
                    decrypt_sqlite(cipher, installation_id.as_str(), scope_ref, row)
                        .map(|item| item.value)
                })
                .transpose()
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let row = sqlx::query(&readable_item_sql("$1", "$2", "$3", "$4"))
                    .bind(installation_id.as_str())
                    .bind(scope_ref.scope.as_str())
                    .bind(scope_ref.scope_id.to_string())
                    .bind(key)
                    .fetch_optional(pool)
                    .await?;
                row.map(|row| {
                    decrypt_postgres(cipher, installation_id.as_str(), scope_ref, row)
                        .map(|item| item.value)
                })
                .transpose()
            }
        }
    }
}

fn aad(installation: &str, scope: InjectionScopeRef, key: &str, version: u64) -> Vec<u8> {
    format!(
        "mwc:v1:{installation}:{}:{}:{key}:{version}",
        scope.scope.as_str(),
        scope.scope_id
    )
    .into_bytes()
}
fn decode_b64(value: String) -> Result<Vec<u8>, StorageError> {
    STANDARD
        .decode(value)
        .map_err(|_| StorageError::InvalidEncryptedInjection)
}
fn decode_array(value: String) -> Result<[u8; 12], StorageError> {
    decode_b64(value)?
        .try_into()
        .map_err(|_| StorageError::InvalidEncryptedInjection)
}
fn as_u64(value: i64) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| StorageError::InvalidEncryptedInjection)
}
fn as_u32(value: i64) -> Result<u32, StorageError> {
    u32::try_from(value).map_err(|_| StorageError::InvalidEncryptedInjection)
}
