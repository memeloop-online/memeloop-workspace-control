use std::collections::BTreeMap;

use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{Node, PersistentVolume, PersistentVolumeClaim, Pod},
    storage::v1::{CSIStorageCapacity, StorageClass},
};
use kube::{
    Api,
    api::{DeleteParams, ListParams, PostParams, Preconditions},
};
use serde::{Deserialize, Serialize};

use super::{
    KubernetesCoordinator,
    ReconcileError::{self, ScratchFallbackBlocked},
    home_volume_capacity_bytes,
};
use crate::kubernetes::{ResolvedPlacement, STORAGE_ROLE_LABEL, workload};
use crate::kubernetes::{WorkspaceCapacitySource, WorkspaceStorageCapacity};
use crate::{
    storage::{Database, StorageError},
    workspace_runtime::WorkspaceResourceNames,
    workspaces::{Workspace, WorkspaceState},
};

const NODE_TOPOLOGY: &str = "topology.topolvm.io/node";
const REPLACES_SCRATCH: &str = "workspace.memeloop.dev/scratch-fallback-from";

impl KubernetesCoordinator {
    pub fn workspace_capacity_source(&self) -> Option<WorkspaceCapacitySource> {
        Some(WorkspaceCapacitySource {
            namespace: self.scratch_fallback.as_ref()?.capacity_namespace.clone(),
            default_class: self.builder.storage_class_name.clone(),
            by_pool: self.shared_storage_class_by_node_pool.clone(),
        })
    }
}

impl WorkspaceCapacitySource {
    pub(crate) async fn available(
        &self,
        client: &kube::Client,
        pools: Vec<crate::storage::AvailableNodePool>,
    ) -> Result<Vec<WorkspaceStorageCapacity>, kube::Error> {
        let hosts: std::collections::BTreeSet<_> = pools
            .iter()
            .flat_map(|pool| pool.nodes.iter().map(|node| node.name.as_str()))
            .collect();
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        // Placement uses hostname, not necessarily the CSI driver's node ID.
        let selector = format!(
            "kubernetes.io/hostname in ({})",
            hosts.into_iter().collect::<Vec<_>>().join(",")
        );
        let nodes = Api::<Node>::all(client.clone());
        let capacities = Api::<CSIStorageCapacity>::namespaced(client.clone(), &self.namespace);
        let node_params = ListParams::default().labels(&selector);
        let params = ListParams::default();
        let (nodes, capacities) =
            tokio::try_join!(nodes.list_metadata(&node_params), capacities.list(&params),)?;
        let mut result = Vec::new();
        for pool in pools {
            for host in pool.nodes {
                // A host override without CSI data must not inherit another class's bytes.
                let Some(class) =
                    super::local_shared_class(&self.by_pool, &pool.name, Some(&host.name))
                        .or(self.default_class.as_ref())
                else {
                    continue;
                };
                let mut matching = nodes
                    .items
                    .iter()
                    .filter(|node| node.metadata.deletion_timestamp.is_none())
                    .filter_map(|node| node.metadata.labels.as_ref())
                    .filter(|labels| labels.get("kubernetes.io/hostname") == Some(&host.name));
                if let Some(labels) = matching.next()
                    && matching.next().is_none()
                    && let Some(available_bytes) = class_capacity(&capacities.items, class, labels)
                {
                    result.push(WorkspaceStorageCapacity {
                        node_pool: pool.name.clone(),
                        node_name: host.name,
                        available_bytes,
                    });
                }
            }
        }
        Ok(result)
    }
}

#[derive(Clone)]
pub(super) struct ScratchFallback {
    pub(super) storage_class: String,
    pub(super) capacity_namespace: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ScratchFallbackPlan {
    set_uid: String,
    home_uid: String,
    home_volume_name: String,
    home_volume_uid: String,
    old_uid: String,
    requested_bytes: u64,
    node: String,
    primary_class: String,
    storage_class: String,
}

pub(crate) enum ScratchFallbackStep {
    Proceed,
    Checkpoint(ScratchFallbackPlan),
    Complete(String),
    Wait,
    Delete { uid: String, version: String },
    Create(Box<PersistentVolumeClaim>),
}

pub(crate) struct ScratchFallbackStart<'a> {
    pub(crate) database: &'a Database,
    pub(crate) plan: &'a ScratchFallbackPlan,
    pub(crate) replacement_uid: String,
}

