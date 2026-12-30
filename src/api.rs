use std::{collections::BTreeMap, net::IpAddr, sync::Arc};

use axum::Router;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::{
    config::{AppConfig, valid_ssh_host},
    crypto::EnvelopeCipher,
    kubernetes::{WorkspaceCapacitySource, WorkspaceObservations},
    observability::Observability,
    plugins::PluginRuntime,
    runtime_incidents::SchedulingClassifier,
    storage::Database,
};

mod admin;
mod auth;
mod catalog;
mod diagnostics;
mod error;
mod events;
mod idempotency;
mod injections;
mod metrics;
mod node_pools;
mod openapi;
mod organization_usage;
mod organizations;
mod plugins;
mod port_mappings;
mod workspace_ports;
pub use workspace_ports::workspace_port_router;
mod routes;
mod runtime;
mod ssh;
mod system;
mod ui;
mod user_quota;
mod web_shell;
mod webhooks;
mod workspace_cpu_overcommit;
mod workspace_creation;
mod workspace_home_capacity;
mod workspace_home_pvc;
mod workspace_image_update;
mod workspace_move_progress;
mod workspace_placement;
mod workspace_response;
mod workspace_scratch_resize;
mod workspace_settings;
mod workspace_storage_growth;
mod workspace_storage_shrink;
mod workspaces;

pub use error::{ApiError, ErrorBody, ErrorEnvelope};
use openapi::openapi;
use system::{health, ready, system_info};

struct SshNodeHosts {
    observations: WorkspaceObservations,
    hosts: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct AppState {
    pub(super) config: AppConfig,
    pub(super) database: Database,
    oidc: Option<Arc<auth::oidc_provider::Provider>>,
    port_login_origin: Option<String>,
    pub(super) cipher: Option<EnvelopeCipher>,
    internal_auth_token_hash: Option<[u8; 32]>,
    trusted_internal_network: bool,
    pub(super) observability: Observability,
    diagnostics_enabled: bool,
    workspace_live_memory_resize: bool,
    workspace_cluster_access: bool,
    workspace_port_snat_ips: Vec<IpAddr>,
    kubernetes_client: Option<kube::Client>,
    capacity_source: Option<WorkspaceCapacitySource>,
    scheduling: SchedulingClassifier,
    process_inspection: Option<Arc<runtime::processes::Inspector>>,
    process_termination: bool,
    manual_only_workspace_nodes: Arc<Vec<String>>,
    ssh_node_hosts: Option<Arc<SshNodeHosts>>,
    jump_host_public_key: Option<crate::storage::WorkspaceSshPublicIdentity>,
    pub(super) plugins: PluginRuntime,
    job_wakeup: Option<Arc<Notify>>,
    organization_metrics: runtime::organization_metrics::OrganizationMetricsCache,
    storage_metrics: runtime::storage_metrics::StorageMetricsCache,
    pod_metrics: runtime::pod_metrics::PodMetricsCache,
    ssh_endpoint_health: Option<runtime::ssh_endpoint_health::Sampler>,
    move_progress: workspace_move_progress::MoveProgressCache,
}

impl AppState {
    pub fn new(config: AppConfig, database: Database) -> Self {
        let plugins = PluginRuntime::disabled(database.clone());
        Self {
            storage_metrics: runtime::storage_metrics::StorageMetricsCache::new(
                config.prometheus_url.is_some(),
            ),
            config,
            database,
            oidc: None,
            port_login_origin: None,
            cipher: None,
            internal_auth_token_hash: None,
            trusted_internal_network: false,
            observability: Observability::default(),
            diagnostics_enabled: false,
            workspace_live_memory_resize: false,
            workspace_cluster_access: true,
            workspace_port_snat_ips: Vec::new(),
            kubernetes_client: None,
            capacity_source: None,
            scheduling: SchedulingClassifier::default(),
            process_inspection: None,
            process_termination: false,
            manual_only_workspace_nodes: Arc::default(),
            ssh_node_hosts: None,
            jump_host_public_key: None,
            plugins,
            job_wakeup: None,
            organization_metrics: Default::default(),
            pod_metrics: Default::default(),
            ssh_endpoint_health: None,
            move_progress: Default::default(),
        }
    }

    pub fn with_cipher(config: AppConfig, database: Database, cipher: EnvelopeCipher) -> Self {
        Self {
            cipher: Some(cipher),
            ..Self::new(config, database)
        }
    }

    pub fn configure_oidc(
        &mut self,
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        origin: &str,
    ) -> Result<(), String> {
        self.oidc = Some(Arc::new(auth::oidc_provider::Provider::new(
            issuer,
            client_id,
            client_secret,
            origin,
        )?));
        self.port_login_origin = Some(origin.to_owned());
        Ok(())
    }

    pub fn set_internal_auth_token(&mut self, token: &str) {
        self.internal_auth_token_hash = Some(Sha256::digest(token.as_bytes()).into());
    }

    pub fn trust_internal_network(&mut self) {
        self.trusted_internal_network = true;
    }

    pub fn set_kubernetes_client(&mut self, client: kube::Client) {
        self.kubernetes_client = Some(client);
    }

    pub fn set_workspace_cluster_access(&mut self, enabled: bool) {
        self.workspace_cluster_access = enabled;
    }

