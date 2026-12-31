use std::ops::ControlFlow;

use uuid::Uuid;

use crate::{
    crypto::EnvelopeCipher,
    events::NewEvent,
    injections::{
        InjectionScope, InjectionSelection, filter_injection_refs, resolve_injections,
        select_injections,
    },
    jobs::{JobHandler, JobHandlerError, PENDING_JOB_DELAY_SECONDS},
    kubernetes::{
        DeleteProgress, InjectionMaterialization, KubernetesCoordinator, MemoryResize,
        ReconcileError, ResourceBuilder, ScratchFallbackPlan, ScratchFallbackStart,
        ScratchFallbackStep, WorkspaceObservations,
    },
    storage::{
        ClaimedJob, Database, InjectionScopeRef, LIVE_MEMORY_INCREASE, PortMapping, StorageError,
    },
    workspaces::{Workspace, WorkspaceObservation, WorkspaceState},
};

#[path = "storage_growth.rs"]
mod storage_growth;
#[path = "storage_shrink.rs"]
mod storage_shrink;

const MEMORY_RESIZE_DEADLINE_SECONDS: i64 = 180;
const SSH_PUBLICATION_RETRY_SECONDS: i64 = 1;
const DELETE_PROGRESS_RETRY_SECONDS: i64 = 1;

pub struct WorkspaceReconcileHandler {
    database: Database,
    cipher: EnvelopeCipher,
    builder: ResourceBuilder,
    coordinator: KubernetesCoordinator,
    observations: Option<WorkspaceObservations>,
}

impl WorkspaceReconcileHandler {
    pub fn new(
        database: Database,
        cipher: EnvelopeCipher,
        builder: ResourceBuilder,
        coordinator: KubernetesCoordinator,
    ) -> Self {
        Self {
            database,
            cipher,
            builder,
            coordinator,
            observations: None,
        }
    }

    pub fn with_observations(mut self, observations: WorkspaceObservations) -> Self {
        self.observations = Some(observations);
        self
    }

    async fn reconcile_workspace(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
    ) -> Result<(), JobHandlerError> {
        if job
            .payload
            .get("runtime_observation")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            // Watch hints never replay an old intent. Any Pod recovery below is
            // guarded by the current running intent and finite resource reads.
            if job
                .payload
                .get("generation")
                .and_then(serde_json::Value::as_u64)
                != Some(workspace.generation)
                || !matches!(
                    workspace.state,
                    WorkspaceState::Ready | WorkspaceState::Starting
                )
            {
                return Ok(());
            }
            let now = unix_timestamp()?;
            return self
                .observe_workspace(workspace, job, true)
                .await
                .map_err(|error| {
                    let error = match error {
                        JobHandlerError::Failed(message) => JobHandlerError::Pending(message),
                        error => error,
                    };
                    checkpoint_error(error, job, workspace, Some(now))
                });
        }

        if workspace.state == WorkspaceState::Deleted {
            return Ok(());
        }
        if workspace.state == WorkspaceState::Deleting {
            return self.reconcile_deletion(workspace).await;
        }

        if startup_checkpoint_matches(workspace, job, unix_timestamp()?) {
            return self
                .observe_workspace(workspace, job, false)
                .await
                .map_err(|error| checkpoint_error(error, job, workspace, None));
        }

        if !Box::pin(self.apply_workspace_for_job(workspace, job)).await? {
            return Ok(());
        }
        Box::pin(
            self.database
                .ensure_desktop_port_mapping(workspace, unix_timestamp()?),
        )
        .await
        .map_err(job_error)?;
        let port_mappings = self.desired_port_mappings(workspace).await?;
        // A new workspace with no mappings has no routes to restore. Mapping
        // edits, including deletion during provisioning, enqueue their own cleanup.
        if workspace.state != WorkspaceState::Provisioning
            || workspace.generation != 1
            || !port_mappings.is_empty()
        {
            self.coordinator
                .reconcile_port_mappings(workspace, &port_mappings)
                .await
                .map_err(|error| reconcile_error_for_job(error, job, job_error))?;
        }

