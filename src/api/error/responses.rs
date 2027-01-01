use super::*;

pub(super) fn operational_response(error: ApiError) -> ErrorResponse {
    match error {
        ApiError::Unauthorized => response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication is required",
        ),
        ApiError::Forbidden => response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "the authenticated user is not allowed to perform this action",
        ),
        ApiError::BadRequest(message) => response(StatusCode::BAD_REQUEST, "bad_request", message),
        ApiError::MissingIdempotencyKey => response(
            StatusCode::BAD_REQUEST,
            "missing_idempotency_key",
            "Idempotency-Key header is required",
        ),
        ApiError::IdempotencyConflict => response(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "this idempotency key was already used with a different request",
        ),
        ApiError::IdempotencyInProgress => response(
            StatusCode::CONFLICT,
            "idempotency_in_progress",
            "an equivalent request is still in progress",
        ),
        ApiError::ApiKeyTokenUnavailable => response(
            StatusCode::CONFLICT,
            "api_key_token_unavailable",
            "the original token for this hash-only API key cannot be recovered; create a new key if needed",
        ),
        ApiError::IdentityProviderUnavailable => response(
            StatusCode::SERVICE_UNAVAILABLE,
            "identity_provider_unavailable",
            "the identity provider is unavailable",
        ),
        ApiError::ExpiredIdentityFlow => response(
            StatusCode::BAD_REQUEST,
            "expired_identity_flow",
            "the identity verification expired; start again",
        ),
        ApiError::IdentityAlreadyLinked => response(
            StatusCode::CONFLICT,
            "identity_link_conflict",
            "the requested identity binding conflicts with an existing binding",
        ),
        ApiError::EncryptionUnavailable => response(
            StatusCode::SERVICE_UNAVAILABLE,
            "encryption_unavailable",
            "injection APIs require MWC_ENCRYPTION_KEY",
        ),
        ApiError::WorkspaceNotConnectable => response(
            StatusCode::CONFLICT,
            "workspace_not_connectable",
            "new Web Shell and SSH authorization requires a ready workspace",
        ),
        ApiError::ProcessSnapshotStale => response(
            StatusCode::CONFLICT,
            "process_snapshot_stale",
            "the process selection is no longer valid; refresh the process list",
        ),
        ApiError::ProcessTerminationUnavailable => response(
            StatusCode::SERVICE_UNAVAILABLE,
            "process_termination_unavailable",
            "SIGTERM delivery could not be confirmed; refresh the process list before acting again",
        ),
        ApiError::KubernetesUnavailable => response(
            StatusCode::SERVICE_UNAVAILABLE,
            "kubernetes_unavailable",
            "runtime observations require Kubernetes coordination",
        ),
        ApiError::Kubernetes(error) => {
            tracing::error!(error = %error, "Kubernetes runtime observation failed");
            response(
                StatusCode::BAD_GATEWAY,
                "kubernetes_error",
                "Kubernetes runtime observations could not be read",
            )
        }
        _ => unreachable!("operational_response only accepts operational API errors"),
    }
}

pub(super) fn injection_response(error: crate::injections::InjectionError) -> ErrorResponse {
    match error {
        error @ crate::injections::InjectionError::LockedOverride { .. } => (
            StatusCode::CONFLICT,
            "locked_injection_conflict",
            error.to_string(),
        ),
        error => (
            StatusCode::BAD_REQUEST,
            "invalid_injection",
            error.to_string(),
        ),
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = self.response_parts();
        (
            status,
            Json(ErrorEnvelope {
                error: ErrorBody { code, message },
            }),
        )
            .into_response()
    }
}

pub(super) fn storage_response(error: StorageError) -> ErrorResponse {
    if let Some(response) = identity_storage_response(&error) {
        return response;
    }
    if let Some(response) = plugin_storage_response(&error) {
        return response;
    }
    if let Some(response) = workspace_storage_response(&error) {
        return response;
    }
    match error {
        StorageError::InvalidJobWorkerConcurrency => response(
            StatusCode::BAD_REQUEST,
            "invalid_job_worker_concurrency",
            "job worker concurrency must be positive",
        ),
        StorageError::InvalidCpuOvercommitRatio => response(
            StatusCode::BAD_REQUEST,
            "invalid_cpu_overcommit_ratio",
            "CPU overcommit ratio must be positive",
        ),
        StorageError::OrganizationNotFound => response(
            StatusCode::NOT_FOUND,
            "organization_not_found",
            "organization was not found",
        ),
        StorageError::Quota(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "quota_exceeded",
            error.to_string(),
        ),
        StorageError::Transition(error) => (
            StatusCode::CONFLICT,
            "invalid_workspace_transition",
            error.to_string(),
        ),
        StorageError::InvalidWebhook => response(
            StatusCode::BAD_REQUEST,
            "invalid_webhook",
            "webhook requires a public HTTPS URL, event prefix, and a signing secret of at least 32 bytes",
        ),
        StorageError::WebhookNotFound => response(
            StatusCode::NOT_FOUND,
            "webhook_not_found",
            "webhook subscription or event was not found",
        ),
        StorageError::InvalidInjectionLock => response(
            StatusCode::BAD_REQUEST,
            "invalid_injection_lock",
            "only organization injections may be locked",
        ),
        error => {
            tracing::error!(error = %error, "API storage operation failed");
            response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "the request could not be completed",
            )
        }
    }
}

