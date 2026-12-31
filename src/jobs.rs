use std::{sync::Arc, time::Duration};

use thiserror::Error;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::storage::{ClaimedJob, Database, StorageError};

mod kubernetes;
mod webhook;

const MAX_JOB_ATTEMPTS: i64 = 10;
const PENDING_JOB_DELAY_SECONDS: i64 = 5;
const ONLINE_MOVE_RETRY_SECONDS: i64 = 1;
const CHECKPOINT_REPAIR_SECONDS: i64 = 60;

pub use kubernetes::WorkspaceReconcileHandler;
pub use webhook::{ControlPlaneJobHandler, WebhookDeliveryHandler};

pub trait JobHandler: Send + Sync + 'static {
    fn handle(
        &self,
        job: &ClaimedJob,
    ) -> impl std::future::Future<Output = Result<(), JobHandlerError>> + Send;

    fn on_checkpoint_deferred(
        &self,
        _job_id: Uuid,
        _now: i64,
    ) -> impl std::future::Future<Output = Result<(), StorageError>> + Send {
        async { Ok(()) }
    }

    fn on_terminal_failure(
        &self,
        _job: &ClaimedJob,
        _error: &JobHandlerError,
        _now: i64,
    ) -> impl std::future::Future<Output = Result<(), StorageError>> + Send {
        async { Ok(()) }
    }
}

pub struct JobWorker<H> {
    database: Database,
    handler: Arc<H>,
    lease_owner: String,
    poll_interval: Duration,
    job_lease_duration: Duration,
    workspace_lease_duration: Duration,
    job_wakeup: Arc<Notify>,
}

impl<H: JobHandler> JobWorker<H> {
    pub fn new(database: Database, handler: Arc<H>, lease_owner: String) -> Self {
        Self {
            database,
            handler,
            lease_owner,
            poll_interval: Duration::from_secs(1),
            job_lease_duration: Duration::from_secs(60),
            workspace_lease_duration: Duration::from_secs(60),
            job_wakeup: Arc::new(Notify::new()),
        }
    }

    pub fn with_job_wakeup(mut self, job_wakeup: Arc<Notify>) -> Self {
        self.job_wakeup = job_wakeup;
        self
    }

    pub async fn run_once(&self, now: i64) -> Result<bool, JobWorkerError> {
        self.run_once_at(now, Duration::ZERO).await
    }

    async fn run_once_at(&self, now: i64, fraction: Duration) -> Result<bool, JobWorkerError> {
        let started = std::time::Instant::now();
        let Some(job) = self
            .database
            .claim_job(&self.lease_owner, now, self.job_lease_duration)
            .await?
        else {
            return Ok(false);
        };
        self.execute_claimed(job, now, fraction, started).await?;
        Ok(true)
    }

    async fn execute_claimed(
        &self,
        job: ClaimedJob,
        now: i64,
        fraction: Duration,
        started: std::time::Instant,
    ) -> Result<(), JobWorkerError> {
        if let Some(workspace_id) = job.workspace_id
            && !self
                .database
                .try_acquire_workspace_lease(
                    workspace_id,
                    &self.lease_owner,
                    now,
                    self.workspace_lease_duration,
                )
                .await?
        {
            let finished_at = execution_finished_at(now, fraction, started.elapsed());
            self.database
                .defer_job_without_attempt(
                    job.id,
                    &self.lease_owner,
                    finished_at.saturating_add(PENDING_JOB_DELAY_SECONDS),
                    finished_at,
                )
                .await?;
            return Ok(());
        }

        if job.payload.get("reconciled_generation").is_some() {
            tracing::info!(job_id = %job.id, workspace_id = ?job.workspace_id,
                "workspace readiness job execution started");
        }
        let result = self.handle_with_lease_heartbeat(&job).await?;
        // Slow external calls must not consume the following retry/readiness delay.
        // Anchor elapsed monotonic time to the caller's clock, including synthetic
        // clocks used by deterministic queue callers.
        let finished_at = execution_finished_at(now, fraction, started.elapsed());
        let watch_checkpoint = matches!(
            &result,
            Err(JobHandlerError::PendingWithCheckpoint {
                retry_after_seconds: None,
                ..
            })
        );
        let persistence_result = self.persist_job_result(&job, result, finished_at).await;
        if let Some(workspace_id) = job.workspace_id {
            self.database
                .release_workspace_lease(workspace_id, &self.lease_owner)
                .await?;
        }
        persistence_result?;
        if watch_checkpoint {
            self.register_deferred_observation(job.id, finished_at)
                .await;
        }
        Ok(())
    }

