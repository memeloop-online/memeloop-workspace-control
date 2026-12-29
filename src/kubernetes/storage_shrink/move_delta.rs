use std::net::IpAddr;

use kube::ResourceExt;

use super::{
    move_controller::{is_sha256, move_delete_params, move_pod_failed},
    move_discovery::move_target_node,
    move_manifests::{
        DeltaVolume, MovePod, Side, delta_move_metadata, delta_move_pod, delta_move_policy,
        quick_delta, side_binding, validate_move_policy,
    },
    *,
};

fn needs_copy(op: &StorageShrinkOperation, volume: DeltaVolume) -> bool {
    volume.binding(op).source.is_some()
        && !(volume == DeltaVolume::Temporary && op.request.discard_temporary())
}

impl KubernetesCoordinator {
    pub(crate) async fn failed_delta_helper(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        if operation.request.local_project().is_some()
            && Self::project_probe_helpers_only(operation)?
        {
            return self.failed_project_probe(workspace, operation, &pods).await;
        }
        for volume in DeltaVolume::ALL {
            for side in [Side::Import, Side::Export] {
                let name = volume.resource_name(operation, side);
                let Some(uid) = operation.helper_pod_uids.get(&name) else {
                    continue;
                };
                if let Some(pod) = pods.get_opt(&name).await.map_err(MoveError::Observe)?
                    && pod.metadata.uid.as_ref() == Some(uid)
                    && move_pod_failed(&pod)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn failed_project_probe(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        pods: &Api<Pod>,
    ) -> Result<bool, MoveError> {
        if operation.phase != crate::storage::StorageShrinkPhase::Queued
            || operation.project_idmap_max.is_some()
        {
            return Ok(false);
        }
        // Reset removes the pair. A failed sibling cannot authorize replacing a stale pin.
        let mut failed = false;
        for (name, uid) in &operation.helper_pod_uids {
            let Some(pod) = pods.get_opt(name).await.map_err(MoveError::Observe)? else {
                return Ok(false);
            };
            if pod.metadata.uid.as_ref() != Some(uid)
                || pod.labels().get(OPERATION_LABEL) != Some(&operation.id.to_string())
            {
                return Ok(false);
            }
            self.shrink_owned(&pod.metadata, workspace)?;
            failed |= move_pod_failed(&pod)?;
        }
        Ok(failed)
    }

    pub(crate) async fn advance_move_delta(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        self.advance_delta_from(workspace, operation, None).await
    }

    pub(super) async fn advance_delta_from(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        seed: Option<&StorageShrinkOperation>,
    ) -> Result<bool, MoveError> {
        let image = storage_shrink_image().map_err(safe_error)?;
        let target = move_target_node(operation)?.to_owned();
        let starting = DeltaVolume::ALL.into_iter().any(|volume| {
            needs_copy(operation, volume)
                && !operation
                    .helper_pod_uids
                    .contains_key(&volume.resource_name(operation, Side::Import))
        });
        let (source, recovered) =
            tokio::try_join!(self.storage_move_source_node(workspace, operation), async {
                if starting && let Some(seed) = seed {
                    return self
                        .check_project_target(workspace, operation, Some((seed, &image)))
                        .await;
                }
                if starting {
                    self.observe_move_destination_bindings(workspace, operation)
                        .await?;
                } else if operation.request.local_project().is_some() {
                    self.observe_project_target(workspace, operation).await?;
                }
                Ok::<_, MoveError>(BTreeMap::new())
            },)?;
        if starting {
            let recovering = !recovered.is_empty();
            operation.helper_pod_uids.extend(recovered);
            // A retryable read must not cancel creation halfway through the Secret pair.
            self.ensure_move_credentials(workspace, operation).await?;
            if recovering {
                // Persist recovered receivers before any exporter can use their IPs.
                return Ok(false);
            }
        }

        // Always validate the original PV identities above. Only the Pod mounts,
        // transport identities and paired proofs refer to the read-only clones.
        let transfer = seed.unwrap_or(operation);
        let mut home_pins = BTreeMap::new();
        let mut temporary_pins = BTreeMap::new();
        let (home, temporary) = tokio::join!(
            self.advance_delta_volume(
                DeltaPair::new(workspace, transfer, DeltaVolume::Home),
                seed.is_some(),
                &source,
                &target,
                &image,
                &mut home_pins,
            ),
            self.advance_delta_volume(
                DeltaPair::new(workspace, transfer, DeltaVolume::Temporary),
                seed.is_some(),
                &source,
                &target,
                &image,
                &mut temporary_pins,
            ),
        );
        // Preserve the UIDs observed on either side even if the other operation failed.
        // The caller persists new pins before taking any phase transition.
        operation.helper_pod_uids.extend(home_pins);
        operation.helper_pod_uids.extend(temporary_pins);
        let Some(home) = home? else {
            temporary?;
            return Ok(false);
        };
        let temporary = temporary?;
        if needs_copy(operation, DeltaVolume::Temporary) && temporary.is_none() {
            return Ok(false);
        }

        self.observe_move_destination_bindings(workspace, operation)
            .await?;
        if seed.is_some() {
            return Ok(true); // Only the stopped source can authorize cutover.
        }
        operation.home.digest = Some(home);
        operation.home.verified = true;
        if let Some(temporary) = temporary {
            operation.temporary.digest = Some(temporary);
            operation.temporary.verified = true;
        }
        Ok(true)
    }

    pub(super) async fn recover_seed_importer(
        &self,
        workspace: &Workspace,
        seed: &StorageShrinkOperation,
        image: &str,
        pod: Pod,
        pins: &mut BTreeMap<String, String>,
    ) -> Result<(), MoveError> {
        let unexpected = "shared project claim has an unexpected consumer";
        let name = pod.metadata.name.as_ref().ok_or(unexpected)?;
        let volume = DeltaVolume::ALL
            .into_iter()
            .find(|volume| &volume.resource_name(seed, Side::Import) == name)
            .ok_or(unexpected)?;
        if seed.helper_pod_uids.contains_key(name)
            || seed
                .helper_pod_uids
                .contains_key(&volume.resource_name(seed, Side::Export))
        {
            return Err(unexpected.into());
        }
        self.ensure_delta_pod(
            &DeltaPair::new(workspace, seed, volume),
            &MovePod {
                side: Side::Import,
                node: move_target_node(seed)?,
                image,
                peer_ip: None,
                seed: requests_seed(&pod),
            },
            Some(pod),
            pins,
        )
        .await?;
        Ok(())
    }

    async fn advance_delta_volume(
        &self,
        pair: DeltaPair<'_>,
        seeding: bool,
        source: &str,
        target: &str,
        image: &str,
        pins: &mut BTreeMap<String, String>,
    ) -> Result<Option<String>, MoveError> {
        if !needs_copy(pair.operation, pair.volume) {
            return Ok(None);
        }
        let pods = Api::<Pod>::namespaced(self.client.clone(), pair.workspace.runtime.namespace());
        let importer_name = pair.name(Side::Import);
        let exporter_name = pair.name(Side::Export);
        let (importer, exporter) =
            tokio::try_join!(pods.get_opt(&importer_name), pods.get_opt(&exporter_name),)
                .map_err(MoveError::Observe)?;
        if importer.is_none() && exporter.is_some() {
            return Err("storage delta importer disappeared after starting its exporter".into());
        }
        // An importer created before the controller upgrade has no seed flag.
        // Keep both Pods on its full-proof protocol, with exact spec validation.
        let seed = seeding && importer.as_ref().is_none_or(requests_seed);
        let expected = if seed {
            DeltaProofKind::SeedMetadata
        } else if quick_delta(pair.operation) {
            DeltaProofKind::SeededTransfer
        } else {
            DeltaProofKind::Full
        };
        let importer = self
            .ensure_delta_pod(
                &pair,
                &MovePod {
                    side: Side::Import,
                    node: target,
                    image,
                    peer_ip: None,
                    seed,
                },
                importer,
                pins,
            )
            .await?;
        let import_proof = delta_proof(&pair, Side::Import, &importer, expected)?;
        if exporter.is_none() {
            if pair.operation.helper_pod_uids.contains_key(&exporter_name) {
                return Err("storage delta exporter disappeared; refusing a new attempt".into());
            }
            if import_proof.is_some() {
                return Err("storage delta importer finished without its paired exporter".into());
            }
            if !delta_importer_ready(&importer)
                || !pair.operation.helper_pod_uids.contains_key(&importer_name)
            {
                // Always persist the receiving Pod's UID before an exporter can
                // use its address. A replacement importer is never adopted later.
                return Ok(None);
            }
        }
        let peer = delta_peer(&importer, exporter.as_ref())?;
        let exporter = self
            .ensure_delta_pod(
                &pair,
                &MovePod {
                    side: Side::Export,
                    node: source,
                    image,
                    peer_ip: Some(peer),
                    seed,
                },
                exporter,
                pins,
            )
            .await?;
        let export_proof = delta_proof(&pair, Side::Export, &exporter, expected)?;
        let (Some(import), Some(export)) = (import_proof, export_proof) else {
            return Ok(None);
        };
        if import != export {
            let (Some(source), Some(target)) = (export.entries, import.entries) else {
                return Err(
                    format!("{} storage transfer receipts differ", pair.volume.name()).into(),
                );
            };
            return Err(format!(
                "{} storage delta proofs differ (source {} entries, replacement {} entries)",
                pair.volume.name(),
                source,
                target,
            )
            .into());
        }
        Ok(Some(import.digest))
    }

    async fn ensure_delta_pod(
        &self,
        pair: &DeltaPair<'_>,
        plan: &MovePod<'_>,
        actual: Option<Pod>,
        pins: &mut BTreeMap<String, String>,
    ) -> Result<Pod, MoveError> {
        let name = pair.name(plan.side);
        let metadata = self.move_metadata(pair.workspace, pair.operation, plan.side);
        let expected_uid = pair.operation.helper_pod_uids.get(&name);
        if expected_uid.is_some() && actual.is_none() {
            return Err("storage delta helper disappeared; refusing a new attempt".into());
        }
        self.ensure_delta_policy(pair, plan.side, metadata.clone(), actual.is_some())
            .await?;
        let quick_export = plan.side == Side::Export && quick_delta(pair.operation);
        let adopting = actual.is_some() && expected_uid.is_none();
        let mount_snapshot = if quick_export {
            if let Some(pod) = &actual {
                // An older controller may have already deleted the clone and
                // started a plain QUICK exporter. Validate its exact manifest.
                pod.spec
                    .iter()
                    .flat_map(|s| s.volumes.iter().flatten())
                    .any(|v| v.name == "seed")
            } else {
                self.observe_quick_seed(pair.workspace, pair.operation, pair.volume.name(), false)
                    .await?
            }
        } else {
            false
        };
        let desired = delta_move_pod(pair.operation, metadata, plan, pair.volume, mount_snapshot)?;
        let pod = match actual {
            Some(pod) => pod,
            None => {
                let pods =
                    Api::<Pod>::namespaced(self.client.clone(), pair.workspace.runtime.namespace());
                match pods.create(&PostParams::default(), &desired).await {
                    Ok(pod) => pod,
                    Err(kube::Error::Api(status)) if status.code == 409 => {
                        pods.get(&name).await.map_err(MoveError::Observe)?
                    }
                    Err(error) => return Err(MoveError::Write(error)),
                }
            }
        };
        self.validate_delta_metadata(pair, plan.side, &pod.metadata)?;
        validate_helper_spec(&pod, &desired)?;
        let uid = pod.uid().ok_or("storage delta helper Pod UID is missing")?;
        if expected_uid.is_some_and(|expected| expected != &uid) {
            return Err("storage delta helper Pod UID changed".into());
        }
        if pod
            .spec
            .as_ref()
            .and_then(|spec| spec.node_name.as_deref())
            .is_some_and(|node| node != plan.node)
        {
            return Err("storage delta helper was scheduled on an unexpected node".into());
        }
        if expected_uid.is_none() {
            pins.insert(name, uid);
        }
        let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
        // A deleting claim can prevent scheduling indefinitely. Observe it
        // while waiting for assignment as well as before trusting a receipt.
        if quick_export && (adopting || phase != Some("Running")) {
            // Pin the validated helper first so a lost mounted clone can
            // invalidate this attempt without adopting an unrelated Pod.
            self.observe_quick_seed(
                pair.workspace,
                pair.operation,
                pair.volume.name(),
                mount_snapshot,
            )
            .await?;
        }
        Ok(pod)
    }

    fn validate_delta_metadata(
        &self,
        pair: &DeltaPair<'_>,
        side: Side,
        actual: &ObjectMeta,
    ) -> Result<(), MoveError> {
        self.shrink_owned(actual, pair.workspace)?;
        let expected = delta_move_metadata(
            pair.operation,
            pair.volume,
            side,
            self.move_metadata(pair.workspace, pair.operation, side),
        );
        if actual.name != expected.name
            || actual.namespace != expected.namespace
            || !actual.labels.as_ref().is_some_and(|labels| {
                expected
                    .labels
                    .iter()
                    .flatten()
                    .all(|(key, label)| labels.get(key) == Some(label))
            })
        {
            return Err("storage delta helper has the wrong operation, volume, or side".into());
        }
        Ok(())
    }

    async fn ensure_delta_policy(
        &self,
        pair: &DeltaPair<'_>,
        side: Side,
        metadata: ObjectMeta,
        pod_exists: bool,
    ) -> Result<(), MoveError> {
        let policies = Api::<NetworkPolicy>::namespaced(
            self.client.clone(),
            pair.workspace.runtime.namespace(),
        );
        let name = pair.name(side);
        let desired = delta_move_policy(pair.operation, side, metadata, pair.volume)?;
        let actual = match policies.get_opt(&name).await.map_err(MoveError::Observe)? {
            Some(policy) => policy,
            None if pod_exists => {
                return Err("storage delta helper lost its transport policy".into());
            }
            None => match policies.create(&PostParams::default(), &desired).await {
                Ok(policy) => policy,
                Err(kube::Error::Api(status)) if status.code == 409 => {
                    policies.get(&name).await.map_err(MoveError::Observe)?
                }
                Err(error) => return Err(MoveError::Write(error)),
            },
        };
        self.validate_delta_metadata(pair, side, &actual.metadata)?;
        Ok(validate_move_policy(&actual, &desired)?)
    }

    pub(super) async fn remove_move_delta_policies(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let mut gone = true;
        for volume in DeltaVolume::ALL {
            let pair = DeltaPair::new(workspace, operation, volume);
            for side in Side::ALL {
                let name = pair.name(side);
                if let Some(policy) = policies.get_opt(&name).await.map_err(MoveError::Observe)? {
                    gone = false;
                    if policy.metadata.deletion_timestamp.is_none() {
                        self.validate_delta_metadata(&pair, side, &policy.metadata)?;
                        policies
                            .delete(&name, &move_delete_params(policy.metadata))
                            .await
                            .map_err(MoveError::Write)?;
                    }
                }
            }
        }
        Ok(gone)
    }
}

struct DeltaPair<'a> {
    workspace: &'a Workspace,
    operation: &'a StorageShrinkOperation,
    volume: DeltaVolume,
}

impl<'a> DeltaPair<'a> {
    fn new(
        workspace: &'a Workspace,
        operation: &'a StorageShrinkOperation,
        volume: DeltaVolume,
    ) -> Self {
        Self {
            workspace,
            operation,
            volume,
        }
    }

    fn name(&self, side: Side) -> String {
        self.volume.resource_name(self.operation, side)
    }
}

fn requests_seed(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|spec| spec.containers.first())
        .and_then(|container| container.env.as_ref())
        .is_some_and(|env| env.iter().any(|v| v.name == "MWC_MOVE_SEED"))
}

fn delta_importer_ready(pod: &Pod) -> bool {
    pod.status.as_ref().is_some_and(|status| {
        status.phase.as_deref() == Some("Running")
            && status
                .conditions
                .iter()
                .flatten()
                .any(|condition| condition.type_ == "Ready" && condition.status == "True")
    })
}

fn delta_peer(importer: &Pod, exporter: Option<&Pod>) -> Result<IpAddr, String> {
    importer
        .status
        .as_ref()
        .and_then(|status| status.pod_ip.as_deref())
        .or_else(|| {
            // Kubernetes can clear the importer IP once it succeeds; an existing
            // exporter's immutable spec still identifies the assigned address.
            exporter?
                .spec
                .as_ref()?
                .containers
                .first()?
                .args
                .as_ref()?
                .get(5)
                .map(String::as_str)
        })
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "storage delta importer has no valid peer address".to_owned())
}