impl ScratchFallbackStart<'_> {
    pub(super) fn verify_set(&self, set: Option<&StatefulSet>) -> Result<(), ReconcileError> {
        if set.is_some_and(|set| {
            set.metadata.uid.as_ref() == Some(&self.plan.set_uid)
                && set.metadata.resource_version.is_some()
                && set.metadata.deletion_timestamp.is_none()
        }) {
            Ok(())
        } else {
            Err(ScratchFallbackBlocked(
                "the recorded StatefulSet has changed",
            ))
        }
    }
}

impl KubernetesCoordinator {
    pub fn with_scratch_fallback(
        mut self,
        storage_class: String,
        capacity_namespace: String,
    ) -> Self {
        self.scratch_fallback = Some(ScratchFallback {
            storage_class,
            capacity_namespace,
        });
        self
    }

    pub(crate) fn scratch_fallback_enabled(&self) -> bool {
        self.scratch_fallback.is_some()
    }

    pub(crate) async fn scratch_fallback_step(
        &self,
        workspace: &Workspace,
        placement: &ResolvedPlacement,
        plan: Option<&ScratchFallbackPlan>,
    ) -> Result<ScratchFallbackStep, ReconcileError> {
        // Once a choice is durable, changing evidence cannot fall through to
        // ordinary creation of a default claim.
        match self
            .inspect_scratch_fallback(workspace, placement, plan)
            .await
        {
            Err(ScratchFallbackBlocked(_)) if plan.is_none() => Ok(ScratchFallbackStep::Proceed),
            result => result,
        }
    }

    async fn inspect_scratch_fallback(
        &self,
        workspace: &Workspace,
        placement: &ResolvedPlacement,
        plan: Option<&ScratchFallbackPlan>,
    ) -> Result<ScratchFallbackStep, ReconcileError> {
        use ScratchFallbackStep::*;
        let (config, request) = self.fallback_request(workspace, plan)?;
        let runtime = self.builder.runtime_names(workspace)?;
        let names = &runtime.resources;
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let scratch = claims.get_opt(&names.scratch_pvc()).await?;
        if let Some(claim) = &scratch {
            self.builder
                .verify_delete_ownership(&claim.metadata, workspace.id)?;
            if claim.metadata.deletion_timestamp.is_some() {
                return Ok(if plan.is_some() { Wait } else { Proceed });
            }
        }
        let primary = &self.builder.scratch_storage_class_name;
        let replacement =
            validate_scratch_fallback_claim(scratch.as_ref(), plan, primary, request)?;
        let home_name = scratch_fallback_home_name(workspace, names);
        let (set_uid, same_start_applied) = self
            .verify_scratch_fallback_workload(workspace, names, &home_name, plan, replacement)
            .await?;
        let home = self
            .verify_scratch_fallback_home(workspace, &home_name, plan)
            .await?;
        if same_start_applied {
            return Ok(Complete(
                scratch
                    .and_then(|claim| claim.metadata.uid)
                    .expect("same Start was verified with its replacement"),
            ));
        }

        let (primary_capacity, alternate_capacity) = self
            .scratch_capacity_on_node(workspace, placement, &home.node, config)
            .await?;
        let primary_insufficient = primary_capacity.is_some_and(|available| available < request);
        let alternate_fits = alternate_capacity.is_some_and(|available| available >= request);
        if let Some(plan) = plan {
            return self.resume_scratch_fallback(
                workspace,
                plan,
                scratch,
                replacement,
                (primary_insufficient, alternate_fits),
            );
        }
        if !primary_insufficient || !alternate_fits {
            return Ok(Proceed);
        }
        let old_uid = scratch
            .and_then(|claim| claim.metadata.uid)
            .expect("validated scratch UID");
        tracing::info!(workspace_id = %workspace.id, node = %home.node, preferred = %primary,
            fallback = %config.storage_class, request_bytes = request,
            "selected same-node temporary storage fallback from CSI capacity");
        Ok(Checkpoint(ScratchFallbackPlan {
            set_uid,
            home_uid: home.claim_uid,
            home_volume_name: home.volume_name,
            home_volume_uid: home.volume_uid,
            old_uid,
            requested_bytes: request,
            node: home.node,
            primary_class: primary.clone(),
            storage_class: config.storage_class.clone(),
        }))
    }