fn workspace_storage_response(error: &StorageError) -> Option<ErrorResponse> {
    if let Some(response) = port_mapping_response(error) {
        return Some(response);
    }
    if let Some(response) = home_pvc_response(error) {
        return Some(response);
    }
    if let Some(response) = node_pool_storage_response(error) {
        return Some(response);
    }
    if let Some(response) = storage_shrink_response(error) {
        return Some(response);
    }
    Some(match error {
        StorageError::WorkspaceNotFound => response(
            StatusCode::NOT_FOUND,
            "workspace_not_found",
            "workspace was not found",
        ),
        StorageError::WorkspaceSettingsUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_settings_update_conflict",
            "Refresh the workspace settings. Only a supported memory increase can change resources while it is running.",
        ),
        StorageError::InvalidWorkspace => response(
            StatusCode::BAD_REQUEST,
            "invalid_workspace",
            "workspace name, image, or resources are invalid",
        ),
        StorageError::InvalidWorkspaceInjectionRefs => response(
            StatusCode::BAD_REQUEST,
            "invalid_workspace_injection_refs",
            "organization and user injection references must be unique valid keys",
        ),
        StorageError::ImageNotAllowed => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "image_not_allowed",
            "workspace image is disabled or does not satisfy Image Contract v1",
        ),
        StorageError::InvalidWorkspaceImageUpdate => response(
            StatusCode::BAD_REQUEST,
            "invalid_workspace_image_update",
            "workspace image must be pinned to an exact lowercase sha256 digest",
        ),
        StorageError::WorkspaceCpuOvercommitUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_cpu_overcommit_update_conflict",
            "workspace must be stopped and at the expected generation before CPU overcommit can change",
        ),
        StorageError::WorkspaceImageUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_image_update_conflict",
            "use the current workspace generation, and set restart to true for a ready workspace; otherwise the workspace must be stopped",
        ),
        StorageError::InvalidWorkspaceTemporaryStorage => response(
            StatusCode::BAD_REQUEST,
            "invalid_workspace_temporary_storage",
            "temporary storage must be a positive whole number of GiB supported by Kubernetes",
        ),
        StorageError::WorkspaceTemporaryStorageUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_temporary_storage_update_conflict",
            "workspace must be stopped and at the expected generation before temporary storage can change",
        ),
        StorageError::TemplateNotFound => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "template_not_found",
            "workspace template is missing, disabled, outside the organization, or its values were changed",
        ),
        StorageError::InvalidTemplate => response(
            StatusCode::BAD_REQUEST,
            "invalid_template",
            "template or image policy is invalid",
        ),
        StorageError::TemplateUpdateConflict => response(
            StatusCode::CONFLICT,
            "template_update_conflict",
            "The template changed since you opened it. Review the latest version before saving again.",
        ),
        StorageError::TemplateInUse => response(
            StatusCode::CONFLICT,
            "template_in_use",
            "the workspace template is still referenced by a workspace",
        ),
        StorageError::PrivilegedTemplateForbidden => response(
            StatusCode::FORBIDDEN,
            "privileged_template_forbidden",
            "cluster-access templates require a system administrator",
        ),
        _ => return None,
    })
}

fn port_mapping_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::PortMappingNotFound => response(
            StatusCode::NOT_FOUND,
            "port_mapping_not_found",
            "workspace port mapping was not found",
        ),
        StorageError::InvalidPortMappingPort => response(
            StatusCode::BAD_REQUEST,
            "invalid_port_mapping_port",
            "choose an application port from 1 through 65535 that is not reserved by the platform",
        ),
        StorageError::PortMappingPortConflict => response(
            StatusCode::CONFLICT,
            "port_mapping_port_conflict",
            "a mapping already uses this internal port; edit the existing mapping or choose another port",
        ),
        StorageError::InvalidPortMappingDisplayName => response(
            StatusCode::BAD_REQUEST,
            "invalid_port_mapping_display_name",
            "port mapping display name cannot contain control characters",
        ),
        StorageError::InvalidPortMappingSubdomain => response(
            StatusCode::BAD_REQUEST,
            "invalid_port_mapping_subdomain",
            "choose a DNS label of 1 through 61 letters, digits, or hyphens, starting and ending with a letter or digit",
        ),
        StorageError::PortMappingSubdomainConflict => response(
            StatusCode::CONFLICT,
            "subdomain_conflict",
            "this subdomain is already in use; choose another one",
        ),
        _ => return None,
    })
}

