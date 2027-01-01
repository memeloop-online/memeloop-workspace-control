use std::{collections::BTreeMap, fmt::Debug};

use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{Pod, Secret, Service},
};
use kube::{Api, Client};
use serde::de::DeserializeOwned;
use thiserror::Error;
use uuid::Uuid;

use super::{
    BuildError, InjectionMaterialization, OwnershipError, ResolvedPlacement, ResourceBuilder,
};
use crate::{
    config::InstallationId,
    storage::StorageError,
    workspace_runtime::{WorkspaceRuntimeIdentityError, WorkspaceRuntimeNames},
    workspaces::Workspace,
};

const FIELD_MANAGER: &str = "memeloop-workspace-control";

#[path = "client_apply.rs"]
mod apply;
#[path = "client_claims.rs"]
mod claims;
#[path = "client_delete.rs"]
mod delete;
#[path = "client_home_volume.rs"]
mod home_volume;
#[path = "client_jump_publication.rs"]
mod jump_publication;
#[path = "client_memory_resize.rs"]
mod memory_resize;
#[path = "client_scratch_fallback.rs"]
mod scratch_fallback;
#[path = "client_scratch_recovery.rs"]
mod scratch_recovery;
#[path = "client_storage_shrink.rs"]
mod storage_shrink;
pub use home_volume::home_volume_capacity_bytes;
pub(crate) use memory_resize::MemoryResize;
pub(super) use memory_resize::retained_memory_revision;
pub(crate) use scratch_fallback::{ScratchFallbackPlan, ScratchFallbackStart, ScratchFallbackStep};
pub(crate) use storage_shrink::storage_shrink_image;
pub(crate) use storage_shrink::{MoveError, ShrinkPodProof, ShrinkPodStage};

#[derive(Clone)]
pub struct KubernetesCoordinator {
    pub(super) client: Client,
    pub(super) builder: ResourceBuilder,
    pub(super) workspace_cluster_access: bool,
    storage_move_source_node_snat: bool,
    shared_storage_class_by_node_pool: BTreeMap<String, String>,
    longhorn_storage_class_by_node_pool: BTreeMap<String, String>,
    scratch_fallback: Option<scratch_fallback::ScratchFallback>,
}

fn local_shared_class<'a>(
    classes: &'a BTreeMap<String, String>,
    pool: &str,
    node_name: Option<&str>,
) -> Option<&'a String> {
    node_name
        .and_then(|host| classes.get(&format!("{pool}/{host}")))
        .or_else(|| classes.get(pool))
}

impl KubernetesCoordinator {
    pub(crate) fn owned_workspace_pod_ready(
        pod: &Pod,
        installation_id: &InstallationId,
        workspace_id: Uuid,
    ) -> bool {
        super::ownership::verify(
            &pod.metadata,
            installation_id.as_str(),
            &workspace_id.to_string(),
        )
        .is_ok()
            && workspace_connection_ready(pod)
    }

    pub fn new(client: Client, builder: ResourceBuilder) -> Self {
        Self {
            client,
            builder,
            workspace_cluster_access: true,
            storage_move_source_node_snat: false,
            shared_storage_class_by_node_pool: BTreeMap::new(),
            longhorn_storage_class_by_node_pool: BTreeMap::new(),
            scratch_fallback: None,
        }
    }

    pub fn with_workspace_cluster_access(mut self, enabled: bool) -> Self {
        self.workspace_cluster_access = enabled;
        self
    }

    pub(crate) fn check_workspace_cluster_access(
        &self,
        workspace: &Workspace,
    ) -> Result<(), ReconcileError> {
        if workspace.template.cluster_access && !self.workspace_cluster_access {
            return Err(ReconcileError::WorkspaceClusterAccessDisabled);
        }
        Ok(())
    }

    pub fn with_storage_move_source_node_snat(mut self, enabled: bool) -> Self {
        self.storage_move_source_node_snat = enabled;
        self
    }

    pub fn with_shared_storage_class_by_node_pool(
        mut self,
        classes: BTreeMap<String, String>,
    ) -> Self {
        self.shared_storage_class_by_node_pool = classes;
        self
    }

