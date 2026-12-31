use super::*;
use crate::kubernetes::KubernetesCoordinator;

const LIVE_CUTOVER_SECONDS: i64 = 10 * 60;

pub(super) fn can_repair_delta(
    operation: &StorageShrinkOperation,
    payload: &serde_json::Value,
) -> bool {
    operation.request.move_to.is_some()
        && !operation.switched
        && operation.block_transfer.is_none()
        && payload["reset_delta"] != true
        && !operation.helper_pod_uids.is_empty()
        && (operation.phase == StorageShrinkPhase::Copying
            || (operation.phase == StorageShrinkPhase::Queued && !operation.move_seed_complete))
        && payload["repaired_delta"] != serde_json::json!(operation.phase)
}

impl WorkspaceReconcileHandler {
    pub(super) async fn reset_delta_helpers(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        job: &ClaimedJob,
    ) -> Result<(), JobHandlerError> {
        if !operation.helper_pod_uids.is_empty() {
            if !self
                .coordinator
                .remove_shrink_helpers(workspace, operation)
                .await
                .map_err(job_error)?
            {
                return pending("waiting for failed transfer helpers to unmount");
            }
            operation.helper_pod_uids.clear();
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        let mut payload = job.payload.clone();
        payload["reset_delta"] = false.into();
        payload["repaired_delta"] = serde_json::json!(operation.phase);
        Err(JobHandlerError::PendingWithCheckpoint {
            message: "resuming the transfer with the existing destination".into(),
            payload,
            retry_after_seconds: Some(PENDING_JOB_DELAY_SECONDS),
        })
    }

    async fn provision_move_destinations(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), JobHandlerError> {
        let first_online_prepare = operation.resume && operation.home.source_volume.is_none();
        let transfer = self
            .coordinator
            .discover_shrink_sources(workspace, operation)
            .await
            .map_err(job_error)?;
        let source_node = self
            .coordinator
            .storage_move_source_node(workspace, operation)
            .await
            .map_err(move_observation_error)?;
        if operation.request.local_project().is_some() {
            if transfer.is_some() || operation.block_transfer.is_some() {
                return Err(job_error(
                    "local project migration cannot use a block transfer",
                ));
            }
            self.coordinator
                .adopt_project_target(workspace, operation)
                .await
                .map_err(move_observation_error)?;
        } else if let Some(name) = transfer
            .as_deref()
            .or_else(|| operation.block_transfer.as_ref().map(|t| t.name.as_str()))
        {
            operation.block_transfer = Some(
                self.coordinator
                    .select_block_transfer(workspace, operation, name, unix_timestamp()?)
                    .await
                    .map_err(move_observation_error)?,
            );
        }
        if operation.block_transfer.is_none() {
            operation.move_source_node_ip = self
                .coordinator
                .storage_move_source_node_ip(&source_node)
                .await
                .map_err(job_error)?;
        }
        if !self
            .coordinator
            .pin_ssh_entry_node(workspace, &source_node)
            .await
            .map_err(move_observation_error)?
        {
            return pending("waiting for the SSH Service entry node to be confirmed");
        }
        if operation.request.local_project().is_some() {
            // The administrator owns the single destination; only source clones
            // are provisioned for an online project move.
            return self
                .database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error);
        }
        if first_online_prepare {
            // Pin both the native and external decisions before any create.
            // A retry after a partial create must not re-read the annotation.
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        for role in ["home", "temporary"] {
            let selected = volume(operation, role);
            if let (Some(source), Some(target)) = (selected.source.as_ref(), selected.target_gib) {
                let destination = self
                    .coordinator
                    .create_shrink_destination(workspace, operation, role, source, target)
                    .await
                    .map_err(job_error)?;
                volume_mut(operation, role).destination = Some(destination);
            }
        }
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)
    }

