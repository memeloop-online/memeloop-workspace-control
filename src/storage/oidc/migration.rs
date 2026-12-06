use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{AUDIT, BIND, NEW_SESSION, TAKE_FLOW, role_scopes};
use crate::{
    auth::ApiKeyScope,
    storage::{Database, StorageError, identity::hash_token},
};

const TTL: i64 = 24 * 60 * 60;
const TARGET: &str = "SELECT u.system_admin, CASE WHEN EXISTS (
    SELECT 1 FROM organization_memberships m WHERE m.installation_id=u.installation_id
      AND m.user_id=u.id AND m.role='organization_admin'
    ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END
    FROM users u WHERE u.installation_id=$1 AND u.id=$2 AND u.disabled=0
      AND NOT EXISTS (SELECT 1 FROM oidc_identities i WHERE i.installation_id=u.installation_id
        AND (i.user_id=u.id OR (i.issuer=$3 AND i.subject=$4)))";
const CLAIM_TARGET: &str = " AND NOT EXISTS (SELECT 1 FROM audit_log a
    WHERE a.installation_id=u.installation_id AND a.actor_user_id=u.id
      AND a.action IN ('user.oidc.bind', 'user.oidc.unbind') AND a.created_at >= $5)";
const PENDING: &str = "SELECT payload FROM oidc_flows
    WHERE installation_id=$1 AND flow_hash=$2 AND expires_at > $3";
const ISSUE: &str = "INSERT INTO oidc_flows (installation_id, flow_hash, payload, expires_at)
    VALUES ($1, $2, $3, $4) ON CONFLICT (installation_id, flow_hash) DO UPDATE
      SET payload=excluded.payload, expires_at=excluded.expires_at
      WHERE oidc_flows.expires_at <= $5";

#[derive(Serialize, Deserialize)]
struct Grant {
    target: Uuid,
    operator: Uuid,
    issued_at: i64,
    scopes: Vec<ApiKeyScope>,
}

pub(super) fn key(issuer: &str, subject: &str) -> String {
    // Separate namespace from cookie flows; include an unambiguous issuer boundary.
    hash_token(&format!(
        "oidc-migration:{}:{issuer}{subject}",
        issuer.len()
    ))
}

fn metadata(issuer: &str, subject: &str, grant: &Grant, reason: Option<&str>) -> String {
    let mut value = serde_json::json!({
        "issuer": issuer,
        "subject_sha256": hash_token(subject),
        "target_user_id": grant.target,
        "authorized_by": grant.operator,
        "authorized_at": grant.issued_at,
        "method": "operator_migration",
    });
    if let Some(reason) = reason {
        value["reason"] = serde_json::json!(reason);
    }
    value.to_string()
}

#[derive(Clone, Copy)]
struct Identity<'a> {
    installation: &'a str,
    issuer: &'a str,
    subject: &'a str,
}

impl Identity<'_> {
    fn key(self) -> String {
        key(self.issuer, self.subject)
    }
}

macro_rules! audit {
    ($tx:ident, $id:expr, $actor:expr, $action:expr, $meta:expr, $now:expr) => {
        sqlx::query(AUDIT)
            .bind(Uuid::now_v7().to_string())
            .bind($id.installation)
            .bind($actor.to_string())
            .bind($action)
            .bind($meta)
            .bind($now)
            .execute(&mut *$tx)
            .await?
    };
}

macro_rules! authorize {
    ($tx:ident, $id:ident, $operator:ident, $target:ident, $reason:ident, $now:ident, $lock:literal) => {{
        let query = format!("{TARGET}{}", $lock);
        let Some((system_admin, org_admin)) = sqlx::query_as::<_, (i64, i64)>(&query)
            .bind($id.installation)
            .bind($target.to_string())
            .bind($id.issuer)
            .bind($id.subject)
            .fetch_optional(&mut *$tx)
            .await?
        else {
            return Ok(false);
        };
        let mut scopes = role_scopes(system_admin != 0, org_admin != 0);
        scopes.retain(|scope| *scope != ApiKeyScope::ManageApiKeys);
        let grant = Grant {
            target: $target,
            operator: $operator,
            issued_at: $now,
            scopes,
        };
        let pending = sqlx::query(ISSUE)
            .bind($id.installation)
            .bind($id.key())
            .bind(serde_json::to_string(&grant)?)
            .bind($now + TTL)
            .bind($now)
            .execute(&mut *$tx)
            .await?;
        if pending.rows_affected() == 0 {
            return Ok(false);
        }
        audit!(
            $tx,
            $id,
            $operator,
            "user.oidc.migration_authorized",
            metadata($id.issuer, $id.subject, &grant, Some($reason)),
            $now
        );
        $tx.commit().await?;
        Ok(true)
    }};
}

