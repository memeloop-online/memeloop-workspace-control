use std::fmt::Debug;

use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{ConfigMap, Namespace, PersistentVolumeClaim, Pod, Secret, Service, ServiceAccount},
    networking::v1::{Ingress, NetworkPolicy},
    rbac::v1::ClusterRoleBinding,
};
use kube::{
    Api, Resource, ResourceExt,
    api::{DeleteParams, ListParams, Preconditions},
    core::DynamicObject,
};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::{workspace_runtime::WorkspaceResourceNames, workspaces::Workspace};

use super::{DeleteProgress, KubernetesCoordinator, ReconcileError, ResourceBuilder};

impl DeleteProgress {
    // Both states block the next phase, but any DELETE accepted in this pass
    // earns an early recheck even if its siblings were already terminating.
    fn include(&mut self, other: Self) {
        if *self == Self::Gone || other == Self::DeletionRequested {
            *self = other;
        }
    }
}

impl KubernetesCoordinator {
    pub(in crate::kubernetes) async fn delete_ssh_node_port(
        &self,
        services: &Api<Service>,
        service: &Service,
        workspace_id: Uuid,
    ) -> Result<(), ReconcileError> {
        // A listed Service can change ownership or type before the delete reaches Kubernetes.
        let version = service.metadata.resource_version.clone();
        match delete_owned_object(services, service, &self.builder, workspace_id, version).await {
            Err(ReconcileError::Kubernetes(kube::Error::Api(error))) if error.code == 404 => Ok(()),
            result => result.map(|_| ()),
        }
    }

    pub(crate) async fn scratch_claim_gone(
        &self,
        workspace: &Workspace,
        name: &str,
        uid: &str,
    ) -> Result<bool, kube::Error> {
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        // A replacement is not the disk selected by the growth job.
        Ok(match claims.get_opt(name).await? {
            None => true,
            Some(claim) => claim
                .metadata
                .uid
                .as_deref()
                .is_some_and(|current| current != uid),
        })
    }

    /// Starts deletion or confirms that Kubernetes has removed every owned workspace resource.
    /// The caller must only mark the database row deleted after receiving `Gone`.
    pub async fn delete_or_confirm(
        &self,
        workspace: &Workspace,
    ) -> Result<DeleteProgress, ReconcileError> {
        self.check_workspace_cluster_access(workspace)?;
        let workspace_id = workspace.id;
        let namespace_name = workspace.runtime.namespace();
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        if self.workspace_cluster_access {
            let binding_name = self.builder.cluster_admin_binding_name(workspace)?;
            let cluster_role_bindings = Api::<ClusterRoleBinding>::all(self.client.clone());
            let progress = delete_owned_if_present(
                &cluster_role_bindings,
                &binding_name,
                &self.builder,
                workspace_id,
            )
            .await?;
            if progress != DeleteProgress::Gone {
                return Ok(progress);
            }
        }

        let namespaces = Api::<Namespace>::all(self.client.clone());
        let Some(namespace) = namespaces.get_opt(namespace_name).await? else {
            return self
                .delete_owned_web_shell_filter(workspace_id, names)
                .await;
        };
        self.builder
            .verify_installation_ownership(&namespace.metadata)?;
        self.delete_workspace_resources(workspace, names).await
    }