    fn fallback_request(
        &self,
        workspace: &Workspace,
        plan: Option<&ScratchFallbackPlan>,
    ) -> Result<(&ScratchFallback, u64), ReconcileError> {
        let config = self
            .scratch_fallback
            .as_ref()
            .ok_or(ScratchFallbackBlocked(
                "the fallback is no longer configured",
            ))?;
        if workspace.scratch_volume_binding.is_some()
            || self.builder.scratch_storage_class_name == config.storage_class
            || plan.is_some_and(|plan| {
                plan.primary_class != self.builder.scratch_storage_class_name
                    || plan.storage_class != config.storage_class
            })
        {
            return Err(ScratchFallbackBlocked(
                "the storage choice or configuration changed",
            ));
        }
        let request = workspace
            .template
            .storage_policy
            .temporary_storage_gib
            .checked_mul(1 << 30)
            .ok_or(ScratchFallbackBlocked(
                "the temporary storage size is invalid",
            ))?;
        if plan.is_some_and(|plan| plan.requested_bytes != request) {
            return Err(ScratchFallbackBlocked(
                "the requested temporary storage size changed",
            ));
        }
        Ok((config, request))
    }

    async fn verify_scratch_fallback_workload(
        &self,
        workspace: &Workspace,
        names: &WorkspaceResourceNames,
        home_name: &str,
        plan: Option<&ScratchFallbackPlan>,
        replacement: bool,
    ) -> Result<(String, bool), ReconcileError> {
        let namespace = workspace.runtime.namespace();
        let sets = Api::<StatefulSet>::namespaced(self.client.clone(), namespace);
        let set = sets
            .get_opt(&names.stateful_set)
            .await?
            .ok_or(ScratchFallbackBlocked("the stopped StatefulSet is missing"))?;
        self.builder
            .verify_delete_ownership(&set.metadata, workspace.id)?;
        let set_uid = set
            .metadata
            .uid
            .as_ref()
            .filter(|_| set.metadata.deletion_timestamp.is_none())
            .ok_or(ScratchFallbackBlocked(
                "the stopped StatefulSet is terminating or has no identity",
            ))?;
        if plan.is_some_and(|plan| set_uid != &plan.set_uid) {
            return Err(ScratchFallbackBlocked(
                "the stopped StatefulSet has changed",
            ));
        }
        // Replaying a same-generation apply after losing its response must not
        // require its correctly started Pods to stop.
        let same_start_applied = replacement
            && super::observed_workspace_generation(&set, 1, true) == Some(workspace.generation);
        if !same_start_applied
            && (set.spec.as_ref().and_then(|spec| spec.replicas) != Some(0)
                || !set
                    .status
                    .as_ref()
                    .is_some_and(|status| status.replicas == 0))
        {
            return Err(ScratchFallbackBlocked(
                "the previous workload has not stopped",
            ));
        }
        if !workload_uses_fallback_claims(
            &set,
            names,
            home_name,
            workspace.home_volume_binding.is_some(),
        ) {
            return Err(ScratchFallbackBlocked(
                "the StatefulSet no longer references the original claims",
            ));
        }
        if !same_start_applied {
            let pods = Api::<Pod>::namespaced(self.client.clone(), namespace);
            let ordinal = names.pod_ordinal_zero();
            let scratch_name = names.scratch_pvc();
            // Terminating or out-of-band Pods can still consume a claim.
            if pods
                .list(&ListParams::default())
                .await?
                .items
                .iter()
                .any(|pod| pod_uses_fallback_claims(pod, &ordinal, home_name, &scratch_name))
            {
                return Err(ScratchFallbackBlocked(
                    "a Pod can still consume either claim",
                ));
            }
        }
        Ok((set_uid.clone(), same_start_applied))
    }

