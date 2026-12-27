use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, SqliteConnection};

use super::{Database, StorageError};

#[derive(Debug, Clone, Copy)]
pub struct IdempotencyCompletion<'a> {
    pub scope: &'a str,
    pub key: &'a str,
    pub request_hash: &'a str,
    pub status_code: u16,
    pub response_json: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyDecision {
    Reserved,
    InProgress,
    Conflict,
    Replay(IdempotencyReplay),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyReplay {
    pub status_code: u16,
    pub response_json: String,
}

#[derive(Clone, Copy)]
pub(super) struct Reservation<'a> {
    pub scope: &'a str,
    pub key: &'a str,
    pub request_hash: &'a str,
    pub now: i64,
    pub expires_at: i64,
}

// Expired entries are replaced by the same statement that claims the key.
// A zero row count means another request owns a live reservation or response.
const CLAIM: &str = "INSERT INTO idempotency_keys \
    (installation_id, scope, key, request_hash, response_json, status_code, created_at, expires_at) \
    VALUES ($1, $2, $3, $4, '', 0, $5, $6) \
    ON CONFLICT (installation_id, scope, key) DO UPDATE SET \
    request_hash = excluded.request_hash, response_json = '', status_code = 0, \
    created_at = excluded.created_at, expires_at = excluded.expires_at \
    WHERE idempotency_keys.expires_at <= excluded.created_at";

impl Reservation<'_> {
    pub(super) async fn reserve_sqlite(
        self,
        db: &mut SqliteConnection,
        installation: &str,
    ) -> Result<(), StorageError> {
        ensure_finished(self.sqlite(db, installation).await?)
    }

    pub(super) async fn reserve_postgres(
        self,
        db: &mut PgConnection,
        installation: &str,
    ) -> Result<(), StorageError> {
        ensure_finished(self.postgres(db, installation).await?)
    }

    async fn sqlite<'e>(
        self,
        db: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
        installation: &str,
    ) -> Result<u64, StorageError> {
        Ok(sqlx::query(CLAIM)
            .bind(installation)
            .bind(self.scope)
            .bind(self.key)
            .bind(self.request_hash)
            .bind(self.now)
            .bind(self.expires_at)
            .execute(db)
            .await?
            .rows_affected())
    }

    async fn postgres<'e>(
        self,
        db: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
        installation: &str,
    ) -> Result<u64, StorageError> {
        Ok(sqlx::query(CLAIM)
            .bind(installation)
            .bind(self.scope)
            .bind(self.key)
            .bind(self.request_hash)
            .bind(self.now)
            .bind(self.expires_at)
            .execute(db)
            .await?
            .rows_affected())
    }
}

impl Database {
    pub async fn begin_idempotency(
        &self,
        scope: &str,
        key: &str,
        request_hash: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<IdempotencyDecision, StorageError> {
        validate(scope, key)?;
        let claim = Reservation {
            scope,
            key,
            request_hash,
            now,
            expires_at,
        };
        loop {
            let inserted = match self {
                Self::Sqlite {
                    pool,
                    installation_id,
                } => claim.sqlite(pool, installation_id.as_str()).await?,
                Self::Postgres {
                    pool,
                    installation_id,
                } => claim.postgres(pool, installation_id.as_str()).await?,
            };
            if inserted == 1 {
                return Ok(IdempotencyDecision::Reserved);
            }
            // The winner may abandon between ON CONFLICT and this read.
            if let Some(decision) = self.read_idempotency(scope, key, request_hash, now).await? {
                return Ok(decision);
            }
        }
    }

    pub async fn finish_idempotency(
        &self,
        scope: &str,
        key: &str,
        request_hash: &str,
        status_code: u16,
        response_json: &str,
    ) -> Result<(), StorageError> {
        let completion = IdempotencyCompletion {
            scope,
            key,
            request_hash,
            status_code,
            response_json,
        };
        let affected = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => finish_sqlite(pool, installation_id.as_str(), completion).await?,
            Self::Postgres {
                pool,
                installation_id,
            } => finish_postgres(pool, installation_id.as_str(), completion).await?,
        };
        ensure_finished(affected)?;
        Ok(())
    }

