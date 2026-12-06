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

use super::{KubernetesCoordinator, ReconcileError, home_volume_capacity_bytes};
use crate::kubernetes::{ResolvedPlacement, STORAGE_ROLE_LABEL, workload};
use crate::{
    storage::{Database, StorageError},
    workspaces::{Workspace, WorkspaceState},
};

const NODE_TOPOLOGY: &str = "topology.topolvm.io/node";
const REPLACES_SCRATCH: &str = "workspace.memeloop.dev/scratch-fallback-from";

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
            Err(ReconcileError::ScratchFallbackBlocked(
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
        use ScratchFallbackStep::*;
        // Once a choice is durable, only its exact replacement may unblock Start.
        // A missing claim or changing evidence cannot fall through to default creation.
        let unavailable = |reason| match plan {
            Some(_) => Err(ReconcileError::ScratchFallbackBlocked(reason)),
            None => Ok(Proceed),
        };
        let Some(config) = self.scratch_fallback.as_ref() else {
            return unavailable("the fallback is no longer configured");
        };
        let primary = &self.builder.scratch_storage_class_name;
        if workspace.scratch_volume_binding.is_some()
            || primary == &config.storage_class
            || plan.is_some_and(|plan| {
                plan.primary_class != *primary || plan.storage_class != config.storage_class
            })
        {
            return unavailable("the storage choice or configuration changed");
        }

        let runtime = self.builder.runtime_names(workspace)?;
        let names = &runtime.resources;
        let namespace = workspace.runtime.namespace();
        let claims = Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), namespace);
        let scratch_name = names.scratch_pvc();
        let Some(request) = workspace
            .template
            .storage_policy
            .temporary_storage_gib
            .checked_mul(1 << 30)
        else {
            return unavailable("the temporary storage size is invalid");
        };
        if plan.is_some_and(|plan| plan.requested_bytes != request) {
            return unavailable("the requested temporary storage size changed");
        }
        let scratch = claims.get_opt(&scratch_name).await?;
        let replacement = match &scratch {
            Some(claim) => {
                self.builder
                    .verify_delete_ownership(&claim.metadata, workspace.id)?;
                if claim.metadata.deletion_timestamp.is_some() {
                    return Ok(if plan.is_some() { Wait } else { Proceed });
                }
                let replacement = plan.is_some_and(|plan| {
                    claim.metadata.uid.as_deref() != Some(plan.old_uid.as_str())
                });
                if replacement {
                    if !plan.is_some_and(|plan| recorded_replacement(claim, plan)) {
                        return unavailable(
                            "the replacement claim identity or specification changed",
                        );
                    }
                } else if !never_bound_scratch(claim, primary, request)
                    || claim.metadata.uid.is_none()
                    || claim.metadata.resource_version.is_none()
                {
                    return unavailable("the original claim no longer qualifies as unused");
                }
                replacement
            }
            None if plan.is_some() => false,
            None => return Ok(Proceed),
        };

        let sets = Api::<StatefulSet>::namespaced(self.client.clone(), namespace);
        let Some(set) = sets.get_opt(&names.stateful_set).await? else {
            return unavailable("the stopped StatefulSet is missing");
        };
        self.builder
            .verify_delete_ownership(&set.metadata, workspace.id)?;
        let Some(set_uid) = set
            .metadata
            .uid
            .as_ref()
            .filter(|_| set.metadata.deletion_timestamp.is_none())
        else {
            return unavailable("the stopped StatefulSet is terminating or has no identity");
        };
        if plan.is_some_and(|plan| set_uid != &plan.set_uid) {
            return unavailable("the stopped StatefulSet has changed");
        }
        // The Kubernetes apply can succeed even when the response or a later job
        // step fails. Replaying a completed write must not require its Pods to stop.
        let same_start_applied = replacement
            && super::observed_workspace_generation(&set, 1, true) == Some(workspace.generation);
        if !same_start_applied
            && (set.spec.as_ref().and_then(|spec| spec.replicas) != Some(0)
                || !set
                    .status
                    .as_ref()
                    .is_some_and(|status| status.replicas == 0))
        {
            return unavailable("the previous workload has not stopped");
        }

        let home_name = workspace.home_volume_binding.as_ref().map_or_else(
            || names.data_pvc_ordinal_zero(),
            |binding| binding.claim_name.clone(),
        );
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
        if mounted_claim("workspace-scratch") != Some(scratch_name.as_str())
            || match &workspace.home_volume_binding {
                Some(_) => mounted_claim(&names.data_claim_template) != Some(home_name.as_str()),
                None => {
                    mounted_claim(&names.data_claim_template).is_some()
                        || !set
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
        {
            return unavailable("the StatefulSet no longer references the original claims");
        }
        let ordinal = names.pod_ordinal_zero();
        let pods = Api::<Pod>::namespaced(self.client.clone(), namespace);
        // A terminating or out-of-band Pod can still consume the claim.
        if !same_start_applied
            && pods
                .list(&ListParams::default())
                .await?
                .items
                .iter()
                .any(|pod| {
                    pod.metadata.name.as_deref() == Some(ordinal.as_str())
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
                                    .is_some_and(|claim| {
                                        claim.claim_name == scratch_name
                                            || claim.claim_name == home_name
                                    })
                            })
                })
        {
            return unavailable("a Pod can still consume either claim");
        }

        let Some(home) = claims.get_opt(&home_name).await? else {
            return unavailable("the original Home claim is missing");
        };
        self.builder
            .verify_delete_ownership(&home.metadata, workspace.id)?;
        let Some(home_uid) = home.metadata.uid.filter(|uid| {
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
        }) else {
            return unavailable("the original Home claim is not bound or its identity changed");
        };
        let Some(home_volume) = home.spec.and_then(|spec| spec.volume_name) else {
            return unavailable("the original Home claim has no backing volume");
        };
        let volumes = Api::<PersistentVolume>::all(self.client.clone());
        let Some(volume) = volumes.get_opt(&home_volume).await? else {
            return unavailable("the original Home volume is missing");
        };
        let Some(volume_uid) = volume.metadata.uid.as_ref().filter(|_| {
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
                                && claim.name.as_deref() == Some(home_name.as_str())
                                && claim.uid.as_deref() == Some(home_uid.as_str())
                        })
                })
        }) else {
            return unavailable("the Home volume no longer matches its bound TopoLVM claim");
        };
        let Some(node) = super::storage_shrink::topolvm_node(&volume) else {
            return unavailable("the original Home volume has no single TopoLVM node");
        };
        if plan.is_some_and(|plan| {
            home_uid != plan.home_uid
                || home_volume != plan.home_volume_name
                || *volume_uid != plan.home_volume_uid
                || node != plan.node
        }) {
            return unavailable("the original Home claim, volume, or node changed");
        }
        if same_start_applied {
            return Ok(Complete(
                scratch
                    .and_then(|claim| claim.metadata.uid)
                    .expect("same Start was verified with its replacement"),
            ));
        }

        let nodes = Api::<Node>::all(self.client.clone());
        let classes = Api::<StorageClass>::all(self.client.clone());
        let (worker, preferred, fallback) = tokio::try_join!(
            nodes.get_opt(&node),
            classes.get_opt(primary),
            classes.get_opt(&config.storage_class)
        )?;
        let Some(labels) = worker
            .as_ref()
            .and_then(|worker| eligible_node_labels(worker, workspace, placement))
        else {
            return unavailable("the original Home node is no longer eligible");
        };
        if !local_class_on_node(preferred.as_ref(), labels)
            || !local_class_on_node(fallback.as_ref(), labels)
        {
            return unavailable(
                "the configured TopoLVM classes are not available on the original node",
            );
        }
        let capacities =
            Api::<CSIStorageCapacity>::namespaced(self.client.clone(), &config.capacity_namespace)
                .list(&ListParams::default())
                .await?;
        let source_capacity = class_capacity(&capacities.items, primary, labels);
        let alternate_capacity = class_capacity(&capacities.items, &config.storage_class, labels);
        let alternate_fits = alternate_capacity.is_some_and(|available| available >= request);
        let primary_insufficient = source_capacity.is_some_and(|available| available < request);

        if replacement {
            let plan = plan.expect("replacement is correlated to a durable plan");
            return if alternate_fits
                && scratch.as_ref().is_some_and(|claim| {
                    never_bound_scratch(claim, &plan.storage_class, plan.requested_bytes)
                }) {
                Ok(Complete(
                    scratch
                        .and_then(|claim| claim.metadata.uid)
                        .expect("replacement checked for a valid UID"),
                ))
            } else {
                unavailable("the replacement cannot be admitted on the original Home node")
            };
        }

        match (plan, scratch) {
            (None, Some(claim)) if primary_insufficient && alternate_fits => {
                tracing::info!(workspace_id = %workspace.id, %node, preferred = %primary,
                    fallback = %config.storage_class, request_bytes = request,
                    "selected same-node temporary storage fallback from CSI capacity");
                Ok(Checkpoint(ScratchFallbackPlan {
                    set_uid: set_uid.clone(),
                    home_uid,
                    home_volume_name: home_volume,
                    home_volume_uid: volume_uid.clone(),
                    old_uid: claim.metadata.uid.expect("validated scratch UID"),
                    requested_bytes: request,
                    node,
                    primary_class: primary.clone(),
                    storage_class: config.storage_class.clone(),
                }))
            }
            (Some(_), Some(claim)) if primary_insufficient && alternate_fits => Ok(Delete {
                uid: claim.metadata.uid.expect("validated scratch UID"),
                version: claim
                    .metadata
                    .resource_version
                    .expect("validated claim resourceVersion"),
            }),
            (Some(plan), None) if alternate_fits => {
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
            _ => unavailable("current same-node CSI capacity does not confirm the recorded choice"),
        }
    }

    pub(crate) async fn apply_scratch_fallback_step(
        &self,
        workspace: &Workspace,
        step: ScratchFallbackStep,
    ) -> Result<(), ReconcileError> {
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
                    .map(|_| ())
            }
            ScratchFallbackStep::Create(claim) => claims
                .create(&PostParams::default(), &claim)
                .await
                .map(|_| ()),
            _ => return Ok(()),
        };
        match result {
            Ok(()) => {
                tracing::info!(workspace_id = %workspace.id, generation = workspace.generation,
                    "advanced temporary storage fallback for an explicitly started workspace");
                Ok(())
            }
            Err(kube::Error::Api(error)) if matches!(error.code, 404 | 409) => Ok(()),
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
        let home_name = workspace.home_volume_binding.as_ref().map_or_else(
            || names.data_pvc_ordinal_zero(),
            |binding| binding.claim_name.clone(),
        );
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
            return Err(ReconcileError::ScratchFallbackBlocked(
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
