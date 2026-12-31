use crate::workspaces::{Workspace, WorkspaceState};
use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{ConfigMap, Namespace, PersistentVolumeClaim, Pod, Secret, Service, ServiceAccount},
    networking::v1::{Ingress, NetworkPolicy},
    rbac::v1::ClusterRoleBinding,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{
    Api,
    api::{DeleteParams, Patch, PatchParams, PostParams},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{error::Error, fmt::Debug, future::Future, time::Instant};
use uuid::Uuid;

use super::super::{
    DesiredResources, InjectionMaterialization,
    bootstrap_refresh::{RESTRICTED_SSH, WORKSPACE_BOOTSTRAP},
    shared_home_scratch_claim,
    workspace_pod::{
        RESTRICTED_SSH_CPU_LIMIT, SCRATCH_INIT, SCRATCH_INIT_CPU_LIMIT, preserve_legacy_pid_probe,
    },
};
use super::{
    FIELD_MANAGER, KubernetesCoordinator, ReconcileError, ScratchFallbackStart,
    memory_resize::{keep_resize_strategy, sync_offline_memory_limit},
    verify_existing,
};

#[path = "client_apply/envoy_filter.rs"]
mod envoy_filter;
#[path = "client_apply/http_proxy.rs"]
mod http_proxy;
#[path = "client_apply/port_mappings.rs"]
mod port_mappings;
#[path = "client_apply/request_observation.rs"]
mod request_observation;
use request_observation::ErrorSummary;
pub(super) use request_observation::observe_request;

#[path = "client_apply/startup_gate.rs"]
mod startup_gate;

// Record only phase names, identity and timing; injection values and API bodies stay out of logs.
async fn observe_apply_stage<T, E: Error + 'static>(
    workspace: &Workspace,
    phase: &'static str,
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    observe_stage(workspace, phase, operation, true).await
}

// Runtime readiness checks are frequent: keep fast successes below the info level,
// but retain the same safe typed causes before callers convert errors to job text.
pub(super) async fn observe_runtime_stage<T, E: Error + 'static>(
    workspace: &Workspace,
    phase: &'static str,
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    observe_stage(workspace, phase, operation, false).await
}

async fn observe_stage<T, E: Error + 'static>(
    workspace: &Workspace,
    phase: &'static str,
    operation: impl Future<Output = Result<T, E>>,
    report_fast: bool,
) -> Result<T, E> {
    let started = Instant::now();
    let result = operation.await;
    let elapsed = started.elapsed();
    if !report_fast && result.is_ok() && elapsed.as_secs() < 1 {
        tracing::debug!(
            workspace_id = %workspace.id,
            generation = workspace.generation,
            phase,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            success = true,
            "workspace resource apply stage completed"
        );
        return result;
    }
    let error = result.as_ref().err().map(ErrorSummary::new);
    tracing::info!(
        error_kind = error.as_ref().map(|e| e.kind),
        error_io_kind = error.as_ref().map(|e| e.io_kind),
        error_api_code = error.as_ref().and_then(|e| e.api_code),
        error_chain = ?error.as_ref().map(|e| &e.source_kinds),
        error_chain_depth = error.as_ref().map(|e| e.source_kinds.len()),
        error_chain_truncated = error.as_ref().map(|e| e.truncated),
        workspace_id = %workspace.id,
        generation = workspace.generation,
        phase,
        elapsed_ms = elapsed.as_secs_f64() * 1000.0,
        success = result.is_ok(),
        "workspace resource apply stage completed"
    );
    result
}

impl KubernetesCoordinator {
    pub async fn reconcile_injections(
        &self,
        workspace: &Workspace,
        injections: &InjectionMaterialization,
    ) -> Result<(), ReconcileError> {
        let names = self.builder.runtime_names(workspace)?.resources;
        let stateful_sets =
            Api::<StatefulSet>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let Some(existing) = stateful_sets.get_opt(&names.stateful_set).await? else {
            // A lifecycle job will create the workload with the latest inputs.
            return Ok(());
        };
        self.builder
            .verify_delete_ownership(&existing.metadata, workspace.id)?;
        if existing.metadata.deletion_timestamp.is_some() {
            return Ok(());
        }
        let compress_files = startup_gate::uses_compressed_files(&existing)?;
        // Projected inputs update files and new SSH sessions without reconciling the Pod
        // template, whose renderer may have changed since this workspace was created.
        if let Some(revision) = self
            .apply_injections(workspace, injections, compress_files)
            .await?
        {
            self.refresh_projected_inputs(
                workspace,
                "workspace.memeloop.dev/injection-projection-revision",
                revision,
                false,
            )
            .await?;
        }
        Ok(())
    }