    pub async fn abandon_idempotency(
        &self,
        scope: &str,
        key: &str,
        request_hash: &str,
    ) -> Result<(), StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query(
                    "DELETE FROM idempotency_keys WHERE installation_id = ?1 AND scope = ?2 AND key = ?3 AND request_hash = ?4 AND status_code = 0",
                ).bind(installation_id.as_str()).bind(scope).bind(key).bind(request_hash)
                    .execute(pool).await?;
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query(
                    "DELETE FROM idempotency_keys WHERE installation_id = $1 AND scope = $2 AND key = $3 AND request_hash = $4 AND status_code = 0",
                ).bind(installation_id.as_str()).bind(scope).bind(key).bind(request_hash)
                    .execute(pool).await?;
            }
        };
        Ok(())
    }

    pub(super) async fn read_idempotency(
        &self,
        scope: &str,
        key: &str,
        request_hash: &str,
        now: i64,
    ) -> Result<Option<IdempotencyDecision>, StorageError> {
        const READ: &str = "SELECT request_hash, status_code, response_json FROM idempotency_keys WHERE installation_id = $1 AND scope = $2 AND key = $3 AND expires_at > $4";
        let row: Option<(String, i64, String)> = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query_as(READ)
                    .bind(installation_id.as_str())
                    .bind(scope)
                    .bind(key)
                    .bind(now)
                    .fetch_optional(pool)
                    .await?
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query_as(READ)
                    .bind(installation_id.as_str())
                    .bind(scope)
                    .bind(key)
                    .bind(now)
                    .fetch_optional(pool)
                    .await?
            }
        };
        let Some((stored_hash, status_code, response_json)) = row else {
            return Ok(None);
        };
        if stored_hash != request_hash {
            return Ok(Some(IdempotencyDecision::Conflict));
        }
        if status_code == 0 {
            return Ok(Some(IdempotencyDecision::InProgress));
        }
        Ok(Some(IdempotencyDecision::Replay(IdempotencyReplay {
            status_code: u16::try_from(status_code)
                .map_err(|_| StorageError::IdempotencyReservationLost)?,
            response_json,
        })))
    }
}

pub(in crate::storage) async fn finish_sqlite<'e, E>(
    executor: E,
    installation: &str,
    completion: IdempotencyCompletion<'_>,
) -> Result<u64, StorageError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    Ok(sqlx::query(
        "UPDATE idempotency_keys SET status_code = ?1, response_json = ?2 WHERE \
         installation_id = ?3 AND scope = ?4 AND key = ?5 AND request_hash = ?6 AND status_code = 0",
    )
    .bind(i64::from(completion.status_code))
    .bind(completion.response_json)
    .bind(installation)
    .bind(completion.scope)
    .bind(completion.key)
    .bind(completion.request_hash)
    .execute(executor)
    .await?
    .rows_affected())
}

pub(in crate::storage) async fn finish_postgres<'e, E>(
    executor: E,
    installation: &str,
    completion: IdempotencyCompletion<'_>,
) -> Result<u64, StorageError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    Ok(sqlx::query(
        "UPDATE idempotency_keys SET status_code = $1, response_json = $2 WHERE \
         installation_id = $3 AND scope = $4 AND key = $5 AND request_hash = $6 AND status_code = 0",
    )
    .bind(i64::from(completion.status_code))
    .bind(completion.response_json)
    .bind(installation)
    .bind(completion.scope)
    .bind(completion.key)
    .bind(completion.request_hash)
    .execute(executor)
    .await?
    .rows_affected())
}

pub(in crate::storage) fn ensure_finished(affected: u64) -> Result<(), StorageError> {
    if affected != 1 {
        return Err(StorageError::IdempotencyReservationLost);
    }
    Ok(())
}

pub(super) fn validate(scope: &str, key: &str) -> Result<(), StorageError> {
    if scope.is_empty() || key.is_empty() || scope.len() > 255 || key.len() > 255 {
        return Err(StorageError::InvalidIdempotencyKey);
    }
    Ok(())
}
