use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::{core::v1::Service, networking::v1::NetworkPolicy};
use kube::{
    Api,
    api::{ListParams, Patch, PatchParams, PostParams},
};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    storage::{Database, StorageError},
    workspace_runtime::{WORKSPACE_NAMESPACE, WorkspaceResourceNames},
    workspaces::{AccessMode, Workspace, WorkspaceState},
};

use super::{
    BuildError, KubernetesCoordinator, ORGANIZATION_ID_LABEL, OWNER_INSTALLATION_LABEL,
    OwnershipError, ReconcileError, WORKSPACE_ID_LABEL, resource_helpers,
};

#[cfg(test)]
#[path = "network_refresh_tests.rs"]
mod tests;

#[derive(Debug, Error)]
pub enum NetworkRefreshError {
    #[error(transparent)]
    Kubernetes(#[from] kube::Error),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Ownership(#[from] OwnershipError),
    #[error(transparent)]
    SshService(#[from] ReconcileError),
}

impl KubernetesCoordinator {
    /// Refresh existing policy objects after an operator configuration change.
    /// Never creates resources or modifies a Pod template.
    pub async fn refresh_network_policies(
        &self,
        database: &Database,
    ) -> Result<u64, NetworkRefreshError> {
        let api: Api<NetworkPolicy> = Api::namespaced(self.client.clone(), WORKSPACE_NAMESPACE);
        let selector = format!(
            "{OWNER_INSTALLATION_LABEL}={}",
            self.builder.installation_id
        );
        let mut cursor = String::new();
        let mut updated = 0;
        loop {
            let mut params = ListParams::default().labels(&selector).limit(100);
            if !cursor.is_empty() {
                params = params.continue_token(&cursor);
            }
            let page = api.list(&params).await?;
            for (organization, policies) in group_resources(page.items) {
                let ids: Vec<_> = policies.iter().map(|(id, _)| *id).collect();
                let workspaces = database.list_workspaces_by_ids(organization, &ids).await?;
                for workspace in workspaces {
                    if matches!(
                        workspace.state,
                        WorkspaceState::Deleting | WorkspaceState::Deleted
                    ) {
                        continue;
                    }
                    let mappings = if policies.iter().any(|(id, policy)| {
                        *id == workspace.id
                            && policy.metadata.labels.as_ref().is_some_and(|labels| {
                                labels.contains_key(super::port_mappings::PORT_MAPPING_ID_LABEL)
                            })
                    }) {
                        database.list_port_mappings(workspace.id).await?
                    } else {
                        Vec::new()
                    };
                    let desired = self.desired_network_policies(&workspace, &mappings)?;
                    for (_, policy) in policies.iter().filter(|(id, _)| *id == workspace.id) {
                        if let Some(target) = desired
                            .iter()
                            .find(|target| target.metadata.name == policy.metadata.name)
                        {
                            updated += u64::from(
                                self.patch_network_policy(&api, workspace.id, policy, target)
                                    .await?,
                            );
                        }
                    }
                }
            }
            cursor = page.metadata.continue_.unwrap_or_default();
            if cursor.is_empty() {
                return Ok(updated);
            }
        }
    }

    /// Converge SSH Services independently of workload and policy reconciliation.
    pub async fn reconcile_ssh_services(
        &self,
        database: &Database,
    ) -> Result<(), NetworkRefreshError> {
        let direct = self.builder.internal_ssh_node_port_enabled;
        if !direct && !self.builder.internal_ssh_jump_only() {
            return Ok(());
        }
        let api = Api::<Service>::namespaced(self.client.clone(), WORKSPACE_NAMESPACE);
        let selector = format!(
            "{OWNER_INSTALLATION_LABEL}={},{WORKSPACE_ID_LABEL},!{}",
            self.builder.installation_id,
            super::port_mappings::PORT_MAPPING_ID_LABEL
        );
        let mut params = ListParams::default().labels(&selector).limit(100);
        // The main and SSH Service may fall on different pages. Keep only names
        // and identities for restoration; never GET one Service per workspace.
        let mut present = BTreeSet::new();
        let mut mains = BTreeMap::<Uuid, BTreeMap<String, Uuid>>::new();
        loop {
            let page = api.list(&params).await?;
            if direct {
                present.extend(page.items.iter().filter_map(|s| s.metadata.name.clone()));
                for (org, services) in group_resources(page.items) {
                    for (id, service) in services {
                        if service.spec.as_ref().and_then(|s| s.type_.as_deref())
                            == Some("ClusterIP")
                            && let Some(name) = &service.metadata.name
                        {
                            self.builder
                                .verify_delete_ownership(&service.metadata, id)?;
                            mains.entry(org).or_default().insert(name.clone(), id);
                        }
                    }
                }
            } else {
                self.retire_ssh_node_ports(database, &api, page.items)
                    .await?;
            }
            let Some(cursor) = page.metadata.continue_.filter(|s| !s.is_empty()) else {
                break;
            };
            params = params.continue_token(&cursor);
        }
        for (org, mut services) in mains {
            services.retain(|name, _| {
                !present.contains(&WorkspaceResourceNames::for_prefix(name).ssh_service)
            });
            let missing: Vec<_> = services.values().copied().collect();
            for ids in missing.chunks(100) {
                for workspace in database.list_workspaces_by_ids(org, ids).await? {
                    self.restore_ssh_node_port(&api, &workspace, &services)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn restore_ssh_node_port(
        &self,
        api: &Api<Service>,
        workspace: &Workspace,
        mains: &BTreeMap<String, Uuid>,
    ) -> Result<(), NetworkRefreshError> {
        if !matches!(
            workspace.state,
            WorkspaceState::Provisioning
                | WorkspaceState::Starting
                | WorkspaceState::Restarting
                | WorkspaceState::Ready
        ) {
            return Ok(());
        }
        let names = self
            .builder
            .runtime_names(workspace)
            .map_err(BuildError::from)?;
        if mains.get(&names.resources.service) != Some(&workspace.id) {
            return Ok(());
        }
        let Some(service) = resource_helpers::internal_ssh_service(
            &names,
            &self.builder.workspace_labels(workspace),
            &resource_helpers::pod_labels(&self.builder.labels(workspace.id)),
            workspace.template.access_mode,
            self.builder.internal_ssh_node_port_enabled,
        ) else {
            return Ok(());
        };
        let params = PostParams {
            field_manager: Some("memeloop-workspace-control".into()),
            ..PostParams::default()
        };
        match api.create(&params, &service).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(error)) if error.code == 409 => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn retire_ssh_node_ports(
        &self,
        database: &Database,
        api: &Api<Service>,
        page: Vec<Service>,
    ) -> Result<(), NetworkRefreshError> {
        let candidates = page.into_iter().filter(super::client::is_node_port);
        for (organization, services) in group_resources(candidates) {
            let ids: Vec<_> = services.iter().map(|(id, _)| *id).collect();
            for workspace in database.list_workspaces_by_ids(organization, &ids).await? {
                if workspace.template.access_mode != AccessMode::Internal
                    || matches!(
                        workspace.state,
                        WorkspaceState::Deleting | WorkspaceState::Deleted
                    )
                {
                    continue;
                }
                let names = self
                    .builder
                    .runtime_names(&workspace)
                    .map_err(BuildError::from)?;
                if let Some((_, service)) = services.iter().find(|(id, service)| {
                    *id == workspace.id
                        && service.metadata.name.as_ref() == Some(&names.resources.ssh_service)
                }) {
                    match self.delete_ssh_node_port(api, service, workspace.id).await {
                        Err(ReconcileError::Kubernetes(kube::Error::Api(error)))
                            if error.code == 409 =>
                        {
                            continue;
                        }
                        result => result?,
                    }
                }
            }
        }
        Ok(())
    }

    fn desired_network_policies(
        &self,
        workspace: &Workspace,
        mappings: &[crate::storage::PortMapping],
    ) -> Result<Vec<NetworkPolicy>, BuildError> {
        let mut policies = vec![self.builder.build(workspace)?.network_policy];
        for mapping in mappings {
            if mapping.workspace_id == workspace.id
                && mapping.organization_id == workspace.organization_id
                && let Some((_, _, policy)) =
                    self.builder.port_mapping_resources(workspace, mapping)?
            {
                policies.push(policy);
            }
        }
        Ok(policies)
    }

    #[cfg(test)]
    async fn refresh_policy(
        &self,
        api: &Api<NetworkPolicy>,
        workspace: &Workspace,
        policy: &NetworkPolicy,
    ) -> Result<bool, NetworkRefreshError> {
        let desired = self.builder.build(workspace)?.network_policy;
        self.patch_network_policy(api, workspace.id, policy, &desired)
            .await
    }

    async fn patch_network_policy(
        &self,
        api: &Api<NetworkPolicy>,
        workspace_id: Uuid,
        policy: &NetworkPolicy,
        desired: &NetworkPolicy,
    ) -> Result<bool, NetworkRefreshError> {
        let mut current = policy.clone();
        for attempt in 0..3 {
            if current.metadata.deletion_timestamp.is_some()
                || current.metadata.name != desired.metadata.name
            {
                return Ok(false);
            }
            self.builder
                .verify_delete_ownership(&current.metadata, workspace_id)?;
            let mapping_label = super::port_mappings::PORT_MAPPING_ID_LABEL;
            if let Some(expected) = desired
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(mapping_label))
            {
                let actual = current
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(mapping_label));
                if actual != Some(expected) {
                    return Err(OwnershipError::LabelMismatch {
                        key: mapping_label,
                        expected: expected.clone(),
                        actual: actual.cloned(),
                    }
                    .into());
                }
            }
            if current.spec == desired.spec {
                return Ok(false);
            }
            let Some(name) = current.metadata.name.as_deref() else {
                return Ok(false);
            };
            let patch = serde_json::json!({
                "metadata": {"resourceVersion": current.metadata.resource_version},
                "spec": desired.spec,
            });
            let params = PatchParams {
                field_manager: Some("memeloop-workspace-control".to_owned()),
                ..PatchParams::default()
            };
            match api.patch(name, &params, &Patch::Merge(&patch)).await {
                Ok(_) => return Ok(true),
                Err(kube::Error::Api(error)) if error.code == 404 => return Ok(false),
                Err(kube::Error::Api(error)) if error.code == 409 && attempt < 2 => {
                    let Some(latest) = api.get_opt(name).await? else {
                        return Ok(false);
                    };
                    current = latest;
                }
                Err(error) => return Err(error.into()),
            }
        }
        unreachable!("the final patch attempt returns either success or an error")
    }
}

fn group_resources<K: kube::Resource>(
    resources: impl IntoIterator<Item = K>,
) -> BTreeMap<Uuid, Vec<(Uuid, K)>> {
    let mut groups = BTreeMap::<Uuid, Vec<(Uuid, K)>>::new();
    for resource in resources {
        if resource.meta().deletion_timestamp.is_some() {
            continue;
        }
        let Some(labels) = &resource.meta().labels else {
            continue;
        };
        let ids = labels
            .get(ORGANIZATION_ID_LABEL)
            .zip(labels.get(WORKSPACE_ID_LABEL));
        if let Some((Ok(organization), Ok(workspace))) =
            ids.map(|(org, workspace)| (Uuid::parse_str(org), Uuid::parse_str(workspace)))
        {
            groups
                .entry(organization)
                .or_default()
                .push((workspace, resource));
        }
    }
    groups
}