    async fn verify_scratch_fallback_home(
        &self,
        workspace: &Workspace,
        home_name: &str,
        plan: Option<&ScratchFallbackPlan>,
    ) -> Result<ScratchFallbackHome, ReconcileError> {
        let namespace = workspace.runtime.namespace();
        let claims = Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), namespace);
        let home = claims
            .get_opt(home_name)
            .await?
            .ok_or(ScratchFallbackBlocked("the original Home claim is missing"))?;
        self.builder
            .verify_delete_ownership(&home.metadata, workspace.id)?;
        let claim_uid = home
            .metadata
            .uid
            .filter(|uid| {
                home.metadata.deletion_timestamp.is_none()
                    && home
                        .status
                        .as_ref()
                        .and_then(|status| status.phase.as_deref())
                        == Some("Bound")
                    && workspace
                        .home_volume_binding
                        .as_ref()
                        .is_none_or(|bound| bound.claim_uid == *uid)
            })
            .ok_or(ScratchFallbackBlocked(
                "the original Home claim is not bound or its identity changed",
            ))?;
        let volume_name =
            home.spec
                .and_then(|spec| spec.volume_name)
                .ok_or(ScratchFallbackBlocked(
                    "the original Home claim has no backing volume",
                ))?;
        let volumes = Api::<PersistentVolume>::all(self.client.clone());
        let volume = volumes
            .get_opt(&volume_name)
            .await?
            .ok_or(ScratchFallbackBlocked(
                "the original Home volume is missing",
            ))?;
        let volume_uid = volume
            .metadata
            .uid
            .as_ref()
            .filter(|_| bound_scratch_fallback_home(&volume, namespace, home_name, &claim_uid))
            .ok_or(ScratchFallbackBlocked(
                "the Home volume no longer matches its bound TopoLVM claim",
            ))?;
        let node = super::storage_shrink::topolvm_node(&volume).ok_or(ScratchFallbackBlocked(
            "the original Home volume has no single TopoLVM node",
        ))?;
        if plan.is_some_and(|plan| {
            claim_uid != plan.home_uid
                || volume_name != plan.home_volume_name
                || *volume_uid != plan.home_volume_uid
                || node != plan.node
        }) {
            return Err(ScratchFallbackBlocked(
                "the original Home claim, volume, or node changed",
            ));
        }
        Ok(ScratchFallbackHome {
            claim_uid,
            volume_name,
            volume_uid: volume_uid.clone(),
            node,
        })
    }

    async fn scratch_capacity_on_node(
        &self,
        workspace: &Workspace,
        placement: &ResolvedPlacement,
        node: &str,
        config: &ScratchFallback,
    ) -> Result<(Option<u64>, Option<u64>), ReconcileError> {
        let nodes = Api::<Node>::all(self.client.clone());
        let classes = Api::<StorageClass>::all(self.client.clone());
        let primary = &self.builder.scratch_storage_class_name;
        let (worker, preferred, fallback) = tokio::try_join!(
            nodes.get_opt(node),
            classes.get_opt(primary),
            classes.get_opt(&config.storage_class)
        )?;
        let labels = worker
            .as_ref()
            .and_then(|worker| eligible_node_labels(worker, workspace, placement))
            .ok_or(ScratchFallbackBlocked(
                "the original Home node is no longer eligible",
            ))?;
        if !local_class_on_node(preferred.as_ref(), labels)
            || !local_class_on_node(fallback.as_ref(), labels)
        {
            return Err(ScratchFallbackBlocked(
                "the configured TopoLVM classes are not available on the original node",
            ));
        }
        let capacities =
            Api::<CSIStorageCapacity>::namespaced(self.client.clone(), &config.capacity_namespace)
                .list(&ListParams::default())
                .await?;
        Ok((
            class_capacity(&capacities.items, primary, labels),
            class_capacity(&capacities.items, &config.storage_class, labels),
        ))
    }

    fn resume_scratch_fallback(
        &self,
        workspace: &Workspace,
        plan: &ScratchFallbackPlan,
        scratch: Option<PersistentVolumeClaim>,
        replacement: bool,
        (primary_insufficient, alternate_fits): (bool, bool),
    ) -> Result<ScratchFallbackStep, ReconcileError> {
        use ScratchFallbackStep::*;
        match scratch {
            Some(claim) if replacement => {
                if !alternate_fits
                    || !never_bound_scratch(&claim, &plan.storage_class, plan.requested_bytes)
                {
                    return Err(ScratchFallbackBlocked(
                        "the replacement cannot be admitted on the original Home node",
                    ));
                }
                Ok(Complete(
                    claim
                        .metadata
                        .uid
                        .expect("replacement checked for a valid UID"),
                ))
            }
            Some(claim) if primary_insufficient && alternate_fits => Ok(Delete {
                uid: claim.metadata.uid.expect("validated scratch UID"),
                version: claim
                    .metadata
                    .resource_version
                    .expect("validated claim resourceVersion"),
            }),
            None if alternate_fits => {
                let runtime = self.builder.runtime_names(workspace)?;
                let mut replacement = workload::scratch_claim(
                    &self.builder,
                    &runtime,
                    &self.builder.labels(workspace.id),
                    workspace,
                );
                replacement
                    .metadata
                    .annotations
                    .get_or_insert_default()
                    .insert(REPLACES_SCRATCH.to_owned(), plan.old_uid.clone());
                if let Some(spec) = &mut replacement.spec {
                    spec.storage_class_name = Some(plan.storage_class.clone());
                }
                Ok(Create(Box::new(replacement)))
            }
            _ => Err(ScratchFallbackBlocked(
                "current same-node CSI capacity does not confirm the recorded choice",
            )),
        }
    }

    pub(crate) async fn apply_scratch_fallback_step(
        &self,
        workspace: &Workspace,
        step: ScratchFallbackStep,
    ) -> Result<bool, ReconcileError> {
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let result = match step {
            ScratchFallbackStep::Delete { uid, version } => {
                let name = self
                    .builder
                    .runtime_names(workspace)?
                    .resources
                    .scratch_pvc();
                claims
                    .delete(
                        &name,
                        &DeleteParams::default().preconditions(Preconditions {
                            uid: Some(uid),
                            resource_version: Some(version),
                        }),
                    )
                    .await
                    .map(|_| false)
            }
            ScratchFallbackStep::Create(claim) => claims
                .create(&PostParams::default(), &claim)
                .await
                .map(|_| true),
            _ => return Ok(false),
        };
        match result {
            Ok(created) => {
                tracing::info!(workspace_id = %workspace.id, generation = workspace.generation,
                    "advanced temporary storage fallback for an explicitly started workspace");
                Ok(created)
            }
            Err(kube::Error::Api(error)) if matches!(error.code, 404 | 409) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

impl KubernetesCoordinator {
    pub(super) async fn verify_scratch_start(
        &self,
        intent: Option<&ScratchFallbackStart<'_>>,
        workspace: &Workspace,
    ) -> Result<(), ReconcileError> {
        let Some(intent) = intent else { return Ok(()) };
        let plan = intent.plan;
        let names = self.builder.runtime_names(workspace)?.resources;
        let home_name = scratch_fallback_home_name(workspace, &names);
        let scratch_name = names.scratch_pvc();
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let (home, scratch) =
            tokio::try_join!(claims.get_opt(&home_name), claims.get_opt(&scratch_name))?;
        if !home.as_ref().is_some_and(|home| {
            home.metadata.uid.as_ref() == Some(&plan.home_uid)
                && home.metadata.deletion_timestamp.is_none()
                && home
                    .status
                    .as_ref()
                    .and_then(|status| status.phase.as_deref())
                    == Some("Bound")
                && home
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.volume_name.as_ref())
                    == Some(&plan.home_volume_name)
        }) || !scratch.as_ref().is_some_and(|scratch| {
            scratch.metadata.uid.as_ref() == Some(&intent.replacement_uid)
                && self
                    .builder
                    .verify_delete_ownership(&scratch.metadata, workspace.id)
                    .is_ok()
                && recorded_replacement(scratch, plan)
        }) {
            return Err(ScratchFallbackBlocked(
                "the recorded Home or scratch claim changed before StatefulSet apply",
            ));
        }
        // The queue lease orders workspace jobs, not API acceptance. A Stop
        // observed by this last DB read cancels this step. A Stop accepted
        // afterward reconciles replicas to zero through the normal queue.
        match intent.database.get_workspace(workspace.id).await {
            Ok(current)
                if current.generation == workspace.generation
                    && current.state == WorkspaceState::Starting =>
            {
                Ok(())
            }
            Ok(_) | Err(StorageError::WorkspaceNotFound) => {
                Err(ReconcileError::ScratchFallbackSuperseded)
            }
            Err(error) => Err(ReconcileError::ScratchFallbackIntent(error)),
        }
    }
}

struct ScratchFallbackHome {
    claim_uid: String,
    volume_name: String,
    volume_uid: String,
    node: String,
}

fn scratch_fallback_home_name(workspace: &Workspace, names: &WorkspaceResourceNames) -> String {
    workspace.home_volume_binding.as_ref().map_or_else(
        || names.data_pvc_ordinal_zero(),
        |binding| binding.claim_name.clone(),
    )
}

fn validate_scratch_fallback_claim(
    claim: Option<&PersistentVolumeClaim>,
    plan: Option<&ScratchFallbackPlan>,
    primary: &str,
    request: u64,
) -> Result<bool, ReconcileError> {
    let Some(claim) = claim else {
        return if plan.is_some() {
            Ok(false)
        } else {
            Err(ScratchFallbackBlocked(
                "the original scratch claim is absent",
            ))
        };
    };
    if let Some(plan) =
        plan.filter(|plan| claim.metadata.uid.as_deref() != Some(plan.old_uid.as_str()))
    {
        if !recorded_replacement(claim, plan) {
            return Err(ScratchFallbackBlocked(
                "the replacement claim identity or specification changed",
            ));
        }
        return Ok(true);
    }
    if !never_bound_scratch(claim, primary, request)
        || claim.metadata.uid.is_none()
        || claim.metadata.resource_version.is_none()
    {
        return Err(ScratchFallbackBlocked(
            "the original claim no longer qualifies as unused",
        ));
    }
    Ok(false)
}

fn workload_uses_fallback_claims(
    set: &StatefulSet,
    names: &WorkspaceResourceNames,
    home_name: &str,
    explicit_home: bool,
) -> bool {
    let mounted_claim = |volume_name: &str| {
        set.spec
            .as_ref()?
            .template
            .spec
            .as_ref()?
            .volumes
            .as_ref()?
            .iter()
            .find(|volume| volume.name == volume_name)?
            .persistent_volume_claim
            .as_ref()
            .map(|claim| claim.claim_name.as_str())
    };
    mounted_claim("workspace-scratch") == Some(names.scratch_pvc().as_str())
        && if explicit_home {
            mounted_claim(&names.data_claim_template) == Some(home_name)
        } else {
            mounted_claim(&names.data_claim_template).is_none()
                && set
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.volume_claim_templates.as_ref())
                    .is_some_and(|templates| {
                        templates.iter().any(|claim| {
                            claim.metadata.name.as_deref()
                                == Some(names.data_claim_template.as_str())
                        })
                    })
        }
}

