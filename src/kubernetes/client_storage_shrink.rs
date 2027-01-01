use std::collections::BTreeMap;

use k8s_openapi::{
    api::{
        apps::v1::StatefulSet,
        core::v1::{PersistentVolume, PersistentVolumeClaim, Pod, PodStatus},
        networking::v1::NetworkPolicy,
        storage::v1::StorageClass,
    },
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::{
    Api,
    api::{DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::super::{OWNER_INSTALLATION_LABEL, STORAGE_ROLE_LABEL, WORKSPACE_ID_LABEL};
use super::{KubernetesCoordinator, claims::pod_claim_names, home_volume_capacity_bytes};
use crate::{
    storage::{StorageShrinkOperation, StorageShrinkVolume, StorageVolumeIdentity},
    workspaces::{Workspace, WorkspaceHomeVolumeBinding},
};

const OPERATION_LABEL: &str = "workspace.memeloop.dev/storage-shrink";
const COMPONENT_LABEL: &str = "app.kubernetes.io/component";

#[path = "storage_shrink/block_transfer.rs"]
mod block_transfer;
#[path = "storage_shrink/local_project.rs"]
mod local_project;
#[path = "storage_shrink/move_controller.rs"]
mod move_controller;
#[path = "storage_shrink/move_discovery.rs"]
mod move_discovery;
#[path = "storage_shrink/move_recovery.rs"]
mod move_recovery;
#[path = "storage_shrink/project_ids.rs"]
mod project_ids;
pub(super) use move_discovery::topolvm_node;
#[path = "storage_shrink/move_delta.rs"]
mod move_delta;
#[path = "storage_shrink/move_manifests.rs"]
mod move_manifests;
#[path = "storage_shrink/move_seed_claims.rs"]
mod move_seed_claims;
#[path = "storage_shrink/move_tls.rs"]
mod move_tls;
#[path = "storage_shrink/scratch_runtime_upgrade.rs"]
mod scratch_runtime_upgrade;
#[path = "storage_shrink/workload_apply.rs"]
mod workload_apply;

#[derive(Debug)]
pub(crate) enum MoveError {
    Observe(kube::Error),
    Write(kube::Error),
    QuickSeedLost,
    Fail(String),
}

impl MoveError {
    pub(crate) fn retryable_observation(&self) -> bool {
        match self {
            // A GET can be repeated even when the client only reports SendRequest
            // without a lower-level cause. Never extend that fallback to writes.
            Self::Observe(kube::Error::Service(_)) => true,
            Self::Observe(kube::Error::Api(status)) | Self::Write(kube::Error::Api(status)) => {
                matches!(status.code, 408 | 429 | 500 | 502..=504)
            }
            Self::Observe(error @ kube::Error::HyperError(_))
            | Self::Write(error @ (kube::Error::Service(_) | kube::Error::HyperError(_))) => {
                use std::{error::Error, io};

                std::iter::successors(error.source(), |&cause| cause.source()).any(|cause| {
                    cause.downcast_ref::<hyper::Error>().is_some_and(|error| {
                        error.is_closed()
                            || error.is_canceled()
                            || error.is_incomplete_message()
                            || error.is_timeout()
                    }) || cause.downcast_ref::<io::Error>().is_some_and(|error| {
                        matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::BrokenPipe
                        )
                    })
                })
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Observe(kube::Error::Api(status)) => write!(
                f,
                "Kubernetes storage move read failed (HTTP {})",
                status.code
            ),
            Self::Observe(_) => f.write_str("Kubernetes storage move read failed"),
            Self::Write(kube::Error::Api(status)) => write!(
                f,
                "Kubernetes storage move write failed (HTTP {})",
                status.code
            ),
            Self::Write(_) => f.write_str("Kubernetes storage move write failed"),
            Self::QuickSeedLost => f.write_str(
                "mounted move seed is missing or being removed; discarding the delta receipts",
            ),
            Self::Fail(error) => f.write_str(error),
        }
    }
}

impl From<String> for MoveError {
    fn from(error: String) -> Self {
        Self::Fail(error)
    }
}

impl From<&str> for MoveError {
    fn from(error: &str) -> Self {
        Self::Fail(error.to_owned())
    }
}

impl From<MoveError> for String {
    fn from(error: MoveError) -> Self {
        error.to_string()
    }
}

struct ShrinkWorkload {
    set: StatefulSet,
    current: serde_json::Value,
}

#[derive(Clone, Copy)]
pub(crate) enum ShrinkPodStage {
    Preflight,
    Measure,
    Copy,
    Verify,
    PrepareLayout,
    RestoreLayout,
}

impl ShrinkPodStage {
    fn name(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Measure => "measure",
            Self::Copy => "copy",
            Self::Verify => "verify",
            Self::PrepareLayout => "prepare-layout",
            Self::RestoreLayout => "restore-layout",
        }
    }
    fn script(self) -> &'static str {
        // Helpers receive a single bash -c argument, including on older images.
        macro_rules! with_inventory {
            ($stage:literal) => {
                concat!(
                    include_str!("storage_shrink/inventory.sh"),
                    "\n",
                    include_str!($stage)
                )
            };
        }
        match self {
            Self::Preflight => include_str!("storage_shrink/preflight.sh"),
            Self::Measure => with_inventory!("storage_shrink/measure.sh"),
            Self::Copy => with_inventory!("storage_shrink/copy.sh"),
            Self::Verify => with_inventory!("storage_shrink/verify.sh"),
            Self::PrepareLayout | Self::RestoreLayout => {
                include_str!("storage_shrink/scratch_layout.py")
            }
        }
    }

    fn layout_action(self) -> Option<&'static str> {
        match self {
            Self::PrepareLayout => Some("prepare"),
            Self::RestoreLayout => Some("restore"),
            _ => None,
        }
    }

    fn pod_name(self, operation: &StorageShrinkOperation, role: &str) -> String {
        format!("shrink-{}-{role}-{}", operation.id.simple(), self.name())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ShrinkUsage {
    pub used_bytes: u64,
    pub used_inodes: u64,
}

pub(crate) enum ShrinkPodProof {
    Usage(ShrinkUsage),
    Layout,
}

impl KubernetesCoordinator {
    async fn shrink_workload(
        &self,
        workspace: &Workspace,
        name: &str,
    ) -> Result<Option<ShrinkWorkload>, MoveError> {
        let request = axum::http::Request::get(format!(
            "/apis/apps/v1/namespaces/{}/statefulsets/{name}",
            workspace.runtime.namespace()
        ))
        .body(Vec::new())
        .map_err(safe_error)?;
        let current = match self.client.request::<serde_json::Value>(request).await {
            Ok(current) => current,
            Err(kube::Error::Api(error)) if error.code == 404 => return Ok(None),
            Err(error) => return Err(MoveError::Observe(error)),
        };
        let set = serde_json::from_value(current.clone()).map_err(safe_error)?;
        Ok(Some(ShrinkWorkload { set, current }))
    }

    async fn apply_shrink_workload(
        &self,
        workspace: &Workspace,
        apply: &serde_json::Value,
    ) -> Result<(), MoveError> {
        let name = apply["metadata"]["name"]
            .as_str()
            .ok_or("workspace apply name is missing")?;
        Api::<StatefulSet>::namespaced(self.client.clone(), workspace.runtime.namespace())
            .patch(
                name,
                &PatchParams::apply(super::FIELD_MANAGER),
                &Patch::Apply(apply),
            )
            .await
            .map_err(MoveError::Write)?;
        Ok(())
    }

    pub(super) async fn verify_scratch_volume_binding(
        &self,
        workspace: &Workspace,
    ) -> Result<(), super::ReconcileError> {
        if let Some(binding) = workspace.scratch_volume_binding.as_ref() {
            let invalid = || super::ReconcileError::InvalidScratchVolumeBinding {
                claim_name: binding.claim_name.clone(),
            };
            let claim = Api::<PersistentVolumeClaim>::namespaced(
                self.client.clone(),
                workspace.runtime.namespace(),
            )
            .get_opt(&binding.claim_name)
            .await?
            .ok_or_else(invalid)?;
            self.builder
                .verify_delete_ownership(&claim.metadata, workspace.id)?;
            let (requested, applied) =
                super::super::storage_growth::claim_sizes(&claim, &binding.claim_uid)
                    .map_err(|_| invalid())?;
            let shared = workspace.home_volume_binding.as_ref() == Some(binding);
            if !scratch_capacity_matches(binding.capacity_gib, requested, applied, shared) {
                return Err(invalid());
            }
        }
        Ok(())
    }
    pub(crate) async fn shrink_volume_identity(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
    ) -> Result<StorageVolumeIdentity, String> {
        let claim = self.shrink_claim(workspace, binding, true).await?;
        Ok(self.volume_identity_for_claim(binding, &claim).await?)
    }

    async fn volume_identity_for_claim(
        &self,
        binding: &WorkspaceHomeVolumeBinding,
        claim: &PersistentVolumeClaim,
    ) -> Result<StorageVolumeIdentity, MoveError> {
        let volume = self.bound_volume(claim).await?;
        self.csi_identity(binding, claim, &volume).await
    }

    async fn bound_volume(
        &self,
        claim: &PersistentVolumeClaim,
    ) -> Result<PersistentVolume, MoveError> {
        let claim_spec = claim.spec.as_ref().ok_or("claim spec is missing")?;
        let pv_name = claim_spec
            .volume_name
            .as_ref()
            .ok_or("source PV name is missing")?;
        let volumes = Api::<PersistentVolume>::all(self.client.clone());
        volumes.get(pv_name).await.map_err(MoveError::Observe)
    }

    async fn csi_identity(
        &self,
        binding: &WorkspaceHomeVolumeBinding,
        claim: &PersistentVolumeClaim,
        volume: &PersistentVolume,
    ) -> Result<StorageVolumeIdentity, MoveError> {
        let claim_spec = claim.spec.as_ref().ok_or("claim spec is missing")?;
        let spec = volume.spec.as_ref().ok_or("PV spec is missing")?;
        let csi = spec
            .csi
            .as_ref()
            .ok_or("safe shrink/reclaim requires a CSI volume")?;
        let class_name = claim_spec
            .storage_class_name
            .as_ref()
            .ok_or("CSI storage class is missing")?;
        let classes = Api::<StorageClass>::all(self.client.clone());
        let class = classes.get(class_name).await.map_err(MoveError::Observe)?;
        if class.provisioner != csi.driver || spec.storage_class_name.as_ref() != Some(class_name) {
            return Err("CSI driver does not match the source storage class".into());
        }
        let mut identity = StorageVolumeIdentity {
            pv_name: claim_spec
                .volume_name
                .clone()
                .ok_or("source PV name is missing")?,
            pv_uid: volume.metadata.uid.clone().ok_or("PV UID is missing")?,
            csi_driver: csi.driver.clone(),
            csi_volume_handle: csi.volume_handle.clone(),
            storage_class_name: class_name.clone(),
            longhorn_namespace: None,
            longhorn_volume_uid: None,
        };
        validate_pv_identity(volume, binding, &identity)?;
        if csi.driver == "driver.longhorn.io" {
            let namespace = std::env::var("MWC_LONGHORN_NAMESPACE")
                .unwrap_or_else(|_| "longhorn-system".to_owned());
            let resource = longhorn_resource();
            let backend =
                Api::<DynamicObject>::namespaced_with(self.client.clone(), &namespace, &resource);
            let longhorn = backend
                .get(&csi.volume_handle)
                .await
                .map_err(MoveError::Observe)?;
            identity.longhorn_volume_uid = Some(
                longhorn
                    .metadata
                    .uid
                    .ok_or("Longhorn Volume UID is missing")?,
            );
            identity.longhorn_namespace = Some(namespace);
        }
        Ok(identity)
    }

    async fn delete_shrink_claim(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        identity: &StorageVolumeIdentity,
    ) -> Result<bool, String> {
        if binding.namespace != workspace.runtime.namespace() || !binding.is_valid() {
            return Err("invalid reclaim namespace or binding".to_owned());
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let volumes = Api::<PersistentVolume>::all(self.client.clone());
        let claim = claims
            .get_opt(&binding.claim_name)
            .await
            .map_err(safe_error)?;
        let volume = volumes
            .get_opt(&identity.pv_name)
            .await
            .map_err(safe_error)?;
        if let Some(volume) = volume.as_ref() {
            validate_pv_identity(volume, binding, identity)?;
        }
        if let Some(waiting) = self
            .check_longhorn_backend(identity, &claim, &volume)
            .await?
        {
            return Ok(waiting);
        }
        let Some(claim) = claim else {
            if let Some(volume) = volume.as_ref() {
                self.delete_released_volume(&volumes, volume, identity)
                    .await?;
                return Ok(false);
            }
            return Ok(true);
        };
        if claim.metadata.uid.as_deref() != Some(binding.claim_uid.as_str()) {
            return Err("source claim UID changed; refusing reclamation".to_owned());
        }
        if claim.metadata.deletion_timestamp.is_some() {
            return Ok(false);
        }
        self.shrink_owned(&claim.metadata, workspace)?;
        self.ensure_claim_unmounted(workspace, binding).await?;
        let volume = volume
            .as_ref()
            .ok_or("source claim's verified PV disappeared before reclamation")?;
        if volume
            .spec
            .as_ref()
            .and_then(|spec| spec.persistent_volume_reclaim_policy.as_deref())
            != Some("Delete")
        {
            volumes.patch(&identity.pv_name, &PatchParams::default(), &Patch::Merge(&json!({"metadata":{"uid":identity.pv_uid,"resourceVersion":volume.metadata.resource_version},"spec":{"persistentVolumeReclaimPolicy":"Delete"}}))).await.map_err(safe_error)?;
            return Ok(false);
        }
        claims
            .delete(
                &binding.claim_name,
                &DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: Some(binding.claim_uid.clone()),
                        resource_version: claim.metadata.resource_version,
                    }),
                    ..DeleteParams::default()
                },
            )
            .await
            .map_err(safe_error)?;
        Ok(false)
    }

    async fn check_longhorn_backend(
        &self,
        identity: &StorageVolumeIdentity,
        claim: &Option<PersistentVolumeClaim>,
        volume: &Option<PersistentVolume>,
    ) -> Result<Option<bool>, String> {
        if let (Some(namespace), Some(expected_uid)) =
            (&identity.longhorn_namespace, &identity.longhorn_volume_uid)
        {
            let backend = Api::<DynamicObject>::namespaced_with(
                self.client.clone(),
                namespace,
                &longhorn_resource(),
            );
            if let Some(longhorn) = backend
                .get_opt(&identity.csi_volume_handle)
                .await
                .map_err(safe_error)?
            {
                if longhorn.metadata.uid.as_ref() != Some(expected_uid) {
                    return Err("Longhorn Volume UID changed; refusing reclamation".to_owned());
                }
                if claim.is_none() && volume.is_none() {
                    return Ok(Some(false));
                }
            }
        } else if identity.csi_driver == "driver.longhorn.io" {
            return Err(
                "Longhorn backend identity was not recorded; refusing reclamation".to_owned(),
            );
        }
        Ok(None)
    }

    async fn delete_released_volume(
        &self,
        volumes: &Api<PersistentVolume>,
        volume: &PersistentVolume,
        identity: &StorageVolumeIdentity,
    ) -> Result<(), String> {
        if volume
            .spec
            .as_ref()
            .and_then(|spec| spec.persistent_volume_reclaim_policy.as_deref())
            != Some("Delete")
        {
            volumes.patch(&identity.pv_name, &PatchParams::default(), &Patch::Merge(&json!({"metadata":{"uid":identity.pv_uid,"resourceVersion":volume.metadata.resource_version},"spec":{"persistentVolumeReclaimPolicy":"Delete"}}))).await.map_err(safe_error)?;
        } else if volume
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            .is_some_and(|phase| matches!(phase, "Released" | "Failed"))
            && volume.metadata.deletion_timestamp.is_none()
        {
            volumes
                .delete(
                    &identity.pv_name,
                    &DeleteParams {
                        preconditions: Some(Preconditions {
                            uid: Some(identity.pv_uid.clone()),
                            resource_version: volume.metadata.resource_version.clone(),
                        }),
                        ..DeleteParams::default()
                    },
                )
                .await
                .map_err(safe_error)?;
        }
        Ok(())
    }

    async fn ensure_claim_unmounted(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
    ) -> Result<(), String> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        for pod in pods
            .list(&ListParams::default())
            .await
            .map_err(safe_error)?
            .items
        {
            if pod_claim_names(&pod).any(|name| name == binding.claim_name) {
                return Err("retained claim is still mounted; refusing reclamation".to_owned());
            }
        }
        Ok(())
    }

    async fn check_reclaim_destination(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        selected: &StorageShrinkVolume,
        current: &WorkspaceHomeVolumeBinding,
    ) -> Result<(), String> {
        if !current.is_valid() || current.namespace != workspace.runtime.namespace() {
            return Err("invalid destination claim namespace or binding".into());
        }
        let claim =
            Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), &current.namespace)
                .get(&current.claim_name)
                .await
                .map_err(safe_error)?;
        self.shrink_owned(&claim.metadata, workspace)?;
        let (requested, applied) =
            super::super::storage_growth::claim_sizes(&claim, &current.claim_uid)
                .map_err(safe_error)?;
        if requested != current.capacity_gib * (1 << 30) || applied < requested {
            return Err("destination claim capacity does not match the current binding".into());
        }

        // The PV and claim pin the backend even if the StorageClass is gone.
        let spec = claim
            .spec
            .as_ref()
            .ok_or("destination claim spec is missing")?;
        let pv_name = spec
            .volume_name
            .as_deref()
            .ok_or("destination PV name is missing")?;
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(pv_name)
            .await
            .map_err(safe_error)?;
        if let Some(target) = operation.request.local_project() {
            return local_project::validate_local_pair(
                &claim,
                &pv,
                target,
                &current.namespace,
                applied,
                move_discovery::move_target_node(operation)?,
            );
        }
        let identity = selected
            .destination_volume
            .as_ref()
            .ok_or("destination PV/CSI identity was not recorded")?;
        if spec.storage_class_name.as_ref() != Some(&identity.storage_class_name) {
            return Err("destination claim storage class changed; refusing reclamation".into());
        }
        validate_pv_identity(&pv, current, identity)
    }

    pub(crate) async fn reclaim_shrink_sources(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        let project = operation.request.local_project().is_some();
        if project {
            operation.validate_project_bindings().map_err(safe_error)?;
            if workspace.home_volume_binding != workspace.scratch_volume_binding {
                return Err("workspace no longer references the shared project volume".into());
            }
        }
        let mut sources = Vec::new();
        for (selected, current, temporary) in [
            (
                &operation.home,
                workspace.home_volume_binding.as_ref(),
                false,
            ),
            (
                &operation.temporary,
                workspace.scratch_volume_binding.as_ref(),
                true,
            ),
        ] {
            if selected.target_gib.is_none() {
                continue;
            }
            let discard = temporary && operation.request.discard_temporary();
            if !selected.verified && !discard {
                return Err(
                    "reclamation requires checksum-verified destination bindings".to_owned(),
                );
            }
            let destination = selected
                .destination
                .as_ref()
                .ok_or("destination is missing")?;
            // Growth changes capacity, not the verified claim's identity. Check
            // the live PVC against the current size, never the pre-growth size.
            let current = current
                .filter(|binding| {
                    binding.namespace == destination.namespace
                        && binding.claim_name == destination.claim_name
                        && binding.claim_uid == destination.claim_uid
                        && binding.capacity_gib >= destination.capacity_gib
                })
                .ok_or(
                    "workspace no longer references the verified destination; refusing reclamation",
                )?;
            // A local project's Home and temporary bindings share the same PV.
            if !project || !temporary {
                self.check_reclaim_destination(workspace, operation, selected, current)
                    .await?;
            }
            // Both target bindings are required even when only Home ever existed.
            if temporary && operation.request.missing_temporary_source() {
                continue;
            }
            let source = selected.source.as_ref().ok_or("source is missing")?;
            if source.claim_uid == destination.claim_uid {
                return Err("source and destination UID must differ".to_owned());
            }
            let identity = selected
                .source_volume
                .as_ref()
                .ok_or("source PV/CSI identity was not recorded")?;
            if !(discard && operation.request.shared_source()) {
                sources.push((source, identity));
            }
        }
        // Validate both destination bindings before initiating either deletion.
        let mut complete = true;
        for (source, identity) in sources {
            complete &= self
                .delete_shrink_claim(workspace, source, identity)
                .await?;
        }
        Ok(complete)
    }

    pub(crate) async fn capture_shrink_cleanup_identities(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), String> {
        self.capture_cleanup_identities(workspace, operation, true)
            .await
    }

    pub(crate) async fn capture_move_cleanup_identities(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), String> {
        self.capture_cleanup_identities(workspace, operation, false)
            .await
    }

    async fn find_cleanup_destination(
        &self,
        workspace: &Workspace,
        claims: &Api<PersistentVolumeClaim>,
        operation_id: uuid::Uuid,
        role: &str,
        target_gib: u64,
    ) -> Result<Option<WorkspaceHomeVolumeBinding>, String> {
        let name = format!("shrink-{}-{role}", operation_id.simple());
        let Some(claim) = claims.get_opt(&name).await.map_err(safe_error)? else {
            return Ok(None);
        };
        self.shrink_owned(&claim.metadata, workspace)?;
        let labels = claim
            .metadata
            .labels
            .as_ref()
            .ok_or("destination labels missing")?;
        if labels.get(OPERATION_LABEL) != Some(&operation_id.to_string())
            || labels.get(STORAGE_ROLE_LABEL).map(String::as_str) != Some(role)
            || claim
                .metadata
                .owner_references
                .as_ref()
                .is_some_and(|owners| !owners.is_empty())
        {
            return Err("unrecorded destination has invalid ownership".to_owned());
        }
        let binding = WorkspaceHomeVolumeBinding {
            namespace: workspace.runtime.namespace().to_owned(),
            claim_name: name,
            claim_uid: claim.metadata.uid.ok_or("destination UID is missing")?,
            capacity_gib: target_gib,
        };
        self.shrink_claim(workspace, &binding, false).await?;
        Ok(Some(binding))
    }

    async fn capture_cleanup_identities(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        include_sources: bool,
    ) -> Result<(), String> {
        // Both ends are administrator-managed retained projects.
        if operation.local_source.is_some() {
            return Ok(());
        }
        let project = operation.request.local_project().is_some();
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        for (role, selected) in [
            ("home", &mut operation.home),
            ("temporary", &mut operation.temporary),
        ] {
            if !project
                && let Some(target_gib) = selected.target_gib
                && selected.destination.is_none()
            {
                selected.destination = self
                    .find_cleanup_destination(workspace, &claims, operation.id, role, target_gib)
                    .await?;
            }
            for (binding, identity, destination) in [
                (selected.source.as_ref(), &mut selected.source_volume, false),
                (
                    selected.destination.as_ref(),
                    &mut selected.destination_volume,
                    true,
                ),
            ] {
                if destination && project || !destination && !include_sources {
                    continue;
                }
                let (Some(binding), None) = (binding, identity.as_ref()) else {
                    continue;
                };
                let Some(claim) = claims
                    .get_opt(&binding.claim_name)
                    .await
                    .map_err(safe_error)?
                else {
                    continue;
                };
                if !include_sources && claim.metadata.deletion_timestamp.is_some() {
                    // An unbound, UID-safely deleted replacement may still be terminating.
                    continue;
                }
                self.shrink_owned(&claim.metadata, workspace)?;
                if claim.metadata.uid.as_ref() != Some(&binding.claim_uid)
                    || destination
                        && claim
                            .metadata
                            .labels
                            .as_ref()
                            .and_then(|labels| labels.get(OPERATION_LABEL))
                            != Some(&operation.id.to_string())
                {
                    return Err("storage cleanup claim identity changed".to_owned());
                }
                if claim
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.volume_name.as_ref())
                    .is_some()
                    && (include_sources
                        || claim
                            .status
                            .as_ref()
                            .and_then(|status| status.phase.as_deref())
                            == Some("Bound"))
                {
                    // A failed discovery may not have journaled the local source yet.
                    let claim = self.observe_shrink_claim(workspace, binding, true).await?;
                    let volume = self.bound_volume(&claim).await?;
                    if !destination
                        && project
                        && volume.spec.as_ref().is_some_and(|s| s.local.is_some())
                    {
                        continue;
                    }
                    *identity = Some(self.csi_identity(binding, &claim, &volume).await?);
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn delete_workspace_shrink_storage(
        &self,
        workspace: &Workspace,
        operations: &[StorageShrinkOperation],
    ) -> Result<bool, String> {
        let mut complete = true;
        let mut seen = std::collections::BTreeSet::new();
        for operation in operations {
            // Failed external writers are outside Kubernetes Pod lifetime.
            // Their targets require explicit release by the node administrator.
            let keep_targets = operation.request.local_project().is_some()
                || operation.block_transfer.is_some() && !operation.switched;
            for volume in [&operation.home, &operation.temporary] {
                for (binding, identity) in [
                    (volume.source.as_ref(), volume.source_volume.as_ref()),
                    (
                        volume.destination.as_ref().filter(|_| !keep_targets),
                        volume.destination_volume.as_ref(),
                    ),
                ] {
                    if let (Some(binding), Some(identity)) = (binding, identity)
                        && seen.insert(binding.claim_uid.clone())
                    {
                        complete &= self
                            .delete_shrink_claim(workspace, binding, identity)
                            .await?;
                    }
                }
            }
            if keep_targets {
                continue;
            }
            for selected in [&operation.home, &operation.temporary] {
                if selected.destination_volume.is_some() {
                    continue;
                }
                let Some(binding) = selected.destination.as_ref() else {
                    continue;
                };
                let claims = Api::<PersistentVolumeClaim>::namespaced(
                    self.client.clone(),
                    workspace.runtime.namespace(),
                );
                let Some(claim) = claims
                    .get_opt(&binding.claim_name)
                    .await
                    .map_err(safe_error)?
                else {
                    continue;
                };
                if claim.metadata.deletion_timestamp.is_some() {
                    complete = false;
                    continue;
                }
                self.shrink_owned(&claim.metadata, workspace)?;
                if claim.metadata.uid.as_ref() != Some(&binding.claim_uid)
                    || claim
                        .metadata
                        .labels
                        .as_ref()
                        .and_then(|labels| labels.get(OPERATION_LABEL))
                        != Some(&operation.id.to_string())
                {
                    return Err(
                        "unverified destination ownership changed before cleanup".to_owned()
                    );
                }
                if claim
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.volume_name.as_ref())
                    .is_none()
                {
                    claims
                        .delete(
                            &binding.claim_name,
                            &DeleteParams {
                                preconditions: Some(Preconditions {
                                    uid: Some(binding.claim_uid.clone()),
                                    resource_version: claim.metadata.resource_version,
                                }),
                                ..DeleteParams::default()
                            },
                        )
                        .await
                        .map_err(safe_error)?;
                    complete = false;
                } else {
                    return Err(
                        "bound destination cleanup requires a durable PV identity before deletion"
                            .to_owned(),
                    );
                }
            }
        }
        Ok(complete)
    }
    fn shrink_owned(&self, metadata: &ObjectMeta, workspace: &Workspace) -> Result<(), String> {
        let labels = metadata
            .labels
            .as_ref()
            .ok_or("storage migration requires ownership labels")?;
        if metadata.namespace.as_deref() != Some(workspace.runtime.namespace())
            || labels.get(WORKSPACE_ID_LABEL) != Some(&workspace.id.to_string())
            || labels.get(OWNER_INSTALLATION_LABEL)
                != Some(&self.builder.installation_id.to_string())
            || metadata.uid.is_none()
            || metadata.deletion_timestamp.is_some()
        {
            return Err("storage migration resource ownership/UID validation failed".to_owned());
        }
        Ok(())
    }

    async fn shrink_claim(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        bound: bool,
    ) -> Result<PersistentVolumeClaim, String> {
        Ok(self.observe_shrink_claim(workspace, binding, bound).await?)
    }

    async fn observe_shrink_claim(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        bound: bool,
    ) -> Result<PersistentVolumeClaim, MoveError> {
        let claim = self.read_shrink_binding(workspace, binding, bound).await?;
        self.shrink_owned(&claim.metadata, workspace)?;
        Ok(claim)
    }

    // Callers must additionally validate ownership and deletion state. A
    // mounted QUICK clone can be Terminating until its exporter is removed.
    async fn read_shrink_binding(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        bound: bool,
    ) -> Result<PersistentVolumeClaim, MoveError> {
        if !binding.is_valid() || binding.namespace != workspace.runtime.namespace() {
            return Err("invalid storage migration claim namespace or binding".into());
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let claim = claims
            .get(&binding.claim_name)
            .await
            .map_err(MoveError::Observe)?;
        let spec = claim.spec.as_ref().ok_or("claim spec is missing")?;
        let bytes = binding
            .capacity_gib
            .checked_mul(1 << 30)
            .ok_or("claim capacity overflow")?;
        let requested = spec
            .resources
            .as_ref()
            .and_then(|resources| resources.requests.as_ref())
            .and_then(|resources| resources.get("storage"))
            .and_then(|quantity| home_volume_capacity_bytes(&quantity.0));
        let capacity = claim
            .status
            .as_ref()
            .and_then(|status| status.capacity.as_ref())
            .and_then(|capacity| capacity.get("storage"))
            .and_then(|quantity| home_volume_capacity_bytes(&quantity.0));
        if claim.metadata.uid.as_deref() != Some(binding.claim_uid.as_str())
            || spec
                .volume_mode
                .as_deref()
                .is_some_and(|mode| mode != "Filesystem")
            || requested != Some(bytes)
            || bound
                && (claim
                    .status
                    .as_ref()
                    .and_then(|status| status.phase.as_deref())
                    != Some("Bound")
                    || capacity != Some(bytes))
        {
            return Err("claim UID, filesystem mode or capacity changed during migration".into());
        }
        Ok(claim)
    }

    pub(crate) async fn discover_shrink_sources(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<Option<String>, String> {
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(safe_error)?
            .resources;
        let moving = operation.request.move_to.is_some();
        // Fail before provisioning and seeding. Retention and stop still check
        // fresh managed fields because ownership can change during the seed.
        if moving
            && operation.resume
            && operation.home.destination.is_none()
            && let Some(workload) = self.shrink_workload(workspace, &names.stateful_set).await?
            && let Some(managers) = workload.current["metadata"]["managedFields"].as_array()
        {
            workload_apply::validate_replica_ownership(managers)?;
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        if operation.home.source.is_none() {
            let claim = claims
                .get(&names.data_pvc_ordinal_zero())
                .await
                .map_err(safe_error)?;
            self.shrink_owned(&claim.metadata, workspace)?;
            operation.home.source = Some(binding_from_claim(&claim, workspace)?);
        }
        let home = operation
            .home
            .source
            .as_ref()
            .ok_or("Home source claim was not found")?;
        let claim = self.shrink_claim(workspace, home, true).await?;
        let mut transfer = None;
        if operation.home.source_volume.is_none() && operation.local_source.is_none() {
            if moving && operation.resume && operation.home.destination.is_none() {
                transfer = claim
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("workspace.memeloop.dev/block-transfer"))
                    .cloned();
            }
            let pv = self.bound_volume(&claim).await?;
            if operation.request.shared_source()
                && pv.spec.as_ref().is_some_and(|s| s.local.is_some())
            {
                if operation.resume {
                    return Err("stop the workspace before migrating a local project source".into());
                }
                operation.local_source = Some(local_project::source_identity(home, &claim, &pv)?);
            } else {
                operation.home.source_volume = Some(self.csi_identity(home, &claim, &pv).await?);
            }
        }
        operation.original_home_gib = home.capacity_gib;
        if moving {
            operation.home.target_gib =
                Some(operation.request.home_gib.unwrap_or(home.capacity_gib));
        } else if operation
            .home
            .target_gib
            .is_some_and(|target| target >= home.capacity_gib)
        {
            return Err("Home target is not smaller than actual source capacity".to_owned());
        }
        if operation.request.shared_source()
            && (workspace.template.storage_policy.temporary_storage_gib == 0
                || operation.local_source.is_some())
        {
            // An explicit local pair already has both PVC bindings and no CSI identity.
            if operation.temporary.source.is_none() {
                operation.temporary.source = Some(home.clone());
                operation.temporary.source_volume = operation.home.source_volume.clone();
            }
            return Ok(transfer);
        }
        self.prepare_shrink_scratch(workspace, operation).await?;
        Ok(transfer)
    }

    async fn prepare_shrink_scratch(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), String> {
        if operation.temporary.source.is_none() {
            self.discover_scratch_source(workspace, operation).await?;
        }
        if let Some(scratch) = operation.temporary.source.as_ref() {
            if operation.temporary.source_volume.is_none() {
                operation.temporary.source_volume =
                    Some(self.shrink_volume_identity(workspace, scratch).await?);
            } else {
                self.shrink_claim(workspace, scratch, true).await?;
            }
            operation.original_temporary_storage_gib = scratch.capacity_gib;
            if operation.request.move_to.is_some() {
                operation.temporary.target_gib = Some(
                    operation
                        .request
                        .temporary_storage_gib
                        .unwrap_or(scratch.capacity_gib),
                );
            } else if operation
                .temporary
                .target_gib
                .is_some_and(|target| target >= scratch.capacity_gib)
            {
                return Err(
                    "temporary target is not smaller than actual source capacity".to_owned(),
                );
            }
        }
        Ok(())
    }

    async fn discover_scratch_source(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), String> {
        if operation.request.missing_temporary_source() {
            return Ok(self.require_absent_scratch(workspace).await?);
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(safe_error)?
            .resources;
        let claim_name = workspace
            .scratch_volume_binding
            .as_ref()
            .map_or_else(|| names.scratch_pvc(), |binding| binding.claim_name.clone());
        let Some(claim) = claims.get_opt(&claim_name).await.map_err(safe_error)? else {
            if operation.request.upgrade_scratch_runtime
                && workspace.scratch_volume_binding.is_some()
            {
                return Err("the recorded temporary volume is missing".to_owned());
            }
            if operation.request.move_to.is_some()
                && workspace.state != crate::workspaces::WorkspaceState::Stopped
            {
                return Err("running workspace has no bound temporary volume to move".to_owned());
            }
            if operation.temporary.target_gib.is_some() {
                return Err(
                    "workspace has no scratch claim; start it before requesting a temporary storage resize"
                        .to_owned(),
                );
            }
            return Ok(());
        };
        self.shrink_owned(&claim.metadata, workspace)?;
        operation.temporary.source = Some(binding_from_claim(&claim, workspace)?);
        Ok(())
    }

    async fn require_absent_scratch(&self, workspace: &Workspace) -> Result<(), MoveError> {
        let names = self.builder.runtime_names(workspace).map_err(safe_error)?;
        let claims =
            Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), &names.namespace);
        let name = names.resources.scratch_pvc();
        if claims
            .get_opt(&name)
            .await
            .map_err(MoveError::Observe)?
            .is_some()
        {
            return Err(
                format!("temporary PVC {name} exists; specify source_temporary_uid").into(),
            );
        }
        Ok(())
    }

    pub(crate) async fn retain_shrink_sources(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(safe_error)?
            .resources;
        let workload = self.shrink_workload(workspace, &names.stateful_set).await?;
        let set = workload.as_ref().map(|workload| &workload.set);
        if let Some(set) = &set {
            self.shrink_owned(&set.metadata, workspace)?;
            let retained = set
                .spec
                .as_ref()
                .and_then(|spec| spec.persistent_volume_claim_retention_policy.as_ref())
                .is_some_and(|policy| {
                    policy.when_scaled.as_deref() == Some("Retain")
                        && policy.when_deleted.as_deref() == Some("Retain")
                });
            let apply = workload_apply::retained_workload_apply(
                &workload
                    .as_ref()
                    .ok_or("workspace workload disappeared")?
                    .current,
                false,
            )?;
            if !retained {
                self.apply_shrink_workload(workspace, &apply).await?;
                return Ok(false);
            }
            if set
                .status
                .as_ref()
                .and_then(|status| status.observed_generation)
                .unwrap_or(0)
                < set.metadata.generation.unwrap_or(0)
            {
                return Ok(false);
            }
        }
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let pod = pods
            .get_opt(&names.pod_ordinal_zero())
            .await
            .map_err(MoveError::Observe)?;
        if let Some(pod) = &pod {
            self.shrink_owned(&pod.metadata, workspace)?;
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        for binding in operation.source_bindings() {
            let claim = self.observe_shrink_claim(workspace, binding, true).await?;
            for owner in claim.metadata.owner_references.iter().flatten() {
                let valid_pod = owner.kind == "Pod"
                    && pod.as_ref().is_some_and(|pod| {
                        pod.metadata.uid.as_deref() == Some(owner.uid.as_str())
                            && pod.metadata.name.as_deref() == Some(owner.name.as_str())
                    });
                let valid_set = owner.kind == "StatefulSet"
                    && set.as_ref().is_some_and(|set| {
                        set.metadata.uid.as_deref() == Some(owner.uid.as_str())
                            && set.metadata.name.as_deref() == Some(owner.name.as_str())
                    });
                if !valid_pod && !valid_set {
                    return Err(
                        "source claim has an unrelated owner; refusing to change GC ownership"
                            .into(),
                    );
                }
            }
            claims.patch(&binding.claim_name, &PatchParams::default(), &Patch::Merge(&json!({"metadata": {"uid": binding.claim_uid, "resourceVersion": claim.metadata.resource_version, "ownerReferences": [], "annotations": {"workspace.memeloop.dev/retained-storage-shrink": operation.id.to_string()}}}))).await.map_err(MoveError::Write)?;
        }
        Ok(true)
    }

    pub(crate) async fn stop_for_storage_shrink(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(safe_error)?
            .resources;
        if let Some(workload) = self.shrink_workload(workspace, &names.stateful_set).await? {
            let set = &workload.set;
            self.shrink_owned(&set.metadata, workspace)?;
            if !set
                .spec
                .as_ref()
                .and_then(|spec| spec.persistent_volume_claim_retention_policy.as_ref())
                .is_some_and(|policy| {
                    policy.when_scaled.as_deref() == Some("Retain")
                        && policy.when_deleted.as_deref() == Some("Retain")
                })
            {
                let apply = workload_apply::retained_workload_apply(&workload.current, false)?;
                self.apply_shrink_workload(workspace, &apply).await?;
                return Ok(false);
            }
            if set
                .status
                .as_ref()
                .and_then(|status| status.observed_generation)
                .unwrap_or(0)
                < set.metadata.generation.unwrap_or(0)
            {
                return Ok(false);
            }
            for binding in operation.source_bindings() {
                let claim = self.observe_shrink_claim(workspace, binding, true).await?;
                if claim
                    .metadata
                    .owner_references
                    .as_ref()
                    .is_some_and(|owners| !owners.is_empty())
                {
                    return Err("source claim regained a GC owner; refusing to stop".into());
                }
            }
            if set.spec.as_ref().and_then(|spec| spec.replicas) != Some(0) {
                let apply = workload_apply::retained_workload_apply(&workload.current, true)?;
                self.apply_shrink_workload(workspace, &apply).await?;
                return Ok(false);
            }
        }
        self.observe_migration_claims_detached(workspace, operation)
            .await
    }

    async fn migration_claims_detached(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        Ok(self
            .observe_migration_claims_detached(workspace, operation)
            .await?)
    }

    async fn observe_migration_claims_detached(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let list = pods
            .list(&ListParams::default())
            .await
            .map_err(MoveError::Observe)?;
        for pod in list.items {
            let is_helper = pod
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                == Some(&operation.id.to_string());
            if is_helper && operation.block_transfer.is_none() {
                continue;
            }
            let owns_workspace = pod
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(WORKSPACE_ID_LABEL))
                == Some(&workspace.id.to_string());
            let references_migration_claim = pod_claim_names(&pod).any(|name| {
                [
                    operation.home.source.as_ref(),
                    operation.temporary.source.as_ref(),
                    operation.home.destination.as_ref(),
                    operation.temporary.destination.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|binding| binding.claim_name == name)
            });
            if references_migration_claim && !owns_workspace {
                return Err("another Pod mounts a migration claim; refusing offline copy".into());
            }
            if owns_workspace || references_migration_claim {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) async fn create_shrink_destination(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        role: &str,
        source: &WorkspaceHomeVolumeBinding,
        target_gib: u64,
    ) -> Result<WorkspaceHomeVolumeBinding, String> {
        let source_claim = self.shrink_claim(workspace, source, true).await?;
        let spec = source_claim
            .spec
            .as_ref()
            .ok_or("source claim spec is missing")?;
        let name = format!("shrink-{}-{role}", operation.id.simple());
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let mut labels = self.builder.labels(workspace.id);
        labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
        labels.insert(STORAGE_ROLE_LABEL.to_owned(), role.to_owned());
        let storage_class = if operation.request.upgrade_scratch_runtime {
            Some(self.builder.scratch_storage_class_name.as_str())
        } else {
            spec.storage_class_name.as_deref()
        };
        let existing = match claims.get_opt(&name).await.map_err(safe_error)? {
            Some(existing) => existing,
            None => {
                let desired: PersistentVolumeClaim = serde_json::from_value(json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":name,"namespace":workspace.runtime.namespace(),"labels":labels},"spec":{"accessModes":spec.access_modes,"storageClassName":storage_class,"volumeMode":"Filesystem","resources":{"requests":{"storage":format!("{target_gib}Gi")}}}})).map_err(safe_error)?;
                claims
                    .create(&PostParams::default(), &desired)
                    .await
                    .map_err(safe_error)?
            }
        };
        self.shrink_owned(&existing.metadata, workspace)?;
        if existing
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(OPERATION_LABEL))
            != Some(&operation.id.to_string())
            || existing
                .metadata
                .owner_references
                .as_ref()
                .is_some_and(|owners| !owners.is_empty())
        {
            return Err("destination claim is not exclusive to this migration".to_owned());
        }
        let binding = WorkspaceHomeVolumeBinding {
            namespace: workspace.runtime.namespace().to_owned(),
            claim_name: name,
            claim_uid: existing
                .metadata
                .uid
                .clone()
                .ok_or("destination claim has no UID")?,
            capacity_gib: target_gib,
        };
        self.shrink_claim(workspace, &binding, false).await?;
        Ok(binding)
    }

    pub(crate) async fn shrink_pod(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        role: &str,
        stage: ShrinkPodStage,
    ) -> Result<Option<ShrinkPodProof>, String> {
        let volume = if role == "home" {
            operation.home.clone()
        } else {
            operation.temporary.clone()
        };
        let source = volume
            .source
            .as_ref()
            .ok_or("migration source is missing")?;
        let image = storage_shrink_image().map_err(safe_error)?;
        if stage.layout_action().is_some() {
            if role != "temporary"
                || volume.source_volume.as_ref()
                    != Some(&self.shrink_volume_identity(workspace, source).await?)
            {
                return Err(
                    "original temporary volume identity changed before layout conversion"
                        .to_owned(),
                );
            }
        } else {
            self.shrink_claim(workspace, source, true).await?;
            if !matches!(stage, ShrinkPodStage::Preflight)
                && let Some(destination) = volume.destination.as_ref()
            {
                self.shrink_claim(workspace, destination, false).await?;
            }
        }
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let name = stage.pod_name(operation, role);
        let mut labels = self.builder.labels(workspace.id);
        labels.insert(COMPONENT_LABEL.to_owned(), "storage-shrink".to_owned());
        labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
        let desired = migration_pod(
            operation,
            ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(workspace.runtime.namespace().to_owned()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            stage,
            source,
            volume.destination.as_ref(),
            &image,
        )?;
        let restoring = matches!(stage, ShrinkPodStage::RestoreLayout);
        let pod =
            match pods.get_opt(&name).await.map_err(safe_error)? {
                Some(pod)
                    if restoring
                        && pod.metadata.deletion_timestamp.is_some()
                        && pod.metadata.uid.as_ref().is_some_and(|uid| {
                            operation.helper_pod_uids.get(&name) == Some(uid)
                        }) =>
                {
                    return Ok(None);
                }
                Some(pod) => pod,
                None if restoring && operation.helper_pod_uids.remove(&name).is_some() => {
                    // Persist retirement of the last UID before creating its replacement.
                    return Ok(None);
                }
                None => {
                    self.ensure_helper_policy(workspace, operation, &labels)
                        .await?;
                    pods.create(&PostParams::default(), &desired)
                        .await
                        .map_err(safe_error)?
                }
            };
        self.validate_shrink_helper_pod(workspace, operation, &pod, &desired)
            .await?;
        let result = self
            .helper_pod_result(workspace, operation, role, stage, &pod, &volume)
            .await;
        if restoring {
            retire_failed_restore_pod(&pods, operation, &name, &pod).await?;
        }
        result
    }

    async fn validate_shrink_helper_pod(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        pod: &Pod,
        desired: &Pod,
    ) -> Result<(), String> {
        self.shrink_owned(&pod.metadata, workspace)?;
        if pod
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(OPERATION_LABEL))
            != Some(&operation.id.to_string())
        {
            return Err("copy Pod belongs to another operation".to_owned());
        }
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let policy = policies
            .get(&format!("shrink-{}", operation.id.simple()))
            .await
            .map_err(safe_error)?;
        self.shrink_owned(&policy.metadata, workspace)?;
        validate_helper_policy(&policy, operation)?;
        validate_helper_spec(pod, desired)
    }

    async fn helper_pod_result(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        role: &str,
        stage: ShrinkPodStage,
        pod: &Pod,
        volume: &StorageShrinkVolume,
    ) -> Result<Option<ShrinkPodProof>, String> {
        let name = pod
            .metadata
            .name
            .as_deref()
            .ok_or("helper Pod name is missing")?;
        let uid = pod
            .metadata
            .uid
            .clone()
            .ok_or("helper Pod UID is missing")?;
        let expected_uid = operation
            .helper_pod_uids
            .entry(name.to_owned())
            .or_insert_with(|| uid.clone());
        if *expected_uid != uid {
            return Err("helper Pod UID changed; refusing its verification evidence".to_owned());
        }
        match pod
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
        {
            Some("Succeeded") if stage.layout_action().is_some() => {
                Ok(Some(ShrinkPodProof::Layout))
            }
            Some("Succeeded") => {
                let usage = parse_usage_evidence(pod.status.as_ref())?;
                if !matches!(stage, ShrinkPodStage::Preflight)
                    && let Some(destination) = volume.destination.as_ref()
                {
                    self.shrink_claim(workspace, destination, true).await?;
                }
                Ok(Some(ShrinkPodProof::Usage(usage)))
            }
            Some("Failed") if stage.layout_action().is_some() => {
                Err(format!("temporary volume {} helper failed", stage.name()))
            }
            Some("Failed") => Err(format!(
                "{role} {} helper failed; check approved image tools, source readability and destination capacity",
                stage.name()
            )),
            _ => Ok(None),
        }
    }

    async fn ensure_helper_policy(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let policy_name = format!("shrink-{}", operation.id.simple());
        if let Some(policy) = policies.get_opt(&policy_name).await.map_err(safe_error)? {
            self.shrink_owned(&policy.metadata, workspace)?;
            if policy
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                != Some(&operation.id.to_string())
            {
                return Err("migration network policy ownership changed".to_owned());
            }
            validate_helper_policy(&policy, operation)?;
        } else {
            let policy: NetworkPolicy = serde_json::from_value(json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy","metadata":{"name":policy_name,"namespace":workspace.runtime.namespace(),"labels":labels},"spec":{"podSelector":{"matchLabels":{OPERATION_LABEL:operation.id.to_string()}},"policyTypes":["Ingress","Egress"],"ingress":[],"egress":[]}})).map_err(safe_error)?;
            policies
                .create(&PostParams::default(), &policy)
                .await
                .map_err(safe_error)?;
        }
        Ok(())
    }

    pub(crate) async fn remove_shrink_helpers(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        if operation.block_transfer.is_some() {
            return Ok(true); // No controller-managed transfer Pods or credentials.
        }
        self.remove_shrink_helpers_except(workspace, operation, None)
            .await
    }

    pub(crate) async fn remove_helpers_before_layout_restore(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        let restore = ShrinkPodStage::RestoreLayout.pod_name(operation, "temporary");
        Ok(self
            .remove_shrink_helpers_except(workspace, operation, Some(&restore))
            .await?)
    }

    async fn remove_shrink_helpers_except(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        keep: Option<&str>,
    ) -> Result<bool, MoveError> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let selector = format!("{OPERATION_LABEL}={}", operation.id);
        let list = pods
            .list(&ListParams::default().labels(&selector))
            .await
            .map_err(MoveError::Observe)?;
        let mut removed = false;
        for pod in list.items {
            if keep.is_some_and(|name| pod.metadata.name.as_deref() == Some(name)) {
                continue;
            }
            let mut metadata = pod.metadata.clone();
            metadata.deletion_timestamp = None;
            self.shrink_owned(&metadata, workspace)?;
            let name = pod
                .metadata
                .name
                .as_deref()
                .ok_or("helper Pod name is missing")?;
            if operation
                .helper_pod_uids
                .get(name)
                .is_some_and(|expected| pod.metadata.uid.as_ref() != Some(expected))
            {
                return Err("helper Pod UID changed before cleanup".into());
            }
            removed = true;
            if pod.metadata.deletion_timestamp.is_some() {
                continue;
            }
            let parameters = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: pod.metadata.uid.clone(),
                    resource_version: pod.metadata.resource_version.clone(),
                }),
                ..DeleteParams::default()
            };
            pods.delete(name, &parameters)
                .await
                .map_err(MoveError::Write)?;
        }
        if removed {
            return Ok(false);
        }
        if keep.is_some() {
            return Ok(true);
        }
        if operation.request.move_to.is_some() {
            if (operation.move_cutover_deadline.is_some()
                || operation.request.local_project().is_some())
                && !self
                    .remove_move_delta_policies(workspace, operation)
                    .await?
            {
                return Ok(false);
            }
            let removed = self.remove_move_support(workspace, operation).await?;
            if !removed || operation.request.local_project().is_none() {
                return Ok(removed);
            }
        }
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let name = format!("shrink-{}", operation.id.simple());
        if let Some(policy) = policies.get_opt(&name).await.map_err(MoveError::Observe)? {
            if policy.metadata.deletion_timestamp.is_some() {
                return Ok(false);
            }
            self.shrink_owned(&policy.metadata, workspace)?;
            if policy
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                != Some(&operation.id.to_string())
            {
                return Err("helper NetworkPolicy ownership changed before cleanup".into());
            }
            policies
                .delete(
                    &name,
                    &DeleteParams {
                        preconditions: Some(Preconditions {
                            uid: policy.metadata.uid,
                            resource_version: policy.metadata.resource_version,
                        }),
                        ..DeleteParams::default()
                    },
                )
                .await
                .map_err(MoveError::Write)?;
            return Ok(false);
        }
        Ok(true)
    }
}

fn mount_root_mtime_policy(
    operation: &StorageShrinkOperation,
    source: &WorkspaceHomeVolumeBinding,
) -> &'static str {
    let source_identity = [&operation.home, &operation.temporary]
        .into_iter()
        .find(|volume| {
            volume.source.as_ref().is_some_and(|binding| {
                binding.namespace == source.namespace
                    && binding.claim_name == source.claim_name
                    && binding.claim_uid == source.claim_uid
            })
        })
        .and_then(|volume| volume.source_volume.as_ref());
    if source_identity.is_some_and(|identity| identity.csi_driver == "driver.longhorn.io") {
        "longhorn-probe"
    } else {
        "strict"
    }
}

