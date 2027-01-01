use crate::{
    jobs::{JobHandlerError, PENDING_JOB_DELAY_SECONDS},
    kubernetes::{MoveError, ShrinkPodProof, ShrinkPodStage},
    storage::{
        ClaimedJob, NewJob, ShrinkWorkspaceUpdate, StorageError, StorageShrinkOperation,
        StorageShrinkPhase, StorageShrinkVolume,
    },
    workspaces::{Workspace, WorkspaceState},
};

use super::{WorkspaceReconcileHandler, job_error, reconcile_error, unix_timestamp};

#[path = "storage_move.rs"]
mod storage_move;
use storage_move::can_repair_delta;
#[cfg(test)]
#[path = "storage_move_tests.rs"]
mod storage_move_tests;

pub(super) fn move_observation_error(error: MoveError) -> JobHandlerError {
    if error.retryable_observation() {
        JobHandlerError::Pending(
            "Kubernetes temporarily unavailable while observing the storage move".into(),
        )
    } else {
        job_error(error)
    }
}

fn cutover_observation_error(
    operation: &StorageShrinkOperation,
    error: MoveError,
) -> JobHandlerError {
    // A lost PATCH/DELETE response is not a failed observation.
    if operation.move_cutover_deadline.is_some() && matches!(error, MoveError::Observe(_)) {
        move_observation_error(error)
    } else {
        job_error(error)
    }
}

fn delta_reset_checkpoint(payload: &serde_json::Value, message: String) -> JobHandlerError {
    // Persist intent before deleting either side of a transfer.
    let mut payload = payload.clone();
    payload["reset_delta"] = true.into();
    JobHandlerError::PendingWithCheckpoint {
        message,
        payload,
        retry_after_seconds: Some(PENDING_JOB_DELAY_SECONDS),
    }
}

fn transfer_error(error: MoveError, payload: &serde_json::Value) -> JobHandlerError {
    if matches!(error, MoveError::QuickSeedLost) {
        // Both Pods may have succeeded. A retry must start a fresh transfer,
        // even if a failed helper was already repaired earlier in this phase.
        return delta_reset_checkpoint(payload, error.to_string());
    }
    move_observation_error(error)
}

impl WorkspaceReconcileHandler {
    pub(super) async fn handle_storage_shrink(
        &self,
        job: &ClaimedJob,
    ) -> Result<(), JobHandlerError> {
        let workspace_id = job
            .workspace_id
            .ok_or_else(|| job_error("storage shrink job has no workspace"))?;
        let Some(mut operation) = self
            .database
            .latest_storage_shrink(workspace_id)
            .await
            .map_err(job_error)?
        else {
            return Ok(());
        };
        if !operation.phase.active()
            || job.payload.get("operation_id").and_then(|id| id.as_str())
                != Some(operation.id.to_string().as_str())
        {
            return Ok(());
        }
        if operation.move_paused()
            && !(operation.phase == StorageShrinkPhase::Queued
                && job.payload["manual_rollback"] == true)
        {
            // A redelivered job cannot implicitly resume or discard a paused move.
            return Ok(());
        }
        let workspace = self
            .database
            .get_workspace(workspace_id)
            .await
            .map_err(job_error)?;
        self.coordinator
            .check_workspace_cluster_access(&workspace)
            .map_err(reconcile_error)?;
        let now = unix_timestamp()?;
        if operation.phase == StorageShrinkPhase::Queued && operation.error.is_some() {
            return self
                .finish_preflight_failure(&workspace, &mut operation, now)
                .await;
        }
        let runtime_restored = (operation.request.move_to.is_some()
            || operation.request.upgrade_scratch_runtime)
            && operation.phase == StorageShrinkPhase::Resuming
            && (!operation.resume || workspace.state == WorkspaceState::Ready);
        let result = if now.saturating_sub(operation.updated_at) > 86_400
            && operation.phase != StorageShrinkPhase::RollingBack
            && !runtime_restored
        {
            Err(job_error(
                "storage migration phase exceeded its 24-hour deadline",
            ))
        } else if operation.can_pause_move() && job.payload["reset_delta"] == true {
            self.reset_delta_helpers(&workspace, &mut operation, job)
                .await
        } else {
            self.advance_storage_shrink(&workspace, &mut operation, job, now)
                .await
        };
        let result = match result {
            Err(JobHandlerError::Failed(_))
                if can_repair_delta(&operation, &job.payload)
                    && self
                        .coordinator
                        .failed_delta_helper(&workspace, &operation)
                        .await
                        .map_err(job_error)? =>
            {
                Err(delta_reset_checkpoint(
                    &job.payload,
                    "restarting failed transfer helpers on the existing volumes".into(),
                ))
            }
            Err(JobHandlerError::Failed(error))
                if operation.phase != StorageShrinkPhase::RollingBack
                    && operation.request.move_to.is_none() =>
            {
                self.recover_storage_failure(&workspace, &mut operation, error, now)
                    .await
            }
            result => result,
        };
        online_move_retry_result(&operation, result)
    }

