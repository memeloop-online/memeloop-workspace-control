use k8s_openapi::{
    api::core::v1::{
        PersistentVolumeClaimSpec, TypedLocalObjectReference, VolumeResourceRequirements,
    },
    apimachinery::pkg::api::resource::Quantity,
};

use super::*;

const SEED_ROLE: &str = "move-seed";
const SEED_SOURCE_UID_ANNOTATION: &str = "workspace.memeloop.dev/move-seed-source-uid";

impl KubernetesCoordinator {
    pub(super) async fn observe_quick_seed(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        role: &str,
        mounted: bool,
    ) -> Result<bool, MoveError> {
        let seed = operation.move_seeds.get(role).ok_or("missing move seed")?;
        let claim = match self.read_shrink_binding(workspace, seed, true).await {
            // Older controllers removed the clone before stopping. Only a
            // missing PVC (not a missing PV or storage class) permits fallback.
            Err(MoveError::Observe(kube::Error::Api(status))) if status.code == 404 => {
                return if mounted {
                    Err(MoveError::QuickSeedLost)
                } else {
                    Ok(false)
                };
            }
            result => result?,
        };
        self.validate_seed_claim(workspace, operation, role, &claim)?;
        let identity = self.volume_identity_for_claim(seed, &claim).await?;
        validate_seed_volume(operation, &identity)?;
        if claim.metadata.deletion_timestamp.is_some() {
            // PVC protection can keep this exact clone alive until reset
            // removes the exporter. Never start a new mount during deletion.
            return if mounted {
                Err(MoveError::QuickSeedLost)
            } else {
                Ok(false)
            };
        }
        Ok(true)
    }