        let reconciled_at = unix_timestamp()?;
        // Public mapping discovery is refreshed alongside observation, so a slow
        // ConfigMap write cannot postpone recording an already-ready workspace.
        let (observation, metadata) = tokio::join!(
            Box::pin(self.observe_workspace(
                workspace,
                job,
                workspace.state == WorkspaceState::Ready
            )),
            Box::pin(
                self.coordinator
                    .apply_port_mapping_metadata(workspace, &port_mappings)
            ),
        );
        // Discovery metadata uses the existing deferred-job retry; its failure
        // must never mark a healthy workspace failed.
        metadata.map_err(|error| JobHandlerError::Pending(error.to_string()))?;
        observation.map_err(|error| checkpoint_error(error, job, workspace, Some(reconciled_at)))
    }

    async fn apply_workspace_for_job(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
    ) -> Result<bool, JobHandlerError> {
        let fallback_enabled = self.coordinator.scratch_fallback_enabled()
            && !crate::kubernetes::shared_home_scratch_claim(workspace);
        // Only queued reconciles can be stale during a scratch claim replacement.
        // A migration owns the current operation across stop, resume and rollback.
        if job.kind == "reconcile_workspace"
            && fallback_enabled
            && workspace.state == WorkspaceState::Starting
            && job.payload["generation"].as_u64() != Some(workspace.generation)
        {
            return Ok(false);
        }
        let fallback_plan = job
            .payload
            .get("scratch_fallback")
            .cloned()
            .map(serde_json::from_value::<ScratchFallbackPlan>)
            .transpose()
            .map_err(job_error)?;
        let fallback_start = job.payload["action"].as_str() == Some("start")
            && (fallback_enabled || fallback_plan.is_some());
        let (fallback_placement, replacement) = if fallback_start {
            if !scratch_fallback_is_current(workspace, job) {
                return Ok(false);
            }
            let placement = self
                .database
                .resolve_workspace_placement(&workspace.node_pool)
                .await
                .map_err(job_error)?;
            let ControlFlow::Continue(replacement) = Box::pin(self.step_scratch_start(
                workspace,
                job,
                &placement,
                fallback_plan.as_ref(),
            ))
            .await?
            else {
                return Ok(false);
            };
            (Some(placement), replacement)
        } else {
            (None, None)
        };
        let scratch_start = replacement.map(|replacement_uid| ScratchFallbackStart {
            database: &self.database,
            plan: fallback_plan
                .as_ref()
                .expect("verified durable fallback plan"),
            replacement_uid,
        });

        let materialization = self.materialize_workspace_injections(workspace).await?;
        let identity = self
            .database
            .ensure_workspace_ssh_identity(&self.cipher, workspace.id, unix_timestamp()?)
            .await
            .map_err(job_error)?;
        let ssh_identity = self
            .builder
            .materialize_ssh_identity(
                workspace.id,
                &workspace.short_id,
                &workspace.runtime,
                &identity,
            )
            .map_err(job_error)?;
        let placement = match fallback_placement {
            Some(placement) => placement,
            None => self
                .database
                .resolve_workspace_placement(&workspace.node_pool)
                .await
                .map_err(job_error)?,
        };
        match self
            .coordinator
            .reconcile_with_start(
                workspace,
                &placement,
                materialization,
                ssh_identity,
                scratch_start.as_ref(),
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(ReconcileError::ScratchFallbackSuperseded) => Ok(false),
            Err(error) => Err(reconcile_error_for_job(error, job, reconcile_error)),
        }
    }

    async fn step_scratch_start(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
        placement: &crate::workspaces::ResolvedPlacement,
        plan: Option<&ScratchFallbackPlan>,
    ) -> Result<ControlFlow<(), Option<String>>, JobHandlerError> {
        let step = match self
            .coordinator
            .scratch_fallback_step(workspace, placement, plan)
            .await
        {
            Ok(step) => step,
            Err(error) if plan.is_none() => {
                tracing::warn!(workspace_id = %workspace.id, %error,
                    "temporary storage fallback preflight unavailable");
                return Ok(ControlFlow::Continue(None));
            }
            Err(error) => return Err(reconcile_error_for_job(error, job, reconcile_error)),
        };
        match step {
            ScratchFallbackStep::Proceed => Ok(ControlFlow::Continue(None)),
            ScratchFallbackStep::Complete(uid) => Ok(ControlFlow::Continue(Some(uid))),
            ScratchFallbackStep::Checkpoint(plan) => {
                let mut payload = job.payload.clone();
                payload["scratch_fallback"] = serde_json::to_value(plan).map_err(job_error)?;
                Err(JobHandlerError::PendingWithCheckpoint {
                    message: "temporary storage fallback selected".to_owned(),
                    payload,
                    retry_after_seconds: Some(PENDING_JOB_DELAY_SECONDS),
                })
            }
            ScratchFallbackStep::Wait => Err(scratch_fallback_pending()),
            step => {
                if !self
                    .scratch_fallback_is_current_in_db(workspace, job)
                    .await?
                {
                    return Ok(ControlFlow::Break(()));
                }
                let created = self
                    .coordinator
                    .apply_scratch_fallback_step(workspace, step)
                    .await
                    .map_err(reconcile_error)?;
                // The replacement is a WaitForFirstConsumer claim. Start can
                // create that consumer as soon as the new claim is verified.
                if created
                    && let ScratchFallbackStep::Complete(uid) = self
                        .coordinator
                        .scratch_fallback_step(workspace, placement, plan)
                        .await
                        .map_err(reconcile_error)?
                {
                    return Ok(ControlFlow::Continue(Some(uid)));
                }
                Err(scratch_fallback_pending())
            }
        }
    }

    async fn scratch_fallback_is_current_in_db(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
    ) -> Result<bool, JobHandlerError> {
        let current = self
            .database
            .get_workspace(workspace.id)
            .await
            .map_err(job_error)?;
        Ok(scratch_fallback_is_current(&current, job))
    }

    async fn resize_memory_for_job(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
    ) -> Result<(), JobHandlerError> {
        if !memory_resize_is_current(workspace, job) {
            return Ok(());
        }
        let now = unix_timestamp()?;
        // A runtime observation can temporarily move an unchanged workspace
        // to Starting. The coordinator still waits for the owned Pod to be
        // connectable before writing; a deliberate Start has a newer generation.
        let result = self.coordinator.increase_workspace_memory(workspace).await;
        let failure = match result {
            Ok(MemoryResize::Applied) => None,
            Ok(MemoryResize::Rejected(reason)) => Some(reason),
            Ok(MemoryResize::Pending)
                if job.payload["requested_at"]
                    .as_i64()
                    .is_some_and(|requested| {
                        now.saturating_sub(requested) < MEMORY_RESIZE_DEADLINE_SECONDS
                    }) =>
            {
                return Err(JobHandlerError::Pending(
                    "waiting for the workspace memory limit to take effect".to_owned(),
                ));
            }
            Ok(MemoryResize::Pending) => Some("timed_out"),
            Err(_) => {
                return Err(job_error(
                    "Kubernetes could not process the workspace memory resize",
                ));
            }
        };
        self.record_memory_resize_result(job, failure, now)
            .await
            .map_err(job_error)
    }

    async fn record_memory_resize_result(
        &self,
        job: &ClaimedJob,
        failure: Option<&str>,
        now: i64,
    ) -> Result<(), StorageError> {
        let Some(workspace_id) = job.workspace_id else {
            return Ok(());
        };
        let workspace = match self.database.get_workspace(workspace_id).await {
            Ok(workspace) => workspace,
            Err(StorageError::WorkspaceNotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !memory_resize_is_current(&workspace, job) {
            return Ok(());
        }
        let mut payload = serde_json::json!({
            "generation": workspace.generation,
            "memory_mib": workspace.template.resources.memory_mib,
        });
        let kind = if let Some(reason) = failure {
            payload["reason"] = reason.into();
            "workspace.memory_resize_failed"
        } else {
            "workspace.memory_resize_applied"
        };
        self.database
            .append_event(
                NewEvent {
                    organization_id: workspace.organization_id,
                    workspace_id: Some(workspace.id),
                    kind: kind.to_owned(),
                    payload,
                },
                now,
            )
            .await?;
        Ok(())
    }

    async fn desired_port_mappings(
        &self,
        workspace: &Workspace,
    ) -> Result<Vec<PortMapping>, JobHandlerError> {
        if matches!(
            workspace.state,
            WorkspaceState::Provisioning
                | WorkspaceState::Starting
                | WorkspaceState::Restarting
                | WorkspaceState::Ready
        ) {
            return self
                .database
                .list_port_mappings(workspace.id)
                .await
                .map_err(job_error);
        }
        Ok(Vec::new())
    }

    pub(super) async fn reconcile_port_mapping_job(
        &self,
        job: &ClaimedJob,
    ) -> Result<(), JobHandlerError> {
        let workspace_id = job.workspace_id.ok_or_else(|| {
            JobHandlerError::Failed("port mapping job has no workspace id".to_owned())
        })?;
        let workspace = match self.database.get_workspace(workspace_id).await {
            Ok(workspace) => workspace,
            Err(StorageError::WorkspaceNotFound) => return Ok(()),
            Err(error) => return Err(job_error(error)),
        };
        if matches!(
            workspace.state,
            WorkspaceState::Deleting | WorkspaceState::Deleted
        ) {
            return Ok(());
        }
        // Standalone mapping jobs do not pass through the lifecycle namespace gate.
        if !self
            .coordinator
            .product_namespace_exists(&workspace)
            .await
            .map_err(reconcile_error)?
        {
            return Err(JobHandlerError::Pending(
                "waiting for the product namespace".to_owned(),
            ));
        }
        // The worker already holds the workspace lease. Use the current declaration
        // so retries and rapid edits cannot replay a superseded route.
        let mappings = self.desired_port_mappings(&workspace).await?;
        self.coordinator
            .reconcile_port_mappings(&workspace, &mappings)
            .await
            .map_err(job_error)?;
        self.coordinator
            .apply_port_mapping_metadata(&workspace, &mappings)
            .await
            .map_err(job_error)
    }

    async fn observe_workspace(
        &self,
        workspace: &Workspace,
        job: &ClaimedJob,
        runtime_observation: bool,
    ) -> Result<(), JobHandlerError> {
        match workspace.state {
            WorkspaceState::Provisioning
            | WorkspaceState::Starting
            | WorkspaceState::Restarting => {
                if !self
                    .has_workspace_connection(workspace, runtime_observation)
                    .await
                    .map_err(|error| match error {
                        ReconcileError::SshPublicationPending => {
                            JobHandlerError::PendingUnwatched {
                                message: error.to_string(),
                                retry_after_seconds: SSH_PUBLICATION_RETRY_SECONDS,
                            }
                        }
                        ReconcileError::SshDiscoveryUnavailable => {
                            JobHandlerError::PendingUnwatched {
                                message: error.to_string(),
                                retry_after_seconds: PENDING_JOB_DELAY_SECONDS,
                            }
                        }
                        ReconcileError::Kubernetes(error)
                            if job.kind == "workspace_storage_shrink"
                                && workspace.state == WorkspaceState::Starting =>
                        {
                            storage_shrink::move_observation_error(
                                crate::kubernetes::MoveError::Observe(error),
                            )
                        }
                        error => job_error(error),
                    })?
                {
                    self.coordinator
                        .recover_scratch_scheduling(workspace, runtime_observation)
                        .await
                        .map_err(|error| JobHandlerError::Pending(error.to_string()))?;
                    return Err(JobHandlerError::Pending(
                        "workspace StatefulSet is not ready yet".to_owned(),
                    ));
                }
                self.record_observation(workspace, WorkspaceObservation::Ready)
                    .await?;
            }
            WorkspaceState::Ready => {
                if !self
                    .has_workspace_connection(workspace, runtime_observation)
                    .await
                    .map_err(|error| JobHandlerError::Pending(error.to_string()))?
                {
                    self.record_observation(workspace, WorkspaceObservation::NotReady)
                        .await?;
                    self.coordinator
                        .recover_scratch_scheduling(workspace, runtime_observation)
                        .await
                        .map_err(|error| JobHandlerError::Pending(error.to_string()))?;
                    return Err(JobHandlerError::Pending(
                        "workspace Pod is recovering readiness".to_owned(),
                    ));
                }
            }
            WorkspaceState::Stopping => {
                if !self
                    .coordinator
                    .has_observed_replicas(workspace, 0)
                    .await
                    .map_err(job_error)?
                {
                    return Err(JobHandlerError::Pending(
                        "workspace StatefulSet has not scaled to zero yet".to_owned(),
                    ));
                }
                if !Box::pin(self.coordinator.delete_stopped_scratch(workspace))
                    .await
                    .map_err(job_error)?
                {
                    return Err(JobHandlerError::PendingUnwatched {
                        message: "waiting for temporary scratch PVC removal".to_owned(),
                        retry_after_seconds: PENDING_JOB_DELAY_SECONDS,
                    });
                }
                self.record_observation(workspace, WorkspaceObservation::Stopped)
                    .await?;
            }
            WorkspaceState::Stopped | WorkspaceState::Failed => {}
            WorkspaceState::Deleting | WorkspaceState::Deleted => unreachable!(),
        }
        Ok(())
    }

    async fn has_workspace_connection(
        &self,
        workspace: &Workspace,
        runtime_observation: bool,
    ) -> Result<bool, ReconcileError> {
        if runtime_observation {
            self.coordinator
                .has_running_workspace_connection(workspace)
                .await
        } else {
            self.coordinator.has_observed_replicas(workspace, 1).await
        }
    }

    async fn reconcile_deletion(&self, workspace: &Workspace) -> Result<(), JobHandlerError> {
        let mut operations = self
            .database
            .list_storage_shrinks(workspace.id)
            .await
            .map_err(job_error)?;
        for operation in &mut operations {
            self.coordinator
                .capture_shrink_cleanup_identities(workspace, operation)
                .await
                .map_err(job_error)?;
            self.database
                .save_storage_shrink_cleanup_identity(operation)
                .await
                .map_err(job_error)?;
        }
        match self
            .coordinator
            .delete_or_confirm(workspace)
            .await
            .map_err(job_error)?
        {
            DeleteProgress::Gone => {
                if !self
                    .coordinator
                    .delete_workspace_shrink_storage(workspace, &operations)
                    .await
                    .map_err(job_error)?
                {
                    return Err(JobHandlerError::Pending(
                        "waiting for storage-shrink bindings and backups to be deleted".to_owned(),
                    ));
                }
                self.record_observation(workspace, WorkspaceObservation::Deleted)
                    .await?;
                Ok(())
            }
            DeleteProgress::DeletionRequested => Err(JobHandlerError::PendingUnwatched {
                message: "checking the next workspace deletion phase".to_owned(),
                retry_after_seconds: DELETE_PROGRESS_RETRY_SECONDS,
            }),
            DeleteProgress::Terminating => Err(JobHandlerError::Pending(
                "workspace resources are still terminating".to_owned(),
            )),
        }
    }

    async fn materialize_workspace_injections(
        &self,
        workspace: &Workspace,
    ) -> Result<InjectionMaterialization, JobHandlerError> {
        let resolved = self.resolve_workspace_injections(workspace).await?;
        self.builder
            .materialize_injections(
                workspace.id,
                &workspace.short_id,
                &workspace.runtime,
                &resolved,
            )
            .map_err(job_error)
    }

    async fn resolve_workspace_injections(
        &self,
        workspace: &Workspace,
    ) -> Result<Vec<crate::injections::ResolvedInjection>, JobHandlerError> {
        let [organization, user, workspace_items] = self
            .database
            .load_workspace_injection_scopes(
                &self.cipher,
                workspace.organization_id,
                workspace.owner_id,
                Some(workspace.id),
            )
            .await
            .map_err(job_error)?;
        let selection = InjectionSelection {
            workspace_id: Some(workspace.id),
            organization_id: workspace.organization_id,
            owner_id: workspace.owner_id,
            template_id: workspace.template_id,
            image: &workspace.template.image,
            access_mode: workspace.template.access_mode,
        };
        let refs = self
            .database
            .workspace_injection_refs(workspace.id)
            .await
            .map_err(job_error)?;
        let organization = filter_injection_refs(
            &select_injections(&organization, selection),
            refs.organization.as_deref(),
            true,
        );
        let user = filter_injection_refs(
            &select_injections(&user, selection),
            refs.user.as_deref(),
            false,
        );
        let workspace_items = select_injections(&workspace_items, selection);
        let mut resolved =
            resolve_injections(&organization, &user, &workspace_items).map_err(job_error)?;
        normalize_resolved_ssh_items(&mut resolved, &workspace.template);
        self.append_shared_ssh_keys(workspace, selection, &mut resolved)
            .await?;
        Ok(resolved)
    }

    async fn append_shared_ssh_keys(
        &self,
        workspace: &Workspace,
        selection: InjectionSelection<'_>,
        resolved: &mut Vec<crate::injections::ResolvedInjection>,
    ) -> Result<(), JobHandlerError> {
        for candidate in self
            .database
            .ssh_access_candidates(workspace.organization_id)
            .await
            .map_err(job_error)?
        {
            if candidate.user_id == workspace.owner_id {
                continue;
            }
            let items = self
                .database
                .load_injections(
                    &self.cipher,
                    InjectionScopeRef {
                        scope: InjectionScope::User,
                        scope_id: candidate.user_id,
                    },
                )
                .await
                .map_err(job_error)?;
            for (index, mut item) in select_injections(&items, selection)
                .into_iter()
                .filter(|item| item.kind == crate::injections::InjectionKind::SshPublicKey)
                .enumerate()
            {
                item.key = format!("mwc-access-{}-{index}", candidate.user_id);
                normalize_ssh_target(
                    &mut item,
                    &workspace.template,
                    &format!("access-{}-{index}", candidate.user_id),
                );
                item.locked = false;
                item.sensitive = false;
                resolved.push(crate::injections::ResolvedInjection {
                    source: InjectionScope::User,
                    item,
                });
            }
        }
        Ok(())
    }

    async fn record_observation(
        &self,
        workspace: &Workspace,
        observation: WorkspaceObservation,
    ) -> Result<(), JobHandlerError> {
        let started = std::time::Instant::now();
        let recorded = self
            .database
            .record_workspace_observation(
                workspace.id,
                workspace.generation,
                observation,
                workspace.owner_id,
                unix_timestamp()?,
            )
            .await
            .map_err(job_error)?;
        if let Some(recorded) = recorded {
            // Audit timestamps are supplied before acquiring the transaction.
            // This log is emitted after commit, so diagnostics can separate them.
            tracing::info!(
                workspace_id = %recorded.id,
                workspace = %recorded.name,
                generation = recorded.generation,
                state = ?recorded.state,
                elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "workspace observation committed"
            );
        }
        Ok(())
    }
}

fn normalize_resolved_ssh_items(
    resolved: &mut [crate::injections::ResolvedInjection],
    template: &crate::templates::WorkspaceTemplateSpec,
) {
    let login_user = template.workspace_user.as_str();
    for item in resolved
        .iter_mut()
        .filter(|item| item.item.kind == crate::injections::InjectionKind::SshPublicKey)
    {
        let name = format!("injected-{}", item.item.key);
        normalize_ssh_target(&mut item.item, template, &name);
        item.item.sensitive = false;
        item.item.file_mode = Some(0o600);
        item.item.owner = Some(login_user.to_owned());
        item.item.group = Some(login_user.to_owned());
    }
}

fn normalize_ssh_target(
    item: &mut crate::injections::InjectionItem,
    template: &crate::templates::WorkspaceTemplateSpec,
    name: &str,
) {
    let login_user = template.workspace_user.as_str();
    item.target = format!("{}/.mwc/{name}.pub", template.workspace_home);
    item.file_mode = Some(0o600);
    item.owner = Some(login_user.to_owned());
    item.group = Some(login_user.to_owned());
}

fn startup_checkpoint_matches(workspace: &Workspace, job: &ClaimedJob, now: i64) -> bool {
    matches!(
        workspace.state,
        WorkspaceState::Provisioning
            | WorkspaceState::Starting
            | WorkspaceState::Restarting
            | WorkspaceState::Stopping
    ) && job
        .payload
        .get("reconciled_generation")
        .and_then(serde_json::Value::as_u64)
        == Some(workspace.generation)
        && job
            .payload
            .get("reconciled_at")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|at| (0..60).contains(&now.saturating_sub(at)))
}

