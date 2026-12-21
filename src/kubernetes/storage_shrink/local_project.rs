//! An existing local PV is never provisioned, written as a block device or
//! reclaimed by the move controller. Its immutable identity lives in the request.
use super::*;
use crate::storage::LocalProjectTarget;

impl KubernetesCoordinator {
    pub(crate) async fn adopt_project_target(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), MoveError> {
        let target = operation
            .request
            .local_project()
            .ok_or("missing local project")?;
        let capacity_gib = operation
            .request
            .home_gib
            .ok_or("missing shared capacity")?;
        let binding = WorkspaceHomeVolumeBinding {
            namespace: workspace.runtime.namespace().to_owned(),
            claim_name: target.claim_name.clone(),
            claim_uid: target.claim_uid.clone(),
            capacity_gib,
        };
        for volume in [&mut operation.home, &mut operation.temporary] {
            volume.destination = Some(binding.clone());
            volume.target_gib = Some(capacity_gib);
        }
        self.observe_project_target(workspace, operation).await
    }

    pub(crate) async fn observe_project_target(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<(), MoveError> {
        operation.validate_project_bindings().map_err(safe_error)?;
        let target = operation
            .request
            .local_project()
            .ok_or("missing local project")?;
        let binding = operation
            .home
            .destination
            .as_ref()
            .ok_or("missing shared claim")?;
        let claim = self.observe_shrink_claim(workspace, binding, true).await?;
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(&target.pv_name)
            .await
            .map_err(MoveError::Observe)?;
        validate_local_pair(
            &claim,
            &pv,
            target,
            binding,
            move_controller::move_target_node(operation)?,
        )?;
        // Before stopping, reject a target still mounted by e.g. a staging Pod.
        // During delta only the two pinned importer Pods may mount the claim.
        let pods = Api::<Pod>::namespaced(self.client.clone(), &binding.namespace)
            .list(&ListParams::default())
            .await
            .map_err(MoveError::Observe)?;
        for pod in pods.items {
            let Some(spec) = &pod.spec else { continue };
            if !spec.volumes.iter().flatten().any(|v| {
                v.persistent_volume_claim
                    .as_ref()
                    .is_some_and(|c| c.claim_name == binding.claim_name)
            }) {
                continue;
            }
            let pinned_importer = move_manifests::DeltaVolume::ALL.into_iter().any(|role| {
                let name = role.resource_name(operation, move_manifests::Side::Import);
                pod.metadata.name.as_ref() == Some(&name)
                    && operation
                        .helper_pod_uids
                        .get(&name)
                        .is_some_and(|uid| pod.metadata.uid.as_ref() == Some(uid))
            });
            let allowed = match operation.phase {
                crate::storage::StorageShrinkPhase::Queued => {
                    let name = project_ids::probe_name(operation, true);
                    pod.metadata.name.as_ref() == Some(&name)
                        && operation
                            .helper_pod_uids
                            .get(&name)
                            .is_some_and(|uid| pod.metadata.uid.as_ref() == Some(uid))
                }
                crate::storage::StorageShrinkPhase::Copying => pinned_importer,
                _ => false,
            };
            if !allowed || spec.host_users != Some(false) {
                return Err("shared project claim has an unexpected consumer".into());
            }
        }
        Ok(())
    }
}

fn validate_local_pair(
    claim: &PersistentVolumeClaim,
    pv: &PersistentVolume,
    target: &LocalProjectTarget,
    binding: &WorkspaceHomeVolumeBinding,
    node: &str,
) -> Result<(), String> {
    let pvc = claim.spec.as_ref().ok_or("missing shared claim spec")?;
    let spec = pv.spec.as_ref().ok_or("missing local PV spec")?;
    let local = spec.local.as_ref().ok_or("target is not a local PV")?;
    let capacity = spec
        .capacity
        .as_ref()
        .and_then(|quantities| quantities.get("storage"))
        .and_then(|quantity| home_volume_capacity_bytes(&quantity.0))
        .ok_or("shared PV capacity is missing or invalid")?;
    let reference = spec
        .claim_ref
        .as_ref()
        .ok_or("local PV has no claim reference")?;
    let terms = &spec
        .node_affinity
        .as_ref()
        .and_then(|a| a.required.as_ref())
        .ok_or("local PV requires node affinity")?
        .node_selector_terms;
    if binding.capacity_gib.checked_mul(1 << 30) != Some(capacity)
        || claim.metadata.uid.as_ref() != Some(&target.claim_uid)
        || claim.metadata.name.as_ref() != Some(&target.claim_name)
        || claim
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| !owners.is_empty())
        || pvc.volume_name.as_ref() != Some(&target.pv_name)
        || pvc.storage_class_name.as_deref().unwrap_or_default()
            != spec.storage_class_name.as_deref().unwrap_or_default()
        || pv.metadata.uid.as_ref() != Some(&target.pv_uid)
        || pv.metadata.name.as_ref() != Some(&target.pv_name)
        || pv.metadata.deletion_timestamp.is_some()
        || pv
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| !owners.is_empty())
        || pv.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Bound")
        || spec.persistent_volume_reclaim_policy.as_deref() != Some("Retain")
        || spec
            .volume_mode
            .as_deref()
            .is_some_and(|mode| mode != "Filesystem")
        || spec.csi.is_some()
        || local.path != target.path
        || local.fs_type.as_deref().is_some_and(|fs| fs != "ext4")
        || reference.uid.as_ref() != Some(&target.claim_uid)
        || reference.name.as_ref() != Some(&target.claim_name)
        || reference.namespace.as_ref() != Some(&binding.namespace)
        || terms.is_empty()
        || !terms.iter().all(|term| {
            term.match_expressions.iter().flatten().any(|r| {
                r.key == "kubernetes.io/hostname"
                    && r.operator == "In"
                    && matches!(r.values.as_deref(), Some([value]) if value == node)
            })
        })
    {
        return Err("local project PV/PVC identity, retention, path or node changed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_target_is_bound_retained_and_pinned_in_every_affinity_term() {
        let target = LocalProjectTarget {
            source_home_uid: "h".into(),
            source_temporary_uid: "t".into(),
            claim_name: "shared".into(),
            claim_uid: "c".into(),
            pv_name: "local".into(),
            pv_uid: "p".into(),
            path: "/projects/a".into(),
        };
        let binding = WorkspaceHomeVolumeBinding {
            namespace: "tenant".into(),
            claim_name: "shared".into(),
            claim_uid: "c".into(),
            capacity_gib: 20,
        };
        let claim = serde_json::from_value(json!({
            "metadata":{"name":"shared","uid":"c"}, "spec":{"volumeName":"local"}
        }))
        .unwrap();
        let pv = json!({
            "metadata":{"name":"local","uid":"p"}, "status":{"phase":"Bound"},
            "spec":{
                "local":{"path":"/projects/a"}, "persistentVolumeReclaimPolicy":"Retain",
                "capacity":{"storage":"20480Mi"},
                "claimRef":{"namespace":"tenant","name":"shared","uid":"c"},
                "nodeAffinity":{"required":{"nodeSelectorTerms":[{"matchExpressions":[
                    {"key":"kubernetes.io/hostname","operator":"In","values":["east"]}
                ]}]}}
            }
        });
        let valid = |value| {
            validate_local_pair(
                &claim,
                &serde_json::from_value(value).unwrap(),
                &target,
                &binding,
                "east",
            )
            .is_ok()
        };
        assert!(valid(pv.clone()));
        for (pointer, value) in [
            ("/metadata/uid", "other"),
            ("/spec/capacity/storage", "19Gi"),
            ("/spec/capacity/storage", "21Gi"),
            ("/spec/claimRef/uid", "other"),
            ("/spec/local/path", "/projects/b"),
            ("/spec/persistentVolumeReclaimPolicy", "Delete"),
            (
                "/spec/nodeAffinity/required/nodeSelectorTerms/0/matchExpressions/0/values/0",
                "west",
            ),
        ] {
            let mut changed = pv.clone();
            *changed.pointer_mut(pointer).unwrap() = json!(value);
            assert!(!valid(changed));
        }
        let mut changed = pv;
        changed["spec"]["nodeAffinity"]["required"]["nodeSelectorTerms"]
            .as_array_mut()
            .unwrap()
            .push(json!({}));
        assert!(!valid(changed));
    }
}