    async fn recover_storage_failure(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        error: String,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let phase = operation.phase;
        if operation.scratch_layout_token.is_some() && phase != StorageShrinkPhase::Reclaiming {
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
            if recorded.switched != operation.switched || recorded.phase != phase {
                return pending("reloading the durable storage phase after interruption");
            }
        }

        operation.error = Some(error);
        operation.updated_at = now;
        let update = match phase {
            StorageShrinkPhase::Reclaiming => {
                operation.phase = StorageShrinkPhase::Completed;
                ShrinkWorkspaceUpdate::None
            }
            StorageShrinkPhase::Queued => ShrinkWorkspaceUpdate::None,
            _ => {
                operation.phase = StorageShrinkPhase::RollingBack;
                rollback_begin(operation)
            }
        };
        self.database
            .save_storage_shrink(operation, update)
            .await
            .map_err(job_error)?;
        match phase {
            StorageShrinkPhase::Reclaiming => Ok(()),
            StorageShrinkPhase::Queued => {
                self.finish_preflight_failure(workspace, operation, now)
                    .await
            }
            _ => pending("migration failed; stopping and preserving recovery volumes"),
        }
    }

    async fn advance_storage_shrink(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        job: &ClaimedJob,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        use StorageShrinkPhase as Phase;
        match operation.phase {
            Phase::Queued if operation.request.upgrade_scratch_runtime => {
                self.advance_scratch_runtime_upgrade(workspace, operation, now)
                    .await
            }
            Phase::Queued if operation.request.move_to.is_some() => {
                self.prepare_storage_move(workspace, operation, now).await
            }
            Phase::Queued => self.advance_queued(workspace, operation, now).await,
            Phase::Stopping => self.advance_stopping(workspace, operation, now).await,
            Phase::Measuring => self.advance_measuring(workspace, operation, now).await,
            Phase::Copying if operation.request.move_to.is_some() => {
                self.copy_storage_move(workspace, operation, job, now).await
            }
            Phase::Copying | Phase::Verifying => {
                self.advance_copying_or_verifying(workspace, operation, now)
                    .await
            }
            Phase::Switching => self.advance_switching(workspace, operation, now).await,
            Phase::Resuming => self.advance_resuming(workspace, operation, job, now).await,
            Phase::RollingBack => {
                self.advance_rolling_back(workspace, operation, job, now)
                    .await
            }
            Phase::Reclaiming => self.advance_reclaiming(workspace, operation, now).await,
            Phase::Completed | Phase::Failed | Phase::Reclaimed => Ok(()),
        }
    }