    pub fn with_longhorn_storage_class_by_node_pool(
        mut self,
        classes: BTreeMap<String, String>,
    ) -> Self {
        self.longhorn_storage_class_by_node_pool = classes;
        self
    }

    pub async fn reconcile(&self, workspace: &Workspace) -> Result<(), ReconcileError> {
        let desired = self.builder.build(workspace)?;
        self.apply_desired(workspace, &desired, None).await
    }

    pub async fn reconcile_with_injections(
        &self,
        workspace: &Workspace,
        placement: &ResolvedPlacement,
        injections: InjectionMaterialization,
        ssh_identity: Secret,
    ) -> Result<(), ReconcileError> {
        self.reconcile_with_start(workspace, placement, injections, ssh_identity, None)
            .await
    }

    pub(crate) async fn reconcile_with_start(
        &self,
        workspace: &Workspace,
        placement: &ResolvedPlacement,
        injections: InjectionMaterialization,
        ssh_identity: Secret,
        scratch_start: Option<&ScratchFallbackStart<'_>>,
    ) -> Result<(), ReconcileError> {
        let mut desired = self.builder.build_with_placement(workspace, placement)?;
        let workspace_container = desired
            .stateful_set
            .spec
            .as_mut()
            .and_then(|spec| spec.template.spec.as_mut())
            .and_then(|spec| {
                spec.containers
                    .iter_mut()
                    .find(|container| container.name == "workspace")
            })
            .ok_or(ReconcileError::MissingWorkspaceContainer)?;
        super::workspace_pod::apply_injected_environment_overrides(
            &workspace.template,
            workspace_container,
            &injections.environment_targets,
        );
        desired.injections = injections;
        desired.ssh_identity = ssh_identity;
        self.apply_desired(workspace, &desired, scratch_start).await
    }

