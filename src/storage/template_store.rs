use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, SqliteConnection, postgres::PgRow, sqlite::SqliteRow};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::templates::{WorkspaceTemplateDocument, WorkspaceTemplateSpec};

use super::{Database, StorageError, image_policy_store::validate_image};

mod row;

use row::{TemplateDatabaseRow, decode_optional_template, decode_template};

const TEMPLATE_COLUMNS: &str =
    "id, organization_id, template_yaml, enabled, created_at, updated_at";

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WorkspaceTemplate {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    #[serde(flatten)]
    pub template: WorkspaceTemplateSpec,
    pub yaml: String,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateWorkspaceTemplate {
    pub organization_id: Option<Uuid>,
    pub yaml: String,
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedTemplateSnapshot {
    pub yaml: String,
    pub spec: WorkspaceTemplateSpec,
}

pub(super) async fn resolve_template_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    template_id: Uuid,
    organization_id: Uuid,
    allow_cluster_access: bool,
) -> Result<ResolvedTemplateSnapshot, StorageError> {
    let yaml: Option<String> = sqlx::query_scalar(
        "SELECT template_yaml FROM workspace_templates WHERE installation_id = ?1 AND id = ?2 \
         AND enabled = 1 AND (organization_id IS NULL OR organization_id = ?3)",
    )
    .bind(installation_id)
    .bind(template_id.to_string())
    .bind(organization_id.to_string())
    .fetch_optional(&mut *connection)
    .await?;
    decode_snapshot(yaml, allow_cluster_access)
}

pub(super) async fn resolve_template_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    template_id: Uuid,
    organization_id: Uuid,
    allow_cluster_access: bool,
) -> Result<ResolvedTemplateSnapshot, StorageError> {
    let yaml: Option<String> = sqlx::query_scalar(
        "SELECT template_yaml FROM workspace_templates WHERE installation_id = $1 AND id = $2 \
         AND enabled = 1 AND (organization_id IS NULL OR organization_id = $3) FOR SHARE",
    )
    .bind(installation_id)
    .bind(template_id.to_string())
    .bind(organization_id.to_string())
    .fetch_optional(&mut *connection)
    .await?;
    decode_snapshot(yaml, allow_cluster_access)
}

fn decode_snapshot(
    yaml: Option<String>,
    allow_cluster_access: bool,
) -> Result<ResolvedTemplateSnapshot, StorageError> {
    let yaml = yaml.ok_or(StorageError::TemplateNotFound)?;
    let document = parse_document(&yaml)?;
    ensure_cluster_access(&document.spec, allow_cluster_access)?;
    Ok(ResolvedTemplateSnapshot {
        yaml,
        spec: document.spec,
    })
}

impl Database {
    pub async fn list_workspace_templates(
        &self,
        organization_id: Option<Uuid>,
    ) -> Result<Vec<WorkspaceTemplate>, StorageError> {
        let organization = organization_id.map(|id| id.to_string());
        match self {
            Self::Sqlite { pool, installation_id } => sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = ?1 AND enabled = 1 AND (organization_id IS NULL OR organization_id = ?2) ORDER BY organization_id, name"))
                .bind(installation_id.as_str()).bind(organization).fetch_all(pool).await?.into_iter().map(decode_template).collect(),
            Self::Postgres { pool, installation_id } => sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = $1 AND enabled = 1 AND (organization_id IS NULL OR organization_id = $2) ORDER BY organization_id, name"))
                .bind(installation_id.as_str()).bind(organization).fetch_all(pool).await?.into_iter().map(decode_template).collect(),
        }
    }

    pub async fn get_workspace_template(
        &self,
        template_id: Uuid,
    ) -> Result<WorkspaceTemplate, StorageError> {
        let row = match self {
            Self::Sqlite { pool, installation_id } => sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = ?1 AND id = ?2"))
                .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_optional(pool).await?.map(TemplateDatabaseRow::Sqlite),
            Self::Postgres { pool, installation_id } => sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = $1 AND id = $2"))
                .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_optional(pool).await?.map(TemplateDatabaseRow::Postgres),
        };
        decode_optional_template(row)
    }

