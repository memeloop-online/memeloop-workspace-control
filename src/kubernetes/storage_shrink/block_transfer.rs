//! An administrator owns the node-side writer and attests closure and readback.
//! The controller only GETs its Secret; the annotation is not an authorization.
use super::*;
use crate::storage::{BlockTransfer, StorageShrinkPhase};
use k8s_openapi::api::core::v1::Secret;
use uuid::Uuid;

const INVALID: &str = "invalid or expired block transfer authorization";
const BAD_RECEIPT: &str = "invalid block transfer receipt";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authorization {
    workspace_id: Uuid,
    actor_user_id: Uuid,
    expected_generation: u64,
    source_home_uid: String,
    source_temporary_uid: String,
    target_node: String,
    expires_at: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    pvc_uid: String,
    pv_uid: String,
    csi_handle: String,
}

impl Endpoint {
    fn matches(
        &self,
        binding: Option<&WorkspaceHomeVolumeBinding>,
        identity: Option<&StorageVolumeIdentity>,
    ) -> bool {
        binding.is_some_and(|claim| claim.claim_uid == self.pvc_uid)
            && identity.is_some_and(|pv| {
                pv.csi_driver == "topolvm.io"
                    && pv.pv_uid == self.pv_uid
                    && pv.csi_volume_handle == self.csi_handle
            })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeReceipt {
    source: Endpoint,
    target: Endpoint,
    source_sha256: String,
    readback_sha256: String,
    closed: bool,
}

impl VolumeReceipt {
    fn validate(&self, volume: &StorageShrinkVolume) -> Result<(), String> {
        if !self.closed
            || self.source_sha256 != self.readback_sha256
            || !move_controller::is_sha256(&self.source_sha256)
            || !self
                .source
                .matches(volume.source.as_ref(), volume.source_volume.as_ref())
            || !self.target.matches(
                volume.destination.as_ref(),
                volume.destination_volume.as_ref(),
            )
        {
            return Err(BAD_RECEIPT.into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    stage: String,
    #[serde(default)]
    challenge: Option<Uuid>,
    operation_id: Uuid,
    home: VolumeReceipt,
    temporary: VolumeReceipt,
}

impl Receipt {
    fn validate(&self, operation: &StorageShrinkOperation) -> Result<(), String> {
        if self.operation_id != operation.id {
            return Err(BAD_RECEIPT.into());
        }
        self.home.validate(&operation.home)?;
        self.temporary.validate(&operation.temporary)
    }
}

fn authorize(
    secret: &Secret,
    operation: &StorageShrinkOperation,
    now: i64,
) -> Result<BlockTransfer, String> {
    let data = secret.data.as_ref().ok_or(INVALID)?;
    let auth: Authorization = serde_json::from_slice(&data.get("authorization").ok_or(INVALID)?.0)
        .map_err(|_| INVALID)?;
    let transfer = BlockTransfer {
        name: secret.metadata.name.clone().ok_or(INVALID)?,
        uid: secret
            .metadata
            .uid
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?,
        expires_at: auth.expires_at,
    };
    if secret.type_.as_deref() != Some("Opaque")
        || secret.metadata.deletion_timestamp.is_some()
        // A pinned retry can find a seed published after PVC creation but
        // before the controller saved their UIDs. Check it after adoption.
        || (operation.block_transfer.is_none()
            && (data.contains_key("seed") || data.contains_key("final")))
        || !operation.resume
        || operation.request.reclaim_source
        || !operation.sources_retained
        || operation.workspace_id != auth.workspace_id
        || operation.actor_user_id != auth.actor_user_id
        || operation.request.expected_generation != auth.expected_generation
        || move_controller::move_target_node(operation)? != auth.target_node
        || auth.expires_at <= now
        || operation
            .block_transfer
            .as_ref()
            .is_some_and(|pinned| pinned != &transfer)
    {
        return Err(INVALID.into());
    }
    for (volume, uid) in [
        (&operation.home, auth.source_home_uid),
        (&operation.temporary, auth.source_temporary_uid),
    ] {
        let source = volume.source.as_ref().ok_or(INVALID)?;
        if source.claim_uid != uid || volume.target_gib != Some(source.capacity_gib) {
            return Err(INVALID.into());
        }
    }
    Ok(transfer)
}

fn receipt(secret: &Secret, key: &str, challenge: Option<Uuid>) -> Result<Option<Receipt>, String> {
    let Some(bytes) = secret.data.as_ref().and_then(|data| data.get(key)) else {
        return Ok(None);
    };
    let proof: Receipt = serde_json::from_slice(&bytes.0).map_err(|_| BAD_RECEIPT)?;
    if proof.stage != key || proof.challenge != challenge || (key == "final" && challenge.is_none())
    {
        return Err(BAD_RECEIPT.into());
    }
    Ok(Some(proof))
}

fn current_receipt(
    secret: &Secret,
    operation: &StorageShrinkOperation,
) -> Result<Option<Receipt>, String> {
    use StorageShrinkPhase::{Copying, Queued, Stopping, Switching};
    let seed = receipt(secret, "seed", None)?;
    let final_receipt = receipt(secret, "final", operation.block_transfer_challenge)?;
    match operation.phase {
        Queued | Stopping if final_receipt.is_some() => {
            Err("block transfer final receipt arrived before cutover".into())
        }
        Queued if !operation.move_seed_complete => Ok(seed),
        Queued | Stopping => Ok(Some(seed.ok_or(BAD_RECEIPT)?)),
        Switching if final_receipt.is_none() => Err(BAD_RECEIPT.into()),
        Copying | Switching => {
            seed.ok_or(BAD_RECEIPT)?.validate(operation)?;
            Ok(final_receipt)
        }
        _ => Err(BAD_RECEIPT.into()),
    }
}

impl KubernetesCoordinator {
    async fn block_secret(&self, workspace: &Workspace, name: &str) -> Result<Secret, MoveError> {
        let suffix = name.strip_prefix("mwc-block-").ok_or(INVALID)?;
        let id = Uuid::parse_str(suffix).map_err(|_| INVALID)?;
        if id.is_nil() || id.to_string() != suffix {
            return Err(INVALID.into());
        }
        Api::<Secret>::namespaced(self.client.clone(), workspace.runtime.namespace())
            .get(name)
            .await
            .map_err(MoveError::Observe)
    }

    pub(crate) async fn select_block_transfer(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        name: &str,
        now: i64,
    ) -> Result<BlockTransfer, MoveError> {
        let secret = self.block_secret(workspace, name).await?;
        let transfer = authorize(&secret, operation, now)?;
        if transfer.name != name {
            return Err(INVALID.into());
        }
        Ok(transfer)
    }

    // No PVC/PV polling during the copy. The writer publishes both roles in a
    // single Secret update after WFFC binding, verification and device closure.
    pub(crate) async fn observe_block_transfer(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<bool, MoveError> {
        use StorageShrinkPhase::{Copying, Queued, Switching};
        let pinned = operation.block_transfer.as_ref().ok_or(INVALID)?;
        let secret = self.block_secret(workspace, &pinned.name).await?;
        authorize(&secret, operation, now)?;
        let Some(proof) = current_receipt(&secret, operation)? else {
            return Ok(false);
        };
        if operation.phase == Queued && !operation.move_seed_complete {
            for volume in [&mut operation.home, &mut operation.temporary] {
                let target = volume.destination.as_ref().ok_or(BAD_RECEIPT)?;
                let claim = self.observe_shrink_claim(workspace, target, true).await?;
                volume.destination_volume =
                    Some(self.volume_identity_for_claim(target, &claim).await?);
            }
        }
        proof.validate(operation)?;
        tokio::try_join!(
            self.storage_move_source_node(workspace, operation),
            self.observe_move_destination_bindings(workspace, operation),
        )?;
        if operation.phase == Switching
            && (operation.home.digest.as_ref() != Some(&proof.home.source_sha256)
                || operation.temporary.digest.as_ref() != Some(&proof.temporary.source_sha256))
        {
            return Err(BAD_RECEIPT.into());
        }
        if operation.phase == Copying {
            for (volume, digest) in [
                (&mut operation.home, proof.home.source_sha256),
                (&mut operation.temporary, proof.temporary.source_sha256),
            ] {
                volume.digest = Some(digest);
                volume.verified = true;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "block_transfer_tests.rs"]
mod tests;
