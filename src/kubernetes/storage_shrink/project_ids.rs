//! Pre-stop ownership check. The source sees native IDs but never writes.
//! Only the isolated probe can write, and only to unnamed inodes.
use super::move_seed_claims::seed_claim_name;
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
            if !importing && op.resume {
                for &role in op.copy_roles() {
                    let seed = op
                        .move_seeds
                        .get(role)
                        .ok_or("online project source probe is missing its recorded move seed")?;
                    self.observe_shrink_claim(workspace, seed, false).await?;
                }
            }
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

    pub(crate) fn project_probe_helpers_only(
        operation: &StorageShrinkOperation,
    ) -> Result<bool, &'static str> {
        if operation.helper_pod_uids.is_empty() {
            return Ok(false);
        }
        let source = probe_name(operation, false);
        let target = probe_name(operation, true);
        if !operation
            .helper_pod_uids
            .keys()
            .any(|name| name == &source || name == &target)
        {
            return Ok(false);
        }
        if operation
            .helper_pod_uids
            .keys()
            .all(|name| name == &source || name == &target)
        {
            Ok(true)
        } else {
            Err("project ID probes are mixed with move helpers")
        }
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
    let mode = match (target, op.request.discard_temporary()) {
        (true, true) => "target-empty",
        (false, true) => "source-home",
        (true, false) => "target",
        (false, false) => "source",
    };
    container.args = Some(vec![mode.into()]);
    let mut mounts = Vec::new();
    let mut volumes = Vec::new();
    for (role, volume) in [("home", &op.home), ("temporary", &op.temporary)] {
        if !target && !op.copy_roles().contains(&role) {
            continue;
        }
        let binding = if target {
            volume
                .destination
                .as_ref()
                .ok_or("missing project probe binding")?
        } else if op.resume {
            let source = volume.source.as_ref().ok_or("missing Home source")?;
            let seed = op
                .move_seeds
                .get(role)
                .ok_or("online project source probe is missing its recorded move seed")?;
            if !valid_source_probe_seed(op, role, source, seed) {
                return Err("online project source probe move seed UID or binding changed".into());
            }
            seed
        } else {
            volume
                .source
                .as_ref()
                .ok_or("missing project probe binding")?
        };
        if !target || role == "home" {
            volumes.push(json!({"name":role,"persistentVolumeClaim":{"claimName":binding.claim_name,"readOnly":(!target).then_some(true)}}));
        }
        let sub_path = (target || op.request.shared_source()).then_some(role);
        mounts.push(
            json!({"name":if target {"home"} else {role}, "mountPath":format!("/{role}-volume"),
            "readOnly":(!target).then_some(true), "subPath":sub_path}),
        );
    }
    spec.volumes = Some(serde_json::from_value(json!(volumes)).map_err(safe_error)?);
    container.volume_mounts = Some(serde_json::from_value(json!(mounts)).map_err(safe_error)?);
    Ok(pod)
}