    pub async fn delete_stopped_scratch(
        &self,
        workspace: &Workspace,
    ) -> Result<bool, ReconcileError> {
        let names = self.builder.runtime_names(workspace)?.resources;
        if self
            .workspace_pod_or_pvc_reference_is_present(workspace, &names)
            .await?
        {
            return Ok(false);
        }
        if workspace.scratch_volume_binding.is_some() {
            return Ok(true);
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        Ok(
            delete_owned_if_present(&claims, &names.scratch_pvc(), &self.builder, workspace.id)
                .await?
                == DeleteProgress::Gone,
        )
    }

    async fn delete_workspace_resources(
        &self,
        workspace: &Workspace,
        names: &WorkspaceResourceNames,
    ) -> Result<DeleteProgress, ReconcileError> {
        let namespace = workspace.runtime.namespace();
        let workspace_id = workspace.id;
        let mapping_resources = ListParams::default().labels(&format!(
            "{}={},{}={},{}",
            super::super::OWNER_INSTALLATION_LABEL,
            self.builder.installation_id,
            super::super::WORKSPACE_ID_LABEL,
            workspace_id,
            super::super::port_mappings::PORT_MAPPING_ID_LABEL,
        ));

        // Delete externally reachable resources first. Mapping objects are
        // selected by both installation and workspace ownership labels so a
        // sibling in the same namespace can never be swept up.
        let ingresses = Api::<Ingress>::namespaced(self.client.clone(), namespace);
        let mut progress = delete_owned_if_present(
            &ingresses,
            &names.web_shell_ingress,
            &self.builder,
            workspace_id,
        )
        .await?;
        progress.include(
            delete_all_owned(&ingresses, &mapping_resources, &self.builder, workspace_id).await?,
        );
        // Keep TLS validation filters until every route using them has disappeared.
        if progress != DeleteProgress::Gone {
            return Ok(progress);
        }
        let mut progress = self
            .delete_owned_web_shell_filter(workspace_id, names)
            .await?;
        let mapping_policies = Api::<NetworkPolicy>::namespaced(self.client.clone(), namespace);
        progress.include(
            delete_all_owned(
                &mapping_policies,
                &mapping_resources,
                &self.builder,
                workspace_id,
            )
            .await?,
        );
        let services = Api::<Service>::namespaced(self.client.clone(), namespace);
        progress.include(
            delete_all_owned(&services, &mapping_resources, &self.builder, workspace_id).await?,
        );
        for name in [&names.ssh_service, &names.service] {
            progress.include(
                delete_owned_if_present(&services, name, &self.builder, workspace_id).await?,
            );
        }
        if progress != DeleteProgress::Gone {
            return Ok(progress);
        }

        let stateful_sets = Api::<StatefulSet>::namespaced(self.client.clone(), namespace);
        let progress = delete_owned_if_present(
            &stateful_sets,
            &names.stateful_set,
            &self.builder,
            workspace_id,
        )
        .await?;
        if progress != DeleteProgress::Gone {
            return Ok(progress);
        }
        if self
            .workspace_pod_or_pvc_reference_is_present(workspace, names)
            .await?
        {
            return Ok(DeleteProgress::Terminating);
        }
        self.delete_workspace_remaining(workspace, names, &mapping_policies)
            .await
    }

    async fn delete_owned_web_shell_filter(
        &self,
        workspace_id: Uuid,
        names: &WorkspaceResourceNames,
    ) -> Result<DeleteProgress, ReconcileError> {
        if self.builder.ttyd_mtls.is_none() {
            return Ok(DeleteProgress::Gone);
        }
        let filters = Api::<DynamicObject>::namespaced_with(
            self.client.clone(),
            &self.builder.higress_namespace,
            &super::super::envoy_filter::api_resource(),
        );
        let mut progress = DeleteProgress::Gone;
        if let Some(existing) = filters.get_opt(&names.web_shell_envoy_filter).await? {
            self.builder
                .verify_delete_ownership(&existing.metadata, workspace_id)?;
            if existing.metadata.deletion_timestamp.is_some() {
                progress = DeleteProgress::Terminating;
            } else {
                let uid = existing
                    .metadata
                    .uid
                    .ok_or(ReconcileError::MissingEnvoyFilterUid)?;
                filters
                    .delete(
                        &names.web_shell_envoy_filter,
                        &DeleteParams::default().preconditions(Preconditions {
                            uid: Some(uid),
                            resource_version: None,
                        }),
                    )
                    .await?;
                progress = DeleteProgress::DeletionRequested;
            }
        }
        if self.builder.port_mapping_domain.is_some() {
            let selector = ListParams::default().labels(&format!(
                "{}={},{}={},{}",
                super::super::OWNER_INSTALLATION_LABEL,
                self.builder.installation_id,
                super::super::WORKSPACE_ID_LABEL,
                workspace_id,
                super::super::port_mappings::PORT_MAPPING_ID_LABEL,
            ));
            progress
                .include(delete_all_owned(&filters, &selector, &self.builder, workspace_id).await?);
        }
        Ok(progress)
    }

    async fn workspace_pod_or_pvc_reference_is_present(
        &self,
        workspace: &Workspace,
        names: &WorkspaceResourceNames,
    ) -> Result<bool, ReconcileError> {
        let namespace = workspace.runtime.namespace();
        let workspace_id = workspace.id;
        let pods = Api::<Pod>::namespaced(self.client.clone(), namespace);
        let target_pod = names.pod_ordinal_zero();
        if let Some(pod) = pods.get_opt(&target_pod).await? {
            self.builder
                .verify_delete_ownership(pod.meta(), workspace_id)?;
            // StatefulSet deletion uses Kubernetes background propagation. Do
            // not remove its durable claim or report Gone until the owned Pod
            // has actually disappeared.
            return Ok(true);
        }
        let data_pvc = names.data_pvc_ordinal_zero();
        for pod in pods.list(&ListParams::default()).await?.items {
            if pod.name_any() == target_pod {
                self.builder
                    .verify_delete_ownership(pod.meta(), workspace_id)?;
                return Ok(true);
            }
            if (workspace.home_volume_binding.is_none() && pod_references_pvc(&pod, &data_pvc))
                || (workspace.scratch_volume_binding.is_none()
                    && pod_references_pvc(&pod, &names.scratch_pvc()))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn delete_workspace_remaining(
        &self,
        workspace: &Workspace,
        names: &WorkspaceResourceNames,
        mapping_policies: &Api<NetworkPolicy>,
    ) -> Result<DeleteProgress, ReconcileError> {
        let namespace = workspace.runtime.namespace();
        let workspace_id = workspace.id;
        let mut progress = delete_owned_if_present(
            mapping_policies,
            &names.network_policy,
            &self.builder,
            workspace_id,
        )
        .await?;
        let config_maps = Api::<ConfigMap>::namespaced(self.client.clone(), namespace);
        let startup_gate = names.startup_gate_config_map();
        for name in [
            &names.workspace_config,
            &names.http_proxy_config,
            &names.environment_config_map,
            &names.files_config_map,
            &startup_gate,
        ] {
            progress.include(
                delete_owned_if_present(&config_maps, name, &self.builder, workspace_id).await?,
            );
        }
        let secrets = Api::<Secret>::namespaced(self.client.clone(), namespace);
        for name in [
            &names.ssh_identity_secret,
            &names.environment_secret,
            &names.files_secret,
        ] {
            progress.include(
                delete_owned_if_present(&secrets, name, &self.builder, workspace_id).await?,
            );
        }
        if self.workspace_cluster_access {
            let service_accounts =
                Api::<ServiceAccount>::namespaced(self.client.clone(), namespace);
            progress.include(
                delete_owned_if_present(
                    &service_accounts,
                    &names.service_account,
                    &self.builder,
                    workspace_id,
                )
                .await?,
            );
        }
        if progress != DeleteProgress::Gone {
            return Ok(progress);
        }
        let pvcs = Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), namespace);
        let home_name = names.data_pvc_ordinal_zero();
        let scratch_name = names.scratch_pvc();
        let (mut progress, scratch) = tokio::try_join!(
            async {
                if workspace.home_volume_binding.is_some() {
                    return Ok(DeleteProgress::Gone);
                }
                delete_owned_if_present(&pvcs, &home_name, &self.builder, workspace_id).await
            },
            async {
                if workspace.scratch_volume_binding.is_some() {
                    return Ok(DeleteProgress::Gone);
                }
                delete_owned_if_present(&pvcs, &scratch_name, &self.builder, workspace_id).await
            }
        )?;
        progress.include(scratch);
        Ok(progress)
    }
}

fn pod_references_pvc(pod: &Pod, pvc_name: &str) -> bool {
    pod.spec
        .as_ref()
        .and_then(|spec| spec.volumes.as_ref())
        .is_some_and(|volumes| {
            volumes.iter().any(|volume| {
                volume
                    .persistent_volume_claim
                    .as_ref()
                    .is_some_and(|claim| claim.claim_name == pvc_name)
            })
        })
}

async fn delete_owned_if_present<K>(
    api: &Api<K>,
    name: &str,
    builder: &ResourceBuilder,
    workspace_id: Uuid,
) -> Result<DeleteProgress, ReconcileError>
where
    K: Clone + DeserializeOwned + Debug + Resource<DynamicType = ()>,
{
    let Some(existing) = api.get_opt(name).await? else {
        return Ok(DeleteProgress::Gone);
    };
    delete_owned_object(api, &existing, builder, workspace_id, None).await
}

async fn delete_all_owned<K>(
    api: &Api<K>,
    list: &ListParams,
    builder: &ResourceBuilder,
    workspace_id: Uuid,
) -> Result<DeleteProgress, ReconcileError>
where
    K: Clone + DeserializeOwned + Debug + Resource,
{
    let objects = api.list(list).await?;
    let mut progress = DeleteProgress::Gone;
    for existing in &objects.items {
        progress.include(delete_owned_object(api, existing, builder, workspace_id, None).await?);
    }
    Ok(progress)
}

async fn delete_owned_object<K>(
    api: &Api<K>,
    existing: &K,
    builder: &ResourceBuilder,
    workspace_id: Uuid,
    resource_version: Option<String>,
) -> Result<DeleteProgress, ReconcileError>
where
    K: Clone + DeserializeOwned + Debug + Resource,
{
    builder.verify_delete_ownership(existing.meta(), workspace_id)?;
    if existing.meta().deletion_timestamp.is_some() {
        return Ok(DeleteProgress::Terminating);
    }
    let uid = existing.meta().uid.clone().ok_or_else(|| {
        kube::Error::Service(
            "owned workspace resource has no UID; refusing an unguarded delete".into(),
        )
    })?;
    api.delete(
        &existing.name_any(),
        &DeleteParams::default().preconditions(Preconditions {
            uid: Some(uid),
            resource_version,
        }),
    )
    .await?;
    Ok(DeleteProgress::DeletionRequested)
}