fn scratch_fallback_is_current(workspace: &Workspace, job: &ClaimedJob) -> bool {
    workspace.state == WorkspaceState::Starting
        && job.payload["generation"].as_u64() == Some(workspace.generation)
}

fn scratch_fallback_pending() -> JobHandlerError {
    JobHandlerError::Pending("waiting to replace the unused temporary storage PVC".to_owned())
}

fn memory_resize_is_current(workspace: &Workspace, job: &ClaimedJob) -> bool {
    job.payload["generation"].as_u64() == Some(workspace.generation)
        && matches!(
            workspace.state,
            WorkspaceState::Ready | WorkspaceState::Starting
        )
}

fn checkpoint_error(
    error: JobHandlerError,
    job: &ClaimedJob,
    workspace: &Workspace,
    reconciled_at: Option<i64>,
) -> JobHandlerError {
    let (message, retry_after_seconds) = match error {
        JobHandlerError::Pending(message) => (message, None),
        // Pod/StatefulSet watches cannot report claim deletion or endpoint publication.
        JobHandlerError::PendingUnwatched {
            message,
            retry_after_seconds,
        } => (message, Some(retry_after_seconds)),
        error => return error,
    };
    let mut payload = job.payload.clone();
    if let Some(at) = reconciled_at {
        payload["reconciled_generation"] = workspace.generation.into();
        payload["reconciled_at"] = at.into();
    }
    JobHandlerError::PendingWithCheckpoint {
        message,
        payload,
        retry_after_seconds,
    }
}