    // Changing live Pod metadata wakes kubelet's projection sync without touching its template.
    async fn refresh_projected_inputs(
        &self,
        workspace: &Workspace,
        annotation: &str,
        revision: String,
        allow_native_projection_refresh: bool,
    ) -> Result<(), ReconcileError> {
        let pod_name = self
            .builder
            .runtime_names(workspace)?
            .resources
            .pod_ordinal_zero();
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let Some(pod) = pods.get_metadata_opt(&pod_name).await? else {
            return Ok(());
        };
        self.builder
            .verify_delete_ownership(&pod.metadata, workspace.id)?;
        if pod.metadata.deletion_timestamp.is_some()
            || pod
                .metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(annotation))
                == Some(&revision)
        {
            return Ok(());
        }
        let patch = serde_json::json!({"metadata":{
            "uid":pod.metadata.uid, "resourceVersion":pod.metadata.resource_version,
            "annotations":{(annotation):revision}
        }});
        match pods
            .patch_metadata(&pod_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(error)) if error.code == 404 => Ok(()),
            Err(kube::Error::Api(error))
                if error.code == 403 && allow_native_projection_refresh =>
            {
                tracing::debug!(
                    workspace_id = %workspace.id,
                    annotation,
                    "Pod refresh not permitted; using kubelet projection sync"
                );
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn apply_desired(
        &self,
        workspace: &Workspace,
        desired: &DesiredResources,
        scratch_start: Option<&ScratchFallbackStart<'_>>,
    ) -> Result<(), ReconcileError> {
        self.check_workspace_cluster_access(workspace)?;
        let namespace_name = desired
            .namespace
            .metadata
            .name
            .as_deref()
            .ok_or(ReconcileError::MissingObjectName)?;
        if namespace_name != workspace.runtime.namespace() {
            return Err(ReconcileError::RuntimeIdentityMismatch);
        }
        observe_apply_stage(
            workspace,
            "home_binding",
            self.verify_home_volume_binding(workspace),
        )
        .await?;
        // Planning only reads existing resources. Both branches must succeed before
        // any workspace inputs, isolation, workload or approval can be written.
        let ((), startup) = tokio::try_join!(
            observe_apply_stage(
                workspace,
                "namespace",
                self.apply_namespace(workspace, desired),
            ),
            observe_apply_stage(
                workspace,
                "startup_plan",
                Box::pin(self.prepare_startup_plan(workspace, desired)),
            ),
        )?;
        let prerequisites = Box::pin(self.apply_startup_prerequisites(
            namespace_name,
            workspace,
            desired,
            &startup,
            scratch_start,
        ));
        let network = observe_apply_stage(
            workspace,
            "network",
            self.apply_network(namespace_name, workspace, desired),
        );
        // Only a new, unapproved gated workload can prepare routes alongside its inputs.
        // Both branches must succeed before approval; existing workloads keep update ordering.
        if startup.overlap && startup.existing.is_none() {
            tokio::try_join!(prerequisites, network)?;
        } else {
            prerequisites.await?;
            network.await?;
        }
        if let Some(gate) = &startup.gate {
            self.verify_scratch_start(scratch_start, workspace).await?;
            let config_maps = Api::<ConfigMap>::namespaced(self.client.clone(), namespace_name);
            let name = gate
                .metadata
                .name
                .as_deref()
                .ok_or(ReconcileError::MissingObjectName)?;
            observe_apply_stage(
                workspace,
                "startup_approval",
                observe_request(
                    workspace.id,
                    "ConfigMap",
                    name,
                    "create",
                    config_maps.create(&PostParams::default(), gate),
                ),
            )
            .await?;
        }
        if !startup.overlap {
            observe_apply_stage(
                workspace,
                "workload",
                Box::pin(self.apply_workload(
                    namespace_name,
                    workspace,
                    &startup.workload,
                    startup.existing.as_ref(),
                    scratch_start,
                )),
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn apply_scratch_claim(
        &self,
        workspace: &Workspace,
        desired: Option<&PersistentVolumeClaim>,
        create_first: bool,
    ) -> Result<(), ReconcileError> {
        let Some(desired) = desired else {
            return Ok(());
        };
        let name = desired
            .metadata
            .name
            .as_deref()
            .ok_or(ReconcileError::MissingObjectName)?;
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let params = PostParams::default();
        let create = || {
            observe_request(
                workspace.id,
                "PersistentVolumeClaim",
                name,
                "create",
                claims.create(&params, desired),
            )
        };
        if create_first {
            // Atomic creation establishes absence without a separate read. Only a
            // name collision needs an ownership check before using the claim.
            match create().await {
                Ok(_) => return Ok(()),
                Err(kube::Error::Api(error)) if error.code == 409 => {}
                Err(error) => return Err(error.into()),
            }
        }
        let existing = observe_request(
            workspace.id,
            "PersistentVolumeClaim",
            name,
            "get_metadata",
            claims.get_metadata_opt(name),
        )
        .await?;
        if let Some(existing) = existing {
            self.builder
                .verify_delete_ownership(&existing.metadata, workspace.id)?;
            return if existing.metadata.deletion_timestamp.is_some() {
                Err(ReconcileError::ScratchVolumeRecreationPending)
            } else {
                // WFFC claims bind only after scheduling. Existing claims need no write.
                Ok(())
            };
        }
        if create_first {
            return Err(ReconcileError::ScratchVolumeRecreationPending);
        }
        match create().await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(error)) if error.code == 409 => {
                Err(ReconcileError::ScratchVolumeRecreationPending)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn product_namespace_exists(
        &self,
        workspace: &Workspace,
    ) -> Result<bool, ReconcileError> {
        let namespaces = Api::<Namespace>::all(self.client.clone());
        Ok(self
            .product_namespace_metadata(workspace, &namespaces)
            .await?
            .is_some())
    }

    async fn product_namespace_metadata(
        &self,
        workspace: &Workspace,
        namespaces: &Api<Namespace>,
    ) -> Result<Option<ObjectMeta>, ReconcileError> {
        let namespace_name = workspace.runtime.namespace();
        let Some(existing) = observe_request(
            workspace.id,
            "Namespace",
            namespace_name,
            "get_metadata",
            namespaces.get_metadata_opt(namespace_name),
        )
        .await?
        else {
            return Ok(None);
        };
        self.builder
            .verify_installation_ownership(&existing.metadata)
            .map_err(ReconcileError::ProductNamespaceOwnership)?;
        if let Some(actual) = existing
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(super::super::WORKSPACE_ID_LABEL))
        {
            return Err(ReconcileError::ProductNamespaceOwnership(
                super::super::OwnershipError::LabelMismatch {
                    key: super::super::WORKSPACE_ID_LABEL,
                    expected: "absent from the product namespace".to_owned(),
                    actual: Some(actual.clone()),
                },
            ));
        }
        if existing.metadata.deletion_timestamp.is_some() {
            return Err(ReconcileError::ProductNamespaceTerminating);
        }
        Ok(Some(existing.metadata))
    }

    async fn apply_namespace(
        &self,
        workspace: &Workspace,
        desired: &DesiredResources,
    ) -> Result<(), ReconcileError> {
        let namespace_name = workspace.runtime.namespace();
        let namespaces = Api::<Namespace>::all(self.client.clone());
        if let Some(existing) = self
            .product_namespace_metadata(workspace, &namespaces)
            .await?
            && let (Some(current), Some(desired)) = (
                existing.labels.as_ref(),
                desired.namespace.metadata.labels.as_ref(),
            )
            && desired
                .iter()
                .all(|(key, value)| current.get(key) == Some(value))
        {
            return Ok(());
        }
        observe_request(
            workspace.id,
            "Namespace",
            namespace_name,
            "apply",
            namespaces.patch(
                namespace_name,
                &PatchParams::apply(FIELD_MANAGER),
                &Patch::Apply(&desired.namespace),
            ),
        )
        .await?;
        Ok(())
    }

    async fn apply_access_identity(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &DesiredResources,
    ) -> Result<(), ReconcileError> {
        if !self.workspace_cluster_access {
            return Ok(());
        }
        let workspace_id = workspace.id;
        let apply = PatchParams::apply(FIELD_MANAGER);
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let service_accounts =
            Api::<ServiceAccount>::namespaced(self.client.clone(), namespace_name);
        let cluster_role_bindings = Api::<ClusterRoleBinding>::all(self.client.clone());
        let binding_name = self.builder.cluster_admin_binding_name(workspace)?;
        if let Some(service_account) = &desired.service_account {
            verify_existing(
                &service_accounts,
                &names.service_account,
                &self.builder,
                workspace_id,
            )
            .await?;
            service_accounts
                .patch(
                    &names.service_account,
                    &apply,
                    &Patch::Apply(service_account),
                )
                .await?;
        }
        if let Some(binding) = &desired.cluster_role_binding {
            verify_existing(
                &cluster_role_bindings,
                &binding_name,
                &self.builder,
                workspace_id,
            )
            .await?;
            cluster_role_bindings
                .patch(&binding_name, &apply, &Patch::Apply(binding))
                .await?;
        } else {
            if let Some(existing) = cluster_role_bindings.get_opt(&binding_name).await? {
                self.builder
                    .verify_delete_ownership(&existing.metadata, workspace_id)?;
                cluster_role_bindings
                    .delete(&binding_name, &DeleteParams::default())
                    .await?;
            }
            if let Some(existing) = service_accounts.get_opt(&names.service_account).await? {
                self.builder
                    .verify_delete_ownership(&existing.metadata, workspace_id)?;
                service_accounts
                    .delete(&names.service_account, &DeleteParams::default())
                    .await?;
            }
        }
        Ok(())
    }

    async fn apply_workspace_identity(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &DesiredResources,
    ) -> Result<(), ReconcileError> {
        let workspace_id = workspace.id;
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let secrets = Api::<Secret>::namespaced(self.client.clone(), namespace_name);
        let config_maps = Api::<ConfigMap>::namespaced(self.client.clone(), namespace_name);
        tokio::try_join!(
            self.apply_owned(
                &secrets,
                &names.ssh_identity_secret,
                &desired.ssh_identity,
                workspace_id,
            ),
            self.apply_generated_config(
                &config_maps,
                &names.workspace_config,
                &desired.workspace_config,
                workspace_id,
                ConfigFields::Bootstrap,
            ),
        )?;
        Ok(())
    }

    async fn apply_generated_config(
        &self,
        maps: &Api<ConfigMap>,
        name: &str,
        desired: &ConfigMap,
        workspace_id: Uuid,
        fields: ConfigFields<'_>,
    ) -> Result<Option<String>, ReconcileError> {
        match self.apply_owned(maps, name, desired, workspace_id).await {
            Err(error) if fields.can_recover(&error, desired, None) => {
                // Keep the rare recovery future off the joined startup stack.
                Box::pin(self.recover_config_fields(maps, name, desired, workspace_id, fields))
                    .await
            }
            result => result,
        }
    }

    async fn recover_config_fields(
        &self,
        maps: &Api<ConfigMap>,
        name: &str,
        desired: &ConfigMap,
        workspace_id: Uuid,
        fields: ConfigFields<'_>,
    ) -> Result<Option<String>, ReconcileError> {
        let Some(existing) =
            observe_request(workspace_id, "ConfigMap", name, "get", maps.get_opt(name)).await?
        else {
            return Err(ReconcileError::RuntimeIdentityMismatch);
        };
        self.builder
            .verify_delete_ownership(&existing.metadata, workspace_id)?;
        let (Some(uid), Some(version)) = (
            existing.metadata.uid.clone(),
            existing.metadata.resource_version.clone(),
        ) else {
            return Err(ReconcileError::RuntimeIdentityMismatch);
        };

        // Verify the conflict on the exact revision we would force. A concurrent
        // modification invalidates the resourceVersion before ownership changes.
        let mut desired = desired.clone();
        desired.metadata.uid = Some(uid);
        desired.metadata.resource_version = Some(version);
        let apply = PatchParams::apply(FIELD_MANAGER);
        let patch = Patch::Apply(&desired);
        let checked = observe_request(
            workspace_id,
            "ConfigMap",
            name,
            "apply",
            maps.patch_metadata(name, &apply, &patch),
        )
        .await
        .map_err(ReconcileError::from);
        match checked {
            Ok(applied) => return Ok(applied.metadata.resource_version),
            Err(error) if fields.can_recover(&error, &desired, Some(&existing)) => {}
            Err(error) => return Err(error),
        }
        let applied = observe_request(
            workspace_id,
            "ConfigMap",
            name,
            "recover_config_fields",
            maps.patch_metadata(name, &apply.force(), &patch),
        )
        .await?;
        Ok(applied.metadata.resource_version)
    }

    async fn apply_workspace_services(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &DesiredResources,
    ) -> Result<(), ReconcileError> {
        let workspace_id = workspace.id;
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let apply = PatchParams::apply(FIELD_MANAGER);
        let services = Api::<Service>::namespaced(self.client.clone(), namespace_name);
        observe_apply_stage(
            workspace,
            "service",
            self.apply_owned(&services, &names.service, &desired.service, workspace_id),
        )
        .await?;
        if let Some(service) = &desired.internal_ssh_service {
            verify_existing(&services, &names.ssh_service, &self.builder, workspace_id).await?;
            services
                .patch(&names.ssh_service, &apply, &Patch::Apply(service))
                .await?;
        } else if let Some(existing) = services
            .get_opt(&names.ssh_service)
            .await?
            .filter(super::is_node_port)
        {
            self.delete_ssh_node_port(&services, &existing, workspace_id)
                .await?;
        }
        Ok(())
    }

    async fn apply_workload(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &StatefulSet,
        existing: Option<&StatefulSet>,
        scratch_start: Option<&ScratchFallbackStart<'_>>,
    ) -> Result<(), ReconcileError> {
        let workspace_id = workspace.id;
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let apply = PatchParams::apply(FIELD_MANAGER);
        let stateful_sets = Api::<StatefulSet>::namespaced(self.client.clone(), namespace_name);
        let persistent_volume_claims =
            Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), namespace_name);
        let pvc_name = names.data_pvc_ordinal_zero();
        let mut stateful_set = desired.clone();
        if let Some(intent) = scratch_start {
            intent.verify_set(existing)?;
            let existing = existing.expect("checked the recorded StatefulSet");
            stateful_set.metadata.uid = existing.metadata.uid.clone();
            stateful_set.metadata.resource_version = existing.metadata.resource_version.clone();
        }
        if let Some(existing) = existing {
            self.builder
                .verify_delete_ownership(&existing.metadata, workspace_id)?;
            verify_unpersisted_home(workspace, existing, &names.data_claim_template, &pvc_name)?;
            if existing.metadata.deletion_timestamp.is_some() {
                return Err(ReconcileError::StatefulSetRecreationPending);
            }
            keep_resize_strategy(workspace.state, &mut stateful_set, existing)?;
            preserve_rollout_defaults(workspace.generation, &mut stateful_set, existing);
            preserve_claim_storage_classes(&mut stateful_set, existing);
            self.preserve_expanded_home_template(workspace, &mut stateful_set, existing)
                .await?;
        } else {
            self.select_shared_claim_storage_class(
                workspace,
                &mut stateful_set,
                &persistent_volume_claims,
                &names.data_claim_template,
                &pvc_name,
            )
            .await?;
        }
        self.verify_home_volume_binding(workspace).await?;
        sync_offline_memory_limit(
            &stateful_sets,
            &names.stateful_set,
            workspace.state,
            &stateful_set,
            existing,
        )
        .await?;
        self.verify_scratch_start(scratch_start, workspace).await?;
        let patch = Patch::Apply(&stateful_set);
        let apply_set = || {
            observe_apply_stage(
                workspace,
                "stateful_set",
                stateful_sets.patch(&names.stateful_set, &apply, &patch),
            )
        };
        if let Err(error) = apply_set().await {
            if existing.is_none()
                && workspace.state == WorkspaceState::Provisioning
                && resource_quota_conflict(&error)
            {
                let delay_ms = 25 + workspace_id.as_u64_pair().1 % 51;
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                // A concurrent creator must go through the normal existing-workload checks.
                if stateful_sets
                    .get_metadata_opt(&names.stateful_set)
                    .await?
                    .is_some()
                {
                    return Err(error.into());
                }
                apply_set().await?;
            } else if immutable_stateful_set_update(&error) && scratch_start.is_none() {
                self.verify_home_volume_binding(workspace).await?;
                stateful_sets
                    .delete(&names.stateful_set, &DeleteParams::default())
                    .await?;
                return Err(ReconcileError::StatefulSetRecreationPending);
            } else {
                return Err(error.into());
            }
        }
        self.sync_home_claim_labels(workspace, desired, &persistent_volume_claims, &pvc_name)
            .await?;
        if matches!(
            workspace.state,
            WorkspaceState::Starting | WorkspaceState::Restarting
        ) {
            self.delete_stale_restart_pod(workspace, &names.pod_ordinal_zero())
                .await?;
        }
        Ok(())
    }

    async fn select_shared_claim_storage_class(
        &self,
        workspace: &Workspace,
        stateful_set: &mut StatefulSet,
        persistent_volume_claims: &Api<PersistentVolumeClaim>,
        template_name: &str,
        pvc_name: &str,
    ) -> Result<(), ReconcileError> {
        if workspace.home_volume_binding.is_some() || !shared_home_scratch_claim(workspace) {
            return Ok(());
        }
        let class = if workspace.template.storage_policy.use_longhorn {
            self.longhorn_storage_class_by_node_pool
                .get(&workspace.node_pool)
        } else {
            super::local_shared_class(
                &self.shared_storage_class_by_node_pool,
                &workspace.node_pool,
                workspace.node_name.as_deref(),
            )
        };
        let Some(class) = class else {
            return Ok(());
        };
        // A retained ordinal-zero PVC can outlive its StatefulSet. Its class wins
        // even while Pending; only seed the pool class on first provisioning.
        let template = stateful_set
            .spec
            .as_mut()
            .and_then(|spec| spec.volume_claim_templates.as_mut())
            .and_then(|claims| {
                claims
                    .iter_mut()
                    .find(|claim| claim.metadata.name.as_deref() == Some(template_name))
            })
            .and_then(|claim| claim.spec.as_mut())
            .ok_or(ReconcileError::RuntimeIdentityMismatch)?;
        if let Some(claim) = persistent_volume_claims.get_opt(pvc_name).await? {
            self.builder
                .verify_delete_ownership(&claim.metadata, workspace.id)?;
            template.storage_class_name = claim.spec.and_then(|spec| spec.storage_class_name);
        } else if workspace.state == WorkspaceState::Provisioning {
            template.storage_class_name = Some(class.clone());
        }
        Ok(())
    }

    async fn sync_home_claim_labels(
        &self,
        workspace: &Workspace,
        desired: &StatefulSet,
        persistent_volume_claims: &Api<PersistentVolumeClaim>,
        pvc_name: &str,
    ) -> Result<(), ReconcileError> {
        if workspace.home_volume_binding.is_some() {
            return Ok(());
        }
        let Some(existing) = observe_request(
            workspace.id,
            "PersistentVolumeClaim",
            pvc_name,
            "get_metadata",
            persistent_volume_claims.get_metadata_opt(pvc_name),
        )
        .await?
        else {
            return Ok(());
        };
        self.builder
            .verify_delete_ownership(&existing.metadata, workspace.id)?;
        let claim_labels = desired
            .spec
            .as_ref()
            .and_then(|spec| spec.volume_claim_templates.as_ref())
            .and_then(|claims| claims.first())
            .and_then(|claim| claim.metadata.labels.as_ref());
        if claim_labels_need_update(&existing.metadata, claim_labels) {
            // StatefulSet-created claims already carry these labels. Avoid an unnecessary
            // write while the scheduler is updating the claim during VolumeBinding.
            observe_request(
                workspace.id,
                "PersistentVolumeClaim",
                pvc_name,
                "patch_labels",
                persistent_volume_claims.patch_metadata(
                    pvc_name,
                    &PatchParams::default(),
                    &Patch::Merge(&serde_json::json!({
                        "metadata": {"labels": claim_labels}
                    })),
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn preserve_expanded_home_template(
        &self,
        workspace: &Workspace,
        desired: &mut StatefulSet,
        existing: &StatefulSet,
    ) -> Result<(), ReconcileError> {
        let names = self.builder.runtime_names(workspace)?.resources;
        let data = &names.data_claim_template;
        let Some(resources) = existing
            .spec
            .as_ref()
            .and_then(|spec| spec.volume_claim_templates.as_ref())
            .and_then(|claims| {
                claims
                    .iter()
                    .find(|claim| claim.metadata.name.as_ref() == Some(data))
            })
            .and_then(|claim| claim.spec.as_ref())
            .and_then(|spec| spec.resources.as_ref())
        else {
            return Ok(());
        };
        let Some(target) = desired
            .spec
            .as_mut()
            .and_then(|spec| spec.volume_claim_templates.as_mut())
            .and_then(|claims| {
                claims
                    .iter_mut()
                    .find(|claim| claim.metadata.name.as_ref() == Some(data))
            })
            .and_then(|claim| claim.spec.as_mut())
        else {
            return Ok(());
        };
        let storage = |resources: &k8s_openapi::api::core::v1::VolumeResourceRequirements| {
            resources
                .requests
                .as_ref()
                .and_then(|res| res.get("storage"))
                .and_then(|quantity| super::home_volume_capacity_bytes(&quantity.0))
        };
        let Some((before, after)) =
            storage(resources).zip(target.resources.as_ref().and_then(storage))
        else {
            return Ok(());
        };
        if after <= before {
            return Ok(());
        }
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        if let Some(claim) = claims.get_opt(&names.data_pvc_ordinal_zero()).await? {
            self.builder
                .verify_delete_ownership(&claim.metadata, workspace.id)?;
            if super::super::storage_growth::matches_applied_growth(
                &claim,
                workspace.template.resources.disk_gib,
            ) {
                // The existing claim already has this size. The immutable template
                // is only a seed for a newly created claim, not the current quota.
                target.resources = Some(resources.clone());
            }
        }
        Ok(())
    }

    async fn apply_network_policy(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &DesiredResources,
        create_first: bool,
    ) -> Result<(), ReconcileError> {
        let workspace_id = workspace.id;
        let apply = PatchParams::apply(FIELD_MANAGER);
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let network_policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), namespace_name);
        if create_first {
            let create = PostParams {
                field_manager: Some(FIELD_MANAGER.to_owned()),
                ..PostParams::default()
            };
            match observe_apply_stage(
                workspace,
                "network_policy_create",
                Box::pin(network_policies.create(&create, &desired.network_policy)),
            )
            .await
            {
                Ok(_) => return Ok(()),
                Err(kube::Error::Api(error)) if error.code == 409 => {}
                Err(error) => return Err(error.into()),
            }
        }
        observe_apply_stage(
            workspace,
            "network_policy_metadata",
            Box::pin(verify_existing(
                &network_policies,
                &names.network_policy,
                &self.builder,
                workspace_id,
            )),
        )
        .await?;
        observe_apply_stage(
            workspace,
            "network_policy_apply",
            Box::pin(network_policies.patch(
                &names.network_policy,
                &apply,
                &Patch::Apply(&desired.network_policy),
            )),
        )
        .await?;
        Ok(())
    }

    async fn apply_network(
        &self,
        namespace_name: &str,
        workspace: &Workspace,
        desired: &DesiredResources,
    ) -> Result<(), ReconcileError> {
        let workspace_id = workspace.id;
        let apply = PatchParams::apply(FIELD_MANAGER);
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        if self.builder.ttyd_mtls.is_some() && desired.web_shell_ingress.is_some() {
            self.apply_web_shell_envoy_filter(workspace, desired)
                .await?;
        }
        let ingresses = Api::<Ingress>::namespaced(self.client.clone(), namespace_name);
        if let Some(existing) = ingresses.get_opt(&names.web_shell_ingress).await? {
            self.builder
                .verify_delete_ownership(&existing.metadata, workspace_id)?;
            if desired.web_shell_ingress.is_none() {
                ingresses
                    .delete(&names.web_shell_ingress, &DeleteParams::default())
                    .await?;
                if self.builder.ttyd_mtls.is_some() {
                    // DELETE acceptance is not absence: retain the SAN protection until
                    // a subsequent reconciliation observes the route has disappeared.
                    return Err(ReconcileError::WebShellIngressTerminating);
                }
            }
        }
        if let Some(ingress) = &desired.web_shell_ingress {
            ingresses
                .patch(&names.web_shell_ingress, &apply, &Patch::Apply(ingress))
                .await?;
        }
        if self.builder.ttyd_mtls.is_some() && desired.web_shell_ingress.is_none() {
            self.apply_web_shell_envoy_filter(workspace, desired)
                .await?;
        }
        Ok(())
    }

    async fn apply_injections(
        &self,
        workspace: &Workspace,
        materialization: &InjectionMaterialization,
        compress_files: bool,
    ) -> Result<Option<String>, ReconcileError> {
        let workspace_id = workspace.id;
        let runtime_names = self.builder.runtime_names(workspace)?;
        let names = &runtime_names.resources;
        let namespace = materialization
            .file_config_map
            .metadata
            .namespace
            .as_deref()
            .ok_or(ReconcileError::MissingObjectName)?;
        if namespace != workspace.runtime.namespace() {
            return Err(ReconcileError::RuntimeIdentityMismatch);
        }
        let secrets = Api::<Secret>::namespaced(self.client.clone(), namespace);
        let config_maps = Api::<ConfigMap>::namespaced(self.client.clone(), namespace);
        let compressed;
        let file_config_map = if compress_files {
            compressed = materialization.compressed_config_files()?;
            &compressed
        } else {
            &materialization.file_config_map
        };
        // These projected inputs are independent. Join all writes before startup approval
        // or updates to existing workloads, retaining the ownership check for every object.
        let (_, file_secret_version, _, file_config_version) = tokio::try_join!(
            self.apply_owned(
                &secrets,
                &names.environment_secret,
                &materialization.environment_secret,
                workspace_id,
            ),
            self.apply_owned(
                &secrets,
                &names.files_secret,
                &materialization.file_secret,
                workspace_id,
            ),
            self.apply_owned(
                &config_maps,
                &names.environment_config_map,
                &materialization.environment_config_map,
                workspace_id,
            ),
            self.apply_generated_config(
                &config_maps,
                &names.files_config_map,
                file_config_map,
                workspace_id,
                ConfigFields::InjectedFiles(materialization),
            ),
        )?;
        // Use server revisions rather than putting hashes of secret values in Pod metadata.
        Ok(file_secret_version
            .zip(file_config_version)
            .map(|(secret, config)| format!("{secret}/{config}")))
    }

    async fn apply_owned<K>(
        &self,
        api: &Api<K>,
        name: &str,
        desired: &K,
        workspace_id: Uuid,
    ) -> Result<Option<String>, ReconcileError>
    where
        K: Clone + Debug + DeserializeOwned + Serialize + k8s_openapi::Resource,
    {
        if let Some(existing) = observe_request(
            workspace_id,
            K::KIND,
            name,
            "get_metadata",
            api.get_metadata_opt(name),
        )
        .await?
        {
            self.builder
                .verify_delete_ownership(&existing.metadata, workspace_id)?;
        }
        let applied = observe_request(
            workspace_id,
            K::KIND,
            name,
            "apply",
            api.patch_metadata(
                name,
                &PatchParams::apply(FIELD_MANAGER),
                &Patch::Apply(desired),
            ),
        )
        .await?;
        Ok(applied.metadata.resource_version)
    }
}

#[derive(Clone, Copy)]
enum ConfigFields<'a> {
    Bootstrap,
    InjectedFiles(&'a InjectionMaterialization),
}

impl ConfigFields<'_> {
    fn can_recover(
        self,
        error: &ReconcileError,
        desired: &ConfigMap,
        existing: Option<&ConfigMap>,
    ) -> bool {
        let ReconcileError::Kubernetes(kube::Error::Api(status)) = error else {
            return false;
        };
        let (Some(details), Some(data)) = (&status.details, &desired.data) else {
            return false;
        };
        status.code == 409
            && !details.causes.is_empty()
            && details.causes.iter().all(|cause| {
                let Some(key) = cause.field.strip_prefix(".data.") else {
                    return false;
                };
                let Some(required) = data.get(key) else {
                    return false;
                };
                let generated = match self {
                    Self::Bootstrap => [WORKSPACE_BOOTSTRAP.0, RESTRICTED_SSH.0].contains(&key),
                    Self::InjectedFiles(inputs) => inputs.is_config_file_key(key),
                };
                cause.reason == "FieldManagerConflict"
                    && generated
                    && existing.is_none_or(|existing| {
                        existing
                            .data
                            .as_ref()
                            .and_then(|data| data.get(key))
                            .is_some_and(|current| current != required)
                    })
            })
    }
}

fn claim_labels_need_update(
    existing: &ObjectMeta,
    desired: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    desired.is_some_and(|labels| {
        labels.iter().any(|(key, value)| {
            existing
                .labels
                .as_ref()
                .and_then(|current| current.get(key))
                != Some(value)
        })
    })
}

fn preserve_rollout_defaults(generation: u64, desired: &mut StatefulSet, existing: &StatefulSet) {
    let (Some(current), Some(next)) = (&existing.spec, &mut desired.spec) else {
        return;
    };
    // A provisioning retry can precede the first StatefulSet status. Use the
    // applied template generation, not readiness, to identify the same rollout.
    let applied = current
        .template
        .metadata
        .as_ref()
        .and_then(super::workspace_generation);
    if current.replicas != Some(1) || next.replicas != Some(1) || applied != Some(generation) {
        return;
    }
    let (Some(current), Some(next)) = (&current.template.spec, &mut next.template.spec) else {
        return;
    };
    // A higher startup burst must not roll a Pod that already ran the old init.
    let previous_cpu = current
        .init_containers
        .iter()
        .flatten()
        .find(|c| c.name == SCRATCH_INIT)
        .and_then(|c| c.resources.as_ref()?.limits.as_ref()?.get("cpu"));
    if let Some(previous) = previous_cpu
        && previous.0 == SCRATCH_INIT_CPU_LIMIT
        && let Some(cpu) = next
            .init_containers
            .iter_mut()
            .flatten()
            .find(|c| c.name == SCRATCH_INIT)
            .and_then(|c| c.resources.as_mut()?.limits.as_mut()?.get_mut("cpu"))
        && cpu.0 == RESTRICTED_SSH_CPU_LIMIT
    {
        cpu.clone_from(previous);
    }
    // Keep only matching stock PID commands and the old one-second delay until
    // the next rollout. Custom commands and thresholds follow the desired probe.
    for name in ["workspace", "ssh-gateway"] {
        let previous = current
            .containers
            .iter()
            .find(|c| c.name == name)
            .and_then(|c| c.readiness_probe.as_ref());
        if let Some(previous) = previous
            && let Some(probe) = next
                .containers
                .iter_mut()
                .find(|c| c.name == name)
                .and_then(|c| c.readiness_probe.as_mut())
        {
            if previous.initial_delay_seconds == Some(1) {
                probe.initial_delay_seconds = Some(1);
            }
            preserve_legacy_pid_probe(previous, probe);
        }
    }
    if let Some(image) = current
        .containers
        .iter()
        .find(|c| c.name == "ttyd")
        .and_then(|c| c.image.as_ref())
        && let Some(ttyd) = next.containers.iter_mut().find(|c| c.name == "ttyd")
    {
        ttyd.image = Some(image.clone());
    }
}

fn preserve_claim_storage_classes(desired: &mut StatefulSet, existing: &StatefulSet) {
    let Some(desired_spec) = desired.spec.as_mut() else {
        return;
    };
    let existing_claims = existing
        .spec
        .as_ref()
        .and_then(|spec| spec.volume_claim_templates.as_ref());
    // Installation defaults apply to new claims. Preserve only the class so
    // resource changes remain effective without rolling Pods on a default change.
    for claim in desired_spec.volume_claim_templates.iter_mut().flatten() {
        if let Some(existing) = existing_claims.into_iter().flatten().find(|existing| {
            claim.metadata.name.is_some() && existing.metadata.name == claim.metadata.name
        }) && let Some(spec) = claim.spec.as_mut()
        {
            spec.storage_class_name = existing
                .spec
                .as_ref()
                .and_then(|spec| spec.storage_class_name.clone());
        }
    }
}

fn resource_quota_conflict(error: &kube::Error) -> bool {
    let kube::Error::Api(status) = error else {
        return false;
    };
    status.code == 409
        && status.reason == "Conflict"
        && status
            .details
            .as_ref()
            .is_some_and(|details| details.kind == "resourcequotas")
}

fn immutable_stateful_set_update(error: &kube::Error) -> bool {
    let kube::Error::Api(response) = error else {
        return false;
    };
    immutable_stateful_set_status(response.code, &response.reason, &response.message)
}

fn verify_unpersisted_home(
    workspace: &Workspace,
    existing: &StatefulSet,
    volume_name: &str,
    default_claim_name: &str,
) -> Result<(), ReconcileError> {
    if workspace.home_volume_binding.is_none()
        && let Some(claim) = existing
            .spec
            .as_ref()
            .and_then(|spec| spec.template.spec.as_ref())
            .and_then(|spec| spec.volumes.as_ref())
            .into_iter()
            .flatten()
            .filter(|volume| volume.name == volume_name)
            .filter_map(|volume| volume.persistent_volume_claim.as_ref())
            .find(|claim| claim.claim_name != default_claim_name)
    {
        return Err(ReconcileError::UnpersistedHomeVolumeBinding {
            claim_name: claim.claim_name.clone(),
        });
    }
    Ok(())
}

fn immutable_stateful_set_status(code: u16, reason: &str, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    code == 422
        && reason == "Invalid"
        && message.contains("updates to statefulset spec")
        && message.contains("forbidden")
}

#[cfg(test)]
mod immutable_stateful_set_tests {
    use super::{
        claim_labels_need_update, immutable_stateful_set_status, preserve_claim_storage_classes,
    };
    use k8s_openapi::api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{PersistentVolumeClaim, PersistentVolumeClaimSpec},
    };

    fn workload(class: Option<&str>, claim_name: &str) -> StatefulSet {
        StatefulSet {
            spec: Some(StatefulSetSpec {
                replicas: Some(1),
                volume_claim_templates: Some(vec![PersistentVolumeClaim {
                    metadata: kube::api::ObjectMeta {
                        name: Some(claim_name.to_owned()),
                        ..Default::default()
                    },
                    spec: Some(PersistentVolumeClaimSpec {
                        storage_class_name: class.map(str::to_owned),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn matching_claim_labels_do_not_write_during_volume_binding() {
        let desired =
            std::collections::BTreeMap::from([("owner".to_owned(), "workspace".to_owned())]);
        let mut existing = kube::api::ObjectMeta::default();
        assert!(claim_labels_need_update(&existing, Some(&desired)));
        existing.labels = Some(desired.clone());
        existing
            .labels
            .as_mut()
            .unwrap()
            .insert("scheduler".to_owned(), "extra".to_owned());
        assert!(!claim_labels_need_update(&existing, Some(&desired)));
        assert!(!claim_labels_need_update(&existing, None));
        existing
            .labels
            .as_mut()
            .unwrap()
            .insert("owner".to_owned(), "stale".to_owned());
        assert!(claim_labels_need_update(&existing, Some(&desired)));
    }

    #[test]
    fn changed_default_preserves_an_existing_home_class_and_other_updates() {
        for original in [Some("original-home"), None] {
            let existing = workload(original, "workspace-data");
            let mut desired = workload(Some("new-default"), "workspace-data");
            desired.spec.as_mut().unwrap().replicas = Some(0);
            preserve_claim_storage_classes(&mut desired, &existing);
            let spec = desired.spec.unwrap();
            assert_eq!(spec.replicas, Some(0));
            assert_eq!(
                spec.volume_claim_templates.unwrap()[0]
                    .spec
                    .as_ref()
                    .unwrap()
                    .storage_class_name
                    .as_deref(),
                original
            );
        }
    }

    #[test]
    fn newly_introduced_claim_keeps_the_new_default() {
        let existing = workload(Some("original-home"), "another-claim");
        let mut desired = workload(Some("new-default"), "workspace-data");
        preserve_claim_storage_classes(&mut desired, &existing);
        assert_eq!(
            desired.spec.unwrap().volume_claim_templates.unwrap()[0]
                .spec
                .as_ref()
                .unwrap()
                .storage_class_name
                .as_deref(),
            Some("new-default")
        );
    }

    #[test]
    fn recognizes_only_immutable_stateful_set_updates() {
        assert!(immutable_stateful_set_status(
            422,
            "Invalid",
            "StatefulSet.apps example is invalid: spec: Forbidden: updates to statefulset spec are forbidden",
        ));
        assert!(!immutable_stateful_set_status(
            422,
            "Invalid",
            "StatefulSet.apps example has an invalid selector",
        ));
        assert!(!immutable_stateful_set_status(
            409,
            "Conflict",
            "updates to statefulset spec are forbidden",
        ));
    }
}