    async fn advance_scratch_runtime_upgrade(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let reuse_layout = self
            .coordinator
            .prepare_scratch_runtime_upgrade(workspace, operation)
            .await
            .map_err(job_error)?;
        if operation.resume || operation.temporary.source.is_some() {
            let placement = self
                .database
                .resolve_workspace_placement(&workspace.node_pool)
                .await
                .map_err(job_error)?;
            self.coordinator
                .check_scratch_runtime_upgrade_source(workspace, operation, &placement)
                .await
                .map_err(job_error)?;
        }
        if operation.resume {
            if !self
                .coordinator
                .retain_shrink_sources(workspace, operation)
                .await
                .map_err(job_error)?
            {
                return pending("waiting for the original temporary volume to be retained");
            }
            let mut stopping = operation.clone();
            if reuse_layout {
                stopping.enable_scratch_layout_reuse().map_err(job_error)?;
            }
            stopping.phase = StorageShrinkPhase::Stopping;
            stopping.updated_at = now;
            self.database
                .save_storage_shrink(&stopping, ShrinkWorkspaceUpdate::Stopping)
                .await
                .map_err(job_error)?;
            return pending("original temporary volume retained; stopping for its upgrade");
        }
        if !self
            .coordinator
            .scratch_runtime_upgrade_offline(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending("waiting for stopped workspace Pods to release the temporary volume");
        }
        let mut next = operation.clone();
        if reuse_layout {
            next.enable_scratch_layout_reuse().map_err(job_error)?;
        }
        next.phase = if operation.temporary.source.is_some() {
            StorageShrinkPhase::Measuring
        } else {
            StorageShrinkPhase::Switching
        };
        next.updated_at = now;
        self.database
            .save_storage_shrink(&next, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("temporary storage upgrade advanced to its next durable phase")
    }

    async fn advance_queued(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        self.coordinator
            .discover_shrink_sources(workspace, operation)
            .await
            .map_err(job_error)?;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        if self
            .run_shrink_pod(workspace, operation, "home", ShrinkPodStage::Preflight, now)
            .await?
            .is_none()
        {
            return pending("checking migration tools before stopping the workspace");
        }
        if !self
            .coordinator
            .retain_shrink_sources(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending(
                "waiting for the StatefulSet controller to observe Retain before removing GC owners",
            );
        }
        operation.phase = StorageShrinkPhase::Stopping;
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::Stopping)
            .await
            .map_err(job_error)?;
        pending("storage migration advanced to its next durable phase")
    }

    async fn advance_stopping(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !self
            .coordinator
            .stop_for_storage_shrink(workspace, operation)
            .await
            .map_err(|error| cutover_observation_error(operation, error))?
        {
            return pending("waiting for workspace Pod termination and volume exclusivity");
        }
        let mut stopped = operation.clone();
        if operation.block_transfer.is_some() {
            self.coordinator
                .observe_block_transfer(workspace, operation, unix_timestamp()?)
                .await
                .map_err(move_observation_error)?;
        }
        stopped.phase = if operation.request.move_to.is_some() {
            StorageShrinkPhase::Copying
        } else {
            StorageShrinkPhase::Measuring
        };
        stopped.updated_at = now;
        self.database
            .save_storage_shrink(&stopped, ShrinkWorkspaceUpdate::Stopped)
            .await
            .map_err(job_error)?;
        pending("storage migration advanced to its next durable phase")
    }

