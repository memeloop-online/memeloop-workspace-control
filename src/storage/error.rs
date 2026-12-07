use thiserror::Error;
use uuid::Uuid;

use crate::config::{ConfigError, InstallationId};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Uuid(#[from] uuid::Error),
    #[error("job worker concurrency must be between 1 and 256")]
    InvalidJobWorkerConcurrency,
    #[error("CPU overcommit ratio must be between 1 and 1000")]
    InvalidCpuOvercommitRatio,
    #[error(
        "workspace must be stopped at the expected generation before CPU overcommit can change"
    )]
    WorkspaceCpuOvercommitUpdateConflict,
    #[error("lease owner must not be empty")]
    EmptyLeaseOwner,
    #[error("lease duration overflowed")]
    LeaseDurationOverflow,
    #[error("job {0} is not leased by this owner")]
    LeaseNotOwned(Uuid),
    #[error("database belongs to installation {stored}, not configured installation {configured}")]
    InstallationMismatch {
        configured: InstallationId,
        stored: String,
    },
    #[error("API tokens must contain at least 32 bytes")]
    TokenTooShort,
    #[error("authenticated user was not found")]
    UserNotFound,
    #[error("display name or avatar upload is invalid")]
    InvalidUserProfile,
    #[error("API key name, scopes, or expiration is invalid")]
    InvalidApiKey,
    #[error("API key pagination query is invalid")]
    InvalidApiKeyQuery,
    #[error("API key was not found")]
    ApiKeyNotFound,
    #[error("administrator API-key revocation cannot target the acting user")]
    SelfApiKeyAdministration,
    #[error("the last active API key cannot be revoked")]
    LastApiKey,
    #[error("a user may have at most 20 active API keys")]
    TooManyApiKeys,
    #[error("audit pagination or filters are invalid")]
    InvalidAuditQuery,
    #[error("organization was not found")]
    OrganizationNotFound,
    #[error("organization membership role is invalid")]
    InvalidOrganizationMembership,
    #[error("the last active system administrator cannot be disabled or demoted")]
    LastSystemAdmin,
    #[error("the last organization administrator cannot be demoted or removed")]
    LastOrganizationAdmin,
    #[error("organization still has dependent workspaces or templates")]
    OrganizationInUse,
    #[error("database contains unknown role {0}")]
    UnknownRole(String),
    #[error("database contains unknown workspace state {0}")]
    UnknownWorkspaceState(String),
    #[error("database contains unknown workspace access mode {0}")]
    UnknownAccessMode(String),
    #[error("database contains unknown runtime incident category {0}")]
    UnknownRuntimeIncidentCategory(String),
    #[error("workspace was not found")]
    WorkspaceNotFound,
    #[error("workspace has an active storage migration; retry after it finishes")]
    WorkspaceStorageShrinkConflict,
    #[error("workspace storage growth is already pending, or the workspace changed")]
    WorkspaceStorageGrowthConflict,
    #[error("storage growth requires a larger whole-GiB capacity")]
    InvalidWorkspaceStorageGrowth,
    #[error("online growth is unavailable for this storage class")]
    WorkspaceStorageGrowthUnavailable,
    #[error(
        "at least one storage target must be positive, smaller than the current capacity, and larger than measured usage"
    )]
    InvalidWorkspaceStorageShrink,
    #[error(
        "managed scratch requires the default or gVisor runtime and the configured temporary storage capacity; it cannot be combined with another storage change"
    )]
    InvalidWorkspaceScratchRuntimeUpgrade,
    #[error(
        "a node move keeps the current disk sizes and requires verified replacements for existing local data"
    )]
    InvalidWorkspaceStorageMove,
    #[error("the caller cannot manage this workspace storage operation")]
    WorkspaceStorageMaintenanceForbidden,
    #[error(
        "storage shrink requires an administrator-approved digest-pinned helper image and explicit POSIX/user xattr policy"
    )]
    WorkspaceStorageShrinkUnavailable,
    #[error("workspace HTTP port must be allowed and between 1 and 65535")]
    InvalidPortMappingPort,
    #[error("workspace port mapping display name is invalid")]
    InvalidPortMappingDisplayName,
    #[error("port mapping subdomain must be a DNS label of 1 through 61 characters")]
    InvalidPortMappingSubdomain,
    #[error("the port mapping subdomain is already in use")]
    PortMappingSubdomainConflict,
    #[error("a mapping already uses this internal port")]
    PortMappingPortConflict,
    #[error("workspace settings changed; refresh and stop before changing compute resources")]
    WorkspaceSettingsUpdateConflict,
    #[error("workspace port mapping was not found")]
    PortMappingNotFound,
    #[error("workspace name and image must not be empty")]
    InvalidWorkspace,
    #[error("Home PVC binding name, UID, or capacity is invalid")]
    InvalidWorkspaceHomePvc,
    #[error(
        "Home PVC binding requires a stopped workspace or verified Ready adoption at the expected generation"
    )]
    WorkspaceHomePvcUpdateConflict,
    #[error("Home PVC is already reserved or referenced by another workspace")]
    WorkspaceHomePvcInUse,
    #[error("Home PVC must exist, be Bound, and match the requested UID and capacity")]
    WorkspaceHomePvcMismatch,
    #[error("workspace injection references are invalid or duplicated")]
    InvalidWorkspaceInjectionRefs,
    #[error("workspace image is not enabled by the image allowlist")]
    ImageNotAllowed,
    #[error("workspace image must be an exact image reference pinned to a lowercase sha256 digest")]
    InvalidWorkspaceImageUpdate,
    #[error("workspace image can only be changed while stopped and at the expected generation")]
    WorkspaceImageUpdateConflict,
    #[error("workspace temporary storage must be between 1 and 2048 GiB")]
    InvalidWorkspaceTemporaryStorage,
    #[error(
        "workspace temporary storage can only be changed while stopped and at the expected generation"
    )]
    WorkspaceTemporaryStorageUpdateConflict,
    #[error("node pool is invalid")]
    InvalidNodePool,
    #[error("node pool was not found")]
    NodePoolNotFound,
    #[error("node pool is disabled or unavailable")]
    NodePoolUnavailable,
    #[error("node pool is not allowed by the workspace template")]
    NodePoolNotAllowed,
    #[error("choose a node from the selected node pool")]
    WorkspaceNodeNotAllowed,
    #[error("this pool requires manually choosing a node")]
    WorkspaceNodeSelectionRequired,
    #[error("workspace storage is tied to a different node")]
    WorkspaceStoragePlacementConflict,
    #[error("node pool is enabled or still referenced")]
    NodePoolInUse,
    #[error("workspace placement can only be changed while stopped and at the expected generation")]
    WorkspacePlacementUpdateConflict,
    #[error("workspace template was not found or is disabled")]
    TemplateNotFound,
    #[error("workspace template changed since it was read")]
    TemplateUpdateConflict,
    #[error("workspace template is invalid")]
    InvalidTemplate,
    #[error("plugin configuration is invalid")]
    InvalidPluginConfiguration,
    #[error("plugin configuration version changed")]
    PluginConfigurationVersionConflict,
    #[error("plugin install inspection was not found")]
    PluginInspectionNotFound,
    #[error("plugin install inspection expired")]
    PluginInspectionExpired,
    #[error("plugin package digest does not match")]
    PluginDigestMismatch,
    #[error("plugin package version changed")]
    PluginPackageVersionConflict,
    #[error("plugin capability was not declared or approved")]
    PluginCapabilityNotApproved,
    #[error("plugin package was not found")]
    PluginPackageNotFound,
    #[error("plugin UI session is invalid or expired")]
    PluginUiSessionInvalid,
    #[error("plugin storage capacity was reached")]
    PluginCapacityExceeded,
    #[error("too many active plugin inspections")]
    TooManyPluginInspections,
    #[error("workspace template is referenced by one or more workspaces")]
    TemplateInUse,
    #[error("cluster-access templates require a system administrator")]
    PrivilegedTemplateForbidden,
    #[error(transparent)]
    Quota(#[from] crate::quota::QuotaError),
    #[error(transparent)]
    Transition(#[from] crate::workspaces::TransitionError),
    #[error("idempotency scope and key must be non-empty and at most 255 bytes")]
    InvalidIdempotencyKey,
    #[error("idempotency reservation is no longer owned by this request")]
    IdempotencyReservationLost,
    #[error(transparent)]
    Crypto(#[from] crate::crypto::CryptoError),
    #[error("database contains invalid encrypted injection data")]
    InvalidEncryptedInjection,
    #[error("database contains unknown injection scope {0}")]
    UnknownInjectionScope(String),
    #[error("database contains unknown injection kind {0}")]
    UnknownInjectionKind(String),
    #[error("only organization-scoped injections may be locked")]
    InvalidInjectionLock,
    #[error("event is invalid")]
    InvalidEvent,
    #[error("web shell ticket lifetime must be between 1 and 300 seconds")]
    InvalidTicketTtl,
    #[error("secure random number generation failed")]
    RandomSource,
    #[error("webhook URL, event prefix, or signing secret is invalid")]
    InvalidWebhook,
    #[error("webhook subscription or event was not found")]
    WebhookNotFound,
    #[error("system clock is invalid")]
    Clock,
    #[error("database version is not supported by this release")]
    UnsupportedDatabaseVersion,
    #[error("workspace SSH identity is invalid")]
    InvalidSshIdentity,
    #[error("database snapshots can only be exported from SQLite mode")]
    ExportRequiresSqlite,
    #[error("database snapshots can only be imported into PostgreSQL mode")]
    ImportRequiresPostgres,
    #[error("snapshot format version {0} is not supported")]
    UnsupportedSnapshotVersion(u32),
    #[error(
        "snapshot belongs to installation {snapshot}, not configured installation {configured}"
    )]
    SnapshotInstallationMismatch {
        snapshot: String,
        configured: String,
    },
    #[error("snapshot row in {table} does not belong to the configured installation")]
    SnapshotRowInstallationMismatch { table: String },
    #[error("snapshot schema version is not supported by this release")]
    UnsupportedSnapshotSchema,
    #[error("snapshot is missing required table {0}")]
    SnapshotMissingTable(String),
    #[error("snapshot contains invalid dynamic plugin state")]
    InvalidPluginSnapshot,
    #[error("PostgreSQL import destination is not empty")]
    ImportDestinationNotEmpty,
}