fn pod_uses_fallback_claims(pod: &Pod, ordinal: &str, home: &str, scratch: &str) -> bool {
    pod.metadata.name.as_deref() == Some(ordinal)
        || pod
            .spec
            .as_ref()
            .and_then(|spec| spec.volumes.as_ref())
            .into_iter()
            .flatten()
            .any(|volume| {
                volume
                    .persistent_volume_claim
                    .as_ref()
                    .is_some_and(|claim| claim.claim_name == scratch || claim.claim_name == home)
            })
}

fn bound_scratch_fallback_home(
    volume: &PersistentVolume,
    namespace: &str,
    home_name: &str,
    home_uid: &str,
) -> bool {
    volume.metadata.deletion_timestamp.is_none()
        && volume
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            == Some("Bound")
        && volume.spec.as_ref().is_some_and(|spec| {
            spec.csi
                .as_ref()
                .is_some_and(|csi| csi.driver == "topolvm.io")
                && spec.claim_ref.as_ref().is_some_and(|claim| {
                    claim.namespace.as_deref() == Some(namespace)
                        && claim.name.as_deref() == Some(home_name)
                        && claim.uid.as_deref() == Some(home_uid)
                })
        })
}

fn requested_scratch(claim: &PersistentVolumeClaim, class: &str, request: u64) -> bool {
    claim
        .metadata
        .owner_references
        .as_ref()
        .is_none_or(Vec::is_empty)
        && claim
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(STORAGE_ROLE_LABEL))
            .map(String::as_str)
            == Some("temporary")
        && claim.spec.as_ref().is_some_and(|spec| {
            spec.storage_class_name.as_deref() == Some(class)
                && spec.selector.is_none()
                && spec.data_source.is_none()
                && spec.data_source_ref.is_none()
                && spec
                    .resources
                    .as_ref()
                    .and_then(|resources| resources.requests.as_ref())
                    .and_then(|values| values.get("storage"))
                    .and_then(|storage| home_volume_capacity_bytes(&storage.0))
                    == Some(request)
        })
}