    async fn advance_measuring(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if operation.scratch_layout_token.is_some() {
            return self.advance_scratch_layout(workspace, operation, now).await;
        }
        for role in ["home", "temporary"] {
            if volume(operation, role).target_gib.is_none()
                || volume(operation, role).used_bytes.is_some()
            {
                continue;
            }
            let Some(ShrinkPodProof::Usage(usage)) = self
                .run_shrink_pod(workspace, operation, role, ShrinkPodStage::Measure, now)
                .await?
            else {
                return pending("measuring offline storage usage");
            };
            let selected = volume_mut(operation, role);
            selected.used_bytes = Some(usage.used_bytes);
            selected.used_inodes = Some(usage.used_inodes);
            if selected
                .target_gib
                .and_then(|target| target.checked_mul(1 << 30))
                .is_none_or(|bytes| bytes <= usage.used_bytes)
            {
                return Err(job_error(format!(
                    "{role} target must be strictly larger than offline used bytes ({})",
                    usage.used_bytes
                )));
            }
            operation.updated_at = now;
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        for role in ["home", "temporary"] {
            let selected = volume(operation, role);
            if let Some(target) = selected.target_gib
                && selected.destination.is_none()
            {
                let source = selected
                    .source
                    .as_ref()
                    .ok_or_else(|| job_error("source claim is missing"))?;
                let destination = self
                    .coordinator
                    .create_shrink_destination(workspace, operation, role, source, target)
                    .await
                    .map_err(job_error)?;
                volume_mut(operation, role).destination = Some(destination);
            }
        }
        operation.phase = StorageShrinkPhase::Copying;
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("storage migration advanced to its next durable phase")
    }

    async fn advance_scratch_layout(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !self
            .coordinator
            .scratch_runtime_upgrade_offline(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending("waiting for the original temporary volume to be released");
        }
        if !matches!(
            self.run_shrink_pod(
                workspace,
                operation,
                "temporary",
                ShrinkPodStage::PrepareLayout,
                now
            )
            .await?,
            Some(ShrinkPodProof::Layout)
        ) {
            return pending("converting the layout of the original temporary volume");
        }
        let mut next = operation.clone();
        let temporary = &mut next.temporary;
        temporary.destination.clone_from(&temporary.source);
        temporary
            .destination_volume
            .clone_from(&temporary.source_volume);
        temporary.verified = true;
        next.phase = StorageShrinkPhase::Switching;
        next.updated_at = now;
        self.database
            .save_storage_shrink(&next, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("the original temporary volume is ready for the managed runtime")
    }

    async fn advance_copying_or_verifying(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let stage = if operation.phase == StorageShrinkPhase::Copying {
            ShrinkPodStage::Copy
        } else {
            ShrinkPodStage::Verify
        };
        for role in ["home", "temporary"] {
            if volume(operation, role).target_gib.is_none() {
                continue;
            }
            let Some(ShrinkPodProof::Usage(usage)) = self
                .run_shrink_pod(workspace, operation, role, stage, now)
                .await?
            else {
                return pending("offline copy/checksum verification is running");
            };
            if volume(operation, role).used_bytes != Some(usage.used_bytes)
                || volume(operation, role).used_inodes != Some(usage.used_inodes)
            {
                return Err(job_error(
                    "source usage changed while the workspace was offline",
                ));
            }
            if operation.phase == StorageShrinkPhase::Verifying {
                let destination = volume(operation, role)
                    .destination
                    .as_ref()
                    .ok_or_else(|| job_error("destination binding is missing"))?;
                let identity = self
                    .coordinator
                    .shrink_volume_identity(workspace, destination)
                    .await
                    .map_err(job_error)?;
                volume_mut(operation, role).destination_volume = Some(identity);
                volume_mut(operation, role).verified = true;
            }
        }
        operation.phase = if operation.phase == StorageShrinkPhase::Copying {
            StorageShrinkPhase::Verifying
        } else {
            StorageShrinkPhase::Switching
        };
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("storage migration advanced to its next durable phase")
    }

    async fn advance_switching(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !self
            .coordinator
            .remove_shrink_helpers(workspace, operation)
            .await
            .map_err(|error| cutover_observation_error(operation, error))?
        {
            return pending("unmounting copy/verification Pods before the atomic binding exchange");
        }
        let upgrade = operation.request.upgrade_scratch_runtime;
        if upgrade {
            if !self
                .coordinator
                .scratch_runtime_upgrade_offline(workspace, operation)
                .await
                .map_err(job_error)?
            {
                return pending("waiting for exclusive offline claims before switching");
            }
            let placement = self
                .database
                .resolve_workspace_placement(&workspace.node_pool)
                .await
                .map_err(job_error)?;
            self.coordinator
                .verify_scratch_runtime_upgrade(workspace, operation, &placement)
                .await
                .map_err(job_error)?;
        } else if !self
            .coordinator
            .stop_for_storage_shrink(workspace, operation)
            .await
            .map_err(|error| cutover_observation_error(operation, error))?
        {
            return pending("waiting for exclusive offline claims before switching");
        }
        if operation.request.move_to.is_some() {
            if operation.request.local_project().is_some() {
                self.coordinator
                    .storage_move_source_node(workspace, operation)
                    .await
                    .map_err(move_observation_error)?;
            }
            if operation.block_transfer.is_some() {
                self.coordinator
                    .observe_block_transfer(workspace, operation, unix_timestamp()?)
                    .await
                    .map_err(move_observation_error)?;
            } else {
                self.coordinator
                    .observe_move_destination_bindings(workspace, operation)
                    .await
                    .map_err(|error| cutover_observation_error(operation, error))?;
            }
        }
        let mut replacement = operation.clone();
        replacement.switched = true;
        replacement.phase = if upgrade && !operation.resume {
            StorageShrinkPhase::Completed
        } else {
            StorageShrinkPhase::Resuming
        };
        replacement.updated_at = now;
        self.database
            .save_storage_shrink(&replacement, ShrinkWorkspaceUpdate::Switch)
            .await
            .map_err(job_error)?;
        if replacement.phase == StorageShrinkPhase::Completed {
            Ok(())
        } else {
            pending("storage migration advanced to its next durable phase")
        }
    }

    async fn advance_resuming(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        job: &ClaimedJob,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if operation.resume {
            if workspace.state == WorkspaceState::Stopped {
                if operation.request.local_project().is_some() {
                    self.coordinator
                        .observe_project_target(workspace, operation)
                        .await
                        .map_err(move_observation_error)?;
                }
                operation.updated_at = now;
                let result = self
                    .database
                    .save_storage_shrink(operation, ShrinkWorkspaceUpdate::Resume)
                    .await;
                if operation.request.upgrade_scratch_runtime
                    && matches!(&result, Err(StorageError::Database(_)))
                {
                    // The transaction may already have started the verified replacement.
                    return pending("checking the recorded start of the upgraded workspace");
                }
                result.map_err(job_error)?;
                return pending("starting workspace with verified replacement volumes");
            }
            if workspace.state != WorkspaceState::Ready {
                self.reconcile_workspace(workspace, job).await?;
                return pending("waiting for workspace recovery readiness");
            }
        } else if operation.request.move_to.is_none() {
            self.reconcile_workspace(workspace, job).await?;
        }
        // The exporters are gone and the replacement is ready. Keep clone
        // reclamation off the downtime path and before any source reclaim.
        if operation.uses_project_seed() && !self.remove_move_seeds(workspace, operation).await? {
            return pending("removing read-only migration clones after workspace recovery");
        }
        let mut finished = operation.clone();
        finished.phase = StorageShrinkPhase::Completed;
        finished.reclaimable =
            !operation.request.upgrade_scratch_runtime && operation.local_source.is_none();
        if finished.request.reclaim_source {
            finished.phase = StorageShrinkPhase::Reclaiming;
        }
        finished.updated_at = now;
        let result = self
            .database
            .save_storage_shrink(&finished, ShrinkWorkspaceUpdate::None)
            .await;
        if (operation.request.move_to.is_some() || operation.request.upgrade_scratch_runtime)
            && result.is_err()
        {
            return pending("recording completion; verified replacement storage is in place");
        }
        result.map_err(job_error)?;
        if finished.phase == StorageShrinkPhase::Reclaiming {
            return pending(
                "recovered workspace is ready; reclaiming sources under the original explicit consent",
            );
        }
        Ok(())
    }

    async fn advance_rolling_back(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        job: &ClaimedJob,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        let online_move = operation.move_cutover_deadline.is_some() && !operation.switched;
        if online_move && workspace.state == WorkspaceState::Starting {
            // This job owns the active migration. A separate reconcile would
            // be skipped until the storage guard is released.
            self.reconcile_workspace(workspace, job).await?;
            return pending("waiting for the original workspace to recover");
        }
        if online_move && workspace.state == WorkspaceState::Ready {
            if !self
                .clean_failed_move_destinations(workspace, operation)
                .await?
            {
                return pending(
                    "removing unused replacement volumes after restarting the original workspace",
                );
            }
            operation.phase = StorageShrinkPhase::Failed;
            operation.updated_at = now;
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
            return Ok(());
        }
        let restore_layout = operation.scratch_layout_token.is_some()
            && !operation.switched
            && !operation.scratch_layout_restored;
        if restore_layout {
            return self.restore_scratch_layout(workspace, operation, now).await;
        }
        if !self
            .coordinator
            .remove_shrink_helpers(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending("removing migration Pods before recovery");
        }
        if online_move {
            operation.updated_at = now;
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::Rollback)
                .await
                .map_err(job_error)?;
            return pending("restarting the workspace on its original volumes");
        }
        let upgrade = operation.request.upgrade_scratch_runtime;
        if (!upgrade || operation.resume)
            && !self
                .coordinator
                .stop_for_storage_shrink(workspace, operation)
                .await
                .map_err(job_error)?
        {
            return pending(
                "waiting for offline recovery; source and destination claims are retained",
            );
        }
        if (upgrade && operation.scratch_layout_token.is_none()
            || operation.request.move_to.is_some())
            && !operation.switched
            && !self
                .clean_failed_move_destinations(workspace, operation)
                .await?
        {
            return pending(
                "removing unreferenced replacement volumes; original volumes are retained",
            );
        }
        operation.phase = StorageShrinkPhase::Failed;
        operation.updated_at = now;
        let update = if upgrade && !operation.resume {
            ShrinkWorkspaceUpdate::None
        } else if operation.switched {
            ShrinkWorkspaceUpdate::Stopped
        } else {
            ShrinkWorkspaceUpdate::Rollback
        };
        self.database
            .save_storage_shrink(operation, update)
            .await
            .map_err(job_error)?;
        Ok(())
    }

    async fn restore_scratch_layout(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !self
            .coordinator
            .remove_helpers_before_layout_restore(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending(
                "unmounting the layout conversion helper before restoring the original layout",
            );
        }
        let offline = if operation.resume {
            self.coordinator
                .stop_for_storage_shrink(workspace, operation)
                .await
                .map_err(job_error)?
        } else {
            self.coordinator
                .scratch_runtime_upgrade_offline(workspace, operation)
                .await
                .map_err(job_error)?
        };
        if !offline {
            return pending(
                "waiting for exclusive access to restore the original temporary layout",
            );
        }
        if !matches!(
            self.run_shrink_pod(
                workspace,
                operation,
                "temporary",
                ShrinkPodStage::RestoreLayout,
                now
            )
            .await?,
            Some(ShrinkPodProof::Layout)
        ) {
            return pending("restoring the original temporary layout before restart");
        }
        operation.scratch_layout_restored = true;
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        pending("original temporary layout restored; removing its helper")
    }

    async fn advance_reclaiming(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !matches!(
            workspace.state,
            WorkspaceState::Ready | WorkspaceState::Stopped
        ) {
            return pending(
                "waiting for a stable Ready or Stopped state before confirmed source reclamation",
            );
        }
        if !self
            .coordinator
            .reclaim_shrink_sources(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending("waiting for UID-verified source PVC reclamation");
        }
        operation.phase = StorageShrinkPhase::Reclaimed;
        operation.sources_retained = false;
        operation.reclaimable = false;
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        Ok(())
    }

    async fn finish_preflight_failure(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        now: i64,
    ) -> Result<(), JobHandlerError> {
        if !self
            .coordinator
            .remove_shrink_helpers(workspace, operation)
            .await
            .map_err(job_error)?
        {
            return pending(
                "cleaning preflight helpers; the workspace remains in its original state",
            );
        }
        if operation.request.move_to.is_some()
            && !self
                .clean_failed_move_destinations(workspace, operation)
                .await?
        {
            return pending(
                "removing unreferenced replacement volumes; the workspace remains in its original state",
            );
        }
        operation.phase = StorageShrinkPhase::Failed;
        operation.updated_at = now;
        self.database
            .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
            .await
            .map_err(job_error)?;
        Ok(())
    }

    async fn run_shrink_pod(
        &self,
        workspace: &Workspace,
        operation: &mut StorageShrinkOperation,
        role: &str,
        stage: ShrinkPodStage,
        now: i64,
    ) -> Result<Option<ShrinkPodProof>, JobHandlerError> {
        let previous = operation.helper_pod_uids.clone();
        let result = self
            .coordinator
            .shrink_pod(workspace, operation, role, stage)
            .await;
        if previous != operation.helper_pod_uids {
            operation.updated_at = now;
            self.database
                .save_storage_shrink(operation, ShrinkWorkspaceUpdate::None)
                .await
                .map_err(job_error)?;
        }
        result.map_err(job_error)
    }

    pub(super) async fn storage_shrink_terminal_failure(
        &self,
        job: &ClaimedJob,
        error: &JobHandlerError,
        now: i64,
    ) -> Result<(), StorageError> {
        let Some(workspace_id) = job.workspace_id else {
            return Ok(());
        };
        if let JobHandlerError::Rejected(reason) = error {
            let Some(id) = job.payload["operation_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
            else {
                return Ok(());
            };
            return self
                .database
                .reject_storage_shrink(
                    workspace_id,
                    id,
                    reason,
                    job.payload["reset_delta"] == true,
                    now,
                )
                .await;
        }
        let Some(mut operation) = self.database.latest_storage_shrink(workspace_id).await? else {
            return Ok(());
        };
        if !operation.phase.active()
            || job.payload.get("operation_id").and_then(|id| id.as_str())
                != Some(operation.id.to_string().as_str())
        {
            return Ok(());
        }
        if operation.can_pause_move() {
            // Preserve the durable phase and bindings until an operator acts.
            return self
                .database
                .pause_storage_move(
                    &operation,
                    error.to_string(),
                    job.payload["reset_delta"] == true,
                    now,
                )
                .await;
        }
        let retry_rollback = operation.phase == StorageShrinkPhase::RollingBack
            && operation.request.move_to.is_some();
        operation.error.get_or_insert_with(|| {
            "background migration exhausted retries; recovery is preserving all volumes".to_owned()
        });
        operation.updated_at = now;
        if operation.phase == StorageShrinkPhase::Queued || retry_rollback {
            self.database
                .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
                .await?;
            self.database
                .enqueue_job(
                    NewJob {
                        kind: "workspace_storage_shrink".to_owned(),
                        workspace_id: Some(workspace_id),
                        payload: serde_json::json!({"operation_id": operation.id}),
                        available_at: now.saturating_add(60),
                    },
                    now,
                )
                .await?;
            return Ok(());
        }
        if operation.phase == StorageShrinkPhase::Reclaiming {
            operation.phase = StorageShrinkPhase::Completed;
            return self
                .database
                .save_storage_shrink(&operation, ShrinkWorkspaceUpdate::None)
                .await;
        }
        operation.phase = StorageShrinkPhase::RollingBack;
        self.database
            .save_storage_shrink(&operation, rollback_begin(&operation))
            .await?;
        self.database
            .enqueue_job(
                NewJob {
                    kind: "workspace_storage_shrink".to_owned(),
                    workspace_id: Some(workspace_id),
                    payload: serde_json::json!({"operation_id": operation.id}),
                    available_at: now.saturating_add(60),
                },
                now,
            )
            .await?;
        Ok(())
    }
}

fn rollback_begin(operation: &StorageShrinkOperation) -> ShrinkWorkspaceUpdate {
    if operation.request.upgrade_scratch_runtime && !operation.resume {
        ShrinkWorkspaceUpdate::None
    } else {
        ShrinkWorkspaceUpdate::Stopping
    }
}

fn volume<'operation>(
    operation: &'operation StorageShrinkOperation,
    role: &str,
) -> &'operation StorageShrinkVolume {
    if role == "home" {
        &operation.home
    } else {
        &operation.temporary
    }
}

