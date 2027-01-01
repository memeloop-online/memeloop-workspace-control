use k8s_openapi::api::{
    core::v1::{Node, PersistentVolume, PersistentVolumeClaim},
    node::v1::RuntimeClass,
    storage::v1::StorageClass,
};
use kube::{Api, api::ListParams};

use super::{KubernetesCoordinator, safe_error, topolvm_node};
use crate::{
    storage::StorageShrinkOperation,
    workspaces::{ResolvedPlacement, Workspace},
};

impl KubernetesCoordinator {
    pub(crate) async fn scratch_runtime_upgrade_offline(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        let names = self.builder.runtime_names(workspace).map_err(safe_error)?;
        if let Some(workload) = self
            .shrink_workload(workspace, &names.resources.stateful_set)
            .await?
        {
            self.shrink_owned(&workload.set.metadata, workspace)?;
            if workload.set.spec.and_then(|spec| spec.replicas) != Some(0) {
                return Err(
                    "stop the workspace before upgrading managed temporary storage".to_owned(),
                );
            }
        }
        self.migration_claims_detached(workspace, operation).await
    }

    pub(crate) async fn prepare_scratch_runtime_upgrade(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, String> {
        let primary = self.builder.scratch_class().map_err(safe_error)?;
        let storage = Api::<StorageClass>::all(self.client.clone())
            .get(primary)
            .await
            .map_err(safe_error)?;
        if storage.provisioner != "topolvm.io"
            || storage.volume_binding_mode.as_deref() != Some("WaitForFirstConsumer")
        {
            return Err("managed temporary storage requires a local scratch class that binds on the workspace node".to_owned());
        }
        if operation.temporary.source.is_none() {
            self.discover_scratch_source(workspace, operation).await?;
        }
        if let Some(source) = operation.temporary.source.as_ref() {
            let claim = self.shrink_claim(workspace, source, true).await?;
            if !operation.resume
                && claim
                    .metadata
                    .owner_references
                    .is_some_and(|owners| !owners.is_empty())
            {
                return Err(
                    "the temporary volume still has a Kubernetes garbage collection owner"
                        .to_owned(),
                );
            }
            operation.temporary.source_volume =
                Some(self.shrink_volume_identity(workspace, source).await?);
            operation.temporary.target_gib = Some(source.capacity_gib);
        } else if operation.resume {
            return Err("running workspace has no temporary volume to preserve".to_owned());
        }
        Ok(operation
            .temporary
            .source_volume
            .as_ref()
            .is_some_and(|volume| {
                volume.csi_driver == "topolvm.io"
                    && volume.storage_class_name == primary
                    && storage.parameters.as_ref().and_then(|parameters| {
                        parameters
                            .get("csi.storage.k8s.io/fstype")
                            .map(String::as_str)
                    }) == Some("xfs")
            }))
    }

    pub(crate) async fn check_scratch_runtime_upgrade_source(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        placement: &ResolvedPlacement,
    ) -> Result<(), String> {
        let source = operation
            .temporary
            .source
            .as_ref()
            .ok_or("missing temporary source")?;
        let identity = operation
            .temporary
            .source_volume
            .as_ref()
            .ok_or("missing temporary source PV")?;
        let node = self
            .move_volume_node(workspace, source, identity, None)
            .await?;
        self.check_scratch_runtime_placement(workspace, operation, placement, Some(&node))
            .await
    }

    pub(crate) async fn verify_scratch_runtime_upgrade(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        placement: &ResolvedPlacement,
    ) -> Result<(), String> {
        let fixed_node = self
            .scratch_upgrade_volume_node(workspace, operation)
            .await?;
        self.check_scratch_runtime_placement(workspace, operation, placement, fixed_node.as_deref())
            .await
    }

    async fn check_scratch_runtime_placement(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        placement: &ResolvedPlacement,
        fixed_node: Option<&str>,
    ) -> Result<(), String> {
        let runtime = operation
            .request
            .managed_scratch_runtime(workspace)
            .ok_or("workspace runtime cannot be upgraded")?;
        let runtime_class = Api::<RuntimeClass>::all(self.client.clone())
            .get(runtime)
            .await
            .map_err(|error| {
                format!(
                    "managed runtime {runtime} is not available: {}",
                    safe_error(error)
                )
            })?;
        let mut selector = runtime_class
            .scheduling
            .and_then(|scheduling| scheduling.node_selector)
            .filter(|selector| {
                selector.contains_key("workspace.memeloop.dev/scratch-runtime-ready")
            })
            .ok_or("managed runtime has no installed-worker selector")?;
        if runtime_class.handler != runtime {
            return Err(
                "managed RuntimeClass does not use the matching runtime handler".to_owned(),
            );
        }
        for (key, value) in &placement.selector {
            if selector
                .insert(key.clone(), value.clone())
                .is_some_and(|existing| existing != *value)
            {
                return Err(
                    "the managed runtime and workspace pool require different node labels"
                        .to_owned(),
                );
            }
        }
        let selector = selector
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        let nodes = Api::<Node>::all(self.client.clone())
            .list(&ListParams::default().labels(&selector))
            .await
            .map_err(safe_error)?;
        if nodes
            .items
            .iter()
            .any(|node| upgrade_runtime_node_matches(node, workspace, placement, fixed_node))
        {
            Ok(())
        } else {
            Err("no eligible node for this workspace has the managed runtime installed".to_owned())
        }
    }

    async fn scratch_upgrade_volume_node(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<Option<String>, String> {
        let primary = self.builder.scratch_class().map_err(safe_error)?;
        let temporary = &operation.temporary;
        let Some(source) = temporary.source.as_ref() else {
            let mut observed = operation.clone();
            self.discover_scratch_source(workspace, &mut observed)
                .await?;
            if observed.temporary.source.is_some() {
                return Err("the original temporary claim appeared during the upgrade; retry to preserve it".to_owned());
            }
            return self.scratch_upgrade_home_node(workspace).await;
        };
        let original = temporary
            .source_volume
            .as_ref()
            .ok_or("source PV identity is missing")?;
        let destination = temporary
            .destination
            .as_ref()
            .ok_or("replacement claim is missing")?;
        let replacement = temporary
            .destination_volume
            .as_ref()
            .ok_or("replacement PV identity is missing")?;
        if replacement.storage_class_name != primary {
            return Err(
                "replacement temporary volume does not use the configured scratch class".to_owned(),
            );
        }
        let node = self
            .move_volume_node(workspace, source, original, None)
            .await?;
        if operation.scratch_layout_token.is_some() {
            if source != destination || original != replacement {
                return Err("temporary volume identity changed during layout conversion".to_owned());
            }
            return Ok(Some(node));
        }
        if self
            .move_volume_node(workspace, destination, replacement, None)
            .await?
            != node
        {
            return Err("replacement temporary volume is not on the original node".to_owned());
        }
        Ok(Some(node))
    }

    async fn scratch_upgrade_home_node(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<String>, String> {
        let pv = if let Some(home) = workspace.home_volume_binding.as_ref() {
            self.shrink_claim(workspace, home, true)
                .await?
                .spec
                .and_then(|spec| spec.volume_name)
        } else {
            let names = self.builder.runtime_names(workspace).map_err(safe_error)?;
            let claims = Api::<PersistentVolumeClaim>::namespaced(
                self.client.clone(),
                workspace.runtime.namespace(),
            );
            if let Some(claim) = claims
                .get_opt(&names.resources.data_pvc_ordinal_zero())
                .await
                .map_err(safe_error)?
            {
                self.shrink_owned(&claim.metadata, workspace)?;
                claim.spec.and_then(|spec| spec.volume_name)
            } else {
                None
            }
        };
        let Some(pv) = pv else { return Ok(None) };
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(&pv)
            .await
            .map_err(safe_error)?;
        Ok(topolvm_node(&pv))
    }
}

pub(super) fn upgrade_runtime_node_matches(
    node: &Node,
    workspace: &Workspace,
    placement: &ResolvedPlacement,
    fixed_node: Option<&str>,
) -> bool {
    let hostname = node
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("kubernetes.io/hostname"));
    let Some(hostname) = hostname else {
        return false;
    };
    fixed_node.is_none_or(|name| node.metadata.name.as_deref() == Some(name))
        && (placement.required_hosts.is_empty() || placement.required_hosts.contains(hostname))
        && workspace.node_name.as_ref().map_or_else(
            || {
                !workspace
                    .template
                    .automatic_excluded_hosts
                    .contains(hostname)
            },
            |chosen| chosen == hostname,
        )
        && !node
            .spec
            .as_ref()
            .and_then(|spec| spec.unschedulable)
            .unwrap_or(false)
}
