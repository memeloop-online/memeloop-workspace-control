use std::net::IpAddr;

use k8s_openapi::api::core::v1::{Node, Secret};
use kube::ResourceExt;
use uuid::Uuid;

use super::{
    move_manifests::{
        MOVE_ROLE_LABEL, MovePod, Side, move_pod, move_policy, selected_volumes, side_binding,
        validate_move_policy,
    },
    move_tls::issue_move_certs,
    *,
};

impl KubernetesCoordinator {
    pub(crate) async fn storage_move_source_node(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<String, MoveError> {
        let mut source_node = None;
        for (_, volume) in selected_volumes(operation) {
            let binding = side_binding(Side::Export, volume)?;
            let identity = volume
                .source_volume
                .as_ref()
                .ok_or("source PV identity is missing")?;
            let node = self
                .move_volume_node(workspace, binding, identity, None)
                .await?;
            if source_node
                .as_ref()
                .is_some_and(|existing| existing != &node)
            {
                return Err(
                    "workspace Home and temporary volumes are on different source nodes".into(),
                );
            }
            source_node = Some(node);
        }
        let source_node = source_node.ok_or("source Home volume is missing")?;
        if source_node == move_target_node(operation)?
            && operation.request.local_project().is_none()
        {
            return Err("source and destination nodes must differ for a storage move".into());
        }
        Ok(source_node)
    }

    pub(crate) async fn storage_move_source_node_ip(
        &self,
        source: &str,
    ) -> Result<Option<IpAddr>, String> {
        if !self.storage_move_source_node_snat {
            return Ok(None);
        }
        let node = Api::<Node>::all(self.client.clone())
            .get(source)
            .await
            .map_err(|error| {
                format!(
                    "could not read source Node {source} for storage move: {}",
                    safe_error(error)
                )
            })?;
        let address = node
            .status
            .and_then(|status| status.addresses)
            .into_iter()
            .flatten()
            .find(|address| address.type_ == "InternalIP")
            .and_then(|address| address.address.parse().ok())
            .ok_or_else(|| {
                format!("source Node {source} has no valid InternalIP for storage move")
            })?;
        Ok(Some(address))
    }

    pub(super) async fn move_volume_node(
        &self,
        workspace: &Workspace,
        binding: &WorkspaceHomeVolumeBinding,
        identity: &StorageVolumeIdentity,
        operation_id: Option<Uuid>,
    ) -> Result<String, MoveError> {
        if identity.csi_driver != "topolvm.io" {
            return Err("cross-node move supports TopoLVM local volumes".into());
        }
        let claim = self.observe_shrink_claim(workspace, binding, true).await?;
        if let Some(operation_id) = operation_id
            && claim
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                != Some(&operation_id.to_string())
        {
            return Err("replacement claim belongs to another operation".into());
        }
        if claim.spec.and_then(|spec| spec.volume_name).as_ref() != Some(&identity.pv_name) {
            return Err("claim no longer references the recorded PV".into());
        }
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(&identity.pv_name)
            .await
            .map_err(MoveError::Observe)?;
        validate_pv_identity(&pv, binding, identity)?;
        topolvm_node(&pv).ok_or_else(|| "TopoLVM PV is not pinned to exactly one node".into())
    }

    pub(crate) async fn prepare_move_importer(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, String> {
        self.prepare_full_move_importer(workspace, operation, false)
            .await
    }

    async fn prepare_full_move_importer(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        seeding: bool,
    ) -> Result<bool, String> {
        if operation.helper_pod_uids.is_empty() {
            self.ensure_move_credentials(workspace, operation).await?;
        }
        let image = storage_shrink_image().map_err(safe_error)?;
        let node = move_target_node(operation)?.to_owned();
        let importer = self
            .ensure_move_pod(
                workspace,
                operation,
                &MovePod {
                    side: Side::Import,
                    node: &node,
                    peer_ip: None,
                    image: &image,
                    seed: seeding,
                },
                None,
            )
            .await?;
        if move_pod_failed(&importer)? {
            return Err(move_helper_failure(Side::Import, &importer));
        }
        let succeeded = importer
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            == Some("Succeeded");
        if succeeded && !seeding {
            return Err(
                "destination importer ended before the source workspace stopped".to_owned(),
            );
        }
        if !succeeded
            && !importer.status.as_ref().is_some_and(|status| {
                status
                    .conditions
                    .iter()
                    .flatten()
                    .any(|condition| condition.type_ == "Ready" && condition.status == "True")
            })
        {
            return Ok(false);
        }
        for selected in [&mut operation.home, &mut operation.temporary]
            .into_iter()
            .filter(|selected| selected.source.is_some())
        {
            let binding = side_binding(Side::Import, selected)?;
            let identity = self.shrink_volume_identity(workspace, binding).await?;
            if self
                .move_volume_node(workspace, binding, &identity, None)
                .await?
                != node
                || selected
                    .source_volume
                    .as_ref()
                    .is_none_or(|source| source.storage_class_name != identity.storage_class_name)
            {
                return Err("replacement volume did not bind on the selected node in the original storage class".to_owned());
            }
            selected.destination_volume = Some(identity);
        }
        Ok(true)
    }

    pub(crate) async fn copy_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let image = storage_shrink_image().map_err(safe_error)?;
        self.observe_move_copy(workspace, operation, &image).await
    }

    fn seed_view(operation: &StorageShrinkOperation) -> Result<StorageShrinkOperation, MoveError> {
        let mut seed = operation.clone();
        if operation.request.discard_temporary() {
            // Only the transient seed view omits scratch. Keep both original
            // identities on the operation for fencing, rollback and reclaim.
            seed.temporary.source = None;
        }
        for (role, volume) in [("home", &mut seed.home), ("temporary", &mut seed.temporary)] {
            if volume.source.is_some() {
                // Seed proof binds only the independent clones. The original claims
                // and their final verification fields are never overwritten here.
                volume.source = Some(
                    operation
                        .move_seeds
                        .get(role)
                        .cloned()
                        .ok_or("move seed is missing")?,
                );
            }
        }
        Ok(seed)
    }

    pub(crate) async fn copy_move_seed(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, MoveError> {
        let mut seed = Self::seed_view(operation)?;
        if operation.request.local_project().is_some() {
            // WFFC clones may still be Pending until their exporters schedule.
            for (_, volume) in selected_volumes(&seed) {
                self.observe_shrink_claim(workspace, side_binding(Side::Export, volume)?, false)
                    .await?;
            }
            return self
                .advance_delta_from(workspace, operation, Some(&seed))
                .await;
        }
        let source = self.storage_move_source_node(workspace, operation).await?;
        let image = storage_shrink_image().map_err(safe_error)?;
        let ready =
            if selected_volumes(&seed).all(|(_, volume)| volume.destination_volume.is_some()) {
                Ok(true)
            } else {
                self.prepare_full_move_importer(workspace, &mut seed, true)
                    .await
            };
        let result = match ready {
            Ok(true) => {
                operation
                    .home
                    .destination_volume
                    .clone_from(&seed.home.destination_volume);
                operation
                    .temporary
                    .destination_volume
                    .clone_from(&seed.temporary.destination_volume);
                self.observe_move_copy_at(workspace, &mut seed, &image, Some(&source))
                    .await
            }
            Ok(false) => Ok(false),
            Err(error) => Err(error.into()),
        };
        operation.helper_pod_uids = seed.helper_pod_uids;
        result
    }

    async fn observe_move_copy(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        image: &str,
    ) -> Result<bool, MoveError> {
        self.observe_move_copy_at(workspace, operation, image, None)
            .await
    }

    async fn observe_move_copy_at(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        image: &str,
        seed_node: Option<&str>,
    ) -> Result<bool, MoveError> {
        let target = move_target_node(operation)?.to_owned();
        let importer = self
            .ensure_move_pod(
                workspace,
                operation,
                &MovePod {
                    side: Side::Import,
                    node: &target,
                    peer_ip: None,
                    image,
                    seed: seed_node.is_some(),
                },
                None,
            )
            .await?;
        let import_proof = move_pod_evidence(Side::Import, &importer)?;
        let (peer_ip, existing_exporter) = self
            .move_export_peer(workspace, operation, &importer)
            .await?;
        let source_node;
        let source = if let Some(node) = seed_node {
            node
        } else {
            source_node = self.storage_move_source_node(workspace, operation).await?;
            &source_node
        };
        let exporter = self
            .ensure_move_pod(
                workspace,
                operation,
                &MovePod {
                    side: Side::Export,
                    node: source,
                    peer_ip: Some(peer_ip),
                    image,
                    seed: seed_node.is_some(),
                },
                existing_exporter,
            )
            .await?;
        let export_proof = move_pod_evidence(Side::Export, &exporter)?;
        let (Some(import_proof), Some(export_proof)) = (import_proof, export_proof) else {
            return Ok(false);
        };
        if seed_node.is_some() {
            compare_move_evidence(
                operation,
                &import_proof,
                &export_proof,
                ProofKind::SeedMetadata,
            )?;
        } else {
            record_move_evidence(operation, &import_proof, &export_proof)?;
        }
        Ok(true)
    }

    async fn move_export_peer(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        importer: &Pod,
    ) -> Result<(IpAddr, Option<Pod>), MoveError> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let exporter_name = Side::Export.resource_name(operation);
        if let Some(exporter) = pods
            .get_opt(&exporter_name)
            .await
            .map_err(MoveError::Observe)?
        {
            self.validate_move_metadata(workspace, operation, Side::Export, &exporter.metadata)?;
            if operation
                .helper_pod_uids
                .get(&exporter_name)
                .is_some_and(|uid| exporter.metadata.uid.as_ref() != Some(uid))
            {
                return Err("storage move exporter Pod UID changed".into());
            }
            return Ok((select_move_peer(importer, Some(&exporter))?, Some(exporter)));
        }
        if operation.helper_pod_uids.contains_key(&exporter_name) {
            return Err(
                "storage move exporter Pod disappeared; refusing a new copy attempt".into(),
            );
        }
        Ok((select_move_peer(importer, None)?, None))
    }

    async fn ensure_move_pod(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        plan: &MovePod<'_>,
        existing: Option<Pod>,
    ) -> Result<Pod, MoveError> {
        let name = plan.side.resource_name(operation);
        let metadata = self.move_metadata(workspace, operation, plan.side);
        self.ensure_move_policy(workspace, operation, plan.side, metadata.clone())
            .await?;
        let pods = Api::<Pod>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let desired = move_pod(operation, metadata, plan)?;
        let existing = if plan.side == Side::Import {
            pods.get_opt(&name).await.map_err(MoveError::Observe)?
        } else {
            existing
        };
        let pod = match existing {
            Some(pod) => pod,
            None if operation.helper_pod_uids.contains_key(&name) => {
                return Err(format!(
                    "storage move {} Pod disappeared; refusing a new copy attempt",
                    plan.side.name()
                )
                .into());
            }
            None => pods
                .create(&PostParams::default(), &desired)
                .await
                .map_err(safe_error)?,
        };
        self.validate_move_metadata(workspace, operation, plan.side, &pod.metadata)?;
        validate_helper_spec(&pod, &desired)?;
        let uid = pod.uid().ok_or("storage move Pod UID is missing")?;
        let expected_uid = operation
            .helper_pod_uids
            .entry(name)
            .or_insert_with(|| uid.clone());
        if *expected_uid != uid {
            return Err("storage move helper Pod UID changed".into());
        }
        // The scheduler sets nodeName; Scheduled Pod observations must still agree
        // with the required hostname and the replacement PV topology.
        if pod
            .spec
            .as_ref()
            .and_then(|spec| spec.node_name.as_deref())
            .is_some_and(|node| node != plan.node)
        {
            return Err("storage move helper was scheduled on an unexpected node".into());
        }
        Ok(pod)
    }

    pub(crate) async fn verify_move_destination_bindings(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<(), String> {
        Ok(self
            .observe_move_destination_bindings(workspace, operation)
            .await?)
    }

    pub(super) async fn observe_move_destination_bindings(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<(), MoveError> {
        if operation.request.local_project().is_some() {
            return self.observe_project_target(workspace, operation).await;
        }
        for (_, volume) in selected_volumes(operation) {
            let destination = side_binding(Side::Import, volume)?;
            let identity = volume
                .destination_volume
                .as_ref()
                .ok_or("replacement PV identity is missing")?;
            if self
                .move_volume_node(workspace, destination, identity, Some(operation.id))
                .await?
                != move_target_node(operation)?
            {
                return Err("replacement volume no longer belongs to the selected node".into());
            }
        }
        Ok(())
    }

    pub(crate) async fn clean_failed_move_destinations(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let mut complete = true;
        for volume in [&operation.home, &operation.temporary] {
            let Some(binding) = volume.destination.as_ref() else {
                continue;
            };
            if [
                &workspace.home_volume_binding,
                &workspace.scratch_volume_binding,
            ]
            .into_iter()
            .any(|current| {
                current
                    .as_ref()
                    .is_some_and(|current| current.claim_name == binding.claim_name)
            }) {
                return Err(
                    "workspace references the replacement claim; refusing removal".to_owned(),
                );
            }
            if let Some(identity) = volume.destination_volume.as_ref() {
                complete &= self
                    .delete_shrink_claim(workspace, binding, identity)
                    .await?;
            } else if let Some(claim) = claims
                .get_opt(&binding.claim_name)
                .await
                .map_err(safe_error)?
            {
                complete = false;
                if claim.metadata.deletion_timestamp.is_none() {
                    self.delete_pending_move_claim(workspace, operation, binding, claim, &claims)
                        .await?;
                }
            }
        }
        Ok(complete)
    }

    async fn delete_pending_move_claim(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        binding: &WorkspaceHomeVolumeBinding,
        claim: PersistentVolumeClaim,
        claims: &Api<PersistentVolumeClaim>,
    ) -> Result<(), String> {
        self.shrink_owned(&claim.metadata, workspace)?;
        if claim.metadata.uid.as_ref() != Some(&binding.claim_uid)
            || claim
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OPERATION_LABEL))
                != Some(&operation.id.to_string())
        {
            return Err("replacement claim ownership changed during cleanup".to_owned());
        }
        // A first consumer can be deleted concurrently with PVC binding.
        // Capture a bound PV identity durably on the next reconciliation.
        if claim
            .spec
            .as_ref()
            .is_some_and(|spec| spec.volume_name.is_some())
        {
            return Ok(());
        }
        self.ensure_claim_unmounted(workspace, binding).await?;
        claims
            .delete(&binding.claim_name, &move_delete_params(claim.metadata))
            .await
            .map_err(safe_error)?;
        Ok(())
    }

    pub(super) fn move_metadata(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        side: Side,
    ) -> ObjectMeta {
        let mut labels = self.builder.labels(workspace.id);
        labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
        labels.insert(MOVE_ROLE_LABEL.to_owned(), side.name().to_owned());
        labels.insert(COMPONENT_LABEL.to_owned(), "storage-move".to_owned());
        ObjectMeta {
            name: Some(side.resource_name(operation)),
            namespace: Some(workspace.runtime.namespace().to_owned()),
            labels: Some(labels),
            ..Default::default()
        }
    }

    fn validate_move_metadata(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        side: Side,
        metadata: &ObjectMeta,
    ) -> Result<(), String> {
        self.shrink_owned(metadata, workspace)?;
        if metadata.name.as_deref() != Some(side.resource_name(operation).as_str())
            || !metadata.labels.as_ref().is_some_and(|labels| {
                labels.get(OPERATION_LABEL) == Some(&operation.id.to_string())
                    && labels.get(MOVE_ROLE_LABEL).map(String::as_str) == Some(side.name())
            })
        {
            return Err("storage move resource operation/role does not match".to_owned());
        }
        Ok(())
    }

    async fn ensure_move_policy(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        side: Side,
        metadata: ObjectMeta,
    ) -> Result<(), MoveError> {
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let desired = move_policy(operation, side, metadata)?;
        let policy = match policies
            .get_opt(&side.resource_name(operation))
            .await
            .map_err(MoveError::Observe)?
        {
            Some(policy) => policy,
            None if !operation
                .helper_pod_uids
                .contains_key(&side.resource_name(operation)) =>
            {
                policies
                    .create(&PostParams::default(), &desired)
                    .await
                    .map_err(safe_error)?
            }
            None => return Err("storage move helper lost its transport NetworkPolicy".into()),
        };
        self.validate_move_metadata(workspace, operation, side, &policy.metadata)?;
        Ok(validate_move_policy(&policy, &desired)?)
    }

    pub(super) async fn ensure_move_credentials(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<(), String> {
        // Kubernetes errors on Secret objects may contain request/serialized data.
        // Report only the operation and the failing step, never the API body.
        let secrets = Api::<Secret>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let importer = Side::Import.resource_name(operation);
        let exporter = Side::Export.resource_name(operation);
        let (import, export) =
            tokio::try_join!(secrets.get_opt(&importer), secrets.get_opt(&exporter))
                .map_err(|_| "could not read storage move credentials")?;
        match (import, export) {
            (Some(import), Some(export)) => {
                self.validate_move_metadata(workspace, operation, Side::Import, &import.metadata)?;
                self.validate_move_metadata(workspace, operation, Side::Export, &export.metadata)?;
                validate_move_secret_pair(&import, &export)
            }
            (None, None) if operation.helper_pod_uids.is_empty() => {
                let credentials = issue_move_certs().await?;
                for (side, data) in Side::ALL.into_iter().zip(credentials) {
                    let secret = Secret {
                        metadata: self.move_metadata(workspace, operation, side),
                        immutable: Some(true),
                        data: Some(data),
                        type_: Some("Opaque".to_owned()),
                        ..Secret::default()
                    };
                    secrets
                        .create(&PostParams::default(), &secret)
                        .await
                        .map_err(|_| "could not create storage move credentials")?;
                }
                Ok(())
            }
            _ => Err(
                "storage move certificate pair is incomplete; restart the move after cleanup"
                    .to_owned(),
            ),
        }
    }

    pub(super) async fn remove_move_support(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, String> {
        let policies =
            Api::<NetworkPolicy>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let secrets = Api::<Secret>::namespaced(self.client.clone(), workspace.runtime.namespace());
        let mut gone = true;
        for side in Side::ALL {
            let name = side.resource_name(operation);
            if let Some(policy) = policies.get_opt(&name).await.map_err(safe_error)? {
                gone = false;
                if policy.metadata.deletion_timestamp.is_none() {
                    self.validate_move_metadata(workspace, operation, side, &policy.metadata)?;
                    policies
                        .delete(&name, &move_delete_params(policy.metadata))
                        .await
                        .map_err(safe_error)?;
                }
            }
            if let Some(secret) = secrets
                .get_opt(&name)
                .await
                .map_err(|_| "could not locate storage move credentials for cleanup")?
            {
                gone = false;
                if secret.metadata.deletion_timestamp.is_none() {
                    self.validate_move_metadata(workspace, operation, side, &secret.metadata)?;
                    secrets
                        .delete(&name, &move_delete_params(secret.metadata))
                        .await
                        .map_err(|_| "could not remove storage move credentials")?;
                }
            }
        }
        Ok(gone)
    }
}

pub(super) fn move_target_node(operation: &StorageShrinkOperation) -> Result<&str, String> {
    operation
        .request
        .move_to
        .as_ref()
        .map(|target| target.node_name.as_str())
        .ok_or_else(|| "move destination is missing".to_owned())
}

fn select_move_peer(importer: &Pod, existing_exporter: Option<&Pod>) -> Result<IpAddr, String> {
    if let Some(exporter) = existing_exporter {
        // The socket address is immutable after creation. Terminal importer
        // Pods may no longer report their IP when we read successful proofs.
        return exporter
            .spec
            .as_ref()
            .and_then(|spec| spec.containers.first())
            .and_then(|container| container.args.as_ref())
            .and_then(|args| args.get(2))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| "storage move exporter has no valid peer address".to_owned());
    }
    importer
        .status
        .as_ref()
        .filter(|status| status.phase.as_deref() == Some("Running"))
        .and_then(|status| status.pod_ip.as_deref())
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "active destination importer has no Pod IP".to_owned())
}

pub(in crate::kubernetes::client) fn topolvm_node(pv: &PersistentVolume) -> Option<String> {
    let terms = &pv
        .spec
        .as_ref()?
        .node_affinity
        .as_ref()?
        .required
        .as_ref()?
        .node_selector_terms;
    let mut node = None;
    for term in terms {
        let topology = term
            .match_expressions
            .iter()
            .flatten()
            .find(|item| item.key == "topology.topolvm.io/node" && item.operator == "In")?;
        let [selected] = topology.values.as_deref()? else {
            return None;
        };
        if node.as_ref().is_some_and(|existing| existing != selected) {
            return None;
        }
        node = Some(selected.clone());
    }
    node
}

pub(super) fn move_delete_params(metadata: ObjectMeta) -> DeleteParams {
    DeleteParams {
        preconditions: Some(Preconditions {
            uid: metadata.uid,
            resource_version: metadata.resource_version,
        }),
        ..DeleteParams::default()
    }
}

fn validate_move_secret_pair(import: &Secret, export: &Secret) -> Result<(), String> {
    let valid = |secret: &Secret| {
        secret.immutable == Some(true)
            && secret.data.as_ref().is_some_and(|data| {
                data.len() == 3
                    && ["ca.crt", "tls.crt", "tls.key"]
                        .into_iter()
                        .all(|name| data.get(name).is_some_and(|value| !value.0.is_empty()))
            })
    };
    if !valid(import)
        || !valid(export)
        || import.data.as_ref().and_then(|data| data.get("ca.crt"))
            != export.data.as_ref().and_then(|data| data.get("ca.crt"))
    {
        return Err(
            "storage move credentials do not match the expected certificate pair".to_owned(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProofKind {
    #[default]
    Full,
    SeedMetadata,
}

#[derive(Deserialize)]
struct MoveEvidence<'a> {
    operation_id: uuid::Uuid,
    role: String,
    #[serde(default)]
    proof_kind: ProofKind,
    volumes: BTreeMap<String, VolumeEvidence>,
    #[serde(skip)]
    message: &'a str,
}

impl<'a> MoveEvidence<'a> {
    fn parse(message: &'a str) -> Result<Self, String> {
        let mut evidence: Self = serde_json::from_str(message)
            .map_err(|_| "storage move helper did not return valid proof")?;
        evidence.message = message;
        Ok(evidence)
    }
}

#[derive(Deserialize)]
struct VolumeEvidence {
    claim_uid: String,
    sha256: Option<String>,
    seed_metadata_sha256: Option<String>,
    entries: u64,
}

impl VolumeEvidence {
    fn digest(&self, kind: ProofKind) -> Option<&str> {
        match (
            kind,
            self.sha256.as_deref(),
            self.seed_metadata_sha256.as_deref(),
        ) {
            (ProofKind::Full, Some(digest), None)
            | (ProofKind::SeedMetadata, None, Some(digest)) => Some(digest),
            _ => None,
        }
    }
}

pub(super) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn proof_category_differs(
    origin: &serde_json::Value,
    received: &serde_json::Value,
    category: &str,
) -> Option<bool> {
    let origin = origin.get(category)?.as_str()?;
    let received = received.get(category)?.as_str()?;
    (is_sha256(origin) && is_sha256(received)).then_some(origin != received)
}

pub(super) fn move_pod_failed(pod: &Pod) -> Result<bool, String> {
    if pod.metadata.deletion_timestamp.is_some() {
        return Err("storage move helper was deleted".to_owned());
    }
    Ok(pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        == Some("Failed"))
}

fn move_pod_evidence(side: Side, pod: &Pod) -> Result<Option<MoveEvidence<'_>>, String> {
    if move_pod_failed(pod)? {
        return Err(move_helper_failure(side, pod));
    }
    let Some(status) = pod
        .status
        .as_ref()
        .filter(|status| status.phase.as_deref() == Some("Succeeded"))
    else {
        return Ok(None);
    };
    let termination = status
        .container_statuses
        .iter()
        .flatten()
        .find(|container| container.name == "migrate")
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .filter(|terminated| terminated.exit_code == 0)
        .ok_or("successful storage move helper has no successful container termination")?;
    let evidence = MoveEvidence::parse(termination.message.as_deref().unwrap_or_default())?;
    Ok(Some(evidence))
}

fn move_helper_failure(side: Side, pod: &Pod) -> String {
    let failure = pod.status.as_ref().and_then(|status| {
        let container = status
            .container_statuses
            .iter()
            .flatten()
            .find(|container| container.name == "migrate")?;
        let termination = container.state.as_ref()?.terminated.as_ref()?;
        let data: serde_json::Value = serde_json::from_str(termination.message.as_deref()?).ok()?;
        let stage = match data.get("stage")?.as_str()? {
            "configuration" => "configuring the helper",
            "tls" => "establishing the authenticated connection",
            "tls-setup" => "loading TLS credentials",
            "tcp-connect" => "opening the TCP connection to the destination",
            "tcp-listen" => "listening for the source TCP connection",
            "tls-handshake" => "authenticating the TLS peer",
            "protocol" => "checking the storage move protocol",
            "home-archive" | "home-sockets" => "copying Home",
            "temporary-archive" | "temporary-sockets" => "copying temporary storage",
            "home-verify" => "verifying Home",
            "temporary-verify" => "verifying temporary storage",
            "close" => "closing the authenticated connection",
            _ => return None,
        };
        let reason = match data.get("reason").and_then(serde_json::Value::as_str) {
            Some("certificate-rejected") => "peer certificate rejected",
            Some("tls-error") => "TLS error",
            Some("timeout") => "timed out",
            Some("EADDRINUSE") => "address already in use",
            Some("EADDRNOTAVAIL") => "address unavailable",
            Some("ECONNREFUSED") => "connection refused (ECONNREFUSED)",
            Some("ECONNRESET") => "connection reset (ECONNRESET)",
            Some("EHOSTUNREACH") => "destination host unreachable",
            Some("ENETUNREACH") => "destination network unreachable",
            Some("archive-no-space") => "destination filesystem ran out of space",
            Some("archive-quota") => "destination filesystem quota was reached",
            Some("archive-read-only") => "destination filesystem was read-only",
            Some("archive-permission") => "destination filesystem denied an archive operation",
            Some("archive-extraction") => "archive extraction failed",
            _ => return Some(format!(" while {stage}")),
        };
        Some(format!(" while {stage}: {reason}"))
    });
    let action = failure.unwrap_or_default();
    format!("storage move {} helper failed{action}", side.name())
}

fn validate_move_evidence(
    operation: &StorageShrinkOperation,
    side: Side,
    evidence: &MoveEvidence<'_>,
    kind: ProofKind,
) -> Result<(), String> {
    if evidence.proof_kind != kind {
        return Err("storage move proof does not match the expected verification phase".to_owned());
    }
    if evidence.operation_id != operation.id
        || evidence.role != side.name()
        || evidence.volumes.len() != selected_volumes(operation).count()
    {
        return Err(
            "storage move proof does not match the operation, helper, or volume set".to_owned(),
        );
    }
    for (role, selected) in selected_volumes(operation) {
        let binding = side_binding(side, selected)?;
        let proof = evidence
            .volumes
            .get(role)
            .ok_or("storage move proof is missing a selected volume")?;
        if proof.claim_uid != binding.claim_uid || !proof.digest(kind).is_some_and(is_sha256) {
            return Err(format!(
                "{role} storage move evidence does not match its claim or SHA-256 format"
            ));
        }
    }
    Ok(())
}

fn compare_move_evidence(
    operation: &StorageShrinkOperation,
    import: &MoveEvidence<'_>,
    export: &MoveEvidence<'_>,
    kind: ProofKind,
) -> Result<(), String> {
    validate_move_evidence(operation, Side::Import, import, kind)?;
    validate_move_evidence(operation, Side::Export, export, kind)?;
    let mut mismatch = None;
    let mut diagnostics = None;
    for (role, received) in &import.volumes {
        let origin = &export.volumes[role];
        if origin.entries == received.entries && origin.digest(kind) == received.digest(kind) {
            continue;
        }
        // Keep diagnostics in the controller log before rollback removes the helpers.
        // Parse optional diagnostics only after the authoritative verification fails.
        let (source_json, replacement_json) = diagnostics.get_or_insert_with(|| {
            let parse =
                |message| serde_json::from_str::<serde_json::Value>(message).unwrap_or_default();
            (parse(export.message), parse(import.message))
        });
        let source_categories = &source_json["volumes"][role]["proof_categories"];
        let replacement_categories = &replacement_json["volumes"][role]["proof_categories"];
        let [paths_differ, metadata_differ, content_differ] =
            ["paths", "metadata", "content"].map(|category| {
                proof_category_differs(source_categories, replacement_categories, category)
            });
        let sizes_differ =
            proof_category_differs(source_categories, replacement_categories, "sizes");
        let metadata_fields = [
            ("mode", "permissions"),
            ("ownership", "ownership"),
            ("mtime", "modification times"),
            ("xattrs", "ACLs or extended attributes"),
            ("links", "links or device metadata"),
        ]
        .into_iter()
        .filter_map(|(field, label)| {
            (proof_category_differs(source_categories, replacement_categories, field) == Some(true))
                .then_some(label)
        })
        .collect::<Vec<_>>();
        tracing::warn!(
            operation_id = %operation.id,
            volume_role = role.as_str(),
            source_entries = origin.entries,
            replacement_entries = received.entries,
            paths_differ,
            metadata_differ,
            content_differ,
            sizes_differ,
            root_metadata_differs = proof_category_differs(source_categories, replacement_categories, "root"),
            metadata_fields = ?metadata_fields,
            "storage move volume proofs differ"
        );
        mismatch.get_or_insert_with(|| {
            if origin.entries != received.entries {
                return format!(
                    "{role} storage move entry counts differ (source {}, replacement {})",
                    origin.entries, received.entries
                );
            }
            let (phase, data_differ, data_label) = match kind {
                ProofKind::Full => ("", content_differ, "file content"),
                ProofKind::SeedMetadata => (" seed", sizes_differ, "file sizes"),
            };
            let differences = [paths_differ, metadata_differ, data_differ];
            if let [Some(paths), Some(metadata), Some(data)] = differences
                && (paths || metadata || data)
            {
                let metadata_label = if !paths && !metadata_fields.is_empty() {
                    format!("file metadata: {}", metadata_fields.join(", "))
                } else {
                    "file metadata".into()
                };
                let categories = [
                    paths.then_some("file paths or types"),
                    metadata.then_some(metadata_label.as_str()),
                    data.then_some(data_label),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", ");
                return format!("{role} storage move{phase} checksums differ ({categories})");
            }
            match kind {
                ProofKind::Full => format!("{role} storage move metadata or content checksums differ with matching entry counts"),
                ProofKind::SeedMetadata => format!("{role} storage move seed paths, sizes, or metadata differ with matching entry counts"),
            }
        });
    }
    mismatch.map_or(Ok(()), Err)
}

fn record_move_evidence(
    operation: &mut StorageShrinkOperation,
    import: &MoveEvidence<'_>,
    export: &MoveEvidence<'_>,
) -> Result<(), String> {
    compare_move_evidence(operation, import, export, ProofKind::Full)?;
    for (role, proof) in &import.volumes {
        let volume = if role == "home" {
            &mut operation.home
        } else {
            &mut operation.temporary
        };
        volume.digest.clone_from(&proof.sha256);
        volume.verified = true;
    }
    Ok(())
}

#[cfg(test)]
#[path = "move_tests.rs"]
mod tests;
