//! An existing local PV is never provisioned, written as a block device or
//! reclaimed by the move controller. Its immutable identity lives in the request.
use super::*;
use crate::storage::{LocalProjectSource, LocalProjectTarget};

const LOCAL_PROJECT_FS_TYPES: [&str; 2] = ["ext4", "xfs"];

fn validate_local_filesystem(fs_type: Option<&str>) -> Result<(), String> {
    // Kubernetes defaults an omitted local PV fsType to ext4.
    match fs_type {
        None => Ok(()),
        Some(fs_type) if LOCAL_PROJECT_FS_TYPES.contains(&fs_type) => Ok(()),
        Some(fs_type) => Err(format!(
            "local project PV filesystem must be ext4 or xfs, found {fs_type}"
        )),
    }
}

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
        self.check_project_target(workspace, operation, None)
            .await?;
        Ok(())
    }

    pub(super) async fn check_project_target(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        recovery: Option<(&StorageShrinkOperation, &str)>,
    ) -> Result<BTreeMap<String, String>, MoveError> {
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
            &binding.namespace,
            binding.capacity_gib * (1 << 30),
            move_discovery::move_target_node(operation)?,
        )?;
        // A staging Pod must relinquish the claim before either rsync pass.
        let pods = Api::<Pod>::namespaced(self.client.clone(), &binding.namespace)
            .list(&ListParams::default())
            .await
            .map_err(MoveError::Observe)?;
        self.check_project_consumers(workspace, operation, recovery, pods.items)
            .await
    }

    pub(super) async fn check_project_consumers(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        recovery: Option<(&StorageShrinkOperation, &str)>,
        pods: Vec<Pod>,
    ) -> Result<BTreeMap<String, String>, MoveError> {
        let binding = operation
            .home
            .destination
            .as_ref()
            .ok_or("missing shared claim")?;
        let mut recovered = BTreeMap::new();
        for pod in pods {
            if !pod_claim_names(&pod).any(|name| name == binding.claim_name) {
                continue;
            }
            if project_consumer_allowed(operation, &pod) {
                continue;
            }
            let (seed, image) = recovery
                .filter(|_| active_project_seed(operation))
                .ok_or("shared project claim has an unexpected consumer")?;
            self.recover_seed_importer(workspace, seed, image, pod, &mut recovered)
                .await?;
        }
        Ok(recovered)
    }
}

fn active_project_seed(op: &StorageShrinkOperation) -> bool {
    op.phase == crate::storage::StorageShrinkPhase::Queued
        && op.resume
        && op.project_idmap_max.is_some()
        && op.has_project_seed_clones()
        && !op.move_seed_complete
}

pub(super) fn project_consumer_allowed(op: &StorageShrinkOperation, pod: &Pod) -> bool {
    use crate::storage::StorageShrinkPhase::{Copying, Queued};
    if pod.spec.as_ref().and_then(|s| s.host_users) != Some(false) {
        return false;
    }
    let pinned = |name: String| {
        pod.metadata.name.as_ref() == Some(&name)
            && op
                .helper_pod_uids
                .get(&name)
                .is_some_and(|uid| pod.metadata.uid.as_ref() == Some(uid))
    };
    if op.phase == Queued && op.project_idmap_max.is_none() {
        return pinned(project_ids::probe_name(op, true));
    }
    (op.phase == Copying || active_project_seed(op))
        && move_manifests::DeltaVolume::ALL
            .into_iter()
            .any(|role| pinned(role.resource_name(op, move_manifests::Side::Import)))
}

pub(super) fn validate_local_pair(
    claim: &PersistentVolumeClaim,
    pv: &PersistentVolume,
    target: &LocalProjectTarget,
    namespace: &str,
    capacity_bytes: u64,
    node: &str,
) -> Result<(), String> {
    if claim.metadata.uid.as_ref() != Some(&target.claim_uid)
        || claim.metadata.name.as_ref() != Some(&target.claim_name)
        || pv.metadata.uid.as_ref() != Some(&target.pv_uid)
        || pv.metadata.name.as_ref() != Some(&target.pv_name)
        || pv
            .spec
            .as_ref()
            .and_then(|s| s.local.as_ref())
            .map(|l| &l.path)
            != Some(&target.path)
    {
        return Err("local project PV/PVC identity or path changed".into());
    }
    if validate_bound_project(claim, pv, namespace, capacity_bytes)? != node {
        return Err("local project target node changed".into());
    }
    Ok(())
}

