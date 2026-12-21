//! Pre-stop ownership check. The source sees native IDs but never writes.
//! Only the isolated probe can write, and only to unnamed inodes.
use super::*;

pub(super) const GUARD: &str = include_str!("project_ids.py");

pub(super) fn probe_name(op: &StorageShrinkOperation, target: bool) -> String {
    let side = if target { "target" } else { "source" };
    format!("move-{}-ids-{side}", op.id.simple())
}

impl KubernetesCoordinator {
    pub(crate) async fn preflight_project_ids(
        &self,
        workspace: &Workspace,
        op: &mut StorageShrinkOperation,
    ) -> Result<Option<u32>, MoveError> {
        let source = self.storage_move_source_node(workspace, op).await?;
        self.observe_project_target(workspace, op).await?;
        let target = move_controller::move_target_node(op)?.to_owned();
        let image = storage_shrink_image().map_err(safe_error)?;
        let mut labels = self.builder.labels(workspace.id);
        labels.insert(COMPONENT_LABEL.into(), "storage-shrink".into());
        labels.insert(OPERATION_LABEL.into(), op.id.to_string());
        self.ensure_helper_policy(workspace, op, &labels).await?;
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let mut results = [None, None];
        for (index, node) in [source, target].into_iter().enumerate() {
            let importing = index == 1;
            let name = probe_name(op, importing);
            let desired = probe_pod(
                op,
                ObjectMeta {
                    name: Some(name.clone()),
                    namespace: Some(workspace.runtime.namespace().into()),
                    labels: Some(labels.clone()),
                    ..Default::default()
                },
                importing,
                &node,
                &image,
            )?;
            let pod = match pods.get_opt(&name).await.map_err(MoveError::Observe)? {
                Some(pod) => pod,
                None if op.helper_pod_uids.contains_key(&name) => {
                    return Err("project ID probe disappeared".into());
                }
                None => pods
                    .create(&PostParams::default(), &desired)
                    .await
                    .map_err(MoveError::Write)?,
            };
            self.validate_shrink_helper_pod(workspace, op, &pod, &desired)
                .await?;
            let uid = pod
                .metadata
                .uid
                .as_ref()
                .ok_or("project ID probe missing UID")?;
            if op
                .helper_pod_uids
                .entry(name)
                .or_insert_with(|| uid.clone())
                != uid
                || pod
                    .spec
                    .as_ref()
                    .and_then(|s| s.node_name.as_ref())
                    .is_some_and(|actual| actual != &node)
            {
                return Err("project ID probe identity changed".into());
            }
            let Some(status) = pod.status else { continue };
            let terminated = status
                .container_statuses
                .iter()
                .flatten()
                .find(|c| c.name == "migrate")
                .and_then(|c| c.state.as_ref()?.terminated.as_ref());
            match status.phase.as_deref() {
                Some("Failed") if terminated.is_some_and(|t| t.exit_code == 77) => {
                    let side = if importing { "target" } else { "source" };
                    return Err(format!("permission denied during {side} project ID probe").into());
                }
                Some("Failed") => return Err("project ID probe failed; check source readability, idmapped local mounts and quota headroom".into()),
                Some("Succeeded") => {
                    let value = terminated
                        .filter(|t| t.exit_code == 0)
                        .and_then(|t| t.message.as_deref())
                        .and_then(|s| s.parse::<u32>().ok())
                        .ok_or("missing project ID probe evidence")?;
                    results[index] = Some(value);
                }
                _ => {}
            }
        }
        let [Some(required), Some(mapped)] = results else {
            return Ok(None);
        };
        verified_limit(required, mapped).map(Some)
    }
}

fn verified_limit(required: u32, mapped: u32) -> Result<u32, MoveError> {
    if mapped < required.max(65535) {
        return Err(format!(
            "source requires numeric UID/GID {required}; target pod maps only through {mapped}"
        )
        .into());
    }
    Ok(mapped)
}