fn recorded_replacement(claim: &PersistentVolumeClaim, plan: &ScratchFallbackPlan) -> bool {
    claim
        .metadata
        .uid
        .as_deref()
        .is_some_and(|uid| uid != plan.old_uid)
        && claim.metadata.deletion_timestamp.is_none()
        && claim
            .metadata
            .annotations
            .as_ref()
            .and_then(|value| value.get(REPLACES_SCRATCH))
            == Some(&plan.old_uid)
        && requested_scratch(claim, &plan.storage_class, plan.requested_bytes)
}

fn never_bound_scratch(claim: &PersistentVolumeClaim, class: &str, request: u64) -> bool {
    requested_scratch(claim, class, request)
        && claim
            .metadata
            .annotations
            .as_ref()
            .is_none_or(|annotations| {
                [
                    "volume.kubernetes.io/selected-node",
                    "pv.kubernetes.io/bind-completed",
                    "pv.kubernetes.io/bound-by-controller",
                ]
                .iter()
                .all(|key| !annotations.contains_key(*key))
            })
        && claim
            .spec
            .as_ref()
            .is_some_and(|spec| spec.volume_name.is_none())
        && claim.status.as_ref().is_some_and(|status| {
            status.phase.as_deref() == Some("Pending") && status.capacity.is_none()
        })
}

