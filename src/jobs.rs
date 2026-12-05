use std::{sync::Arc, time::Duration};

use thiserror::Error;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::storage::{ClaimedJob, Database, StorageError};

mod kubernetes;
mod webhook;

const MAX_JOB_ATTEMPTS: i64 = 10;
const PENDING_JOB_DELAY_SECONDS: i64 = 5;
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
        let started = std::time::Instant::now();
        let Some(job) = self
            .database
            .claim_job(&self.lease_owner, now, self.job_lease_duration)
            .await?
        else {
            return Ok(false);
        };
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
            let finished_at = execution_finished_at(now, started.elapsed());
            self.database
                .defer_job_without_attempt(
                    job.id,
                    &self.lease_owner,
                    finished_at.saturating_add(PENDING_JOB_DELAY_SECONDS),
                    finished_at,
                )
                .await?;
            return Ok(true);
        }

        if job.payload.get("reconciled_generation").is_some() {
            tracing::info!(job_id = %job.id, workspace_id = ?job.workspace_id,
                "workspace readiness job execution started");
        }
        let result = self.handle_with_lease_heartbeat(&job).await?;
        // Slow external calls must not consume the following retry/readiness delay.
        // Anchor elapsed monotonic time to the caller's clock, including synthetic
        // clocks used by deterministic queue callers.
        let finished_at = execution_finished_at(now, started.elapsed());
        let watch_checkpoint = matches!(
            &result,
            Err(JobHandlerError::PendingWithCheckpoint {
                short_retry: false,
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
        Ok(true)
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
                short_retry,
            }) => {
                tracing::debug!(job_id = %job.id, error = %message, "job is waiting after applying resources");
                self.park_workspace_for_readiness(job, &payload, short_retry, now)
                    .await
            }
            Err(JobHandlerError::Pending(error)) => {
                tracing::debug!(
                    job_id = %job.id,
                    attempts = job.attempts,
                    error = %error,
                    "job execution is waiting for external readiness"
                );
                self.database
                    .defer_job_without_attempt(
                        job.id,
                        &self.lease_owner,
                        now.saturating_add(PENDING_JOB_DELAY_SECONDS),
                        now,
                    )
                    .await
            }
            Err(error) => self.persist_failed_job(job, error, now).await,
        }
    }

    async fn park_workspace_for_readiness(
        &self,
        job: &ClaimedJob,
        payload: &serde_json::Value,
        short_retry: bool,
        now: i64,
    ) -> Result<(), StorageError> {
        // Repeated readiness checks share the original apply deadline.
        // An expired cycle must be claimable immediately for a fresh apply.
        let repair_at = payload
            .get("reconciled_at")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(now)
            .saturating_add(CHECKPOINT_REPAIR_SECONDS);
        let until = if short_retry {
            repair_at.min(now.saturating_add(PENDING_JOB_DELAY_SECONDS))
        } else {
            repair_at
        };
        self.database
            .park_workspace_job(job.id, &self.lease_owner, payload, until, now)
            .await?;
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
            let delay = retry_delay(job.attempts);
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
                    let now = unix_timestamp()?;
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

    /// The installation setting changes admission live. Idle slots only wait on watch channels;
    /// in-flight work drains when concurrency decreases or the process shuts down.
    pub async fn run_pool_until_shutdown(
        &self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), JobWorkerError> {
        let initial = self.database.job_worker_concurrency().await?;
        let (admission, receiver) = watch::channel(usize::from(initial));
        let (stop, stopped) = watch::channel(false);
        let mut tasks = tokio::task::JoinSet::new();
        for slot in 0..usize::from(crate::storage::MAX_JOB_WORKER_CONCURRENCY) {
            let worker = Self {
                database: self.database.clone(),
                handler: self.handler.clone(),
                lease_owner: format!("{}:worker-{slot}", self.lease_owner),
                poll_interval: self.poll_interval,
                job_lease_duration: self.job_lease_duration,
                workspace_lease_duration: self.workspace_lease_duration,
                job_wakeup: self.job_wakeup.clone(),
            };
            let concurrency = receiver.clone();
            let shutdown = shutdown.clone();
            let stop = stopped.clone();
            tasks
                .spawn(async move { worker.run_admitted(slot, concurrency, shutdown, stop).await });
        }
        let mut refresh = tokio::time::interval(self.poll_interval);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let result = loop {
            if *shutdown.borrow() {
                break Ok(());
            }
            tokio::select! {
                _ = refresh.tick() => {
                    match self.database.job_worker_concurrency().await {
                        Ok(value) => { admission.send_if_modified(|current| {
                            let changed = *current != usize::from(value);
                            *current = usize::from(value);
                            changed
                        }); }
                        Err(error) => break Err(JobWorkerError::Storage(error)),
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { break Ok(()); }
                }
                Some(completed) = tasks.join_next() => {
                    break completed.map_err(JobWorkerError::Task).and_then(|result| result);
                }
            }
        };
        let _ = stop.send(true);
        while let Some(completed) = tasks.join_next().await {
            completed.map_err(JobWorkerError::Task)??;
        }
        result
    }

    async fn run_admitted(
        &self,
        slot: usize,
        mut concurrency: watch::Receiver<usize>,
        mut shutdown: watch::Receiver<bool>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), JobWorkerError> {
        loop {
            if *shutdown.borrow() || *stop.borrow() {
                return Ok(());
            }
            let admitted = slot < *concurrency.borrow();
            let notified = self.job_wakeup.notified();
            tokio::pin!(notified);
            if admitted {
                // Register before claiming so a wake during the SQL await is retained.
                notified.as_mut().enable();
            }
            if admitted && self.run_once(unix_timestamp()?).await? {
                continue;
            }
            let active = slot < *concurrency.borrow();
            tokio::select! {
                () = tokio::time::sleep(self.poll_interval), if active => {},
                () = &mut notified, if active => {},
                changed = concurrency.changed() => {
                    if changed.is_err() { return Ok(()); }
                },
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { return Ok(()); }
                },
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return Ok(()); }
                }
            }
        }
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
            if self.run_once(unix_timestamp()?).await? {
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

fn execution_finished_at(started_at: i64, elapsed: Duration) -> i64 {
    started_at.saturating_add(i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
}

fn retry_delay(attempts: i64) -> i64 {
    let exponent = u32::try_from(attempts.clamp(0, 8)).unwrap_or(8);
    2_i64.pow(exponent).min(300)
}

fn unix_timestamp() -> Result<i64, JobWorkerError> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| JobWorkerError::Clock)?
        .as_secs();
    i64::try_from(seconds).map_err(|_| JobWorkerError::Clock)
}

#[derive(Debug, Error)]
pub enum JobHandlerError {
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Pending(String),
    #[error("waiting for temporary scratch PVC removal")]
    PendingScratchRemoval,
    #[error("{message}")]
    PendingWithCheckpoint {
        message: String,
        payload: serde_json::Value,
        short_retry: bool,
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