pub(super) fn source_identity(
    binding: &WorkspaceHomeVolumeBinding,
    claim: &PersistentVolumeClaim,
    pv: &PersistentVolume,
) -> Result<LocalProjectSource, String> {
    let spec = pv.spec.as_ref().ok_or("missing source PV spec")?;
    let local = spec.local.as_ref().ok_or("source is not a local PV")?;
    if claim.metadata.name.as_ref() != Some(&binding.claim_name)
        || claim.metadata.uid.as_ref() != Some(&binding.claim_uid)
        || !local.path.starts_with('/')
        || local
            .path
            .split('/')
            .skip(1)
            .any(|p| matches!(p, "" | "." | ".."))
    {
        return Err("invalid local project source binding or path".into());
    }
    let node = validate_bound_project(
        claim,
        pv,
        &binding.namespace,
        binding.capacity_gib * (1 << 30),
    )?;
    Ok(LocalProjectSource {
        pv_name: pv
            .metadata
            .name
            .clone()
            .ok_or("source PV name is missing")?,
        pv_uid: pv.metadata.uid.clone().ok_or("source PV UID is missing")?,
        path: local.path.clone(),
        node,
        fs_type: local.fs_type.clone(),
        storage_class: spec.storage_class_name.clone(),
    })
}

fn validate_bound_project(
    claim: &PersistentVolumeClaim,
    pv: &PersistentVolume,
    namespace: &str,
    capacity_bytes: u64,
) -> Result<String, String> {
    let pvc = claim.spec.as_ref().ok_or("missing shared claim spec")?;
    let spec = pv.spec.as_ref().ok_or("missing local PV spec")?;
    let local = spec.local.as_ref().ok_or("target is not a local PV")?;
    validate_local_filesystem(local.fs_type.as_deref())?;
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
    if capacity != capacity_bytes
        || claim.metadata.deletion_timestamp.is_some()
        || claim
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| !owners.is_empty())
        || pvc.volume_name != pv.metadata.name
        || pvc.storage_class_name.as_deref().unwrap_or_default()
            != spec.storage_class_name.as_deref().unwrap_or_default()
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
        || reference.uid != claim.metadata.uid
        || reference.name != claim.metadata.name
        || reference.namespace.as_deref() != Some(namespace)
    {
        return Err("local project PV/PVC identity, retention, path or node changed".into());
    }
    move_discovery::pinned_node(pv, "kubernetes.io/hostname")
        .ok_or_else(|| "local project PV must be pinned to one node".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_pair_fixture() -> (LocalProjectTarget, PersistentVolumeClaim, serde_json::Value) {
        let target = LocalProjectTarget {
            source_home_uid: "h".into(),
            source_temporary_uid: Some("t".into()),
            discard_temporary: false,
            claim_name: "shared".into(),
            claim_uid: "c".into(),
            pv_name: "local".into(),
            pv_uid: "p".into(),
            path: "/projects/a".into(),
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
        (target, claim, pv)
    }

    fn validate(
        target: &LocalProjectTarget,
        claim: &PersistentVolumeClaim,
        pv: serde_json::Value,
    ) -> Result<(), String> {
        validate_local_pair(
            claim,
            &serde_json::from_value(pv).unwrap(),
            target,
            "tenant",
            20 << 30,
            "east",
        )
    }

    #[test]
    fn local_target_is_bound_retained_and_pinned_in_every_affinity_term() {
        let (target, claim, pv) = local_pair_fixture();
        let valid = |value| validate(&target, &claim, value).is_ok();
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

    #[test]
    fn local_target_accepts_ext4_and_xfs_and_rejects_unsupported_filesystems() {
        let (target, claim, pv) = local_pair_fixture();
        for fs_type in [None, Some("ext4"), Some("xfs")] {
            let mut accepted = pv.clone();
            if let Some(fs_type) = fs_type {
                accepted["spec"]["local"]["fsType"] = json!(fs_type);
            }
            validate(&target, &claim, accepted).unwrap();
        }
        for fs_type in ["", "btrfs", "tmpfs", "EXT4"] {
            let mut rejected = pv.clone();
            rejected["spec"]["local"]["fsType"] = json!(fs_type);
            assert_eq!(
                validate(&target, &claim, rejected).unwrap_err(),
                format!("local project PV filesystem must be ext4 or xfs, found {fs_type}")
            );
        }
    }
}