fn volume_mut<'operation>(
    operation: &'operation mut StorageShrinkOperation,
    role: &str,
) -> &'operation mut StorageShrinkVolume {
    if role == "home" {
        &mut operation.home
    } else {
        &mut operation.temporary
    }
}

fn pending(message: &str) -> Result<(), JobHandlerError> {
    Err(JobHandlerError::Pending(message.to_owned()))
}

fn online_move_retry_result(
    operation: &StorageShrinkOperation,
    result: Result<(), JobHandlerError>,
) -> Result<(), JobHandlerError> {
    let in_online_cutover = operation.resume
        && operation.request.move_to.is_some()
        && operation.move_cutover_deadline.is_some()
        && matches!(
            operation.phase,
            StorageShrinkPhase::Stopping
                | StorageShrinkPhase::Copying
                | StorageShrinkPhase::Switching
                | StorageShrinkPhase::Resuming
                | StorageShrinkPhase::RollingBack
        );
    if !in_online_cutover {
        return result;
    }
    match result {
        Err(JobHandlerError::Pending(message)) => Err(JobHandlerError::PendingCutover {
            message,
            checkpoint: None,
        }),
        Err(JobHandlerError::PendingWithCheckpoint {
            message, payload, ..
        }) => Err(JobHandlerError::PendingCutover {
            message,
            checkpoint: Some(payload),
        }),
        result => result,
    }
}
