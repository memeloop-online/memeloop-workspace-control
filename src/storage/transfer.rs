use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::Row;

use crate::{config::InstallationId, templates::WorkspaceTemplateDocument};

use super::{Database, StorageError};

mod plugin_state;
mod workspace_rows;

const SNAPSHOT_FORMAT_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseSnapshot {
    pub format_version: u32,
    pub schema_version: i64,
    pub installation_id: String,
    pub exported_at: i64,
    pub tables: BTreeMap<String, Vec<serde_json::Value>>,
}

impl Database {
    pub async fn export_snapshot(&self, now: i64) -> Result<DatabaseSnapshot, StorageError> {
        let Self::Sqlite {
            pool,
            installation_id,
        } = self
        else {
            return Err(StorageError::ExportRequiresSqlite);
        };
        // Keep every table, plugin blob and the schema version on one SQLite
        // read snapshot. In WAL mode writers may continue, while the exported
        // document cannot mix rows observed before and after a concurrent
        // transaction commits.
        let mut transaction = pool.begin().await?;
        let mut tables = BTreeMap::new();
        for (name, sql) in EXPORT_QUERIES {
            let rows = sqlx::query(sql)
                .bind(installation_id.as_str())
                .fetch_all(&mut *transaction)
                .await?;
            let values = rows
                .into_iter()
                .map(|row| {
                    let json = row.try_get::<String, _>("item")?;
                    serde_json::from_str(&json).map_err(StorageError::from)
                })
                .collect::<Result<Vec<_>, _>>()?;
            tables.insert((*name).to_owned(), values);
        }
        tables
            .extend(plugin_state::export_tables(&mut transaction, installation_id.as_str()).await?);
        let schema_version =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
                .fetch_one(&mut *transaction)
                .await?;
        transaction.commit().await?;
        Ok(DatabaseSnapshot {
            format_version: SNAPSHOT_FORMAT_VERSION,
            schema_version,
            installation_id: installation_id.to_string(),
            exported_at: now,
            tables,
        })
    }

    pub async fn import_snapshot(&self, snapshot: &DatabaseSnapshot) -> Result<(), StorageError> {
        let Self::Postgres {
            pool,
            installation_id,
        } = self
        else {
            return Err(StorageError::ImportRequiresPostgres);
        };
        if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
            return Err(StorageError::UnsupportedSnapshotVersion(
                snapshot.format_version,
            ));
        }
        if snapshot.installation_id != installation_id.as_str() {
            return Err(StorageError::SnapshotInstallationMismatch {
                snapshot: snapshot.installation_id.clone(),
                configured: installation_id.to_string(),
            });
        }
        if snapshot.schema_version != self.schema_version().await? {
            return Err(StorageError::UnsupportedSnapshotSchema);
        }

        let plugin_tables = plugin_state::prepare_import(snapshot)?;
        let mut transaction = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("mwc:import:{installation_id}"))
            .execute(&mut *transaction)
            .await?;
        ensure_import_destination_empty(&mut transaction).await?;
        for table in IMPORT_ORDER {
            let rows = plugin_tables
                .as_ref()
                .and_then(|tables| tables.get(*table))
                .or_else(|| snapshot.tables.get(*table));
            let Some(rows) = rows else {
                return Err(StorageError::SnapshotMissingTable((*table).to_owned()));
            };
            validate_snapshot_row_installations(table, rows, installation_id)?;
            if rows.is_empty() {
                continue;
            }
            if *table == "workspaces" {
                workspace_rows::validate(rows, installation_id)?;
            }
            let json = serde_json::to_string(rows)?;
            let sql = format!(
                "INSERT INTO {table} SELECT * FROM json_populate_recordset(NULL::{table}, $1::json)"
            );
            sqlx::query(&sql)
                .bind(json)
                .execute(&mut *transaction)
                .await?;
        }
        validate_imported_templates(&mut transaction, installation_id).await?;
        validate_imported_workspaces(&mut transaction, installation_id).await?;
        transaction.commit().await?;
        Ok(())
    }
}

