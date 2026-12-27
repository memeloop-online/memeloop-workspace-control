//! Online pre-copy uses clone bindings, never the live workspace claims.
use super::{
    CopyPass, KubernetesCoordinator, MoveError, Side, StorageShrinkOperation, Workspace,
    safe_error, selected_volumes, side_binding, storage_shrink_image,
};

impl KubernetesCoordinator {
    pub(super) fn seed_view(
        operation: &StorageShrinkOperation,
    ) -> Result<StorageShrinkOperation, MoveError> {
        let mut seed = operation.clone();
        if operation.request.discard_temporary() {
            // Keep the original scratch identity for fencing, rollback and reclaim.
            seed.temporary.source = None;
        }
        for (role, volume) in [("home", &mut seed.home), ("temporary", &mut seed.temporary)] {
            if volume.source.is_some() {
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
        let pass = CopyPass::Seed {
            source_node: &source,
        };
        let ready =
            if selected_volumes(&seed).all(|(_, volume)| volume.destination_volume.is_some()) {
                Ok(true)
            } else {
                self.prepare_full_move_importer(workspace, &mut seed, pass)
                    .await
            };
        let importer_ready = matches!(&ready, Ok(true));
        let result = match ready {
            Ok(true) => {
                self.reconcile_move_copy(workspace, &mut seed, &image, pass)
                    .await
            }
            Ok(false) => Ok(false),
            Err(error) => Err(error.into()),
        };
        checkpoint_seed(operation, seed, importer_ready);
        result
    }
}

// A retry must reuse even a partially created helper pair. Only a fully
// prepared importer has checked all destination identities. Never publish
// clone bindings, seed digests or verification flags to the live operation.
pub(super) fn checkpoint_seed(
    operation: &mut StorageShrinkOperation,
    seed: StorageShrinkOperation,
    importer_ready: bool,
) {
    operation.helper_pod_uids = seed.helper_pod_uids;
    if importer_ready {
        operation.home.destination_volume = seed.home.destination_volume;
        operation.temporary.destination_volume = seed.temporary.destination_volume;
    }
}
