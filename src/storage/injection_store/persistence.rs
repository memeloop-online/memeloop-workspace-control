use base64::{Engine, engine::general_purpose::STANDARD};
use sqlx::{PgConnection, Row, SqliteConnection, postgres::PgRow, sqlite::SqliteRow};
use uuid::Uuid;

use crate::{
    crypto::{EncryptedEnvelope, EnvelopeCipher},
    injections::{InjectionItem, InjectionKind, InjectionScope, InjectionValue},
};

use super::{
    InjectionScopeRef, StoredInjectionSummary, aad, as_u32, as_u64, decode_array, decode_b64,
};
use crate::storage::{StorageError, ssh_access::eligible_ssh_users_sql};

const METADATA: &str = "scope, scope_id, key, kind, target, sensitive, locked, version, file_mode, owner_name, group_name, template_selector, labels_json, updated_at";
const VALUES: &str = ", value_encoding, ciphertext, value_nonce, wrapped_data_key, key_nonce";

pub(super) fn encrypted_sql(i: &str, s: &str, id: &str) -> String {
    format!(
        "SELECT {METADATA}{VALUES} FROM injection_items WHERE installation_id = {i} AND scope = {s} AND scope_id = {id} ORDER BY key"
    )
}

pub(super) fn ssh_public_keys_sql(install: &str, org: &str) -> String {
    let eligible = eligible_ssh_users_sql(install, org);
    format!(
        "SELECT {METADATA}{VALUES} FROM injection_items \
         WHERE installation_id = {install} AND scope = 'user' AND kind = 'ssh_public_key' \
         AND scope_id IN ({eligible}) ORDER BY scope_id, key"
    )
}

pub(super) fn workspace_scopes_sql(
    [i, org, user, workspace]: [&str; 4],
    include_values: bool,
) -> String {
    let values = if include_values { VALUES } else { "" };
    let select =
        format!("SELECT {METADATA}{values} FROM injection_items WHERE installation_id = {i}");
    format!(
        "{select} AND scope = 'organization' AND scope_id = {org}
         UNION ALL {select} AND scope = 'user' AND scope_id = {user}
         UNION ALL {select} AND scope = 'workspace' AND scope_id = {workspace}
         ORDER BY key"
    )
}

pub(super) fn readable_item_sql(i: &str, s: &str, id: &str, key: &str) -> String {
    format!(
        "SELECT {METADATA}{VALUES} FROM injection_items WHERE installation_id = {i} AND scope = {s} AND scope_id = {id} AND key = {key} AND sensitive = 0 AND kind <> 'secret_file'"
    )
}

pub(super) fn summary_sql(i: &str, s: &str, id: &str) -> String {
    format!(
        "SELECT {METADATA} FROM injection_items WHERE installation_id = {i} AND scope = {s} AND scope_id = {id} ORDER BY key"
    )
}

pub(super) fn decode_summary_sqlite(
    row: SqliteRow,
) -> Result<StoredInjectionSummary, StorageError> {
    decode_summary(&row)
}

pub(super) fn decode_summary_postgres(row: PgRow) -> Result<StoredInjectionSummary, StorageError> {
    decode_summary(&row)
}

fn decode_summary<R: Row>(row: &R) -> Result<StoredInjectionSummary, StorageError>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
    i64: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
{
    let scope: String = row.try_get("scope")?;
    let scope_id: String = row.try_get("scope_id")?;
    let scope = InjectionScopeRef {
        scope: InjectionScope::from_database(&scope)
            .ok_or(StorageError::UnknownInjectionScope(scope))?,
        scope_id: Uuid::parse_str(&scope_id)?,
    };
    Ok(summary(
        scope,
        metadata_item(row)?,
        row.try_get("updated_at")?,
        |()| None,
    ))
}

pub(super) fn decrypt_sqlite(
    cipher: &EnvelopeCipher,
    installation: &str,
    scope: InjectionScopeRef,
    row: SqliteRow,
) -> Result<InjectionItem, StorageError> {
    decrypt_row(cipher, installation, scope, &row)
}

pub(super) fn decrypt_postgres(
    cipher: &EnvelopeCipher,
    installation: &str,
    scope: InjectionScopeRef,
    row: PgRow,
) -> Result<InjectionItem, StorageError> {
    decrypt_row(cipher, installation, scope, &row)
}

