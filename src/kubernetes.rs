mod bootstrap_refresh;
mod builder;
mod buildkit;
mod client;
#[cfg(test)]
mod client_tests;
pub mod config;
mod egress_refresh;
mod envoy_filter;
mod higress;
mod http_proxy;
mod internet_egress;
mod materialization;
mod network_policy;
mod network_refresh;
pub use network_refresh::NetworkRefreshError;
mod observations;
mod ownership;
mod port_mappings;
mod request_client;
mod resource_helpers;
pub(crate) mod storage_growth;
mod ttyd_mtls;
mod workload;
mod workspace_pod;

pub use builder::{BuildError, DesiredResources, NodeGpu, ResourceBuilder};
pub(crate) use client::MemoryResize;
pub(crate) use client::storage_shrink_image;
pub use client::{
    DeleteProgress, KubernetesCoordinator, ReconcileError, home_volume_capacity_bytes,
    workspace_ssh_node_port,
};
pub(crate) use client::{
    MoveError, ScratchFallbackPlan, ScratchFallbackStart, ScratchFallbackStep, ShrinkPodProof,
    ShrinkPodStage, workspace_ssh_entry,
};
pub use egress_refresh::{
    DynamicEgressRefresh, DynamicEgressRefreshConfig, DynamicEgressRefreshError,
};
pub use internet_egress::{InternetEgressConfig, InternetEgressConfigError};
pub use materialization::{InjectionMaterialization, MaterializationError};
pub use observations::WorkspaceObservations;
pub use ownership::OwnershipError;
pub use request_client::{request_client, watch_client};
pub use ttyd_mtls::{TtydMtlsConfig, TtydMtlsConfigError};
pub(crate) use workload::shared_home_scratch_claim;

pub(crate) use resource_helpers::namespaced_metadata;

pub use crate::workspaces::ResolvedPlacement;

#[derive(Clone)]
pub struct WorkspaceCapacitySource {
    pub namespace: String,
    pub default_class: Option<String>,
    pub by_pool: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub(crate) struct WorkspaceStorageCapacity {
    pub node_pool: String,
    pub node_name: String,
    pub available_bytes: u64,
}

pub const OWNER_INSTALLATION_LABEL: &str = "workspace.memeloop.dev/owner-installation";
pub const WORKSPACE_ID_LABEL: &str = "workspace.memeloop.dev/workspace-id";
pub const ORGANIZATION_ID_LABEL: &str = "workspace.memeloop.dev/organization-id";
pub const OWNER_USER_ID_LABEL: &str = "workspace.memeloop.dev/owner-user-id";
pub const STORAGE_ROLE_LABEL: &str = "workspace.memeloop.dev/storage-role";
/// Carries the immutable template identity into Prometheus' `kube_pod_labels`
/// series so a template-restricted API key can never obtain an organization-wide
/// aggregate and filter it after the fact.
pub const TEMPLATE_ID_LABEL: &str = "workspace.memeloop.dev/template-id";
const COMPONENT_LABEL: &str = "app.kubernetes.io/component";
const MANAGED_BY_LABEL: &str = "app.kubernetes.io/managed-by";
pub mod prepull;