    pub(super) async fn delete_stale_restart_pod(
        &self,
        workspace: &Workspace,
        name: &str,
    ) -> Result<(), ReconcileError> {
        use kube::api::{DeleteParams, Preconditions};

        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let Some(pod) = apply::observe_request(
            workspace.id,
            "Pod",
            name,
            "get_metadata",
            pods.get_metadata_opt(name),
        )
        .await?
        else {
            return Ok(());
        };
        self.builder
            .verify_delete_ownership(&pod.metadata, workspace.id)?;
        if pod.metadata.deletion_timestamp.is_some()
            || !restart_generation_is_stale(&pod.metadata, workspace.generation)
        {
            return Ok(());
        }
        let (Some(uid), Some(version)) = (pod.metadata.uid, pod.metadata.resource_version) else {
            return Ok(());
        };
        let params = DeleteParams::default().preconditions(Preconditions {
            uid: Some(uid),
            resource_version: Some(version),
        });
        match apply::observe_request(
            workspace.id,
            "Pod",
            name,
            "delete",
            pods.delete(name, &params),
        )
        .await
        {
            Ok(_) => Ok(()),
            // The StatefulSet may already have replaced this ordinal. Let readiness observe it.
            Err(kube::Error::Api(error)) if matches!(error.code, 404 | 409) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn has_observed_replicas(
        &self,
        workspace: &Workspace,
        expected: i32,
    ) -> Result<bool, ReconcileError> {
        let phase = if expected == 0 {
            "observe_stopped_replicas"
        } else {
            "observe_ready_replicas"
        };
        apply::observe_runtime_stage(
            workspace,
            phase,
            Box::pin(self.has_observed_replicas_inner(workspace, expected, false)),
        )
        .await
    }

    /// Health of the workload currently running, independent of an unapplied edit.
    pub(crate) async fn has_running_workspace_connection(
        &self,
        workspace: &Workspace,
    ) -> Result<bool, ReconcileError> {
        apply::observe_runtime_stage(
            workspace,
            "observe_running_workspace_connection",
            Box::pin(self.has_observed_replicas_inner(workspace, 1, true)),
        )
        .await
    }

    async fn has_observed_replicas_inner(
        &self,
        workspace: &Workspace,
        expected: i32,
        observe_applied_generation: bool,
    ) -> Result<bool, ReconcileError> {
        let namespace_name = workspace.runtime.namespace();
        let names = self.builder.runtime_names(workspace)?;
        let stateful_sets = Api::<StatefulSet>::namespaced(self.client.clone(), namespace_name);
        let pods = Api::<Pod>::namespaced(self.client.clone(), namespace_name);
        let (stateful_set, pod) = tokio::join!(
            apply::observe_runtime_stage(
                workspace,
                "observe_statefulset_read",
                Box::pin(stateful_sets.get_opt(&names.resources.stateful_set)),
            ),
            async {
                if expected != 1 {
                    return Ok(None);
                }
                apply::observe_runtime_stage(
                    workspace,
                    "observe_ready_pod_read",
                    Box::pin(pods.get_opt(&names.resources.pod_ordinal_zero())),
                )
                .await
            }
        );
        let Some(stateful_set) = stateful_set? else {
            return Ok(false);
        };
        self.builder
            .verify_delete_ownership(&stateful_set.metadata, workspace.id)?;
        let retained_revision = observe_applied_generation
            .then(|| retained_memory_revision(&stateful_set))
            .flatten();
        let Some(applied_generation) = applied_workspace_generation(
            &stateful_set,
            expected,
            retained_revision.is_some(),
            workspace.generation,
            observe_applied_generation,
        ) else {
            return Ok(false);
        };
        if expected == 0 {
            return Ok(stateful_set
                .status
                .as_ref()
                .is_some_and(|status| status.replicas == 0));
        }
        let Some(pod) = pod? else {
            return Ok(false);
        };
        self.builder
            .verify_delete_ownership(&pod.metadata, workspace.id)?;
        let ready = expected == 1
            && (!super::workload::shared_home_scratch_claim(workspace)
                || (pod.spec.as_ref().and_then(|spec| spec.host_users) == Some(false)
                    && stateful_set
                        .spec
                        .as_ref()
                        .and_then(|s| s.template.spec.as_ref())
                        .and_then(|spec| spec.host_users)
                        == Some(false)))
            && current_workspace_pod(
                &stateful_set,
                &pod,
                applied_generation,
                &names.resources.stateful_set,
                retained_revision,
            )
            && workspace_connection_ready(&pod);
        if ready {
            self.check_jump_publication(workspace, &names.resources.service, &pod)
                .await?;
        }
        Ok(ready)
    }
}

pub(super) fn workspace_connection_ready(pod: &Pod) -> bool {
    let Some(status) = &pod.status else {
        return false;
    };
    if pod.metadata.deletion_timestamp.is_some() || status.phase.as_deref() != Some("Running") {
        return false;
    }
    let conditions = status.conditions.as_deref().unwrap_or_default();
    let Some(ready) = conditions
        .iter()
        .find(|condition| condition.type_ == "Ready")
    else {
        return false;
    };
    if ready.status == "True" {
        return true;
    }
    // SSH, terminal and desktop Services publish endpoints independently of Pod Ready.
    // BuildKit's own probes and runtime status still report its health.
    let (Some(spec), Some(containers)) = (&pod.spec, &status.container_statuses) else {
        return false;
    };
    ready.status == "False"
        && ready.reason.as_deref() == Some("ContainersNotReady")
        && spec
            .readiness_gates
            .as_deref()
            .unwrap_or_default()
            .is_empty()
        && ["Initialized", "PodReadyToStartContainers"]
            .into_iter()
            .all(|required| {
                conditions
                    .iter()
                    .any(|condition| condition.type_ == required && condition.status == "True")
            })
        && ["workspace", "ttyd", "buildkitd"].into_iter().all(|name| {
            spec.containers
                .iter()
                .any(|container| container.name == name)
        })
        && spec.containers.iter().all(|container| {
            containers.iter().any(|status| {
                status.name == container.name && status.ready == (container.name != "buildkitd")
            })
        })
}

// Runtime observations follow the deployed template across metadata-only edits.
// Lifecycle jobs must still wait for their exact requested generation.
fn applied_workspace_generation(
    set: &StatefulSet,
    expected: i32,
    retain_revision: bool,
    requested: u64,
    runtime_observation: bool,
) -> Option<u64> {
    observed_workspace_generation(set, expected, retain_revision)
        .filter(|&applied| applied == requested || (runtime_observation && applied < requested))
}

fn observed_workspace_generation(
    set: &StatefulSet,
    expected: i32,
    retain_revision: bool,
) -> Option<u64> {
    let (spec, status) = (set.spec.as_ref()?, set.status.as_ref()?);
    if spec.replicas != Some(expected)
        || set.metadata.deletion_timestamp.is_some()
        || (!retain_revision && status.observed_generation? < set.metadata.generation?)
    {
        return None;
    }
    workspace_generation(spec.template.metadata.as_ref()?)
}

fn workspace_generation(metadata: &kube::api::ObjectMeta) -> Option<u64> {
    metadata
        .annotations
        .as_ref()?
        .get("workspace.memeloop.dev/generation")?
        .parse()
        .ok()
}

fn current_workspace_pod(
    set: &StatefulSet,
    pod: &Pod,
    generation: u64,
    set_name: &str,
    retained_revision: Option<&str>,
) -> bool {
    let (Some(uid), Some(revision)) = (
        set.metadata.uid.as_deref(),
        set.status
            .as_ref()
            .and_then(|status| status.update_revision.as_deref()),
    ) else {
        return false;
    };
    pod.metadata.uid.is_some()
        && pod.metadata.deletion_timestamp.is_none()
        && workspace_generation(&pod.metadata) == Some(generation)
        && pod
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| {
                owners.iter().any(|owner| {
                    owner.controller == Some(true)
                        && owner.api_version == "apps/v1"
                        && owner.kind == "StatefulSet"
                        && owner.name == set_name
                        && owner.uid == uid
                })
            })
        && pod.metadata.labels.as_ref().is_some_and(|labels| {
            labels
                .get("controller-revision-hash")
                .is_some_and(|pod_revision| {
                    pod_revision == revision || Some(pod_revision.as_str()) == retained_revision
                })
        })
}

const SSH_ENTRY_NODE: &str = "workspace.memeloop.dev/ssh-entry-node";

impl KubernetesCoordinator {
    pub(crate) async fn pin_ssh_entry_node(
        &self,
        workspace: &Workspace,
        source: &str,
    ) -> Result<bool, MoveError> {
        use kube::api::{Patch, PatchParams};

        if !self.builder.internal_ssh_node_port_enabled
            || workspace.template.access_mode != crate::workspaces::AccessMode::Internal
        {
            return Ok(true);
        }
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(|error| MoveError::Fail(error.to_string()))?;
        let name = &names.resources.ssh_service;
        let services = Api::<Service>::namespaced(self.client.clone(), &names.namespace);
        let read = || async {
            let service = services.get_opt(name).await.map_err(MoveError::Observe)?;
            if let Some(existing) = &service {
                self.builder
                    .verify_delete_ownership(&existing.metadata, workspace.id)
                    .map_err(|error| MoveError::Fail(error.to_string()))?;
            }
            Ok::<_, MoveError>(service)
        };
        let Some(service) = read().await? else {
            return Ok(true);
        };
        if !cluster_node_port(&service)
            || node_port_from_service(&service).is_none()
            || ssh_entry_node(&service).is_some()
        {
            return Ok(true);
        }
        // Keep the first entry independent of the regular Service apply manager.
        let patch = serde_json::json!({"metadata": {
            "resourceVersion": service.metadata.resource_version,
            "annotations": { (SSH_ENTRY_NODE): source }
        }});
        match services
            .patch(
                name,
                &PatchParams::apply("mwc-ssh-entry"),
                &Patch::Merge(patch),
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(status))
                if !matches!(status.code, 408 | 409 | 429 | 500..=599) =>
            {
                Err(MoveError::Fail(format!(
                    "SSH entry patch failed (HTTP {})",
                    status.code
                )))
            }
            // A competing writer or a lost response may already have established the pin.
            // Never issue a second PATCH here; a pending move starts with a fresh GET.
            Err(_) => Ok(read().await?.as_ref().and_then(ssh_entry_node).is_some()),
        }
    }
}