    pub(crate) async fn prepull_templates(
        &self,
    ) -> Result<Vec<WorkspaceTemplateSpec>, StorageError> {
        let images: std::collections::HashSet<_> = self
            .list_image_policies()
            .await?
            .into_iter()
            .filter(|p| {
                p.enabled && p.contract_version == super::image_policy_store::IMAGE_CONTRACT_VERSION
            })
            .map(|p| p.image)
            .collect();
        let query = "SELECT template_yaml FROM workspace_templates WHERE installation_id = $1 AND enabled = 1";
        let documents: Vec<String> = match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .fetch_all(pool)
                    .await?
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                sqlx::query_scalar(query)
                    .bind(installation_id.as_str())
                    .fetch_all(pool)
                    .await?
            }
        };
        let mut templates = Vec::new();
        for yaml in documents {
            let spec = parse_catalog_document(&yaml)?.spec;
            if spec.prepull_image && images.contains(&spec.image) {
                templates.push(spec);
            }
        }
        Ok(templates)
    }

    pub async fn create_workspace_template(
        &self,
        command: CreateWorkspaceTemplate,
        allow_cluster_access: bool,
        now: i64,
    ) -> Result<WorkspaceTemplate, StorageError> {
        self.insert_workspace_template(command, allow_cluster_access, now, None)
            .await
    }

    pub(crate) async fn insert_workspace_template(
        &self,
        command: CreateWorkspaceTemplate,
        allow_cluster_access: bool,
        now: i64,
        request: Option<&mut super::CreateRequest<'_>>,
    ) -> Result<WorkspaceTemplate, StorageError> {
        let (document, yaml) = prepare_catalog_write(&command.yaml, None)?;
        ensure_cluster_access(&document.spec, allow_cluster_access)?;
        validate_image(&document.spec.image)?;
        let template = WorkspaceTemplate {
            id: Uuid::now_v7(),
            organization_id: command.organization_id,
            name: document.metadata.name,
            template: document.spec,
            yaml,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let commit = request
            .map(|request| {
                request.prepare(
                    &template,
                    template.organization_id,
                    None,
                    "template.create",
                    serde_json::json!({
                        "template_id": template.id,
                        "name": template.name,
                        "image": template.template.image,
                    }),
                )
            })
            .transpose()?;
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                if let Some(commit) = &commit {
                    commit
                        .claim
                        .reserve_sqlite(&mut transaction, installation_id.as_str())
                        .await?;
                }
                insert_template_sqlite(&mut transaction, installation_id.as_str(), &template, now)
                    .await?;
                super::node_pool_store::sync_template_placement_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    template.id,
                    &template.template.placement,
                )
                .await?;
                if let Some(commit) = commit {
                    commit
                        .sqlite(&mut transaction, installation_id.as_str())
                        .await?;
                }
                transaction.commit().await?;
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                if let Some(commit) = &commit {
                    commit
                        .claim
                        .reserve_postgres(&mut transaction, installation_id.as_str())
                        .await?;
                }
                insert_template_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    &template,
                    now,
                )
                .await?;
                super::node_pool_store::sync_template_placement_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    template.id,
                    &template.template.placement,
                )
                .await?;
                if let Some(commit) = commit {
                    commit
                        .postgres(&mut transaction, installation_id.as_str())
                        .await?;
                }
                transaction.commit().await?;
            }
        }
        Ok(template)
    }

    pub async fn replace_workspace_template(
        &self,
        template_id: Uuid,
        expected_yaml: &str,
        yaml: &str,
        allow_cluster_access: bool,
        now: i64,
    ) -> Result<WorkspaceTemplate, StorageError> {
        let (document, yaml) = prepare_catalog_write(yaml, Some(expected_yaml))?;
        ensure_cluster_access(&document.spec, allow_cluster_access)?;
        validate_image(&document.spec.image)?;
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let row = update_template_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    template_id,
                    expected_yaml,
                    &document,
                    &yaml,
                    now,
                )
                .await?
                .ok_or(StorageError::TemplateUpdateConflict)?;
                super::node_pool_store::sync_template_placement_sqlite(
                    &mut transaction,
                    installation_id.as_str(),
                    template_id,
                    &document.spec.placement,
                )
                .await?;
                transaction.commit().await?;
                decode_template(row)
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let row = update_template_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    template_id,
                    expected_yaml,
                    &document,
                    &yaml,
                    now,
                )
                .await?
                .ok_or(StorageError::TemplateUpdateConflict)?;
                super::node_pool_store::sync_template_placement_postgres(
                    &mut transaction,
                    installation_id.as_str(),
                    template_id,
                    &document.spec.placement,
                )
                .await?;
                transaction.commit().await?;
                decode_template(row)
            }
        }
    }

    pub async fn delete_workspace_template(
        &self,
        template_id: Uuid,
        allow_cluster_access: bool,
    ) -> Result<WorkspaceTemplate, StorageError> {
        match self {
            Self::Sqlite {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let current = sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = ?1 AND id = ?2"))
                    .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_optional(&mut *transaction).await?.map(TemplateDatabaseRow::Sqlite);
                let template = ensure_template_access(current, allow_cluster_access)?;
                let referenced = sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM workspaces WHERE installation_id = ?1 AND template_id = ?2)")
                    .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_one(&mut *transaction).await? != 0;
                ensure_template_unreferenced(referenced)?;
                sqlx::query(
                    "DELETE FROM workspace_templates WHERE installation_id = ?1 AND id = ?2",
                )
                .bind(installation_id.as_str())
                .bind(template_id.to_string())
                .execute(&mut *transaction)
                .await?;
                transaction.commit().await?;
                Ok(template)
            }
            Self::Postgres {
                pool,
                installation_id,
            } => {
                let mut transaction = pool.begin().await?;
                let current = sqlx::query(&format!("SELECT {TEMPLATE_COLUMNS} FROM workspace_templates WHERE installation_id = $1 AND id = $2 FOR UPDATE"))
                    .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_optional(&mut *transaction).await?.map(TemplateDatabaseRow::Postgres);
                let template = ensure_template_access(current, allow_cluster_access)?;
                let referenced = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM workspaces WHERE installation_id = $1 AND template_id = $2)")
                    .bind(installation_id.as_str()).bind(template_id.to_string()).fetch_one(&mut *transaction).await?;
                ensure_template_unreferenced(referenced)?;
                sqlx::query(
                    "DELETE FROM workspace_templates WHERE installation_id = $1 AND id = $2",
                )
                .bind(installation_id.as_str())
                .bind(template_id.to_string())
                .execute(&mut *transaction)
                .await?;
                transaction.commit().await?;
                Ok(template)
            }
        }
    }
}