    pub fn set_workspace_port_snat_ips(&mut self, ips: Vec<IpAddr>) {
        self.workspace_port_snat_ips = ips;
    }

    fn check_workspace_cluster_access(&self, requested: bool) -> Result<(), ApiError> {
        if requested && !self.workspace_cluster_access {
            return Err(ApiError::BadRequest(
                "workspace cluster access is disabled for this installation",
            ));
        }
        Ok(())
    }

    pub fn set_manual_only_workspace_nodes(&mut self, nodes: Arc<Vec<String>>) {
        self.manual_only_workspace_nodes = nodes;
    }

    pub fn set_workspace_capacity_source(&mut self, source: Option<WorkspaceCapacitySource>) {
        self.capacity_source = source;
    }

    pub fn set_scheduling_classifier(&mut self, scheduling: SchedulingClassifier) {
        self.scheduling = scheduling;
    }

    pub fn set_job_wakeup(&mut self, wakeup: Arc<Notify>) {
        self.job_wakeup = Some(wakeup);
    }

    /// Wake one idle worker after the job commits. Polling remains the fallback.
    fn wake_job_worker(&self) {
        if let Some(wakeup) = &self.job_wakeup {
            wakeup.notify_one();
        }
    }

    /// Publish configured direct SSH hosts for nodes seen by the existing Pod watch.
    pub fn set_ssh_node_hosts(
        &mut self,
        observations: WorkspaceObservations,
        hosts: BTreeMap<String, String>,
    ) -> Result<(), &'static str> {
        if !hosts.is_empty() && self.config.internal_ssh_host.is_none() {
            return Err("SSH node hosts require MWC_INTERNAL_SSH_HOST");
        }
        if hosts.values().any(|host| !valid_ssh_host(host)) {
            return Err("SSH node hosts must use IP addresses or lower-case DNS hostnames");
        }
        self.ssh_node_hosts = (!hosts.is_empty()).then(|| {
            Arc::new(SshNodeHosts {
                observations,
                hosts,
            })
        });
        Ok(())
    }

    pub fn set_jump_host_public_key(&mut self, value: &str) -> Result<(), ssh_key::Error> {
        let key = ssh_key::PublicKey::from_openssh(value)?;
        self.jump_host_public_key = Some(crate::storage::WorkspaceSshPublicIdentity {
            algorithm: "ssh-ed25519",
            public_key: key.to_openssh()?,
            fingerprint: key.fingerprint(ssh_key::HashAlg::Sha256).to_string(),
        });
        Ok(())
    }

    pub fn set_plugin_runtime(&mut self, plugins: PluginRuntime) {
        self.plugins = plugins;
    }

    pub fn enable_diagnostics(&mut self) {
        self.diagnostics_enabled = true;
    }

    pub fn enable_workspace_live_memory_resize(&mut self) {
        self.workspace_live_memory_resize = true;
    }

    pub fn enable_process_inspection(&mut self, client: kube::Client, pods: &str) {
        self.process_inspection = Some(Arc::new(runtime::processes::Inspector::new(client, pods)));
    }

    pub fn enable_guarded_process_inspection(&mut self, client: kube::Client) {
        self.process_inspection = Some(Arc::new(runtime::processes::Inspector::guarded(client)));
    }

    pub fn enable_process_termination(&mut self) {
        self.process_termination = true;
    }

    fn workspace_live_memory_resize_supported(&self) -> bool {
        self.workspace_live_memory_resize && self.kubernetes_client.is_some()
    }

    pub fn observability(&self) -> Observability {
        self.observability.clone()
    }

    pub fn spawn_ssh_endpoint_health(
        &mut self,
        observations: WorkspaceObservations,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let (sampler, task) = runtime::ssh_endpoint_health::Sampler::spawn(observations, shutdown);
        self.ssh_endpoint_health = Some(sampler);
        task
    }

    pub fn spawn_runtime_incidents(
        &self,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        Some(tokio::spawn(
            crate::runtime_incidents::collect_until_shutdown(
                self.kubernetes_client.clone()?,
                self.database.clone(),
                self.scheduling.clone(),
                shutdown,
            ),
        ))
    }

    pub fn spawn_pod_metrics(
        &self,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        Some(tokio::spawn(self.pod_metrics.clone().collect(
            self.kubernetes_client.clone()?,
            self.config.installation_id.clone(),
            shutdown,
        )))
    }

    pub fn spawn_storage_metrics(
        &self,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let url = self.config.prometheus_url.clone()?;
        self.kubernetes_client.as_ref()?;
        Some(tokio::spawn(self.storage_metrics.clone().collect(
            url,
            self.observability(),
            shutdown,
        )))
    }

    fn verify_internal_auth_token(&self, token: &str) -> bool {
        let Some(expected) = self.internal_auth_token_hash else {
            return false;
        };
        let actual: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        expected
            .iter()
            .zip(actual)
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
    }

    fn internal_caller_allowed(&self, token: Option<&str>) -> bool {
        token.is_some_and(|token| self.verify_internal_auth_token(token))
    }

    fn web_shell_internal_caller_allowed(&self, token: Option<&str>) -> bool {
        self.trusted_internal_network || self.internal_caller_allowed(token)
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    routes::router(state)
}

pub fn internal_router(state: Arc<AppState>) -> Router {
    routes::internal_router(state)
}

#[cfg(test)]
mod tests;