impl JobHandler for WorkspaceReconcileHandler {
    async fn handle(&self, job: &ClaimedJob) -> Result<(), JobHandlerError> {
        if job.kind == crate::storage::workspace_storage_growth::STORAGE_GROWTH_JOB {
            return self.handle_storage_growth(job).await;
        }
        if job.kind == "workspace_storage_shrink" {
            // Keep the migration phases out of the shared job future.
            return Box::pin(self.handle_storage_shrink(job)).await;
        }
        if job.kind != "reconcile_workspace" {
            return Err(JobHandlerError::Failed(format!(
                "unsupported background job kind {}",
                job.kind
            )));
        }
        let workspace_id = job.workspace_id.ok_or_else(|| {
            JobHandlerError::Failed("workspace job has no workspace id".to_owned())
        })?;
        let workspace = match self.database.get_workspace(workspace_id).await {
            Ok(workspace) => workspace,
            Err(StorageError::WorkspaceNotFound) => {
                tracing::info!(%workspace_id, %job.id, "discarding obsolete workspace job");
                return Ok(());
            }
            Err(error) => return Err(job_error(error)),
        };
        self.coordinator
            .check_workspace_cluster_access(&workspace)
            .map_err(reconcile_error)?;
        if self
            .database
            .storage_shrink_active(workspace_id)
            .await
            .map_err(job_error)?
        {
            return Ok(());
        }
        let reason = job.payload["reason"].as_str();
        if reason == Some(LIVE_MEMORY_INCREASE) {
            return Box::pin(self.resize_memory_for_job(&workspace, job)).await;
        }
        // A queued startup/configuration reconcile can survive its original
        // generation. Once Ready, it must not apply a newer memory edit as a
        // normal rollout before the dedicated job reaches the workspace.
        if matches!(
            workspace.state,
            WorkspaceState::Ready | WorkspaceState::Starting
        ) && job.payload["generation"]
            .as_u64()
            .is_some_and(|generation| generation != workspace.generation)
            && reason != Some("injection_changed")
            && job.payload["runtime_observation"].as_bool() != Some(true)
            && self
                .database
                .has_live_memory_increase(workspace.id, workspace.generation)
                .await
                .map_err(job_error)?
        {
            return Ok(());
        }
        if job
            .payload
            .get("reason")
            .and_then(serde_json::Value::as_str)
            == Some("injection_changed")
        {
            if matches!(
                workspace.state,
                WorkspaceState::Deleting | WorkspaceState::Deleted
            ) {
                return Ok(());
            }
            let materialization = self.materialize_workspace_injections(&workspace).await?;
            return self
                .coordinator
                .reconcile_injections(&workspace, &materialization)
                .await
                .map_err(reconcile_error);
        }
        // The lifecycle itself composes several substantial Kubernetes futures.
        Box::pin(self.reconcile_workspace(&workspace, job)).await
    }