    async fn prepare_local_project_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if operation.project_idmap_max.is_none() {
            if operation.resume {
                self.ensure_running_move_seeds(workspace, operation).await?;
            }
            let previous = operation.helper_pod_uids.len();
            let result = self
                .coordinator
                .preflight_project_ids(workspace, operation)
                .await;
            if let Ok(Some(limit)) = &result {
                operation.project_idmap_max = Some(*limit);
            }
            if previous != operation.helper_pod_uids.len() || operation.project_idmap_max.is_some()
            {
                self.database
                    .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                    .await
                    .map_err(job_error)?;
            }
            result.map_err(move_observation_error)?;
            return pending("checking numeric ownership against both project ID mappings");
        }
        if KubernetesCoordinator::project_probe_helpers_only(operation).map_err(job_error)? {
            if !self
                .coordinator
                .remove_shrink_helpers(workspace, operation)
                .await
                .map_err(job_error)?
            {
                return pending("unmounting project ID mapping probes");
            }
            operation.helper_pod_uids.clear();
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        if operation.resume {
            // Older queued operations marked the ID probe itself as a seed.
            if !operation.has_project_seed_clones() {
                operation.move_seed_complete = false;
            }
            self.seed_running_storage_move(workspace, operation, now)
                .await?;
        }
        self.coordinator
            .observe_project_target(workspace, operation)
            .await
            .map_err(move_observation_error)
    }