fn probe_pod(
    op: &StorageShrinkOperation,
    metadata: ObjectMeta,
    target: bool,
    node: &str,
    image: &str,
) -> Result<Pod, String> {
    let home = op.home.source.as_ref().ok_or("missing Home source")?;
    let mut pod = migration_pod(op, metadata, ShrinkPodStage::Preflight, home, None, image)?;
    let spec = pod.spec.as_mut().ok_or("missing probe spec")?;
    spec.host_users = Some(!target);
    let mut selector = if target {
        op.move_node_selector.clone()
    } else {
        BTreeMap::new()
    };
    selector.insert("kubernetes.io/hostname".into(), node.into());
    spec.node_selector = Some(selector);
    let container = &mut spec.containers[0];
    container.command = Some(vec![
        "/usr/bin/python3".into(),
        "-I".into(),
        "-c".into(),
        GUARD.into(),
    ]);
    container.args = Some(vec![if target { "target" } else { "source" }.into()]);
    let mut mounts = Vec::new();
    let mut volumes = Vec::new();
    for (role, volume) in [("home", &op.home), ("temporary", &op.temporary)] {
        let binding = if target {
            &volume.destination
        } else {
            &volume.source
        };
        let binding = binding.as_ref().ok_or("missing project probe binding")?;
        if !target || role == "home" {
            volumes.push(json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name,"readOnly":(!target).then_some(true)}}));
        }
        mounts.push(
            json!({"name":if target {"home"} else {role}, "mountPath":format!("/{role}-volume"),
            "readOnly":(!target).then_some(true), "subPath":target.then_some(role)}),
        );
    }
    spec.volumes = Some(serde_json::from_value(json!(volumes)).map_err(safe_error)?);
    container.volume_mounts = Some(serde_json::from_value(json!(mounts)).map_err(safe_error)?);
    Ok(pod)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_mapping_is_required_only_when_source_needs_it() {
        assert_eq!(verified_limit(65535, 65535).unwrap(), 65535);
        assert!(verified_limit(65536, 65535).is_err());
        assert!(verified_limit(240001, 131071).is_err());
        assert_eq!(verified_limit(240001, 262143).unwrap(), 262143);
    }

    #[test]
    fn only_shifted_probe_writes_and_only_to_project_subdirectories() {
        use crate::storage::StorageShrinkRequest;
        let mut op = StorageShrinkOperation::new(
            uuid::Uuid::now_v7(),
            StorageShrinkRequest {
                expected_generation: 1,
                home_gib: Some(80),
                temporary_storage_gib: None,
                reclaim_source: false,
                move_to: None,
                upgrade_scratch_runtime: false,
            },
            uuid::Uuid::now_v7(),
            1,
        );
        let binding = |name: &str| WorkspaceHomeVolumeBinding {
            namespace: "test".into(),
            claim_name: name.into(),
            claim_uid: name.into(),
            capacity_gib: 80,
        };
        op.home.source = Some(binding("source-home"));
        op.temporary.source = Some(binding("source-tmp"));
        op.home.destination = Some(binding("shared"));
        op.temporary.destination = op.home.destination.clone();
        for target in [false, true] {
            let pod = probe_pod(&op, ObjectMeta::default(), target, "node", "image").unwrap();
            validate_helper_spec(&pod, &pod).unwrap();
            let spec = pod.spec.unwrap();
            assert_eq!(spec.host_users, Some(!target));
            assert_eq!(spec.automount_service_account_token, Some(false));
            let volumes = spec.volumes.unwrap();
            assert_eq!(volumes.len(), if target { 1 } else { 2 });
            for volume in volumes {
                let claim = volume.persistent_volume_claim.unwrap();
                assert_eq!(claim.read_only.unwrap_or(false), !target);
                assert_eq!(claim.claim_name == "shared", target);
            }
            let mounts = spec.containers[0].volume_mounts.as_ref().unwrap();
            assert_eq!(mounts.len(), 2);
            for (mount, role) in mounts.iter().zip(["home", "temporary"]) {
                assert_eq!(mount.read_only.unwrap_or(false), !target);
                assert_eq!(mount.sub_path.as_deref(), target.then_some(role));
            }
        }
    }
}
