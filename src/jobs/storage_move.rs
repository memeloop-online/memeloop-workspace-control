use super::*;

const LIVE_CUTOVER_SECONDS: i64 = 10 * 60;

impl WorkspaceReconcileHandler {
    pub(super) async fn recover_failed_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        error: String,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        // A failed DB response does not prove a phase update failed to commit.
        let Some(recorded) = self
            .database
            .latest_storage_shrink(workspace.id)
            .await
            .map_err(job_error)?
        else {
            return Ok(());
        };
        if recorded.id != operation.id || !recorded.phase.active() {
            return Ok(());
        }
        if recorded.switched != operation.switched || recorded.phase != operation.phase {
            return pending("reloading the durable storage move phase after interruption");
        }
        operation.error = Some(error);
        operation.updated_at = now;
        if operation.phase == StorageShrinkPhase::Queued {
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
            return self
                .finish_preflight_failure(workspace, operation, now)
                .await;
        }
        operation.phase = StorageShrinkPhase::RollingBack;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::Stopping)
            .await
            .map_err(job_error)?;
        pending("migration failed; stopping and preserving recovery volumes")
    }

    pub(super) async fn prepare_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if operation.home.destination.is_none() {
            self.coordinator
                .discover_shrink_sources(workspace, operation)
                .await
                .map_err(job_error)?;
            let source_node = self
                .coordinator
                .storage_move_source_node(workspace, operation)
                .await
                .map_err(job_error)?;
            operation.move_source_node_ip = self
                .coordinator
                .storage_move_source_node_ip(&source_node)
                .await
                .map_err(job_error)?;
            for role in ["home", "temporary"] {
                let selected = volume(operation, role);
                if let Some(source) = selected.source.as_ref() {
                    let destination = self
                        .coordinator
                        .create_shrink_destination(
                            workspace,
                            operation,
                            role,
                            source,
                            source.capacity_gib,
                        )
                        .await
                        .map_err(job_error)?;
                    volume_mut(operation, role).destination = Some(destination);
                }
            }
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        if operation.resume {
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
        let mut stopping = operation.clone();
        stopping.phase = StorageShrinkPhase::Stopping;
        stopping.updated_at = unix_timestamp()?;
        if stopping.resume {
            stopping.move_cutover_deadline = Some(stopping.updated_at + LIVE_CUTOVER_SECONDS);
        }
        self.database
            .save_storage_shrink(&stopping, ShrinkWorkspaceUpdate::Stopping)
            .await
            .map_err(job_error)?;
        pending("destination volumes are ready; stopping the source workspace")
    }

    async fn seed_running_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !operation.move_seed_complete {
            for role in ["home", "temporary"] {
                if let Some(source) = volume(operation, role).source.as_ref()
                    && !operation.move_seeds.contains_key(role)
                {
                    let seed = match self
                        .coordinator
                        .ensure_move_seed_claim(workspace, operation, role, source)
                        .await
                    {
                        Ok(seed) => seed,
                        Err(error) if error.retryable_observation() => {
                            return pending(
                                "waiting for Kubernetes to confirm the move seed claim",
                            );
                        }
                        Err(error) => return Err(job_error(error)),
                    };
                    operation.move_seeds.insert(role.to_owned(), seed);
                    self.database
                        .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                        .await
                        .map_err(job_error)?;
                }
            }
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
        if !self
            .coordinator
            .remove_shrink_helpers(workspace, operation)
            .await
            .map_err(job_error)?
            || !self.remove_move_seeds(workspace, operation).await?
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
        if operation.resume {
            for role in ["home", "temporary"] {
                if volume(operation, role).source.is_none() {
                    continue;
                }
                let seed = match operation.move_seeds.get(role) {
                    Some(recorded) => Some(recorded.clone()),
                    None => self
                        .coordinator
                        .find_move_seed_claim(workspace, operation, role)
                        .await
                        .map_err(job_error)?,
                };
                if let Some(seed) = seed {
                    gone &= self
                        .coordinator
                        .remove_move_seed_claim(workspace, operation, role, &seed)
                        .await
                        .map_err(job_error)?;
                }
            }
        }
        Ok(gone)
    }

    pub(super) async fn copy_storage_move(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let previous = operation.helper_pod_uids.len();
        let result = if operation.move_cutover_deadline.is_some() {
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
                return pending(
                    "waiting for both authenticated volume copies and digest verification",
                );
            }
            Err(error) if error.retryable_observation() => {
                return pending(
                    "Kubernetes temporarily unavailable while observing the storage move",
                );
            }
            Err(error) => return Err(job_error(error)),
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