fn valid_source_probe_seed(
    op: &StorageShrinkOperation,
    role: &str,
    source: &WorkspaceHomeVolumeBinding,
    seed: &WorkspaceHomeVolumeBinding,
) -> bool {
    let other = if role == "home" { "temporary" } else { "home" };
    !seed.claim_name.is_empty()
        && !seed.claim_uid.is_empty()
        && seed.claim_name == seed_claim_name(op, role)
        && seed.namespace == source.namespace
        && seed.capacity_gib == source.capacity_gib
        && seed.claim_name != source.claim_name
        && seed.claim_uid != source.claim_uid
        && op.home.destination.as_ref().is_none_or(|destination| {
            seed.claim_name != destination.claim_name && seed.claim_uid != destination.claim_uid
        })
        && op.move_seeds.get(other).is_none_or(|other| {
            seed.claim_name != other.claim_name && seed.claim_uid != other.claim_uid
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_operation(resume: bool) -> StorageShrinkOperation {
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
        let binding = |name: &str, uid: &str| WorkspaceHomeVolumeBinding {
            namespace: crate::workspace_runtime::WORKSPACE_NAMESPACE.to_owned(),
            claim_name: name.into(),
            claim_uid: uid.into(),
            capacity_gib: 80,
        };
        op.resume = resume;
        op.home.source = Some(binding("source-home", "uid-source-home"));
        op.temporary.source = Some(binding("source-tmp", "uid-source-tmp"));
        op.home.destination = Some(binding("shared", "uid-shared"));
        op.temporary.destination = op.home.destination.clone();
        let home_seed = seed_claim_name(&op, "home");
        let temporary_seed = seed_claim_name(&op, "temporary");
        op.move_seeds
            .insert("home".into(), binding(&home_seed, "uid-home-seed"));
        op.move_seeds.insert(
            "temporary".into(),
            binding(&temporary_seed, "uid-temporary-seed"),
        );
        op
    }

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

    #[test]
    fn stopped_home_probe_reads_the_root_and_checks_an_empty_target_scratch() {
        let (_, op) = super::super::tests::stopped_home_project();
        for target in [false, true] {
            let pod = probe_pod(&op, ObjectMeta::default(), target, "node", "image").unwrap();
            validate_helper_spec(&pod, &pod).unwrap();
            let spec = pod.spec.unwrap();
            let volumes = spec.volumes.unwrap();
            assert_eq!(volumes.len(), 1);
            let claim = volumes[0].persistent_volume_claim.as_ref().unwrap();
            let helper = &spec.containers[0];
            let mode = &helper.args.as_ref().unwrap()[0];
            let mounts = helper.volume_mounts.as_ref().unwrap();
            if target {
                assert_eq!(mode, "target-empty");
                assert_eq!(claim.claim_name, "shared");
                assert_eq!(mounts.len(), 2);
                assert_eq!(mounts[0].sub_path.as_deref(), Some("home"));
                assert_eq!(mounts[1].sub_path.as_deref(), Some("temporary"));
            } else {
                assert_eq!(mode, "source-home");
                assert_eq!(claim.claim_name, "root-home");
                assert_eq!(claim.read_only, Some(true));
                assert_eq!(mounts.len(), 1);
                assert_eq!(mounts[0].read_only, Some(true));
                assert!(mounts[0].sub_path.is_none());
            }
        }
    }

    #[test]
    fn online_source_probe_mounts_recorded_read_only_seeds_and_offline_uses_sources() {
        let online = probe_operation(true);
        let home_seed = seed_claim_name(&online, "home");
        let temporary_seed = seed_claim_name(&online, "temporary");
        let pod = probe_pod(&online, ObjectMeta::default(), false, "node", "image").unwrap();
        validate_helper_spec(&pod, &pod).unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.host_users, Some(true));
        let volumes = spec.volumes.unwrap();
        assert_eq!(volumes.len(), 2);
        let claims: Vec<_> = volumes
            .iter()
            .map(|volume| {
                let claim = volume.persistent_volume_claim.as_ref().unwrap();
                (claim.claim_name.as_str(), claim.read_only)
            })
            .collect();
        assert_eq!(
            claims,
            [
                (home_seed.as_str(), Some(true)),
                (temporary_seed.as_str(), Some(true)),
            ]
        );
        let mounts = spec.containers[0].volume_mounts.as_ref().unwrap();
        for (mount, role) in mounts.iter().zip(["home", "temporary"]) {
            assert_eq!(mount.read_only, Some(true));
            assert_eq!(mount.mount_path, format!("/{role}-volume"));
            assert!(mount.sub_path.is_none());
        }

        let mutations: [fn(&mut StorageShrinkOperation); 11] = [
            |op| op.move_seeds.get_mut("home").unwrap().claim_uid = "uid-source-home".into(),
            |op| op.move_seeds.get_mut("home").unwrap().claim_name = "source-home".into(),
            |op| op.move_seeds.get_mut("home").unwrap().claim_uid = "uid-shared".into(),
            |op| op.move_seeds.get_mut("home").unwrap().claim_name = "shared".into(),
            |op| op.move_seeds.get_mut("temporary").unwrap().claim_name = "temporary-seed".into(),
            |op| op.move_seeds.get_mut("temporary").unwrap().claim_uid = "uid-home-seed".into(),
            |op| op.move_seeds.get_mut("temporary").unwrap().capacity_gib = 79,
            |op| op.move_seeds.get_mut("temporary").unwrap().namespace = "other".into(),
            |op| {
                op.move_seeds
                    .get_mut("temporary")
                    .unwrap()
                    .claim_uid
                    .clear()
            },
            |op| {
                op.move_seeds.remove("temporary");
            },
            |op| op.move_seeds.get_mut("home").unwrap().claim_uid = "uid-temporary-seed".into(),
        ];
        for mutate in mutations {
            let mut invalid = online.clone();
            mutate(&mut invalid);
            assert!(probe_pod(&invalid, ObjectMeta::default(), false, "node", "image").is_err());
        }

        let offline = probe_operation(false);
        let pod = probe_pod(&offline, ObjectMeta::default(), false, "node", "image").unwrap();
        let volumes = pod.spec.unwrap().volumes.unwrap();
        let claims: Vec<_> = volumes
            .iter()
            .map(|volume| {
                let claim = volume.persistent_volume_claim.as_ref().unwrap();
                (claim.claim_name.as_str(), claim.read_only)
            })
            .collect();
        assert_eq!(
            claims,
            [("source-home", Some(true)), ("source-tmp", Some(true)),]
        );
    }

    #[test]
    fn probe_cleanup_requires_only_the_two_exact_probe_uids() {
        let mut op = probe_operation(false);
        assert_eq!(
            KubernetesCoordinator::project_probe_helpers_only(&op),
            Ok(false)
        );
        let source = probe_name(&op, false);
        let target = probe_name(&op, true);
        let genuine = format!("move-{}-delta-home-import", op.id.simple());

        op.helper_pod_uids
            .insert(source.clone(), "source-uid".into());
        assert_eq!(
            KubernetesCoordinator::project_probe_helpers_only(&op),
            Ok(true)
        );
        op.helper_pod_uids
            .insert(target.clone(), "target-uid".into());
        assert_eq!(
            KubernetesCoordinator::project_probe_helpers_only(&op),
            Ok(true)
        );

        op.helper_pod_uids.clear();
        op.helper_pod_uids
            .insert(genuine.clone(), "genuine-uid".into());
        assert_eq!(
            KubernetesCoordinator::project_probe_helpers_only(&op),
            Ok(false)
        );

        op.helper_pod_uids.insert(source, "source-uid".into());
        assert_eq!(
            KubernetesCoordinator::project_probe_helpers_only(&op),
            Err("project ID probes are mixed with move helpers")
        );
    }
}