fn storage_shrink_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::WorkspaceStorageGrowthConflict => response(
            StatusCode::CONFLICT,
            "workspace_storage_growth_conflict",
            "refresh the workspace and wait for any current storage change to finish",
        ),
        StorageError::InvalidWorkspaceStorageGrowth => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_workspace_storage_growth",
            "choose a larger capacity in whole GiB",
        ),
        StorageError::WorkspaceStorageGrowthUnavailable => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workspace_storage_growth_unavailable",
            "online growth is unavailable for this storage class",
        ),
        StorageError::WorkspaceStorageShrinkConflict => response(
            StatusCode::CONFLICT,
            "workspace_storage_shrink_conflict",
            "workspace storage migration is active or the workspace generation/state has changed",
        ),
        StorageError::WorkspaceStorageShrinkUnavailable => response(
            StatusCode::SERVICE_UNAVAILABLE,
            "workspace_storage_shrink_unavailable",
            "an administrator must configure MWC_STORAGE_SHRINK_IMAGE with a reviewed sha256 digest and MWC_STORAGE_SHRINK_XATTR_POLICY=posix-user",
        ),
        StorageError::InvalidWorkspaceStorageMove => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_workspace_storage_move",
            "choose a node in an allowed pool; a move keeps both current disk sizes and retains the original volumes",
        ),
        StorageError::WorkspaceStorageMaintenanceForbidden => response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "the authenticated user is not allowed to manage this storage operation",
        ),
        StorageError::InvalidWorkspaceStorageShrink => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_workspace_storage_shrink",
            "provide a positive storage target smaller than current capacity and larger than offline usage",
        ),
        StorageError::InvalidWorkspaceScratchRuntimeUpgrade => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_workspace_scratch_runtime_upgrade",
            "upgrade managed temporary storage on a ready or stopped default-runtime or gVisor workspace, without resizing or moving it",
        ),
        _ => return None,
    })
}

fn home_pvc_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::InvalidWorkspaceHomePvc => response(
            StatusCode::BAD_REQUEST,
            "invalid_workspace_home_pvc",
            "Home PVC requires the workspace namespace, a valid claim name and UID, and positive whole-GiB capacity",
        ),
        StorageError::WorkspaceHomePvcUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_home_pvc_update_conflict",
            "workspace must be stopped or eligible for Ready adoption, at the expected generation with no reconciliation in progress",
        ),
        StorageError::WorkspaceHomePvcInUse => response(
            StatusCode::CONFLICT,
            "workspace_home_pvc_in_use",
            "Home PVC is mounted by a Pod or reserved by another workspace or workload",
        ),
        StorageError::WorkspaceHomePvcMismatch => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workspace_home_pvc_mismatch",
            "Home PVC must be a non-terminating Bound filesystem claim with the expected UID and capacity",
        ),
        _ => return None,
    })
}

fn node_pool_storage_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::InvalidNodePool => response(
            StatusCode::BAD_REQUEST,
            "invalid_node_pool",
            "node pool name, display name, or private placement is invalid",
        ),
        StorageError::NodePoolNotFound => response(
            StatusCode::NOT_FOUND,
            "node_pool_not_found",
            "node pool was not found",
        ),
        StorageError::NodePoolUnavailable => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node_pool_unavailable",
            "node pool is disabled or unavailable",
        ),
        StorageError::NodePoolNotAllowed => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node_pool_not_allowed",
            "node pool is not allowed by the workspace template",
        ),
        StorageError::WorkspaceNodeNotAllowed => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workspace_node_not_allowed",
            "choose a node from the selected node pool",
        ),
        StorageError::WorkspaceNodeSelectionRequired => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workspace_node_selection_required",
            "this pool requires choosing a specific node",
        ),
        StorageError::WorkspaceStoragePlacementConflict => response(
            StatusCode::CONFLICT,
            "workspace_storage_placement_conflict",
            "workspace storage is tied to a different node; choose its current node or migrate the storage first",
        ),
        StorageError::NodePoolInUse => response(
            StatusCode::CONFLICT,
            "node_pool_in_use",
            "disable the node pool and remove all template and workspace references before deleting it",
        ),
        StorageError::WorkspacePlacementUpdateConflict => response(
            StatusCode::CONFLICT,
            "workspace_placement_update_conflict",
            "refresh the workspace and retry after pending changes finish; while ready, specify a pool containing the current node and keep the node selection unchanged",
        ),
        _ => return None,
    })
}