async fn ensure_import_destination_empty(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), StorageError> {
    for table in IMPORT_DESTINATION_DATA_TABLES {
        if *table == "node_pools" {
            let unexpected: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM node_pools WHERE name <> 'default' LIMIT 1)",
            )
            .fetch_one(&mut **transaction)
            .await?;
            if unexpected {
                return Err(StorageError::ImportDestinationNotEmpty);
            }
            continue;
        }
        let sql = format!("SELECT EXISTS (SELECT 1 FROM {table} LIMIT 1)");
        let has_rows: bool = sqlx::query_scalar(&sql)
            .fetch_one(&mut **transaction)
            .await?;
        if has_rows {
            return Err(StorageError::ImportDestinationNotEmpty);
        }
    }
    sqlx::query("DELETE FROM node_pools WHERE name = 'default'")
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

fn validate_snapshot_row_installations(
    table: &str,
    rows: &[Value],
    installation_id: &InstallationId,
) -> Result<(), StorageError> {
    if rows.iter().any(|row| {
        row.as_object()
            .and_then(|object| string_field(object, "installation_id"))
            != Some(installation_id.as_str())
    }) {
        return Err(StorageError::SnapshotRowInstallationMismatch {
            table: table.to_owned(),
        });
    }
    Ok(())
}

async fn validate_imported_templates(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    installation_id: &InstallationId,
) -> Result<(), StorageError> {
    let rows =
        sqlx::query("SELECT template_yaml FROM workspace_templates WHERE installation_id = $1")
            .bind(installation_id.as_str())
            .fetch_all(&mut **transaction)
            .await?;
    for row in rows {
        let yaml: String = row.try_get("template_yaml")?;
        WorkspaceTemplateDocument::parse_catalog(&yaml)
            .map_err(|_| StorageError::InvalidTemplate)?;
    }
    Ok(())
}