async fn retire_failed_restore_pod(
    pods: &Api<Pod>,
    operation: &StorageShrinkOperation,
    name: &str,
    pod: &Pod,
) -> Result<(), String> {
    let Some(uid) = pod.metadata.uid.as_ref() else {
        return Ok(());
    };
    if pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        == Some("Failed")
        && operation.helper_pod_uids.get(name) == Some(uid)
    {
        // Restore is idempotent. Retire only the failed Pod whose manifest
        // and UID we just proved, never replace a live writer.
        let delete = DeleteParams {
            preconditions: Some(Preconditions {
                uid: Some(uid.clone()),
                resource_version: pod.metadata.resource_version.clone(),
            }),
            ..Default::default()
        };
        pods.delete(name, &delete).await.map_err(safe_error)?;
    }
    Ok(())
}

fn migration_pod(
    operation: &StorageShrinkOperation,
    metadata: ObjectMeta,
    stage: ShrinkPodStage,
    source: &WorkspaceHomeVolumeBinding,
    destination: Option<&WorkspaceHomeVolumeBinding>,
    image: &str,
) -> Result<Pod, String> {
    let layout_action = stage.layout_action();
    let root_mtime_policy = if matches!(stage, ShrinkPodStage::Verify) {
        mount_root_mtime_policy(operation, source)
    } else {
        "strict"
    };
    let mut env = vec![
        json!({"name":"TARGET_BYTES","value":destination.map(|binding| (binding.capacity_gib * (1 << 30)).to_string()).unwrap_or_else(|| "0".to_owned())}),
        json!({"name":"OPERATION_ID","value":operation.id.to_string()}),
        json!({"name":"MOUNT_ROOT_MTIME_POLICY","value":root_mtime_policy}),
    ];
    if operation.request.upgrade_scratch_runtime
        && matches!(stage, ShrinkPodStage::Copy | ShrinkPodStage::Verify)
    {
        env.push(json!({"name":"MWC_STORAGE_DESTINATION_LAYOUT","value":"scratch-data"}));
    }
    let source_read_only = layout_action.is_none().then_some(true);
    let mut volumes = vec![
        json!({"name":"source","persistentVolumeClaim":{"claimName":source.claim_name,"readOnly":source_read_only}}),
        json!({"name":"tmp","emptyDir":{"medium":"Memory","sizeLimit":"128Mi"}}),
    ];
    let mut mounts = vec![
        json!({"name":"source","mountPath":"/source","readOnly":source_read_only}),
        json!({"name":"tmp","mountPath":"/tmp"}),
    ];
    if matches!(stage, ShrinkPodStage::Preflight) {
        volumes.remove(0);
        mounts.remove(0);
    }
    if let Some(destination) = destination.filter(|_| layout_action.is_none()) {
        volumes.push(json!({"name":"destination","persistentVolumeClaim":{"claimName":destination.claim_name,"readOnly":matches!(stage, ShrinkPodStage::Verify).then_some(true)}}));
        mounts.push(json!({"name":"destination","mountPath":"/destination","readOnly":matches!(stage, ShrinkPodStage::Verify).then_some(true)}));
    }
    let (command, args) = if let Some(action) = layout_action {
        let token = operation
            .scratch_layout_token
            .as_deref()
            .ok_or("temporary layout token is missing")?;
        (
            vec!["/usr/bin/python3", "-I", "-c"],
            vec![stage.script(), action, token],
        )
    } else {
        (vec!["/bin/bash", "-c"], vec![stage.script()])
    };
    serde_json::from_value(json!({"apiVersion":"v1","kind":"Pod","metadata":metadata,"spec":{"restartPolicy":"Never","activeDeadlineSeconds":86400,"automountServiceAccountToken":false,"enableServiceLinks":false,"securityContext":{"runAsUser":0,"runAsGroup":0,"seccompProfile":{"type":"RuntimeDefault"}},"containers":[{"name":"migrate","image":image,"command":command,"args":args,"env":env,"securityContext":{"allowPrivilegeEscalation":false,"privileged":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"],"add":["CHOWN","DAC_OVERRIDE","FOWNER","FSETID"]}},"resources":{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"cpu":"1000m","memory":"512Mi"}},"terminationMessagePolicy":"File","volumeMounts":mounts}],"volumes":volumes}})).map_err(safe_error)
}

fn parse_usage_evidence(status: Option<&PodStatus>) -> Result<ShrinkUsage, String> {
    let message = status
        .and_then(|status| status.container_statuses.as_ref())
        .and_then(|containers| {
            containers
                .iter()
                .find(|container| container.name == "migrate")
        })
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .and_then(|terminated| terminated.message.as_ref())
        .ok_or("copy Pod did not publish its verification result")?;
    serde_json::from_str(message).map_err(|_| "copy Pod returned invalid usage evidence".to_owned())
}

fn scratch_capacity_matches(gib: u64, requested: u64, applied: u64, shared: bool) -> bool {
    let Some(bytes) = gib.checked_mul(1 << 30) else {
        return false;
    };
    // A completed PVC expansion can outlive its workspace update. Restarting
    // the same volume neither requests more storage nor changes its binding.
    requested >= bytes && applied >= bytes && (!shared || requested == applied)
}

fn binding_from_claim(
    claim: &PersistentVolumeClaim,
    workspace: &Workspace,
) -> Result<WorkspaceHomeVolumeBinding, String> {
    let bytes = claim
        .status
        .as_ref()
        .and_then(|status| status.capacity.as_ref())
        .and_then(|capacity| capacity.get("storage"))
        .and_then(|quantity| home_volume_capacity_bytes(&quantity.0))
        .ok_or("source claim capacity is unavailable")?;
    if bytes == 0 || bytes % (1 << 30) != 0 {
        return Err("source claim capacity must be an exact positive GiB quantity".to_owned());
    }
    Ok(WorkspaceHomeVolumeBinding {
        namespace: workspace.runtime.namespace().to_owned(),
        claim_name: claim
            .metadata
            .name
            .clone()
            .ok_or("source claim name is unavailable")?,
        claim_uid: claim
            .metadata
            .uid
            .clone()
            .ok_or("source claim UID is unavailable")?,
        capacity_gib: bytes / (1 << 30),
    })
}

fn validate_helper_spec(actual: &Pod, desired: &Pod) -> Result<(), String> {
    let actual_spec = actual.spec.as_ref().ok_or("helper Pod has no spec")?;
    let desired_spec = desired
        .spec
        .as_ref()
        .ok_or("helper Pod desired spec is missing")?;
    if actual_spec.containers.len() != 1
        || actual_spec
            .init_containers
            .as_ref()
            .is_some_and(|containers| !containers.is_empty())
        || actual_spec
            .ephemeral_containers
            .as_ref()
            .is_some_and(|containers| !containers.is_empty())
        || actual_spec.automount_service_account_token != Some(false)
        || desired_spec.host_users.is_some() && actual_spec.host_users != desired_spec.host_users
        || actual_spec.volumes != desired_spec.volumes
        || actual_spec.security_context != desired_spec.security_context
        || actual_spec.host_network.unwrap_or(false)
        || actual_spec.host_pid.unwrap_or(false)
        || actual_spec.host_ipc.unwrap_or(false)
        || actual_spec.node_selector != desired_spec.node_selector
        || actual
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| !owners.is_empty())
    {
        return Err("helper Pod security or volume manifest changed".to_owned());
    }
    let actual_container = &actual_spec.containers[0];
    let desired_container = &desired_spec.containers[0];
    if actual_container.name != desired_container.name
        || actual_container.image != desired_container.image
        || actual_container.command != desired_container.command
        || actual_container.args != desired_container.args
        || actual_container.env != desired_container.env
        || actual_container.env_from.is_some()
        || actual_container.volume_mounts != desired_container.volume_mounts
        || actual_container.security_context != desired_container.security_context
        || actual_container.readiness_probe != desired_container.readiness_probe
    {
        return Err("helper Pod command, image, credentials or mounts changed".to_owned());
    }
    Ok(())
}

fn validate_helper_policy(
    policy: &NetworkPolicy,
    operation: &StorageShrinkOperation,
) -> Result<(), String> {
    let spec = policy
        .spec
        .as_ref()
        .ok_or("helper NetworkPolicy spec is missing")?;
    let selector = spec
        .pod_selector
        .as_ref()
        .ok_or("helper NetworkPolicy selector is missing")?;
    let expected = BTreeMap::from([(OPERATION_LABEL.to_owned(), operation.id.to_string())]);
    let types: std::collections::BTreeSet<&str> = spec
        .policy_types
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    if selector.match_labels.as_ref() != Some(&expected)
        || selector
            .match_expressions
            .as_ref()
            .is_some_and(|values| !values.is_empty())
        || spec.ingress.as_ref().is_some_and(|rules| !rules.is_empty())
        || spec.egress.as_ref().is_some_and(|rules| !rules.is_empty())
        || types != std::collections::BTreeSet::from(["Ingress", "Egress"])
    {
        return Err("helper NetworkPolicy rules/selectors changed; refusing reuse".to_owned());
    }
    Ok(())
}

fn safe_error(error: impl std::fmt::Display) -> String {
    format!("Kubernetes storage migration: {error}")
}

fn longhorn_resource() -> ApiResource {
    let mut resource =
        ApiResource::from_gvk(&GroupVersionKind::gvk("longhorn.io", "v1beta2", "Volume"));
    resource.plural = "volumes".to_owned();
    resource
}

fn validate_pv_identity(
    volume: &PersistentVolume,
    binding: &WorkspaceHomeVolumeBinding,
    identity: &StorageVolumeIdentity,
) -> Result<(), String> {
    let spec = volume.spec.as_ref().ok_or("PV spec is missing")?;
    let reference = spec.claim_ref.as_ref().ok_or("PV claimRef is missing")?;
    let csi = spec.csi.as_ref().ok_or("PV CSI identity is missing")?;
    if volume.metadata.name.as_ref() != Some(&identity.pv_name)
        || volume.metadata.uid.as_ref() != Some(&identity.pv_uid)
        || reference.namespace.as_ref() != Some(&binding.namespace)
        || reference.name.as_ref() != Some(&binding.claim_name)
        || reference.uid.as_ref() != Some(&binding.claim_uid)
        || csi.driver != identity.csi_driver
        || csi.volume_handle != identity.csi_volume_handle
        || spec.storage_class_name.as_ref() != Some(&identity.storage_class_name)
    {
        return Err("PV UID, claimRef UID, storage class or CSI backend identity changed; refusing reclamation".to_owned());
    }
    Ok(())
}

pub(crate) fn storage_shrink_image() -> Result<String, crate::storage::StorageError> {
    let image = std::env::var("MWC_STORAGE_SHRINK_IMAGE")
        .map_err(|_| crate::storage::StorageError::WorkspaceStorageShrinkUnavailable)?;
    let valid = image
        .rsplit_once("@sha256:")
        .is_some_and(|(repository, digest)| {
            !repository.is_empty()
                && !repository.contains('@')
                && !repository.chars().any(char::is_whitespace)
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if !valid || std::env::var("MWC_STORAGE_SHRINK_XATTR_POLICY").as_deref() != Ok("posix-user") {
        return Err(crate::storage::StorageError::WorkspaceStorageShrinkUnavailable);
    }
    Ok(image)
}

#[cfg(test)]
#[path = "storage_shrink/tests.rs"]
mod tests;