fn ssh_entry_node(service: &Service) -> Option<&String> {
    service.metadata.annotations.as_ref()?.get(SSH_ENTRY_NODE)
}

pub(super) fn is_node_port(service: &Service) -> bool {
    service
        .spec
        .as_ref()
        .is_some_and(|spec| spec.type_.as_deref() == Some("NodePort"))
}

fn cluster_node_port(service: &Service) -> bool {
    is_node_port(service)
        && service.spec.as_ref().is_some_and(|spec| {
            spec.external_traffic_policy.as_deref().unwrap_or("Cluster") == "Cluster"
        })
}

/// Returns the apiserver-assigned SSH NodePort for an internal workspace.
pub async fn workspace_ssh_node_port(
    client: kube::Client,
    installation_id: &InstallationId,
    workspace: &Workspace,
) -> Result<Option<u16>, kube::Error> {
    Ok(workspace_ssh_entry(client, installation_id, workspace)
        .await?
        .map(|(port, _)| port))
}

pub(crate) async fn workspace_ssh_entry(
    client: kube::Client,
    installation_id: &InstallationId,
    workspace: &Workspace,
) -> Result<Option<(u16, Option<String>)>, kube::Error> {
    let names = WorkspaceRuntimeNames::for_workspace(
        installation_id,
        &workspace.runtime,
        &workspace.short_id,
    )
    .map_err(|error| kube::Error::Service(error.to_string().into()))?;
    let service = Api::<Service>::namespaced(client, workspace.runtime.namespace())
        .get_opt(&names.resources.ssh_service)
        .await?;
    Ok(service.and_then(|service| {
        let port = node_port_from_service(&service)?;
        let node = ssh_entry_node(&service).filter(|_| cluster_node_port(&service));
        if node.is_some() {
            super::ownership::verify(
                &service.metadata,
                installation_id.as_str(),
                &workspace.id.to_string(),
            )
            .ok()?;
        }
        Some((port, node.cloned()))
    }))
}