async fn validate_imported_workspaces(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    installation_id: &InstallationId,
) -> Result<(), StorageError> {
    let jobs: Vec<(String, String)> = sqlx::query_as(
        "SELECT workspace_id, payload_json FROM jobs WHERE installation_id = $1 \
         AND kind = $2 AND status IN ('pending', 'running')",
    )
    .bind(installation_id.as_str())
    .bind(super::workspace_storage_growth::STORAGE_GROWTH_JOB)
    .fetch_all(&mut **transaction)
    .await?;
    let mut reservations = BTreeMap::new();
    for (id, payload) in jobs {
        let workspace_id = uuid::Uuid::parse_str(&id)?;
        if workspace_id.to_string() != id || reservations.insert(workspace_id, payload).is_some() {
            return Err(StorageError::InvalidWorkspace);
        }
    }
    let sql = format!(
        "SELECT {}, cpu_millis, memory_mib, gpu_count, disk_gib \
         FROM workspaces WHERE installation_id = $1",
        super::workspace_store::WORKSPACE_COLUMNS
    );
    let rows = sqlx::query(&sql)
        .bind(installation_id.as_str())
        .fetch_all(&mut **transaction)
        .await?;
    for row in rows {
        let billed = ["cpu_millis", "memory_mib", "gpu_count", "disk_gib"]
            .map(|column| row.try_get::<i64, _>(column));
        let workspace = super::workspace_store::decode_postgres(row, installation_id)?;
        let resources = workspace.template.resources;
        let growth = reservations.remove(&workspace.id);
        let disk = workspace_rows::reserved_disk(installation_id, &workspace, growth.as_deref())?;
        let expected = [
            resources.cpu_millis,
            resources.memory_mib,
            u64::from(resources.gpu_count),
            disk,
        ];
        for (value, expected) in billed.into_iter().zip(expected) {
            if u64::try_from(value?).ok() != Some(expected) {
                return Err(StorageError::InvalidWorkspace);
            }
        }
    }
    Ok(())
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

const IMPORT_ORDER: &[&str] = &[
    "users",
    "user_api_keys",
    "oidc_identities",
    "plugin_packages",
    "plugin_assets",
    "plugin_catalog_metadata",
    "organizations",
    "organization_memberships",
    "organization_quotas",
    "user_quotas",
    "plugin_configurations",
    "image_policies",
    "node_pools",
    "workspace_templates",
    "workspace_template_node_pools",
    "workspaces",
    "workspace_storage_shrinks",
    "workspace_runtime_incidents",
    "workspace_port_subdomain_claims",
    "workspace_port_mappings",
    "workspace_injection_refs",
    "audit_log",
    "injection_items",
    "webhook_subscriptions",
    "workspace_ssh_identities",
    "workspace_tombstones",
    "installation_runtime_settings",
    "jobs",
    "events",
];

// A snapshot restore is replacement, not merge, semantics. Include both the
// authoritative tables in the snapshot and ephemeral tables that are reset by
// export so a partially initialized destination cannot be mistaken for empty.
const IMPORT_DESTINATION_DATA_TABLES: &[&str] = &[
    "users",
    "user_api_keys",
    "oidc_identities",
    "oidc_sessions",
    "oidc_flows",
    "organizations",
    "organization_memberships",
    "organization_quotas",
    "user_quotas",
    "image_policies",
    "node_pools",
    "workspace_templates",
    "workspace_template_node_pools",
    "workspaces",
    "workspace_storage_shrinks",
    "workspace_runtime_incidents",
    "workspace_port_subdomain_claims",
    "workspace_port_mappings",
    "workspace_port_mapping_tickets",
    "workspace_port_mapping_sessions",
    "workspace_injection_refs",
    "audit_log",
    "injection_items",
    "webhook_subscriptions",
    "workspace_ssh_identities",
    "workspace_tombstones",
    "installation_runtime_settings",
    "jobs",
    "workspace_leases",
    "events",
    "web_shell_tickets",
    "idempotency_keys",
    "plugin_install_inspections",
    "plugin_packages",
    "plugin_assets",
    "plugin_catalog_metadata",
    "plugin_configurations",
    "plugin_ui_sessions",
];

const EXPORT_QUERIES: &[(&str, &str)] = &[
    (
        "installation_runtime_settings",
        "SELECT json_object('installation_id', installation_id, 'job_worker_concurrency', job_worker_concurrency, 'cpu_overcommit_ratio', cpu_overcommit_ratio, 'updated_at', updated_at) item FROM installation_runtime_settings WHERE installation_id = ?1",
    ),
    (
        "users",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'display_name', display_name, 'token_hash', token_hash, 'system_admin', system_admin, 'disabled', disabled, 'created_at', created_at, 'avatar_url', avatar_url) item FROM users WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "user_api_keys",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'user_id', user_id, 'name', name, 'token_prefix', token_prefix, 'token_hash', token_hash, 'token', token, 'last_used_at', last_used_at, 'created_at', created_at, 'revoked_at', revoked_at, 'scopes_json', scopes_json, 'expires_at', expires_at, 'allowed_template_ids_json', allowed_template_ids_json) item FROM user_api_keys WHERE installation_id = ?1 ORDER BY user_id, created_at, id",
    ),
    (
        "oidc_identities",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'issuer', issuer, 'subject', subject, 'user_id', user_id, 'scopes_json', scopes_json, 'created_at', created_at) item FROM oidc_identities WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "organizations",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'name', name, 'created_at', created_at) item FROM organizations WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "organization_memberships",
        "SELECT json_object('installation_id', installation_id, 'organization_id', organization_id, 'user_id', user_id, 'role', role, 'created_at', created_at) item FROM organization_memberships WHERE installation_id = ?1 ORDER BY organization_id, user_id",
    ),
    (
        "organization_quotas",
        "SELECT json_object('installation_id', installation_id, 'organization_id', organization_id, 'cpu_millis', cpu_millis, 'memory_mib', memory_mib, 'gpu_count', gpu_count, 'disk_gib', disk_gib, 'temporary_storage_gib', temporary_storage_gib, 'updated_at', updated_at) item FROM organization_quotas WHERE installation_id = ?1 ORDER BY organization_id",
    ),
    (
        "user_quotas",
        "SELECT json_object('installation_id', installation_id, 'user_id', user_id, 'cpu_millis', cpu_millis, 'memory_mib', memory_mib, 'gpu_count', gpu_count, 'disk_gib', disk_gib, 'temporary_storage_gib', temporary_storage_gib, 'updated_at', updated_at) item FROM user_quotas WHERE installation_id = ?1 ORDER BY user_id",
    ),
    (
        "plugin_configurations",
        "SELECT json_object('installation_id', installation_id, 'plugin_id', plugin_id, 'scope_key', scope_key, 'scope_kind', scope_kind, 'organization_id', organization_id, 'value_json', value_json, 'schema_digest', schema_digest, 'version', version, 'updated_by', updated_by, 'updated_at', updated_at) item FROM plugin_configurations WHERE installation_id = ?1 ORDER BY plugin_id, scope_key",
    ),
    (
        "image_policies",
        "SELECT json_object('installation_id', installation_id, 'image', image, 'contract_version', contract_version, 'enabled', enabled, 'created_at', created_at, 'updated_at', updated_at) item FROM image_policies WHERE installation_id = ?1 ORDER BY image",
    ),
    (
        "node_pools",
        "SELECT json_object('installation_id', installation_id, 'name', name, 'display_name', display_name, 'placement_json', placement_json, 'enabled', enabled, 'created_at', created_at, 'updated_at', updated_at) item FROM node_pools WHERE installation_id = ?1 ORDER BY name",
    ),
    (
        "workspace_templates",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'organization_id', organization_id, 'name', name, 'image', image, 'access_mode', access_mode, 'cpu_millis', cpu_millis, 'memory_mib', memory_mib, 'gpu_count', gpu_count, 'disk_gib', disk_gib, 'temporary_storage_gib', temporary_storage_gib, 'enabled', enabled, 'created_at', created_at, 'updated_at', updated_at, 'template_yaml', template_yaml) item FROM workspace_templates WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "workspace_template_node_pools",
        "SELECT json_object('installation_id', installation_id, 'template_id', template_id, 'node_pool', node_pool, 'is_default', is_default) item FROM workspace_template_node_pools WHERE installation_id = ?1 ORDER BY template_id, node_pool",
    ),
    (
        "workspaces",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'short_id', short_id, 'organization_id', organization_id, 'owner_id', owner_id, 'name', name, 'template_id', template_id, 'image', image, 'access_mode', access_mode, 'state', state, 'cpu_millis', cpu_millis, 'memory_mib', memory_mib, 'gpu_count', gpu_count, 'disk_gib', disk_gib, 'temporary_storage_gib', temporary_storage_gib, 'node_pool', node_pool, 'node_name', node_name, 'generation', generation, 'created_at', created_at, 'updated_at', updated_at, 'deleted_at', deleted_at, 'template_snapshot_yaml', template_snapshot_yaml, 'home_pvc_namespace', home_pvc_namespace, 'home_pvc_name', home_pvc_name, 'home_pvc_uid', home_pvc_uid, 'home_pvc_capacity_gib', home_pvc_capacity_gib, 'scratch_volume_binding_json', scratch_volume_binding_json) item FROM workspaces WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "workspace_storage_shrinks",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'workspace_id', workspace_id, 'operation_json', operation_json, 'active', active, 'created_at', created_at, 'updated_at', updated_at) item FROM workspace_storage_shrinks WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "workspace_runtime_incidents",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'workspace_id', workspace_id, 'category', category, 'observed_at', observed_at, 'count', count, 'first_seen_at', first_seen_at, 'last_seen_at', last_seen_at, 'details_json', details_json) item FROM workspace_runtime_incidents WHERE installation_id = ?1 ORDER BY workspace_id, observed_at, category, id",
    ),
    (
        "workspace_port_subdomain_claims",
        "SELECT json_object('subdomain', subdomain, 'installation_id', installation_id, 'workspace_id', workspace_id) item FROM workspace_port_subdomain_claims WHERE installation_id = ?1 ORDER BY subdomain",
    ),
    (
        "workspace_port_mappings",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'organization_id', organization_id, 'workspace_id', workspace_id, 'internal_port', internal_port, 'display_name', display_name, 'subdomain', subdomain, 'created_by', created_by, 'created_at', created_at) item FROM workspace_port_mappings WHERE installation_id = ?1 ORDER BY workspace_id, created_at, id",
    ),
    (
        "workspace_injection_refs",
        "SELECT json_object('installation_id', installation_id, 'workspace_id', workspace_id, 'scope', scope, 'injection_key', injection_key, 'created_at', created_at) item FROM workspace_injection_refs WHERE installation_id = ?1 ORDER BY workspace_id, scope, injection_key",
    ),
    (
        "audit_log",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'actor_user_id', actor_user_id, 'organization_id', organization_id, 'workspace_id', workspace_id, 'action', action, 'metadata_json', metadata_json, 'created_at', created_at) item FROM audit_log WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "injection_items",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'scope', scope, 'scope_id', scope_id, 'key', key, 'kind', kind, 'target', target, 'value_encoding', value_encoding, 'ciphertext', ciphertext, 'value_nonce', value_nonce, 'wrapped_data_key', wrapped_data_key, 'key_nonce', key_nonce, 'sensitive', sensitive, 'locked', locked, 'version', version, 'file_mode', file_mode, 'owner_name', owner_name, 'group_name', group_name, 'template_selector', template_selector, 'labels_json', labels_json, 'created_by', created_by, 'created_at', created_at, 'updated_at', updated_at) item FROM injection_items WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "webhook_subscriptions",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'organization_id', organization_id, 'url', url, 'event_prefix', event_prefix, 'ciphertext', ciphertext, 'value_nonce', value_nonce, 'wrapped_data_key', wrapped_data_key, 'key_nonce', key_nonce, 'enabled', enabled, 'created_by', created_by, 'created_at', created_at, 'updated_at', updated_at) item FROM webhook_subscriptions WHERE installation_id = ?1 ORDER BY id",
    ),
    (
        "workspace_ssh_identities",
        "SELECT json_object('installation_id', installation_id, 'workspace_id', workspace_id, 'public_key', public_key, 'fingerprint', fingerprint, 'ciphertext', ciphertext, 'value_nonce', value_nonce, 'wrapped_data_key', wrapped_data_key, 'key_nonce', key_nonce, 'created_at', created_at) item FROM workspace_ssh_identities WHERE installation_id = ?1 ORDER BY workspace_id",
    ),
    (
        "workspace_tombstones",
        "SELECT json_object('installation_id', installation_id, 'workspace_id', workspace_id, 'organization_id', organization_id, 'deleted_at', deleted_at) item FROM workspace_tombstones WHERE installation_id = ?1 ORDER BY workspace_id",
    ),
    (
        "jobs",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'kind', kind, 'workspace_id', workspace_id, 'payload_json', payload_json, 'status', CASE WHEN status = 'running' THEN 'pending' ELSE status END, 'available_at', available_at, 'lease_owner', NULL, 'lease_expires_at', NULL, 'attempts', attempts, 'created_at', created_at, 'updated_at', updated_at) item FROM jobs WHERE installation_id = ?1 AND status <> 'completed' ORDER BY id",
    ),
    (
        "events",
        "SELECT json_object('id', id, 'installation_id', installation_id, 'organization_id', organization_id, 'workspace_id', workspace_id, 'kind', kind, 'payload_json', payload_json, 'created_at', created_at) item FROM events WHERE installation_id = ?1 ORDER BY id",
    ),
];

#[cfg(test)]
mod tests;