    async fn register_deferred_observation(&self, job_id: Uuid, now: i64) {
        // The durable deadline remains the repair path if registration fails.
        match tokio::time::timeout(
            Duration::from_secs(5),
            self.handler.on_checkpoint_deferred(job_id, now),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%job_id, %error, "could not register deferred workspace observation")
            }
            Err(_) => {
                tracing::warn!(%job_id, "deferred workspace observation registration timed out")
            }
        }
    }

    async fn persist_job_result(
        &self,
        job: &ClaimedJob,
        result: Result<(), JobHandlerError>,
        now: i64,
    ) -> Result<(), StorageError> {
        match result {
            Ok(()) => {
                self.database
                    .complete_job(job.id, &self.lease_owner, now)
                    .await
            }
            Err(JobHandlerError::PendingWithCheckpoint {
                message,
                payload,
                retry_after_seconds,
            }) => {
                tracing::debug!(job_id = %job.id, error = %message, "job is waiting after applying resources");
                self.park_workspace_for_readiness(job, payload, retry_after_seconds, now)
                    .await
            }
            Err(JobHandlerError::Pending(error)) => {
                self.persist_pending_job(job, error, PENDING_JOB_DELAY_SECONDS, now)
                    .await
            }
            Err(JobHandlerError::PendingUnwatched {
                message,
                retry_after_seconds,
            }) => {
                self.persist_pending_job(job, message, retry_after_seconds, now)
                    .await
            }
            Err(JobHandlerError::PendingCutover {
                message,
                checkpoint,
            }) => {
                self.persist_cutover_pending(job, message, checkpoint, now)
                    .await
            }
            Err(error) => self.persist_failed_job(job, error, now).await,
        }
    }

    async fn persist_pending_job(
        &self,
        job: &ClaimedJob,
        error: String,
        delay: i64,
        now: i64,
    ) -> Result<(), StorageError> {
        tracing::debug!(
            job_id = %job.id,
            attempts = job.attempts,
            error = %error,
            "job execution is waiting for external readiness"
        );
        self.defer_job_without_attempt(job, delay, now).await
    }

    async fn persist_cutover_pending(
        &self,
        job: &ClaimedJob,
        message: String,
        checkpoint: Option<serde_json::Value>,
        now: i64,
    ) -> Result<(), StorageError> {
        tracing::debug!(
            job_id = %job.id,
            attempts = job.attempts,
            error = %message,
            "online move cutover job is waiting for external readiness"
        );
        if let Some(payload) = checkpoint {
            self.park_workspace_for_readiness(job, payload, Some(ONLINE_MOVE_RETRY_SECONDS), now)
                .await
        } else {
            self.defer_job_without_attempt(job, ONLINE_MOVE_RETRY_SECONDS, now)
                .await
        }
    }

    async fn defer_job_without_attempt(
        &self,
        job: &ClaimedJob,
        delay: i64,
        now: i64,
    ) -> Result<(), StorageError> {
        self.database
            .defer_job_without_attempt(job.id, &self.lease_owner, now.saturating_add(delay), now)
            .await
    }

    async fn park_workspace_for_readiness(
        &self,
        job: &ClaimedJob,
        mut payload: serde_json::Value,
        retry_after_seconds: Option<i64>,
        now: i64,
    ) -> Result<(), StorageError> {
        // Repeated readiness checks share the original apply deadline.
        // An expired cycle must be claimable immediately for a fresh apply.
        let repair_at = payload
            .get("reconciled_at")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(now)
            .saturating_add(CHECKPOINT_REPAIR_SECONDS);
        let until = if let Some(delay) = retry_after_seconds {
            // A timer supersedes any prior Pod watch, including after a worker restart.
            if let Some(fields) = payload.as_object_mut() {
                fields.remove("runtime_wait");
            }
            let until = repair_at.min(now.saturating_add(delay));
            self.database
                .defer_workspace_checkpoint(job.id, &self.lease_owner, &payload, until, now)
                .await?;
            until
        } else {
            self.database
                .park_workspace_job(job.id, &self.lease_owner, &payload, repair_at, now)
                .await?;
            repair_at
        };
        tracing::info!(job_id = %job.id, workspace_id = ?job.workspace_id,
            repair_at, wake_at = until, "workspace readiness job parked");
        Ok(())
    }

    async fn persist_failed_job(
        &self,
        job: &ClaimedJob,
        error: JobHandlerError,
        now: i64,
    ) -> Result<(), StorageError> {
        tracing::warn!(job_id = %job.id, attempts = job.attempts, error = %error, "job execution failed");
        if matches!(error, JobHandlerError::Rejected(_)) || job.attempts >= MAX_JOB_ATTEMPTS {
            tracing::error!(job_id = %job.id, attempts = job.attempts, "job failed permanently");
            self.handler.on_terminal_failure(job, &error, now).await?;
            self.database.fail_job(job.id, &self.lease_owner, now).await
        } else {
            // A storage transfer may already own a stopped workspace. Keep
            // retries on its normal polling cadence rather than sleeping minutes.
            let delay = if job.kind == "workspace_storage_shrink" {
                retry_delay(job.attempts).min(PENDING_JOB_DELAY_SECONDS)
            } else {
                retry_delay(job.attempts)
            };
            self.database
                .defer_job(job.id, &self.lease_owner, now.saturating_add(delay), now)
                .await
        }
    }

    async fn handle_with_lease_heartbeat(
        &self,
        job: &ClaimedJob,
    ) -> Result<Result<(), JobHandlerError>, JobWorkerError> {
        let handler = self.handler.handle(job);
        tokio::pin!(handler);
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(20),
            Duration::from_secs(20),
        );
        loop {
            tokio::select! {
                result = &mut handler => return Ok(result),
                _ = heartbeat.tick() => {
                    let (now, _) = unix_time()?;
                    self.database
                        .renew_job_lease(job.id, &self.lease_owner, now, self.job_lease_duration)
                        .await?;
                    if let Some(workspace_id) = job.workspace_id
                        && !self.database
                            .try_acquire_workspace_lease(
                                workspace_id,
                                &self.lease_owner,
                                now,
                                self.workspace_lease_duration,
                            )
                            .await?
                    {
                        return Err(JobWorkerError::WorkspaceLeaseLost(workspace_id));
                    }
                }
            }
        }
    }

    /// Claim only when this process has room. Lower concurrency and shutdown
    /// close admission while existing job and workspace leases drain normally.
    pub async fn run_pool_until_shutdown(
        &self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), JobWorkerError> {
        let notified = self.job_wakeup.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let mut concurrency = usize::from(self.database.job_worker_concurrency().await?);
        let refresh = tokio::time::sleep(self.poll_interval);
        tokio::pin!(refresh);
        let mut tasks = tokio::task::JoinSet::new();
        let mut may_have_jobs = true;
        let mut result = loop {
            if *shutdown.borrow() {
                break Ok(());
            }
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break Ok(());
                    }
                }
                () = &mut refresh => {
                    match self.database.job_worker_concurrency().await {
                        Ok(value) => {
                            concurrency = usize::from(value);
                            may_have_jobs = true;
                            refresh.as_mut().reset(tokio::time::Instant::now() + self.poll_interval);
                        }
                        Err(error) => break Err(error.into()),
                    }
                }
                Some(completed) = tasks.join_next() => {
                    if let Err(error) = completed.map_err(JobWorkerError::Task).and_then(|result| result) {
                        break Err(error);
                    }
                }
                () = std::future::ready(()), if may_have_jobs && tasks.len() < concurrency => {
                    let (now, fraction) = match unix_time() {
                        Ok(now) => now,
                        Err(error) => break Err(error),
                    };
                    let started = std::time::Instant::now();
                    let owner = format!("{}:worker-{}", self.lease_owner, Uuid::now_v7());
                    // Finish handing off a claim even if shutdown arrives during SQL.
                    match self.database.claim_job(&owner, now, self.job_lease_duration).await {
                        Ok(Some(job)) => {
                            let worker = Self {
                                database: self.database.clone(),
                                handler: self.handler.clone(),
                                lease_owner: owner,
                                poll_interval: self.poll_interval,
                                job_lease_duration: self.job_lease_duration,
                                workspace_lease_duration: self.workspace_lease_duration,
                                job_wakeup: self.job_wakeup.clone(),
                            };
                            tasks.spawn(async move { worker.execute_claimed(job, now, fraction, started).await });
                        }
                        Ok(None) => may_have_jobs = false,
                        Err(error) => break Err(error.into()),
                    }
                }
                () = &mut notified, if !may_have_jobs => {
                    notified.set(self.job_wakeup.notified());
                    notified.as_mut().enable();
                    may_have_jobs = true;
                }
            }
        };
        while let Some(completed) = tasks.join_next().await {
            if let Err(error) = completed
                .map_err(JobWorkerError::Task)
                .and_then(|result| result)
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        result
    }

    pub async fn run_until_shutdown(
        &self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), JobWorkerError> {
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let notified = self.job_wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (now, fraction) = unix_time()?;
            if self.run_once_at(now, fraction).await? {
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep(self.poll_interval) => {},
                () = &mut notified => {},
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod wakeup_tests;

fn execution_finished_at(started_at: i64, fraction: Duration, elapsed: Duration) -> i64 {
    // Floor only after adding elapsed time: 100.9s + 0.2s must schedule from 101s.
    let seconds = fraction.saturating_add(elapsed).as_secs();
    started_at.saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX))
}