fn ensure_template_access(
    row: Option<TemplateDatabaseRow>,
    allow_cluster_access: bool,
) -> Result<WorkspaceTemplate, StorageError> {
    let template = match row {
        Some(TemplateDatabaseRow::Sqlite(row)) => decode_template(row),
        Some(TemplateDatabaseRow::Postgres(row)) => decode_template(row),
        None => return Err(StorageError::TemplateNotFound),
    }?;
    ensure_cluster_access(&template.template, allow_cluster_access)?;
    if template.template.prepull_image && !allow_cluster_access {
        return Err(StorageError::PrivilegedTemplateForbidden);
    }
    Ok(template)
}

fn ensure_template_unreferenced(referenced: bool) -> Result<(), StorageError> {
    if referenced {
        return Err(StorageError::TemplateInUse);
    }
    Ok(())
}

async fn insert_template_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    template: &WorkspaceTemplate,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspace_templates (id, installation_id, organization_id, name, image, access_mode, cpu_millis, memory_mib, gpu_count, disk_gib, temporary_storage_gib, enabled, created_at, updated_at, template_yaml) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?12, ?13)")
        .bind(template.id.to_string()).bind(installation_id).bind(template.organization_id.map(|id| id.to_string())).bind(&template.name).bind(&template.template.image).bind(template.template.access_mode.as_str()).bind(as_i64(template.template.resources.cpu_millis)?).bind(as_i64(template.template.resources.memory_mib)?).bind(i64::from(template.template.resources.gpu_count)).bind(as_i64(template.template.resources.disk_gib)?).bind(as_i64(template.template.storage_policy.temporary_storage_gib)?).bind(now).bind(&template.yaml).execute(&mut *connection).await?;
    Ok(())
}

async fn insert_template_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    template: &WorkspaceTemplate,
    now: i64,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO workspace_templates (id, installation_id, organization_id, name, image, access_mode, cpu_millis, memory_mib, gpu_count, disk_gib, temporary_storage_gib, enabled, created_at, updated_at, template_yaml) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $12, $13)")
        .bind(template.id.to_string()).bind(installation_id).bind(template.organization_id.map(|id| id.to_string())).bind(&template.name).bind(&template.template.image).bind(template.template.access_mode.as_str()).bind(as_i64(template.template.resources.cpu_millis)?).bind(as_i64(template.template.resources.memory_mib)?).bind(i64::from(template.template.resources.gpu_count)).bind(as_i64(template.template.resources.disk_gib)?).bind(as_i64(template.template.storage_policy.temporary_storage_gib)?).bind(now).bind(&template.yaml).execute(&mut *connection).await?;
    Ok(())
}

