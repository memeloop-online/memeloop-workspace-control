use std::str::FromStr;

use crate::config::{DatabaseMode, InstallationId};
use sqlx::{
    PgPool, SqlitePool,
    postgres::PgPoolOptions,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};

mod admin_store;
mod audit_store;
mod create_commit;
mod error;
mod event_store;
mod idempotency;
mod identity;
mod image_policy_store;
mod injection_reconcile;
mod injection_store;
mod installation_identity;
mod job_store;
mod job_types;
mod leases;
mod metrics_store;
mod migration;
mod node_pool_store;
mod oidc;
mod plugin_package_store;
mod plugin_store;
mod port_mappings;
mod runtime_incidents;
mod runtime_settings;
mod schema;
mod ssh_access;
mod ssh_identity;
mod template_store;
mod transfer;
mod user_settings;
mod web_shell;
mod webhook_store;
mod workspace_actions;
mod workspace_admission;
mod workspace_cpu_overcommit;
mod workspace_events;
mod workspace_home_capacity;
mod workspace_home_pvc;
mod workspace_image_update;
mod workspace_injection_refs;
mod workspace_observation_jobs;
mod workspace_placement_update;
mod workspace_scratch_resize;
mod workspace_settings;
mod workspace_stopped_update;
pub(crate) mod workspace_storage_growth;
pub(crate) use workspace_settings::LIVE_MEMORY_INCREASE;
pub use workspace_settings::WorkspaceSettingsUpdate;
mod workspace_storage_shrink;
mod workspace_store;

pub use admin_store::{
    AuditRecord, MembershipPage, MembershipSummary, OrganizationPage, UserPage, UserSummary,
};
pub use audit_store::{AuditFilter, AuditPage};
pub(crate) use create_commit::CreateRequest;
pub use error::StorageError;
pub use event_store::{EventNotifier, EventRecord};
pub use idempotency::{IdempotencyCompletion, IdempotencyDecision, IdempotencyReplay};
pub use identity::{CreateOrganization, InitialUserCommand, Membership, Organization, Principal};
pub use image_policy_store::ImagePolicy;
pub use injection_store::{InjectionScopeRef, StoredInjectionSummary};
pub use job_types::{ClaimedJob, NewJob, ParkedWorkspaceJob, ParkedWorkspaceJobsPage};
pub use metrics_store::{JobCounts, UserWorkspaceMetrics, WorkspaceMetrics};
pub(crate) use node_pool_store::valid_pool_host;
pub use node_pool_store::{
    AvailableNodePool, AvailableWorkspaceNode, NodePool, PutNodePool, WorkspacePlacementChoice,
};
pub use oidc::OidcBindingResult;
pub use plugin_package_store::{
    ConfirmPluginInstall, CreatePluginUiSession, PluginAssetBlob, PluginInstallInspection,
    PluginPackageRecord, PluginUiSession, StorePluginInspection,
};
pub use plugin_store::{PluginConfigurationWrite, StoredPluginConfiguration};
pub(crate) use port_mappings::PORT_MAPPING_RECONCILE_JOB;
pub use port_mappings::{IssuedPortMappingTicket, PortMapping, hash_secret, validate_http_port};
pub use runtime_incidents::{
    NewWorkspaceRuntimeIncident, RuntimeEventCategory, WorkspaceRuntimeIncident,
};
pub use runtime_settings::{
    DEFAULT_CPU_OVERCOMMIT_RATIO, DEFAULT_JOB_WORKER_CONCURRENCY, RuntimeSettings,
};
pub use ssh_access::SshAccessCandidate;
pub use ssh_identity::{WorkspaceSshIdentity, WorkspaceSshPublicIdentity};
pub use template_store::{CreateWorkspaceTemplate, WorkspaceTemplate};
pub use transfer::DatabaseSnapshot;
pub use user_settings::{
    ApiKeyListStatus, ApiKeyPage, ApiKeyRevokeResult, ApiKeySummary, ApiKeyWithToken,
    CreatedApiKey, StoredUserProfile,
};
pub use web_shell::{IssuedWebShellTicket, WebShellIdentity};
pub use webhook_store::{CreateWebhookSubscription, WebhookDelivery, WebhookSubscriptionSummary};
pub use workspace_image_update::WorkspaceImageUpdate;
pub use workspace_injection_refs::WorkspaceInjectionRefs;
pub use workspace_placement_update::WorkspacePlacementUpdate;
pub use workspace_storage_shrink::StorageVolumeIdentity;
pub(crate) use workspace_storage_shrink::{
    BlockTransfer, LocalProjectSource, ShrinkWorkspaceUpdate, StorageMaintenanceAccess,
};
pub use workspace_storage_shrink::{
    LocalProjectTarget, StorageMoveRequest, StorageShrinkOperation, StorageShrinkPhase,
    StorageShrinkRequest, StorageShrinkVolume,
};
pub(crate) use workspace_storage_shrink::{StorageMoveProgress, StorageMoveProgressStage};
pub use workspace_store::{
    AdmittedWorkspaceCreation, CreateWorkspace, WorkspacePage, WorkspaceSearch, WorkspaceSort,
    WorkspaceUsageSummary,
};

#[derive(Debug, Clone)]
pub enum Database {
    Sqlite {
        pool: SqlitePool,
        installation_id: InstallationId,
    },
    Postgres {
        pool: PgPool,
        installation_id: InstallationId,
    },
}

impl Database {
    pub async fn ping(&self) -> Result<(), StorageError> {
        match self {
            Self::Sqlite { pool, .. } => {
                sqlx::query("SELECT 1").execute(pool).await?;
            }
            Self::Postgres { pool, .. } => {
                sqlx::query("SELECT 1").execute(pool).await?;
            }
        }
        Ok(())
    }

    pub async fn connect(url: &str, installation_id: InstallationId) -> Result<Self, StorageError> {
        match DatabaseMode::from_url(url)? {
            DatabaseMode::Sqlite => {
                let options = SqliteConnectOptions::from_str(url)?
                    .create_if_missing(true)
                    .foreign_keys(true)
                    .journal_mode(SqliteJournalMode::Wal);
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(options)
                    .await?;
                Ok(Self::Sqlite {
                    pool,
                    installation_id,
                })
            }
            DatabaseMode::Postgres => {
                let pool = PgPoolOptions::new()
                    .max_connections(20)
                    .connect(url)
                    .await?;
                Ok(Self::Postgres {
                    pool,
                    installation_id,
                })
            }
        }
    }

    pub fn mode(&self) -> DatabaseMode {
        match self {
            Self::Sqlite { .. } => DatabaseMode::Sqlite,
            Self::Postgres { .. } => DatabaseMode::Postgres,
        }
    }

    pub fn installation_id(&self) -> &InstallationId {
        match self {
            Self::Sqlite {
                installation_id, ..
            }
            | Self::Postgres {
                installation_id, ..
            } => installation_id,
        }
    }

    pub async fn migrate(&self) -> Result<(), StorageError> {
        migration::migrate(self).await
    }

    pub async fn schema_version(&self) -> Result<i64, StorageError> {
        let version = match self {
            Self::Sqlite { pool, .. } => {
                sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
                    .fetch_one(pool)
                    .await?
            }
            Self::Postgres { pool, .. } => {
                sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
                    .fetch_one(pool)
                    .await?
            }
        };
        Ok(version)
    }
}