fn eligible_node_labels<'a>(
    node: &'a Node,
    workspace: &Workspace,
    placement: &ResolvedPlacement,
) -> Option<&'a BTreeMap<String, String>> {
    let labels = node.metadata.labels.as_ref()?;
    let host = labels.get("kubernetes.io/hostname")?;
    (node.metadata.deletion_timestamp.is_none()
        && labels.get(NODE_TOPOLOGY) == node.metadata.name.as_ref()
        && (placement.required_hosts.is_empty() || placement.required_hosts.contains(host))
        && workspace.node_name.as_ref().map_or_else(
            || !workspace.template.automatic_excluded_hosts.contains(host),
            |chosen| chosen == host,
        )
        && placement
            .selector
            .iter()
            .all(|(key, value)| labels.get(key) == Some(value))
        && node
            .spec
            .as_ref()
            .is_some_and(|spec| spec.unschedulable != Some(true))
        && node
            .status
            .as_ref()
            .and_then(|status| status.conditions.as_ref())
            .is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|c| c.type_ == "Ready" && c.status == "True")
            }))
    .then_some(labels)
}

fn local_class_on_node(class: Option<&StorageClass>, labels: &BTreeMap<String, String>) -> bool {
    class.is_some_and(|class| {
        class.provisioner == "topolvm.io"
            && class.volume_binding_mode.as_deref() == Some("WaitForFirstConsumer")
            && class.allowed_topologies.as_ref().is_none_or(|terms| {
                terms.is_empty()
                    || terms.iter().any(|term| {
                        term.match_label_expressions
                            .as_ref()
                            .filter(|items| !items.is_empty())
                            .is_some_and(|items| {
                                items.iter().all(|item| {
                                    labels
                                        .get(&item.key)
                                        .is_some_and(|value| item.values.contains(value))
                                })
                            })
                    })
            })
    })
}