    pub(super) async fn prepare_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let provisioning = operation.home.destination.is_none();
        if provisioning {
            self.provision_move_destinations(workspace, operation)
                .await?;
        }
        if operation.request.local_project().is_some() {
            self.prepare_local_project_move(workspace, operation, now)
                .await?;
        } else if operation.block_transfer.is_some() {
            if !self
                .coordinator
                .observe_block_transfer(workspace, operation, unix_timestamp()?)
                .await
                .map_err(move_observation_error)?
            {
                return pending("waiting for the external block seed receipt");
            }
            if !operation.move_seed_complete {
                operation.move_seed_complete = true;
                operation.updated_at = now;
                self.database
                    .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                    .await
                    .map_err(job_error)?;
            }
        } else if operation.resume {
            self.seed_running_storage_move(workspace, operation, now)
                .await?;
        } else {
            let previous = operation.helper_pod_uids.len();
            let importer = self
                .coordinator
                .prepare_move_importer(workspace, operation)
                .await;
            if operation.helper_pod_uids.len() != previous {
                self.database
                    .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                    .await
                    .map_err(job_error)?;
            }
            if !importer.map_err(job_error)? {
                return pending(
                    "waiting for replacement volumes and importer on the destination node",
                );
            }
        }
        if !self
            .coordinator
            .retain_shrink_sources(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending(
                "waiting for the StatefulSet controller to observe source volume retention",
            );
        }
        if operation.request.missing_temporary_source() {
            // Already stopped, with no scratch binding to pin. Still require
            // exclusive access to the retained Home before starting the copy.
            return self.advance_stopping(workspace, operation, now).await;
        }
        let mut stopping = operation.clone();
        stopping.phase = StorageShrinkPhase::Stopping;
        stopping.updated_at = unix_timestamp()?;
        if stopping.resume {
            let deadline = stopping.updated_at + LIVE_CUTOVER_SECONDS;
            stopping.move_cutover_deadline = Some(match &stopping.block_transfer {
                Some(transfer) if transfer.expires_at <= stopping.updated_at => {
                    return Err(job_error(
                        "block transfer authorization expired before stopping",
                    ));
                }
                Some(transfer) => deadline.min(transfer.expires_at),
                None => deadline,
            });
        }
        self.database
            .save_storage_shrink(&stopping, ShrinkWorkspaceUpdate::Stopping)
            .await
            .map_err(job_error)?;
        *operation = stopping;
        pending("destination volumes are ready; stopping the source workspace")
    }

    async fn ensure_running_move_seeds(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<(), JobHandlerError> {
        for &role in operation.copy_roles() {
            let Some(source) = volume(operation, role).source.as_ref() else {
                continue;
            };
            if operation.move_seeds.contains_key(role) {
                continue;
            }
            let seed = match self
                .coordinator
                .ensure_move_seed_claim(workspace, operation, role, source)
                .await
            {
                Ok(seed) => seed,
                Err(error) if error.retryable_observation() => {
                    return pending("waiting for Kubernetes to confirm the move seed claim");
                }
                Err(error) => return Err(job_error(error)),
            };
            operation.move_seeds.insert(role.to_owned(), seed);
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        Ok(())
    }

    async fn seed_running_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !operation.move_seed_complete {
            self.ensure_running_move_seeds(workspace, operation).await?;
            let previous = (
                operation.helper_pod_uids.len(),
                operation.home.destination_volume.clone(),
                operation.temporary.destination_volume.clone(),
            );
            let result = self.coordinator.copy_move_seed(workspace, operation).await;
            if (
                operation.helper_pod_uids.len(),
                &operation.home.destination_volume,
                &operation.temporary.destination_volume,
            ) != (previous.0, &previous.1, &previous.2)
            {
                self.database
                    .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                    .await
                    .map_err(job_error)?;
            }
            match result {
                Ok(false) => {
                    return pending(
                        "seeding the destination while the source workspace stays online",
                    );
                }
                Err(error) if error.retryable_observation() => {
                    return pending(
                        "Kubernetes temporarily unavailable while observing the migration seed",
                    );
                }
                Err(error) => return Err(job_error(error)),
                Ok(true) => {}
            }
            operation.move_seed_complete = true;
            operation.updated_at = now;
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        // QUICK reuses the verified clones for directory identities. Unmount
        // the seed helpers now, but keep the PVCs across pauses and retries.
        if !self
            .coordinator
            .remove_shrink_helpers(workspace, operation)
            .await
            .map_err(job_error)?
            || (!operation.uses_project_seed()
                && !self.remove_move_seeds(workspace, operation).await?)
        {
            return pending("unmounting the verified seed before stopping the source workspace");
        }
        operation.helper_pod_uids.clear();
        Ok(())
    }

    pub(super) async fn remove_move_seeds(
        &self,
        workspace: &Workspace,
        operation: &StorageShrinkOperation,
    ) -> Result<bool, JobHandlerError> {
        let mut gone = true;
        if operation.resume && operation.block_transfer.is_none() {
            for &role in operation.copy_roles() {
                if volume(operation, role).source.is_none() {
                    continue;
                }
                gone &= self
                    .coordinator
                    .remove_move_seed_claim(workspace, operation, role)
                    .await
                    .map_err(job_error)?;
            }
        }
        Ok(gone)
    }

    pub(super) async fn copy_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        job: &ClaimedJob,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let previous = operation.helper_pod_uids.len();
        let result = if operation.block_transfer.is_some() {
            self.coordinator
                .observe_block_transfer(workspace, operation, now)
                .await
        } else if operation.move_cutover_deadline.is_some()
            || operation.request.local_project().is_some()
        {
            self.coordinator
                .advance_move_delta(workspace, operation)
                .await
        } else {
            self.coordinator
                .copy_storage_move(workspace, operation)
                .await
        };
        if operation.helper_pod_uids.len() != previous {
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        match result {
            Ok(true) => {}
            Ok(false) => {
                return pending("waiting for authenticated volume copy and digest verification");
            }
            Err(error) => return Err(transfer_error(error, &job.payload)),
        }
        let mut switching = operation.clone();
        switching.phase = StorageShrinkPhase::Switching;
        switching.updated_at = now;
        self.database
            .save_storage_shrink(&switching, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("copied volumes match; unmounting helpers before switching workspace storage")
    }

    pub(super) async fn clean_failed_move_destinations(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
    ) -> Result<bool, JobHandlerError> {
        if (operation.phase == StorageShrinkPhase::Queued || operation.uses_project_seed())
            && !self.remove_move_seeds(workspace, operation).await?
        {
            return Ok(false);
        }
        if operation.request.local_project().is_some() {
            return Ok(true); // Administrator-owned Retain target, even on preflight failure.
        }
        if operation.block_transfer.is_some() {
            // Expiry or lost contact is not evidence that a node writer closed.
            // Leave both replacement claims for explicit administrator cleanup.
            return Ok(true);
        }
        let previous = (operation.home.clone(), operation.temporary.clone());
        self.coordinator
            .capture_move_cleanup_identities(workspace, operation)
            .await
            .map_err(job_error)?;
        if previous.0 != operation.home || previous.1 != operation.temporary {
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        self.coordinator
            .clean_failed_move_destinations(workspace, operation)
            .await
            .map_err(job_error)
    }
}