#[derive(Deserialize)]
struct DeltaEvidence {
    kind: String,
    operation_id: uuid::Uuid,
    role: String,
    volume: String,
    #[serde(default)]
    proof_kind: DeltaProofKind,
    proof: DeltaVolumeProof,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DeltaProofKind {
    #[default]
    Full,
    SeedMetadata,
    SeededDelta,
    SeededTransfer,
}

#[derive(Deserialize)]
struct DeltaVolumeProof {
    claim_uid: String,
    sha256: Option<String>,
    seed_metadata_sha256: Option<String>,
    transfer_sha256: Option<String>,
    entries: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct DeltaProof {
    kind: DeltaProofKind,
    digest: String,
    entries: Option<u64>,
}

impl DeltaEvidence {
    fn into_proof(self, expected: DeltaProofKind) -> Result<DeltaProof, String> {
        use DeltaProofKind::{Full, SeedMetadata, SeededDelta, SeededTransfer};
        // Older images may return a full proof or the previous seeded delta.
        // Transfer-only receipts are exclusive to an already verified seed.
        if self.proof_kind != Full
            && self.proof_kind != expected
            && !(self.proof_kind == SeededDelta && expected == SeededTransfer)
        {
            return Err("unexpected storage delta proof kind".to_owned());
        }
        let digest = match (
            self.proof_kind,
            self.proof.sha256,
            self.proof.seed_metadata_sha256,
            self.proof.transfer_sha256,
            self.proof.entries,
        ) {
            (Full | SeededDelta, Some(digest), None, None, Some(_))
            | (SeedMetadata, None, Some(digest), None, Some(_))
            | (SeededTransfer, None, None, Some(digest), None) => digest,
            _ => return Err("storage delta digest does not match proof kind".to_owned()),
        };
        if !is_sha256(&digest) {
            return Err("invalid storage delta digest".to_owned());
        }
        Ok(DeltaProof {
            kind: self.proof_kind,
            digest,
            entries: self.proof.entries,
        })
    }
}

fn delta_proof(
    pair: &DeltaPair<'_>,
    side: Side,
    pod: &Pod,
    expected: DeltaProofKind,
) -> Result<Option<DeltaProof>, String> {
    if move_pod_failed(pod)? {
        return Err(format!(
            "{} storage delta {} helper failed",
            pair.volume.name(),
            side.name()
        ));
    }
    let Some(status) = pod
        .status
        .as_ref()
        .filter(|status| status.phase.as_deref() == Some("Succeeded"))
    else {
        return Ok(None);
    };
    let message = status
        .container_statuses
        .iter()
        .flatten()
        .find(|container| container.name == "migrate")
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .filter(|terminated| terminated.exit_code == 0)
        .and_then(|terminated| terminated.message.as_deref())
        .ok_or("successful storage delta helper has no termination proof")?;
    let evidence: DeltaEvidence =
        serde_json::from_str(message).map_err(|_| "storage delta proof is malformed")?;
    let binding = side_binding(side, pair.volume.binding(pair.operation))?;
    if evidence.kind != "delta-volume"
        || evidence.operation_id != pair.operation.id
        || evidence.role != side.name()
        || evidence.volume != pair.volume.name()
        || evidence.proof.claim_uid != binding.claim_uid
    {
        return Err("storage delta proof does not match its operation or volume claim".to_owned());
    }
    evidence.into_proof(expected).map(Some)
}

#[test]
fn metadata_only_delta_receipts_are_exclusive_to_the_online_seed() {
    use DeltaProofKind::{Full, SeedMetadata, SeededDelta, SeededTransfer};

    let digest = "a".repeat(64);
    let full = json!({
        "kind": "delta-volume", "operation_id": uuid::Uuid::now_v7(),
        "role": "import", "volume": "home",
        "proof": {"claim_uid": "target", "entries": 2, "sha256": digest}
    });
    let mut seed = full.clone();
    seed["proof_kind"] = json!("seed_metadata");
    seed["proof"] = json!({"claim_uid": "target", "entries": 2, "seed_metadata_sha256": digest});
    let mut quick = full.clone();
    quick["proof_kind"] = json!("seeded_delta");
    let mut transfer = full.clone();
    transfer["proof_kind"] = json!("seeded_transfer");
    transfer["proof"] = json!({"claim_uid": "target", "transfer_sha256": digest});
    let read = |receipt: &serde_json::Value, expected| {
        serde_json::from_value::<DeltaEvidence>(receipt.clone())
            .unwrap()
            .into_proof(expected)
    };
    let full_proof = read(&full, SeedMetadata).unwrap();
    assert_eq!(full_proof, read(&full, Full).unwrap());
    assert_eq!(full_proof, read(&full, SeededDelta).unwrap());
    assert_ne!(full_proof, read(&seed, SeedMetadata).unwrap());
    assert!(read(&seed, Full).is_err());
    assert!(read(&seed, SeededDelta).is_err());
    assert!(read(&quick, SeededDelta).is_ok());
    assert!(read(&quick, Full).is_err());
    assert!(read(&quick, SeedMetadata).is_err());
    assert_eq!(full_proof, read(&full, SeededTransfer).unwrap());
    assert!(read(&seed, SeededTransfer).is_err());
    assert!(read(&transfer, Full).is_err());
    assert!(read(&transfer, SeedMetadata).is_err());
    let receipt = read(&transfer, SeededTransfer).unwrap();
    assert_ne!(receipt, read(&quick, SeededTransfer).unwrap());
    transfer["proof"]["transfer_sha256"] = json!("b".repeat(64));
    assert_ne!(receipt, read(&transfer, SeededTransfer).unwrap());
    transfer["proof"]["sha256"] = json!(digest);
    assert!(read(&transfer, SeededTransfer).is_err());

    let mut malformed = seed.clone();
    malformed.as_object_mut().unwrap().remove("proof_kind");
    assert!(read(&malformed, Full).is_err());
    assert!(read(&malformed, SeedMetadata).is_err());
    malformed["proof_kind"] = json!("seed_metadata");
    malformed["proof"]["sha256"] = json!(digest);
    assert!(read(&malformed, SeedMetadata).is_err());
    seed["proof"]["seed_metadata_sha256"] = json!("invalid");
    assert!(read(&seed, SeedMetadata).is_err());
}