fn decrypt_row<R: Row>(
    cipher: &EnvelopeCipher,
    installation: &str,
    scope: InjectionScopeRef,
    row: &R,
) -> Result<InjectionItem, StorageError>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
    i64: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
{
    let key: String = row.try_get("key")?;
    let version = as_u64(row.try_get("version")?)?;
    let envelope = EncryptedEnvelope {
        ciphertext: decode_b64(row.try_get("ciphertext")?)?,
        value_nonce: decode_array(row.try_get("value_nonce")?)?,
        wrapped_data_key: decode_b64(row.try_get("wrapped_data_key")?)?,
        key_nonce: decode_array(row.try_get("key_nonce")?)?,
    };
    let plaintext = cipher.decrypt(&envelope, &aad(installation, scope, &key, version))?;
    let encoding: String = row.try_get("value_encoding")?;
    let value = match encoding.as_str() {
        "utf8" => InjectionValue::Utf8(
            String::from_utf8(plaintext.to_vec())
                .map_err(|_| StorageError::InvalidEncryptedInjection)?,
        ),
        "base64" => InjectionValue::Base64(STANDARD.encode(plaintext.as_slice())),
        _ => return Err(StorageError::InvalidEncryptedInjection),
    };
    decode_item(row, key, version, value)
}

pub(super) fn metadata_item<R: Row>(row: &R) -> Result<InjectionItem<()>, StorageError>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
    i64: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
{
    decode_item(
        row,
        row.try_get("key")?,
        as_u64(row.try_get("version")?)?,
        (),
    )
}

fn decode_item<R: Row, V>(
    row: &R,
    key: String,
    version: u64,
    value: V,
) -> Result<InjectionItem<V>, StorageError>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    String: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
    i64: for<'d> sqlx::Decode<'d, R::Database> + sqlx::Type<R::Database>,
{
    let kind: String = row.try_get("kind")?;
    let kind =
        InjectionKind::from_database(&kind).ok_or(StorageError::UnknownInjectionKind(kind))?;
    Ok(InjectionItem {
        key,
        kind,
        target: row.try_get("target")?,
        value,
        sensitive: row.try_get::<i64, _>("sensitive")? != 0 || kind == InjectionKind::SecretFile,
        locked: row.try_get::<i64, _>("locked")? != 0,
        version,
        file_mode: row
            .try_get::<Option<i64>, _>("file_mode")?
            .map(as_u32)
            .transpose()?,
        owner: row.try_get("owner_name")?,
        group: row.try_get("group_name")?,
        template_selector: row.try_get("template_selector")?,
        labels: serde_json::from_str(&row.try_get::<String, _>("labels_json")?)?,
    })
}

pub(super) async fn audit_sqlite(
    connection: &mut SqliteConnection,
    installation: &str,
    scope: InjectionScopeRef,
    item: &InjectionItem,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'injection.replace', ?6, ?7)").bind(Uuid::now_v7().to_string()).bind(installation).bind(actor.to_string()).bind((scope.scope == InjectionScope::Organization).then(|| scope.scope_id.to_string())).bind((scope.scope == InjectionScope::Workspace).then(|| scope.scope_id.to_string())).bind(serde_json::json!({"key": item.key, "scope": scope.scope.as_str(), "version": item.version}).to_string()).bind(now).execute(&mut *connection).await?;
    Ok(())
}

pub(super) async fn audit_postgres(
    connection: &mut PgConnection,
    installation: &str,
    scope: InjectionScopeRef,
    item: &InjectionItem,
    actor: Uuid,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO audit_log (id, installation_id, actor_user_id, organization_id, workspace_id, action, metadata_json, created_at) VALUES ($1, $2, $3, $4, $5, 'injection.replace', $6, $7)").bind(Uuid::now_v7().to_string()).bind(installation).bind(actor.to_string()).bind((scope.scope == InjectionScope::Organization).then(|| scope.scope_id.to_string())).bind((scope.scope == InjectionScope::Workspace).then(|| scope.scope_id.to_string())).bind(serde_json::json!({"key": item.key, "scope": scope.scope.as_str(), "version": item.version}).to_string()).bind(now).execute(&mut *connection).await?;
    Ok(())
}

pub(super) fn summary<V>(
    scope: InjectionScopeRef,
    item: InjectionItem<V>,
    now: i64,
    value: impl FnOnce(V) -> Option<InjectionValue>,
) -> StoredInjectionSummary {
    let redact = item.sensitive || item.kind == InjectionKind::SecretFile;
    StoredInjectionSummary {
        key: item.key,
        kind: item.kind,
        target: item.target,
        scope: scope.scope,
        scope_id: scope.scope_id,
        sensitive: item.sensitive,
        locked: item.locked,
        version: item.version,
        file_mode: item.file_mode,
        owner: item.owner,
        group: item.group,
        template_selector: item.template_selector,
        labels: item.labels,
        updated_at: now,
        value: if redact { None } else { value(item.value) },
    }
}
