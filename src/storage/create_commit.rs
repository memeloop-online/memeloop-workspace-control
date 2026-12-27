use serde::Serialize;
use sqlx::{PgConnection, SqliteConnection};
use uuid::Uuid;

use super::{
    Database, IdempotencyCompletion, IdempotencyDecision, StorageError,
    idempotency::{self, Reservation},
};

/// The lookup is read-only. Claim the key inside the business transaction.
pub(crate) struct CreateRequest<'a> {
    actor: Uuid,
    pub(super) claim: Reservation<'a>,
    pub body: String,
}

impl<'a> CreateRequest<'a> {
    pub(crate) fn new(
        actor: Uuid,
        scope: &'a str,
        key: &'a str,
        request_hash: &'a str,
        now: i64,
        ttl: i64,
    ) -> Self {
        Self {
            actor,
            claim: Reservation {
                scope,
                key,
                request_hash,
                now,
                expires_at: now + ttl,
            },
            body: String::new(),
        }
    }

    pub(crate) async fn lookup(
        &self,
        db: &Database,
    ) -> Result<Option<IdempotencyDecision>, StorageError> {
        let claim = self.claim;
        idempotency::validate(claim.scope, claim.key)?;
        db.read_idempotency(claim.scope, claim.key, claim.request_hash, claim.now)
            .await
    }

    pub(super) fn prepare(
        &mut self,
        response: &impl Serialize,
        organization: Option<Uuid>,
        workspace: Option<Uuid>,
        action: &'static str,
        metadata: serde_json::Value,
    ) -> Result<CreateCommit<'_>, StorageError> {
        self.body = serde_json::to_string(response)?;
        Ok(CreateCommit {
            actor: self.actor,
            organization,
            workspace,
            action,
            metadata: metadata.to_string(),
            claim: self.claim,
            completion: IdempotencyCompletion {
                scope: self.claim.scope,
                key: self.claim.key,
                request_hash: self.claim.request_hash,
                status_code: 201,
                response_json: &self.body,
            },
        })
    }
}

pub(super) struct CreateCommit<'a> {
    actor: Uuid,
    organization: Option<Uuid>,
    workspace: Option<Uuid>,
    action: &'static str,
    metadata: String,
    pub(super) claim: Reservation<'a>,
    completion: IdempotencyCompletion<'a>,
}

impl CreateCommit<'_> {
    pub(super) async fn sqlite(
        &self,
        db: &mut SqliteConnection,
        installation: &str,
    ) -> Result<(), StorageError> {
        sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")
            .bind(Uuid::now_v7().to_string()).bind(installation).bind(self.actor.to_string())
            .bind(self.organization.map(|id| id.to_string())).bind(self.workspace.map(|id| id.to_string()))
            .bind(self.action).bind(&self.metadata).bind(self.claim.now).execute(&mut *db).await?;
        idempotency::ensure_finished(
            idempotency::finish_sqlite(db, installation, self.completion).await?,
        )
    }

    pub(super) async fn postgres(
        &self,
        db: &mut PgConnection,
        installation: &str,
    ) -> Result<(), StorageError> {
        sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
            .bind(Uuid::now_v7().to_string()).bind(installation).bind(self.actor.to_string())
            .bind(self.organization.map(|id| id.to_string())).bind(self.workspace.map(|id| id.to_string()))
            .bind(self.action).bind(&self.metadata).bind(self.claim.now).execute(&mut *db).await?;
        idempotency::ensure_finished(
            idempotency::finish_postgres(db, installation, self.completion).await?,
        )
    }
}