fn class_capacity(
    capacities: &[CSIStorageCapacity],
    class: &str,
    labels: &BTreeMap<String, String>,
) -> Option<u64> {
    // Multiple records matching one node and class can disagree during a rollout;
    // none is authoritative enough to replace a claim.
    let mut matching = capacities.iter().filter(|capacity| {
        capacity.storage_class_name == class
            && capacity.metadata.deletion_timestamp.is_none()
            && capacity
                .node_topology
                .as_ref()
                .and_then(|topology| topology.match_labels.as_ref())
                .is_some_and(|matches| {
                    matches.contains_key(NODE_TOPOLOGY)
                        && matches
                            .iter()
                            .all(|(key, value)| labels.get(key) == Some(value))
                })
    });
    let capacity = matching.next()?;
    if matching.next().is_some()
        || capacity
            .node_topology
            .as_ref()?
            .match_expressions
            .as_ref()
            .is_some_and(|expressions| !expressions.is_empty())
    {
        return None;
    }
    let available = home_volume_capacity_bytes(&capacity.capacity.as_ref()?.0)?;
    match &capacity.maximum_volume_size {
        Some(limit) => Some(available.min(home_volume_capacity_bytes(&limit.0)?)),
        None => Some(available),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn capacity_is_specific_to_the_node_and_the_single_volume() {
        let record = |node: &str, class: &str, capacity: &str, max: &str| {
            serde_json::from_value::<CSIStorageCapacity>(json!({
                "metadata": {"name": format!("{node}-{class}")},
                "storageClassName": class,
                "nodeTopology": {"matchLabels": {(NODE_TOPOLOGY): node}},
                "capacity": capacity,
                "maximumVolumeSize": max,
            }))
            .unwrap()
        };
        let records = [
            record("haixia", "scratch-thin", "9Gi", "9Gi"),
            record("haixia", "scratch-in-place", "50172Mi", "50172Mi"),
            record("chenhouse", "scratch-thin", "42Gi", "42Gi"),
            record("haixia", "small-contiguous", "42Gi", "8Gi"),
        ];
        let labels = BTreeMap::from([(NODE_TOPOLOGY.to_owned(), "haixia".to_owned())]);
        assert_eq!(
            class_capacity(&records, "scratch-thin", &labels),
            Some(9 << 30)
        );
        assert!(class_capacity(&records, "scratch-in-place", &labels).unwrap() >= 10 << 30);
        assert_eq!(
            class_capacity(&records, "small-contiguous", &labels),
            Some(8 << 30)
        );
        assert_eq!(class_capacity(&records, "not-reported", &labels), None);
        let conflicting = [
            record("haixia", "scratch-in-place", "1Gi", "1Gi"),
            record("haixia", "scratch-in-place", "20Gi", "20Gi"),
        ];
        assert_eq!(
            class_capacity(&conflicting, "scratch-in-place", &labels),
            None
        );
    }

    #[test]
    fn a_new_uid_needs_the_recorded_replacement_class_role_size_and_lineage() {
        let plan = ScratchFallbackPlan {
            set_uid: "existing-set".into(),
            home_uid: "original-home".into(),
            home_volume_name: "original-pv-name".into(),
            home_volume_uid: "original-pv-uid".into(),
            old_uid: "deleted-scratch".into(),
            requested_bytes: 10 << 30,
            node: "haixia".into(),
            primary_class: "scratch-thin".into(),
            storage_class: "scratch-in-place".into(),
        };
        let fixture = json!({
            "metadata": {
                "uid": "new-scratch",
                "labels": {(STORAGE_ROLE_LABEL): "temporary"},
                "annotations": {(REPLACES_SCRATCH): "deleted-scratch"},
            },
            "spec": {
                "storageClassName": "scratch-in-place",
                "resources": {"requests": {"storage": "10Gi"}}
            },
            "status": {"phase": "Pending"}
        });
        let recorded = |value: serde_json::Value| {
            recorded_replacement(&serde_json::from_value(value).unwrap(), &plan)
        };
        assert!(recorded(fixture.clone()));
        for (path, replacement) in [
            ("/metadata/uid", "deleted-scratch"),
            (
                "/metadata/labels/workspace.memeloop.dev~1storage-role",
                "home",
            ),
            (
                "/metadata/annotations/workspace.memeloop.dev~1scratch-fallback-from",
                "unrelated",
            ),
            ("/spec/storageClassName", "scratch-thin"),
            ("/spec/resources/requests/storage", "11Gi"),
        ] {
            let mut altered = fixture.clone();
            *altered.pointer_mut(path).unwrap() = json!(replacement);
            assert!(!recorded(altered), "{path}");
        }
    }

    #[test]
    fn never_replace_scratch_that_was_selected_bound_or_not_using_default() {
        let mut fixture = json!({
            "metadata": {
                "namespace": "workspace",
                "labels": {(STORAGE_ROLE_LABEL): "temporary"}
            },
            "spec": {
                "storageClassName": "scratch-thin",
                "resources": {"requests": {"storage": "10Gi"}}
            },
            "status": {"phase": "Pending"}
        });
        let allowed = |fixture: &serde_json::Value| {
            never_bound_scratch(
                &serde_json::from_value(fixture.clone()).unwrap(),
                "scratch-thin",
                10 << 30,
            )
        };
        assert!(allowed(&fixture));
        fixture["metadata"]["annotations"] =
            json!({"volume.kubernetes.io/selected-node": "haixia"});
        assert!(!allowed(&fixture));
        fixture["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("annotations");
        fixture["spec"]["volumeName"] = json!("original-data");
        assert!(!allowed(&fixture));
        fixture["spec"]
            .as_object_mut()
            .unwrap()
            .remove("volumeName");
        fixture["spec"]["storageClassName"] = json!("manually-chosen");
        assert!(!allowed(&fixture));
    }
}