fn retry_delay(attempts: i64) -> i64 {
    let exponent = u32::try_from(attempts.clamp(0, 8)).unwrap_or(8);
    2_i64.pow(exponent).min(300)
}

fn unix_time() -> Result<(i64, Duration), JobWorkerError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| JobWorkerError::Clock)?;
    let seconds = i64::try_from(now.as_secs()).map_err(|_| JobWorkerError::Clock)?;
    Ok((seconds, Duration::from_nanos(u64::from(now.subsec_nanos()))))
}

#[derive(Debug, Error)]
pub enum JobHandlerError {
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Pending(String),
    #[error("{message}")]
    PendingUnwatched {
        message: String,
        retry_after_seconds: i64,
    },
    #[error("{message}")]
    PendingWithCheckpoint {
        message: String,
        payload: serde_json::Value,
        // None uses Pod/StatefulSet notifications until the normal repair deadline.
        retry_after_seconds: Option<i64>,
    },
    #[error("{message}")]
    PendingCutover {
        message: String,
        checkpoint: Option<serde_json::Value>,
    },
}

#[derive(Debug, Error)]
pub enum JobWorkerError {
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("system clock is invalid")]
    Clock,
    #[error("workspace lease for {0} was lost during job execution")]
    WorkspaceLeaseLost(uuid::Uuid),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_is_bounded_exponential() {
        assert_eq!(retry_delay(1), 2);
        assert_eq!(retry_delay(3), 8);
        assert_eq!(retry_delay(100), 256);
    }
}