    async fn on_checkpoint_deferred(&self, job_id: Uuid, now: i64) -> Result<(), StorageError> {
        if let Some(observations) = &self.observations {
            observations.register(job_id, now).await?;
        }
        Ok(())
    }

    async fn on_terminal_failure(
        &self,
        job: &ClaimedJob,
        error: &JobHandlerError,
        now: i64,
    ) -> Result<(), StorageError> {
        if job.kind == "workspace_storage_shrink" {
            return self.storage_shrink_terminal_failure(job, error, now).await;
        }
        if job.kind == "reconcile_workspace"
            && job.payload["reason"].as_str() == Some(LIVE_MEMORY_INCREASE)
        {
            return self
                .record_memory_resize_result(job, Some("runtime_changed"), now)
                .await;
        }
        if job.kind != "reconcile_workspace"
            || job
                .payload
                .get("reason")
                .and_then(serde_json::Value::as_str)
                == Some("injection_changed")
            || job
                .payload
                .get("runtime_observation")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        {
            return Ok(());
        }
        let Some(workspace_id) = job.workspace_id else {
            return Ok(());
        };
        let Some(expected_generation) = job
            .payload
            .get("generation")
            .and_then(|value| value.as_u64())
        else {
            tracing::debug!(job_id = %job.id, "terminal reconcile job has no generation guard");
            return Ok(());
        };
        if !self
            .database
            .mark_workspace_failed_if_generation(workspace_id, expected_generation, now)
            .await?
        {
            tracing::debug!(
                job_id = %job.id,
                %workspace_id,
                expected_generation,
                "ignoring terminal failure for a stale workspace reconcile generation"
            );
        }
        Ok(())
    }
}