    pub(crate) async fn ensure_move_seed_claim(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        role: &str,
        source: &WorkspaceHomeVolumeBinding,
    ) -> Result<WorkspaceHomeVolumeBinding, MoveError> {
        let volume = seed_volume(workspace, operation, role)?;
        let identity = seed_source_identity(volume)?;
        let name = seed_claim_name(operation, role);
        if volume.source.as_ref() != Some(source) || source.claim_name == name {
            return Err("move seed does not refer to the recorded source claim".into());
        }
        let source_claim = self.observe_shrink_claim(workspace, source, true).await?;
        let source_spec = source_claim
            .spec
            .ok_or("move seed source spec is missing")?;
        if source_spec.volume_name.as_ref() != Some(&identity.pv_name)
            || source_spec.storage_class_name.as_ref() != Some(&identity.storage_class_name)
        {
            return Err("move seed source no longer uses the recorded PV and storage class".into());
        }

        let claims =
            Api::<PersistentVolumeClaim>::namespaced(self.client.clone(), &source.namespace);
        let claim = match claims.get_opt(&name).await.map_err(MoveError::Observe)? {
            Some(claim) => claim,
            None => {
                let mut labels = self.builder.labels(workspace.id);
                labels.insert(OPERATION_LABEL.to_owned(), operation.id.to_string());
                labels.insert(STORAGE_ROLE_LABEL.to_owned(), SEED_ROLE.to_owned());
                let desired = PersistentVolumeClaim {
                    metadata: ObjectMeta {
                        name: Some(name.clone()),
                        namespace: Some(source.namespace.clone()),
                        labels: Some(labels),
                        annotations: Some(BTreeMap::from([(
                            SEED_SOURCE_UID_ANNOTATION.to_owned(),
                            source.claim_uid.clone(),
                        )])),
                        ..Default::default()
                    },
                    spec: Some(PersistentVolumeClaimSpec {
                        access_modes: source_spec.access_modes.clone(),
                        storage_class_name: Some(identity.storage_class_name.clone()),
                        volume_mode: Some("Filesystem".to_owned()),
                        resources: Some(VolumeResourceRequirements {
                            requests: Some(BTreeMap::from([(
                                "storage".to_owned(),
                                Quantity(format!("{}Gi", source.capacity_gib)),
                            )])),
                            ..Default::default()
                        }),
                        data_source: Some(TypedLocalObjectReference {
                            api_group: None,
                            kind: "PersistentVolumeClaim".to_owned(),
                            name: source.claim_name.clone(),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                match claims.create(&PostParams::default(), &desired).await {
                    Ok(claim) => claim,
                    Err(kube::Error::Api(status)) if status.code == 409 => {
                        claims.get(&name).await.map_err(MoveError::Observe)?
                    }
                    Err(error) => return Err(MoveError::Write(error)),
                }
            }
        };
        let spec = self.validate_seed_claim(workspace, operation, role, &claim)?;
        if claim.metadata.deletion_timestamp.is_some() {
            return Err("move seed claim is being removed".into());
        }
        if spec.access_modes != source_spec.access_modes {
            return Err("move seed access modes differ from the source PVC".into());
        }
        seed_binding(source, name, &claim.metadata)
    }

    pub(crate) async fn remove_move_seed_claim(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        role: &str,
    ) -> Result<bool, MoveError> {
        let source = seed_volume(workspace, operation, role)?
            .source
            .as_ref()
            .ok_or("move seed source is missing")?;
        let name = seed_claim_name(operation, role);
        let recorded = operation.move_seeds.get(role);
        let wrong_seed = "refusing to remove a claim other than this operation's move seed";
        let valid_binding = |seed: &WorkspaceHomeVolumeBinding| {
            seed.is_valid()
                && seed.namespace == workspace.runtime.namespace()
                && seed.claim_name == name
                && seed.capacity_gib == source.capacity_gib
                && ![
                    operation.home.source.as_ref(),
                    operation.home.destination.as_ref(),
                    operation.temporary.source.as_ref(),
                    operation.temporary.destination.as_ref(),
                    workspace.home_volume_binding.as_ref(),
                    workspace.scratch_volume_binding.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|binding| {
                    binding.claim_name == seed.claim_name || binding.claim_uid == seed.claim_uid
                })
        };
        if recorded.is_some_and(|seed| !valid_binding(seed)) {
            return Err(wrong_seed.into());
        }

        let claims = Api::<PersistentVolumeClaim>::namespaced(
            self.client.clone(),
            workspace.runtime.namespace(),
        );
        let Some(claim) = claims.get_opt(&name).await.map_err(MoveError::Observe)? else {
            return Ok(true);
        };
        let deleting = claim.metadata.deletion_timestamp.is_some();
        if recorded.is_some_and(|seed| claim.metadata.uid.as_ref() != Some(&seed.claim_uid)) {
            return Err("move seed claim UID changed; refusing removal".into());
        }
        if deleting && recorded.is_some() {
            return Ok(false);
        }
        let spec = self.validate_seed_claim(workspace, operation, role, &claim)?;
        let discovered;
        let seed = if let Some(seed) = recorded {
            seed
        } else {
            // A crash between PVC creation and recording its UID leaves a discoverable seed.
            discovered = seed_binding(source, name.clone(), &claim.metadata)?;
            if !valid_binding(&discovered) {
                return Err(wrong_seed.into());
            }
            &discovered
        };
        if deleting {
            return Ok(false);
        }
        if spec.volume_name.is_some() {
            let identity = self.shrink_volume_identity(workspace, seed).await?;
            validate_seed_volume(operation, &identity)?;
            // This path verifies the bound PV and handles its reclaim policy before deletion.
            return Ok(self.delete_shrink_claim(workspace, seed, &identity).await?);
        }

        self.ensure_claim_unmounted(workspace, seed).await?;
        // The resourceVersion also prevents deleting a claim that has just bound a PV.
        claims
            .delete(
                &seed.claim_name,
                &DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: Some(seed.claim_uid.clone()),
                        resource_version: claim.metadata.resource_version,
                    }),
                    ..Default::default()
                },
            )
            .await
            .map_err(MoveError::Write)?;
        Ok(false)
    }

    fn validate_seed_claim<'a>(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        role: &str,
        claim: &'a PersistentVolumeClaim,
    ) -> Result<&'a PersistentVolumeClaimSpec, MoveError> {
        self.builder
            .verify_delete_ownership(&claim.metadata, workspace.id)
            .map_err(safe_error)?;
        let volume = seed_volume(workspace, operation, role)?;
        let source = volume
            .source
            .as_ref()
            .ok_or("move seed source is missing")?;
        let identity = seed_source_identity(volume)?;
        let spec = claim
            .spec
            .as_ref()
            .ok_or("move seed claim spec is missing")?;
        let requested = spec
            .resources
            .as_ref()
            .and_then(|resources| resources.requests.as_ref())
            .and_then(|requests| requests.get("storage"))
            .and_then(|quantity| home_volume_capacity_bytes(&quantity.0));
        let source_uid = claim
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(SEED_SOURCE_UID_ANNOTATION));
        if !source.is_valid()
            || source.namespace != workspace.runtime.namespace()
            || claim.metadata.namespace.as_deref() != Some(workspace.runtime.namespace())
            || claim.metadata.name.as_deref() != Some(seed_claim_name(operation, role).as_str())
            || !claim.metadata.labels.as_ref().is_some_and(|labels| {
                labels.get(OPERATION_LABEL) == Some(&operation.id.to_string())
                    && labels.get(STORAGE_ROLE_LABEL).map(String::as_str) == Some(SEED_ROLE)
            })
            || source_uid != Some(&source.claim_uid)
            || claim
                .metadata
                .owner_references
                .as_ref()
                .is_some_and(|owners| !owners.is_empty())
            || spec.storage_class_name.as_ref() != Some(&identity.storage_class_name)
            || spec.volume_mode.as_deref() != Some("Filesystem")
            || requested != source.capacity_gib.checked_mul(1 << 30)
            || !spec.data_source.as_ref().is_some_and(|reference| {
                reference
                    .api_group
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
                    && reference.kind == "PersistentVolumeClaim"
                    && reference.name == source.claim_name
            })
        {
            return Err("move seed claim ownership or clone source changed".into());
        }
        Ok(spec)
    }
}