fn identity_storage_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::UserNotFound => response(
            StatusCode::NOT_FOUND,
            "user_not_found",
            "the user was not found",
        ),
        StorageError::InvalidUserProfile => response(
            StatusCode::BAD_REQUEST,
            "invalid_user_profile",
            "display name must be 1-120 characters without control characters and custom avatars must be uploaded PNG, JPEG, or WebP images",
        ),
        StorageError::InvalidApiKey => response(
            StatusCode::BAD_REQUEST,
            "invalid_api_key",
            "API keys require a 1-80 character name, explicit non-wildcard scopes, and an expiration within 365 days",
        ),
        StorageError::InvalidApiKeyQuery => response(
            StatusCode::BAD_REQUEST,
            "invalid_api_key_query",
            "the API key pagination cursor is invalid",
        ),
        StorageError::InvalidOrganizationMembership => response(
            StatusCode::BAD_REQUEST,
            "invalid_organization_membership",
            "organization memberships require a member or organization administrator role",
        ),
        StorageError::ApiKeyNotFound => response(
            StatusCode::NOT_FOUND,
            "api_key_not_found",
            "the API key was not found",
        ),
        StorageError::SelfApiKeyAdministration => response(
            StatusCode::BAD_REQUEST,
            "self_api_key_administration",
            "use the personal API-key endpoint when revoking your own key",
        ),
        StorageError::LastApiKey => response(
            StatusCode::CONFLICT,
            "last_api_key",
            "create another active API key with the required recovery permissions before revoking this key",
        ),
        StorageError::TooManyApiKeys => response(
            StatusCode::CONFLICT,
            "too_many_api_keys",
            "revoke an API key before creating another one",
        ),
        StorageError::LastSystemAdmin => response(
            StatusCode::CONFLICT,
            "last_system_admin",
            "create or promote another active system administrator before disabling or demoting this user",
        ),
        StorageError::LastOrganizationAdmin => response(
            StatusCode::CONFLICT,
            "last_organization_admin",
            "create or promote another organization administrator before demoting or removing this member",
        ),
        StorageError::OrganizationInUse => response(
            StatusCode::CONFLICT,
            "organization_in_use",
            "delete or move dependent workspaces and templates before deleting this organization",
        ),
        StorageError::InvalidAuditQuery => response(
            StatusCode::BAD_REQUEST,
            "invalid_audit_query",
            "audit pagination or filters are invalid",
        ),
        _ => return None,
    })
}

fn plugin_storage_response(error: &StorageError) -> Option<ErrorResponse> {
    Some(match error {
        StorageError::InvalidPluginConfiguration => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_plugin_configuration",
            "the plugin configuration is invalid",
        ),
        StorageError::PluginConfigurationVersionConflict => response(
            StatusCode::CONFLICT,
            "plugin_configuration_version_conflict",
            "the plugin configuration version changed",
        ),
        StorageError::PluginInspectionNotFound => response(
            StatusCode::NOT_FOUND,
            "plugin_inspection_not_found",
            "the plugin inspection was not found",
        ),
        StorageError::PluginInspectionExpired => response(
            StatusCode::CONFLICT,
            "plugin_inspection_expired",
            "the plugin inspection expired",
        ),
        StorageError::PluginDigestMismatch => response(
            StatusCode::CONFLICT,
            "plugin_digest_mismatch",
            "the plugin package digest changed",
        ),
        StorageError::PluginPackageVersionConflict => response(
            StatusCode::CONFLICT,
            "plugin_package_version_conflict",
            "the installed plugin version changed",
        ),
        StorageError::PluginCapabilityNotApproved => response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "plugin_capability_not_approved",
            "a requested plugin capability was not declared",
        ),
        StorageError::PluginPackageNotFound => response(
            StatusCode::NOT_FOUND,
            "plugin_not_found",
            "the plugin package was not found",
        ),
        StorageError::PluginUiSessionInvalid => response(
            StatusCode::UNAUTHORIZED,
            "plugin_ui_session_invalid",
            "the plugin UI session is invalid or expired",
        ),
        StorageError::PluginCapacityExceeded => response(
            StatusCode::CONFLICT,
            "plugin_capacity_exceeded",
            "the installation plugin capacity was reached",
        ),
        StorageError::TooManyPluginInspections => response(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_plugin_inspections",
            "finish or wait for existing plugin inspections before uploading another package",
        ),
        _ => return None,
    })
}

pub(super) fn response(status: StatusCode, code: &'static str, message: &str) -> ErrorResponse {
    (status, code, message.to_owned())
}