fn job_error(error: impl std::fmt::Display) -> JobHandlerError {
    JobHandlerError::Failed(error.to_string())
}

fn reconcile_error(error: ReconcileError) -> JobHandlerError {
    match error {
        ReconcileError::ProductNamespaceOwnership(_)
        | ReconcileError::WorkspaceClusterAccessDisabled => {
            JobHandlerError::Rejected(error.to_string())
        }
        ReconcileError::ProductNamespaceTerminating
        | ReconcileError::StatefulSetRecreationPending
        | ReconcileError::ScratchVolumeRecreationPending
        | ReconcileError::UnpersistedHomeVolumeBinding { .. } => {
            JobHandlerError::Pending(error.to_string())
        }
        error => job_error(error),
    }
}

fn reconcile_error_for_job(
    error: ReconcileError,
    job: &ClaimedJob,
    fallback: fn(ReconcileError) -> JobHandlerError,
) -> JobHandlerError {
    if job.kind == "workspace_storage_shrink"
        && matches!(
            &error,
            ReconcileError::Kubernetes(kube::Error::Api(status)) if status.code == 429
        )
    {
        return JobHandlerError::Pending(
            "Kubernetes is temporarily unavailable; retrying the workspace recovery".to_owned(),
        );
    }
    fallback(error)
}