macro_rules! claim {
    ($tx:ident, $id:ident, $session:ident, $expires:ident, $now:ident, $lock:literal) => {{
        let Some(payload) = sqlx::query_scalar::<_, String>(PENDING)
            .bind($id.installation)
            .bind($id.key())
            .bind($now)
            .fetch_optional(&mut *$tx)
            .await?
        else {
            return Ok(false);
        };
        let grant: Grant = serde_json::from_str(&payload)?;
        let target = grant.target.to_string();
        let query = format!("{TARGET}{CLAIM_TARGET}{}", $lock);
        let row = sqlx::query_as::<_, (i64, i64)>(&query)
            .bind($id.installation)
            .bind(&target)
            .bind($id.issuer)
            .bind($id.subject)
            .bind(grant.issued_at)
            .fetch_optional(&mut *$tx)
            .await?;
        // Acquire the account before modifying the flow, matching ordinary binding.
        let taken = sqlx::query_scalar::<_, String>(TAKE_FLOW)
            .bind($id.installation)
            .bind($id.key())
            .bind($now)
            .fetch_optional(&mut *$tx)
            .await?;
        if taken.as_deref() != Some(payload.as_str()) {
            return Ok(false);
        }
        let mut bound = false;
        if let Some((system_admin, org_admin)) = row {
            let ceiling = role_scopes(system_admin != 0, org_admin != 0);
            let scopes: Vec<_> = grant
                .scopes
                .iter()
                .filter(|scope| ceiling.contains(scope))
                .collect();
            bound = sqlx::query(BIND)
                .bind($id.installation)
                .bind($id.issuer)
                .bind($id.subject)
                .bind(&target)
                .bind(Uuid::now_v7().to_string())
                .bind(serde_json::to_string(&scopes)?)
                .bind($now)
                .execute(&mut *$tx)
                .await?
                .rows_affected()
                == 1;
        }
        if bound {
            sqlx::query(NEW_SESSION)
                .bind($session)
                .bind($expires)
                .bind($id.installation)
                .bind($id.issuer)
                .bind($id.subject)
                .execute(&mut *$tx)
                .await?;
        }
        let action = if bound {
            "user.oidc.bind"
        } else {
            "user.oidc.migration_rejected"
        };
        audit!(
            $tx,
            $id,
            grant.target,
            action,
            metadata($id.issuer, $id.subject, &grant, None),
            $now
        );
        $tx.commit().await?;
        Ok(bound)
    }};
}

impl Database {
    pub async fn oidc_authorize_migration(
        &self,
        issuer: &str,
        subject: &str,
        operator: Uuid,
        target: Uuid,
        reason: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        let id = Identity {
            installation: self.installation_id().as_str(),
            issuer,
            subject,
        };
        match self {
            Self::Sqlite { pool, .. } => {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                authorize!(tx, id, operator, target, reason, now, "")
            }
            Self::Postgres { pool, .. } => {
                let mut tx = pool.begin().await?;
                authorize!(tx, id, operator, target, reason, now, " FOR UPDATE OF u")
            }
        }
    }

    pub async fn oidc_claim_migration(
        &self,
        issuer: &str,
        subject: &str,
        session_hash: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<bool, StorageError> {
        let id = Identity {
            installation: self.installation_id().as_str(),
            issuer,
            subject,
        };
        match self {
            Self::Sqlite { pool, .. } => {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                claim!(tx, id, session_hash, expires_at, now, "")
            }
            Self::Postgres { pool, .. } => {
                let mut tx = pool.begin().await?;
                claim!(tx, id, session_hash, expires_at, now, " FOR UPDATE OF u")
            }
        }
    }
}