async fn update_template_sqlite(
    connection: &mut SqliteConnection,
    installation_id: &str,
    id: Uuid,
    expected_yaml: &str,
    document: &WorkspaceTemplateDocument,
    yaml: &str,
    now: i64,
) -> Result<Option<SqliteRow>, StorageError> {
    Ok(sqlx::query(&format!("UPDATE workspace_templates SET name=?1,image=?2,access_mode=?3,cpu_millis=?4,memory_mib=?5,gpu_count=?6,disk_gib=?7,temporary_storage_gib=?8,template_yaml=?9,updated_at=?10 WHERE installation_id=?11 AND id=?12 AND template_yaml=?13 RETURNING {TEMPLATE_COLUMNS}"))
        .bind(document.metadata.name.trim()).bind(document.spec.image.trim()).bind(document.spec.access_mode.as_str()).bind(as_i64(document.spec.resources.cpu_millis)?).bind(as_i64(document.spec.resources.memory_mib)?).bind(i64::from(document.spec.resources.gpu_count)).bind(as_i64(document.spec.resources.disk_gib)?).bind(as_i64(document.spec.storage_policy.temporary_storage_gib)?).bind(yaml).bind(now).bind(installation_id).bind(id.to_string()).bind(expected_yaml).fetch_optional(&mut *connection).await?)
}

async fn update_template_postgres(
    connection: &mut PgConnection,
    installation_id: &str,
    id: Uuid,
    expected_yaml: &str,
    document: &WorkspaceTemplateDocument,
    yaml: &str,
    now: i64,
) -> Result<Option<PgRow>, StorageError> {
    Ok(sqlx::query(&format!("UPDATE workspace_templates SET name=$1,image=$2,access_mode=$3,cpu_millis=$4,memory_mib=$5,gpu_count=$6,disk_gib=$7,temporary_storage_gib=$8,template_yaml=$9,updated_at=$10 WHERE installation_id=$11 AND id=$12 AND template_yaml=$13 RETURNING {TEMPLATE_COLUMNS}"))
        .bind(document.metadata.name.trim()).bind(document.spec.image.trim()).bind(document.spec.access_mode.as_str()).bind(as_i64(document.spec.resources.cpu_millis)?).bind(as_i64(document.spec.resources.memory_mib)?).bind(i64::from(document.spec.resources.gpu_count)).bind(as_i64(document.spec.resources.disk_gib)?).bind(as_i64(document.spec.storage_policy.temporary_storage_gib)?).bind(yaml).bind(now).bind(installation_id).bind(id.to_string()).bind(expected_yaml).fetch_optional(&mut *connection).await?)
}

fn parse_catalog_document(yaml: &str) -> Result<WorkspaceTemplateDocument, StorageError> {
    WorkspaceTemplateDocument::parse_catalog(yaml).map_err(|_| StorageError::InvalidTemplate)
}

fn parse_document(yaml: &str) -> Result<WorkspaceTemplateDocument, StorageError> {
    WorkspaceTemplateDocument::parse(yaml).map_err(|_| StorageError::InvalidTemplate)
}

fn prepare_catalog_write(
    yaml: &str,
    expected_yaml: Option<&str>,
) -> Result<(WorkspaceTemplateDocument, String), StorageError> {
    if yaml.trim().is_empty() || yaml.len() > 128 * 1024 {
        return Err(StorageError::InvalidTemplate);
    }
    let yaml = if yaml.ends_with('\n') {
        yaml.to_owned()
    } else {
        format!("{yaml}\n")
    };
    WorkspaceTemplateDocument::for_catalog_write(yaml, expected_yaml)
        .map_err(|_| StorageError::InvalidTemplate)
}

fn ensure_cluster_access(
    spec: &WorkspaceTemplateSpec,
    allow_cluster_access: bool,
) -> Result<(), StorageError> {
    if spec.cluster_access && !allow_cluster_access {
        return Err(StorageError::PrivilegedTemplateForbidden);
    }
    Ok(())
}

fn as_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::InvalidTemplate)
}