fn unix_timestamp() -> Result<i64, JobHandlerError> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(job_error)?
        .as_secs();
    i64::try_from(seconds).map_err(job_error)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{
        injections::{
            InjectionItem, InjectionKind, InjectionScope, InjectionValue, ResolvedInjection,
        },
        quota::Resources,
        templates::WorkspaceTemplateSpec,
        workspaces::AccessMode,
    };

    use super::{
        ClaimedJob, JobHandlerError, ReconcileError, job_error, normalize_resolved_ssh_items,
        reconcile_error, reconcile_error_for_job,
    };

    #[test]
    fn ssh_materialization_uses_the_runtime_home_and_ownership() {
        let mut resolved = vec![ResolvedInjection {
            source: InjectionScope::User,
            item: InjectionItem {
                key: "personal-key".to_owned(),
                kind: InjectionKind::SshPublicKey,
                target: "/wrong/location".to_owned(),
                value: InjectionValue::Utf8("ssh-ed25519 test".to_owned()),
                sensitive: true,
                locked: false,
                version: 1,
                file_mode: None,
                owner: None,
                group: None,
                template_selector: None,
                labels: BTreeMap::new(),
            },
        }];

        let mut template = WorkspaceTemplateSpec::standard(
            "registry.example/node:latest",
            AccessMode::Internal,
            Resources {
                cpu_millis: 6_000,
                memory_mib: 4_096,
                gpu_count: 0,
                disk_gib: 60,
            },
        );
        template.workspace_user = "node-dev".to_owned();
        template.workspace_home = "/home/node-dev".to_owned();
        normalize_resolved_ssh_items(&mut resolved, &template);

        let item = &resolved[0].item;
        assert_eq!(item.target, "/home/node-dev/.mwc/injected-personal-key.pub");
        assert_eq!(item.file_mode, Some(0o600));
        assert_eq!(item.owner.as_deref(), Some("node-dev"));
        assert_eq!(item.group.as_deref(), Some("node-dev"));
        assert!(!item.sensitive);
    }

    #[test]
    fn migration_kubernetes_429_becomes_pending_without_changing_other_jobs() {
        let status = |code: u16| {
            serde_json::from_value(serde_json::json!({
                "status": "Failure",
                "code": code,
                "reason": "TooManyRequests",
                "message": "storage is (re)initializing, please try again later",
            }))
            .unwrap()
        };
        let job = |kind: &str| ClaimedJob {
            id: uuid::Uuid::now_v7(),
            kind: kind.to_owned(),
            workspace_id: Some(uuid::Uuid::now_v7()),
            payload: serde_json::json!({"operation_id": "operation"}),
            attempts: 1,
            lease_expires_at: 2,
        };

        let migration_429 = reconcile_error_for_job(
            ReconcileError::Kubernetes(kube::Error::Api(Box::new(status(429)))),
            &job("workspace_storage_shrink"),
            reconcile_error,
        );
        assert!(matches!(migration_429, JobHandlerError::Pending(_)));

        let reconcile_429 = reconcile_error_for_job(
            ReconcileError::Kubernetes(kube::Error::Api(Box::new(status(429)))),
            &job("reconcile_workspace"),
            reconcile_error,
        );
        assert!(matches!(reconcile_429, JobHandlerError::Failed(_)));

        let migration_403 = reconcile_error_for_job(
            ReconcileError::Kubernetes(kube::Error::Api(Box::new(status(403)))),
            &job("workspace_storage_shrink"),
            job_error,
        );
        assert!(matches!(migration_403, JobHandlerError::Failed(_)));
    }
}