pub(super) fn node_port_from_service(service: &Service) -> Option<u16> {
    service
        .spec
        .as_ref()?
        .ports
        .as_ref()?
        .iter()
        .find(|port| port.name.as_deref() == Some("ssh"))?
        .node_port
        .and_then(|port| u16::try_from(port).ok())
}

pub(super) fn restart_generation_is_stale(metadata: &kube::api::ObjectMeta, expected: u64) -> bool {
    workspace_generation(metadata).is_none_or(|generation| generation < expected)
}

async fn verify_existing<K>(
    api: &Api<K>,
    name: &str,
    builder: &ResourceBuilder,
    workspace_id: Uuid,
) -> Result<(), ReconcileError>
where
    K: Clone + DeserializeOwned + Debug,
{
    if let Some(existing) = api.get_metadata_opt(name).await? {
        builder.verify_delete_ownership(&existing.metadata, workspace_id)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteProgress {
    DeletionRequested,
    Terminating,
    Gone,
}

#[derive(Debug, Error)]
pub enum ReconcileError {
    #[error("workspace cluster access is disabled for this installation")]
    WorkspaceClusterAccessDisabled,
    #[error(
        "workspace StatefulSet explicitly uses Home PVC {claim_name} without a persisted binding; adopt this claim before reconciling"
    )]
    UnpersistedHomeVolumeBinding { claim_name: String },
    #[error("bound Home PVC {claim_name} is unavailable or invalid: {reason}")]
    InvalidHomeVolumeBinding {
        claim_name: String,
        reason: &'static str,
    },
    #[error("bound scratch PVC {claim_name} is unavailable or its UID/capacity/ownership changed")]
    InvalidScratchVolumeBinding { claim_name: String },
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Materialization(#[from] crate::kubernetes::MaterializationError),
    #[error(transparent)]
    RuntimeIdentity(#[from] WorkspaceRuntimeIdentityError),
    #[error(transparent)]
    Ownership(#[from] OwnershipError),
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Kubernetes(#[from] kube::Error),
    #[error("desired Kubernetes object has no metadata.name")]
    MissingObjectName,
    #[error("desired workspace StatefulSet has no Pod template metadata")]
    MissingPodTemplateMetadata,
    #[error("desired workspace StatefulSet has no workspace container")]
    MissingWorkspaceContainer,
    #[error("desired Kubernetes resources do not match the persisted workspace runtime identity")]
    RuntimeIdentityMismatch,
    #[error("ttyd mTLS EnvoyFilter requested without mTLS configuration")]
    MissingTtydMtlsConfig,
    #[error("configured Higress ttyd client Secret is missing")]
    MissingTtydMtlsSecret,
    #[error("configured Higress ttyd client CA companion Secret is missing")]
    MissingTtydMtlsCompanion,
    #[error("configured Higress ttyd client Secret lacks tls.crt or tls.key")]
    InvalidTtydMtlsClientSecret,
    #[error("configured Higress ttyd client CA companion lacks cacert")]
    InvalidTtydMtlsCompanion,
    #[error("owned Higress EnvoyFilter has no UID; refusing an unguarded delete")]
    MissingEnvoyFilterUid,
    #[error("waiting for Web Shell Ingress removal before deleting its TLS validation filter")]
    WebShellIngressTerminating,
    #[error("waiting for an immutable workspace StatefulSet to be recreated")]
    StatefulSetRecreationPending,
    #[error("waiting for the workspace SSH Service to publish the current Pod")]
    SshPublicationPending,
    #[error("waiting for Kubernetes SSH endpoint discovery to recover")]
    SshDiscoveryUnavailable,
    #[error("product namespace ownership conflict: {0}")]
    ProductNamespaceOwnership(#[source] OwnershipError),
    #[error("waiting for the product namespace to finish terminating")]
    ProductNamespaceTerminating,
    #[error("waiting for temporary scratch PVC removal or concurrent creation")]
    ScratchVolumeRecreationPending,
    #[error("the temporary storage fallback has been superseded by a newer workspace action")]
    ScratchFallbackSuperseded,
    #[error("temporary storage fallback is waiting for its recorded replacement: {0}")]
    ScratchFallbackBlocked(&'static str),
    #[error("could not verify the accepted Start for temporary storage fallback: {0}")]
    ScratchFallbackIntent(#[source] StorageError),
}

#[test]
fn desktop_accepts_only_owned_connection_ready_pods() {
    let installation: InstallationId = "test".parse().unwrap();
    let id = Uuid::now_v7();
    let mut pod: Pod = serde_json::from_value(serde_json::json!({
        "metadata":{"labels":{
            (super::OWNER_INSTALLATION_LABEL):"test", (super::WORKSPACE_ID_LABEL):id
        }},
        "spec":{"containers":[{"name":"workspace"},{"name":"ttyd"},{"name":"buildkitd"}]},
        "status":{"phase":"Running","conditions":[
            {"type":"Ready","status":"False","reason":"ContainersNotReady"},
            {"type":"Initialized","status":"True"},
            {"type":"PodReadyToStartContainers","status":"True"}
        ],"containerStatuses":[
            {"name":"workspace","ready":true,"image":"dev","imageID":"dev","restartCount":0},
            {"name":"ttyd","ready":true,"image":"tty","imageID":"tty","restartCount":0},
            {"name":"buildkitd","ready":false,"image":"bk","imageID":"bk","restartCount":0}
        ]}
    }))
    .unwrap();
    assert!(KubernetesCoordinator::owned_workspace_pod_ready(
        &pod,
        &installation,
        id
    ));
    assert!(!KubernetesCoordinator::owned_workspace_pod_ready(
        &pod,
        &installation,
        Uuid::now_v7()
    ));
    pod.status
        .as_mut()
        .unwrap()
        .container_statuses
        .as_mut()
        .unwrap()[1]
        .ready = false;
    assert!(!KubernetesCoordinator::owned_workspace_pod_ready(
        &pod,
        &installation,
        id
    ));
}