fn validate_seed_volume(
    operation: &StorageShrinkOperation,
    identity: &StorageVolumeIdentity,
) -> Result<(), MoveError> {
    if identity.csi_driver != "topolvm.io" {
        return Err("move seed is bound to a non-TopoLVM volume".into());
    }
    if [
        operation.home.source_volume.as_ref(),
        operation.home.destination_volume.as_ref(),
        operation.temporary.source_volume.as_ref(),
        operation.temporary.destination_volume.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|protected| {
        protected.pv_uid == identity.pv_uid
            || (protected.csi_driver == identity.csi_driver
                && protected.csi_volume_handle == identity.csi_volume_handle)
    }) {
        return Err("move seed PV or storage backend matches a source or destination".into());
    }
    Ok(())
}

fn seed_binding(
    source: &WorkspaceHomeVolumeBinding,
    name: String,
    metadata: &ObjectMeta,
) -> Result<WorkspaceHomeVolumeBinding, MoveError> {
    Ok(WorkspaceHomeVolumeBinding {
        namespace: source.namespace.clone(),
        claim_name: name,
        claim_uid: metadata
            .uid
            .clone()
            .ok_or("move seed claim UID is missing")?,
        capacity_gib: source.capacity_gib,
    })
}

fn seed_volume<'a>(
    workspace: &Workspace,
    operation: &'a StorageShrinkOperation,
    role: &str,
) -> Result<&'a StorageShrinkVolume, MoveError> {
    if operation.workspace_id != workspace.id {
        return Err("move seed belongs to a different workspace".into());
    }
    match role {
        "home" => Ok(&operation.home),
        "temporary" => Ok(&operation.temporary),
        _ => Err("unknown move seed storage role".into()),
    }
}

fn seed_source_identity(volume: &StorageShrinkVolume) -> Result<&StorageVolumeIdentity, MoveError> {
    volume
        .source_volume
        .as_ref()
        .filter(|identity| identity.csi_driver == "topolvm.io")
        .ok_or_else(|| "move seed requires a recorded TopoLVM source PV".into())
}

pub(super) fn seed_claim_name(operation: &StorageShrinkOperation, role: &str) -> String {
    format!("move-{}-{role}-seed", operation.id.simple())
}
