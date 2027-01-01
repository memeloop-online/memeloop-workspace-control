//! Read-only topology and binding checks, shared by pre-copy and cutover.
use std::net::IpAddr;

use k8s_openapi::api::core::v1::Node;
use uuid::Uuid;

use super::{
    Api, KubernetesCoordinator, MoveError, OPERATION_LABEL, PersistentVolume,
    StorageShrinkOperation, StorageVolumeIdentity, Workspace, WorkspaceHomeVolumeBinding,
    local_project,
    move_manifests::{Side, selected_volumes, side_binding},
    safe_error, validate_pv_identity,
};

impl KubernetesCoordinator {
    pub(crate) async fn storage_move_source_node(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<String, MoveError> {
        // A default PVC could have appeared since discovery, including while paused.
        if operation.phase == crate::storage::StorageShrinkPhase::Switching
            && operation.request.missing_temporary_source()
        {
            self.require_absent_scratch(workspace).await?;
        }
        if let Some(source) = &operation.local_source {
            let binding = side_binding(Side::Export, &operation.home)?;
            let claim = self.observe_shrink_claim(workspace, binding, true).await?;
            let pv = self.bound_volume(&claim).await?;
            if local_project::source_identity(binding, &claim, &pv)? != *source {
                return Err("local project source PV identity changed".into());
            }
            return Ok(source.node.clone());
        }
        let mut source_node = None;
        for (_, volume) in selected_volumes(operation) {
            let binding = side_binding(Side::Export, volume)?;
            let identity = volume
                .source_volume
                .as_ref()
                .ok_or("source PV identity is missing")?;
            let node = self
                .move_volume_node(workspace, binding, identity, None)
                .await?;
            if source_node
                .as_ref()
                .is_some_and(|existing| existing != &node)
            {
                return Err(
                    "workspace Home and temporary volumes are on different source nodes".into(),
                );
            }
            source_node = Some(node);
        }
        let source_node = source_node.ok_or("source Home volume is missing")?;
        if source_node == move_target_node(operation)?
            && operation.request.local_project().is_none()
        {
            return Err("source and destination nodes must differ for a storage move".into());
        }
        Ok(source_node)
    }

    pub(crate) async fn storage_move_source_node_ip(
        &self,
        source: &str,
    ) -> Result<Option<IpAddr>, String> {
        if !self.storage_move_source_node_snat {
            return Ok(None);
        }
        let node = Api::<Node>::all(self.client.clone())
            .get(source)
            .await
            .map_err(|error| {
                format!(
                    "could not read source Node {source} for storage move: {}",
                    safe_error(error)
                )
            })?;
        let address = node
            .status
            .and_then(|status| status.addresses)
            .into_iter()
            .flatten()
            .find(|address| address.type_ == "InternalIP")
            .and_then(|address| address.address.parse().ok())
            .ok_or_else(|| {
                format!("source Node {source} has no valid InternalIP for storage move")
            })?;
        Ok(Some(address))
    }

    pub(super) async fn move_volume_node(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        identity: &StorageVolumeIdentity,
        operation_id: Option<Uuid>,
    ) -> Result<String, MoveError> {
        if identity.csi_driver != "topolvm.io" {
            return Err("cross-node move supports TopoLVM local volumes".into());
        }
        let claim = self.observe_shrink_claim(workspace, binding, true).await?;
        if let Some(operation_id) = operation_id
            && claim
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                != Some(&operation_id.to_string())
        {
            return Err("replacement claim belongs to another operation".into());
        }
        if claim.spec.and_then(|spec| spec.volume_name).as_ref() != Some(&identity.pv_name) {
            return Err("claim no longer references the recorded PV".into());
        }
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(&identity.pv_name)
            .await
            .map_err(MoveError::Observe)?;
        validate_pv_identity(&pv, binding, identity)?;
        topolvm_node(&pv).ok_or_else(|| "TopoLVM PV is not pinned to exactly one node".into())
    }

    pub(crate) async fn observe_move_destination_bindings(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<(), MoveError> {
        if operation.request.local_project().is_some() {
            return self.observe_project_target(workspace, operation).await;
        }
        for (_, volume) in selected_volumes(operation) {
            let destination = side_binding(Side::Import, volume)?;
            let identity = volume
                .destination_volume
                .as_ref()
                .ok_or("replacement PV identity is missing")?;
            if self
                .move_volume_node(workspace, destination, identity, Some(operation.id))
                .await?
                != move_target_node(operation)?
            {
                return Err("replacement volume no longer belongs to the selected node".into());
            }
        }
        Ok(())
    }
}

pub(super) fn move_target_node(operation: &StorageShrinkOperation) -> Result<&str, String> {
    operation
        .request
        .move_to
        .as_ref()
        .map(|target| target.node_name.as_str())
        .ok_or_else(|| "move destination is missing".to_owned())
}

pub(in crate::kubernetes::client) fn topolvm_node(pv: &PersistentVolume) -> Option<String> {
    pinned_node(pv, "topology.topolvm.io/node")
}

pub(super) fn pinned_node(pv: &PersistentVolume, key: &str) -> Option<String> {
    let terms = &pv
        .spec
        .as_ref()?
        .node_affinity
        .as_ref()?
        .required
        .as_ref()?
        .node_selector_terms;
    let mut node = None;
    for term in terms {
        let topology = term
            .match_expressions
            .iter()
            .flatten()
            .find(|item| item.key == key && item.operator == "In")?;
        let [selected] = topology.values.as_deref()? else {
            return None;
        };
        if node.as_ref().is_some_and(|existing| existing != selected) {
            return None;
        }
        node = Some(selected.clone());
    }
    node
}
