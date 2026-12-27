//! Rollback of replacement claims only. Retained source reclamation is a
//! separate operation and requires verification of the active destination.
use super::{
    Api, KubernetesCoordinator, OPERATION_LABEL, PersistentVolumeClaim, StorageShrinkOperation,
    Workspace, WorkspaceHomeVolumeBinding, move_controller::move_delete_params, safe_error,
};

impl KubernetesCoordinator {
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
            .flatten()
            .any(|current| current.claim_name == binding.claim_name)
            {
                return Err(
                    "workspace references the replacement claim; refusing removal".to_owned(),
                );
            }
            if let Some(identity) = volume.destination_volume.as_ref() {
                complete &= self
                    .delete_shrink_claim(workspace, binding, identity)
                    .await?;
            } else {
                complete &= self
                    .clean_unrecorded_destination(workspace, operation, binding, &claims)
                    .await?;
            }
        }
        Ok(complete)
    }

    async fn clean_unrecorded_destination(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
        binding: &WorkspaceHomeVolumeBinding,
        claims: &Api<PersistentVolumeClaim>,
    ) -> Result<bool, String> {
        let Some(claim) = claims
            .get_opt(&binding.claim_name)
            .await
            .map_err(safe_error)?
        else {
            return Ok(true);
        };
        if claim.metadata.deletion_timestamp.is_some() {
            return Ok(false);
        }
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
            return Ok(false);
        }
        self.ensure_claim_unmounted(workspace, binding).await?;
        claims
            .delete(&binding.claim_name, &move_delete_params(claim.metadata))
            .await
            .map_err(safe_error)?;
        Ok(false)
    }
}
