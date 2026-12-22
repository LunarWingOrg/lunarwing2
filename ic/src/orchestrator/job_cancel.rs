//! Shared cancellation sequencing for sandbox and external-worker jobs.
//!
//! Cancellation has three separate effects: stop the runtime, move the
//! in-memory context to `Cancelled`, and persist the `cancelled` sandbox-job
//! status. The web route, chat and `cancel_job` tool use this module so container
//! and external runtimes cannot drift into different orderings.
//!
//! A still-cancellable context is transitioned before the durable write. This
//! prevents a completion that already won the terminal race from being
//! overwritten in the database. A missing context does not block persistence:
//! once cancellation is delivered, a context lookup failure is reported
//! separately from a store failure. If persistence fails after the context
//! moved, a caller may retry the durable write without requiring a runtime
//! handle that has already disappeared.

use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;

use crate::context::{ContextManager, JobState};
use crate::db::Database;
use crate::error::OrchestratorError;
use crate::orchestrator::external_worker::ExternalWorkerManager;
use crate::orchestrator::job_manager::ContainerJobManager;
use crate::tools::builtin::SchedulerSlot;

pub const USER_CANCEL_REASON: &str = "Cancelled by user";

/// Whether cancellation requires a runtime to accept the stop request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelPolicy {
    /// The web sandbox route requires a live runtime except when retrying a
    /// persistence failure for an already-cancelled context.
    RequireRuntime,
    /// The tool retains its context-only behavior when no runtime backends
    /// were configured at all.
    AllowContextOnly,
}

/// A cancellation that cannot proceed without overwriting a terminal result
/// or claiming a runtime stop that was not delivered.
#[derive(Debug, thiserror::Error)]
pub enum JobCancelError {
    #[error(
        "job {job_id} is finalizing write-back promotion; cancellation is refused — retry once it completes"
    )]
    Finalizing { job_id: Uuid },
    #[error("failed to stop scheduled job: {message}")]
    Scheduler { job_id: Uuid, message: String },
    #[error("failed to read the stored outcome for job {job_id} before cancellation")]
    StoreRead { job_id: Uuid },
    #[error("job {job_id} has no active runtime to cancel")]
    NoActiveRuntime { job_id: Uuid },
    #[error(
        "job {job_id} finished in state '{state}' before cancellation could be synchronized; the terminal result was preserved"
    )]
    ContextConflict { job_id: Uuid, state: JobState },
    #[error(
        "job {job_id} already reached stored terminal status '{status}'; the terminal result was preserved and the job was not cancelled"
    )]
    StoredOutcomeConflict { job_id: Uuid, status: String },
    /// WI#1262 (checklist item 4): a worker result already claimed the
    /// container handle — `/complete` or the unreported-exit watcher recorded
    /// it. Cancellation must not claim a synthetic stop over it, move the
    /// context, or write a second terminal status.
    #[error(
        "job {job_id} already reported a worker result; the terminal outcome was preserved and the job was not cancelled"
    )]
    CompletionConflict { job_id: Uuid },
}

/// The independent effects achieved by one cancellation attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CancelReport {
    pub delivered: bool,
    pub persisted: bool,
    pub persistence_error: Option<String>,
    pub context_synced: bool,
    pub context_error: Option<String>,
    /// The terminal container state was claimed and credentials were revoked,
    /// but container teardown still needs the reaper to finish it.
    pub runtime_stop_deferred: bool,
}

#[derive(Debug, Default)]
struct DeliveryOutcome {
    delivered: bool,
    runtime_stop_deferred: bool,
}

enum ContextSync {
    Synced,
    Conflict(JobState),
    Unavailable(String),
}

/// Cancellation backends owned by a caller. Unset backends are not attempted.
pub struct JobCanceller {
    context_manager: Option<Arc<ContextManager>>,
    scheduler: Option<SchedulerSlot>,
    job_manager: Option<Arc<ContainerJobManager>>,
    external_worker_manager: Option<Arc<ExternalWorkerManager>>,
    store: Option<Arc<dyn Database>>,
}

/// Whether a stored `agent_jobs.status` still accepts a terminal write. Mirrors
/// the `update_sandbox_job_status_if_active` predicate on both backends.
fn stored_status_is_active(status: &str) -> bool {
    matches!(status, "pending" | "creating" | "running" | "in_progress")
}

impl JobCanceller {
    pub fn new(context_manager: Option<Arc<ContextManager>>) -> Self {
        Self {
            context_manager,
            scheduler: None,
            job_manager: None,
            external_worker_manager: None,
            store: None,
        }
    }

    pub fn with_scheduler(mut self, scheduler: SchedulerSlot) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    pub fn with_container_jobs(mut self, job_manager: Arc<ContainerJobManager>) -> Self {
        self.job_manager = Some(job_manager);
        self
    }

    pub fn with_external_workers(mut self, manager: Arc<ExternalWorkerManager>) -> Self {
        self.external_worker_manager = Some(manager);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    pub async fn cancel(
        &self,
        job_id: Uuid,
        policy: CancelPolicy,
    ) -> Result<CancelReport, JobCancelError> {
        // WI#1262 (checklist item 4): whichever path claims the handle first
        // owns the terminal outcome. A worker result already recorded by
        // `/complete` or the exit watcher — including one whose database write
        // has not landed yet — must win, so refuse before any runtime call. A
        // handle this canceller already claimed for a stop (persistence retry)
        // is not a worker result and stays cancellable.
        if self.handle_has_worker_result(job_id).await {
            return Err(JobCancelError::CompletionConflict { job_id });
        }
        let persistence_retry = self.context_is_cancelled(job_id).await;
        // WI#1262 BIL-1: refuse before stopping anything when the stored row
        // already holds a terminal outcome that is not a cancellation and the
        // context is not itself terminal. The worker's result (e.g. `stuck` from
        // an approval request) is preserved and the conflict reaches the caller
        // before the context or the deferred reply can claim cancellation. A
        // terminal context keeps its own `ContextConflict` signal below.
        let stored = if let Some(store) = &self.store {
            // A failed preflight read is not an absent/active row. Refuse
            // before delivery or context mutation: acknowledging cancellation
            // here could overwrite an unseen worker outcome later.
            let record = store.get_sandbox_job(job_id).await.map_err(|error| {
                tracing::warn!(%job_id, %error, "Failed to read job before cancellation");
                JobCancelError::StoreRead { job_id }
            })?;
            if let Some(record) = &record
                && !stored_status_is_active(&record.status)
                && record.status != "cancelled"
                && !self.context_would_conflict(job_id).await
            {
                return Err(JobCancelError::StoredOutcomeConflict {
                    job_id,
                    status: record.status.clone(),
                });
            }
            record.is_some()
        } else {
            false
        };
        let delivery = self.deliver(job_id).await?;
        let any_runtime_configured = self.external_worker_manager.is_some()
            || self.job_manager.is_some()
            || self.scheduler.is_some();
        if !delivery.delivered
            && !persistence_retry
            && (any_runtime_configured || policy == CancelPolicy::RequireRuntime)
        {
            return Err(JobCancelError::NoActiveRuntime { job_id });
        }

        let mut report = CancelReport {
            delivered: delivery.delivered,
            runtime_stop_deferred: delivery.runtime_stop_deferred,
            ..Default::default()
        };
        match self.sync_context(job_id).await {
            ContextSync::Synced => report.context_synced = true,
            ContextSync::Conflict(state) => {
                return Err(JobCancelError::ContextConflict { job_id, state });
            }
            ContextSync::Unavailable(error) => {
                tracing::warn!(job_id = %job_id, %error, "Failed to synchronize cancelled job context");
                report.context_error = Some(error);
            }
        }

        // A delivered cancel must become durable even when the context could
        // not be loaded. The only exception is the terminal conflict above,
        // where the completion result deliberately wins.
        self.persist_terminal_status(job_id, &mut report).await;
        // The tool and gateway also cancel jobs without a sandbox row. For
        // a stored job, a skipped UPDATE is only success if the reread
        // confirmed the same cancellation (for example, waiter backfill).
        if stored && !report.persisted && report.persistence_error.is_none() {
            report.persistence_error = Some("stored cancellation could not be confirmed".into());
        }
        Ok(report)
    }

    /// Whether a worker result already owns the container handle. A handle
    /// this canceller claimed for a stop (`stop_claimed`) is not a worker
    /// result, so a persistence retry stays possible.
    async fn handle_has_worker_result(&self, job_id: Uuid) -> bool {
        let Some(manager) = &self.job_manager else {
            return false;
        };
        manager
            .get_handle(job_id)
            .await
            .is_some_and(|handle| handle.completion_result.is_some() && !handle.stop_claimed)
    }

    async fn context_is_cancelled(&self, job_id: Uuid) -> bool {
        match &self.context_manager {
            Some(manager) => manager
                .get_context(job_id)
                .await
                .is_ok_and(|context| context.state == JobState::Cancelled),
            None => false,
        }
    }

    async fn context_would_conflict(&self, job_id: Uuid) -> bool {
        match &self.context_manager {
            Some(manager) => manager.get_context(job_id).await.is_ok_and(|context| {
                context.state != JobState::Cancelled
                    && !context.state.can_transition_to(JobState::Cancelled)
            }),
            None => false,
        }
    }

    async fn deliver(&self, job_id: Uuid) -> Result<DeliveryOutcome, JobCancelError> {
        let mut outcome = DeliveryOutcome::default();
        let mut scheduler_error = None;

        if let Some(manager) = &self.external_worker_manager {
            outcome.delivered |= manager.cancel_task(job_id).await;
        }

        if let Some(slot) = &self.scheduler {
            let scheduler = slot.read().await.clone();
            if let Some(scheduler) = scheduler {
                match scheduler.stop(job_id).await {
                    Ok(stopped) => outcome.delivered |= stopped,
                    Err(error) => scheduler_error = Some(error.to_string()),
                }
            }
        }

        if let Some(manager) = &self.job_manager {
            match manager.stop_job_with_outcome(job_id).await {
                Ok(stop) => {
                    outcome.delivered = true;
                    outcome.runtime_stop_deferred |= stop.runtime_stop_deferred;
                }
                Err(
                    OrchestratorError::ContainerNotFound { .. }
                    | OrchestratorError::InvalidContainerState { .. },
                ) => {}
                Err(OrchestratorError::JobFinalizing { .. }) => {
                    return Err(JobCancelError::Finalizing { job_id });
                }
                // WI#1262 (checklist item 4): a worker result claimed the
                // handle between the preflight read and this stop. The stop
                // claimed nothing, so the outcome stays with the worker.
                Err(OrchestratorError::JobAlreadyCompleted { .. }) => {
                    return Err(JobCancelError::CompletionConflict { job_id });
                }
                Err(OrchestratorError::Docker { reason }) => {
                    // stop_job claims the terminal handle and revokes all job
                    // credentials before obtaining the Docker client. The
                    // runtime stop is therefore deferred, not undelivered.
                    tracing::warn!(
                        job_id = %job_id,
                        %reason,
                        "Container stop deferred after its terminal state was claimed"
                    );
                    outcome.delivered = true;
                    outcome.runtime_stop_deferred = true;
                }
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        %error,
                        "Failed to stop container during cancellation"
                    );
                }
            }
        }

        if let Some(message) = scheduler_error {
            if outcome.delivered {
                tracing::warn!(
                    job_id = %job_id,
                    %message,
                    "Scheduler stop failed after another runtime accepted cancellation"
                );
            } else {
                return Err(JobCancelError::Scheduler { job_id, message });
            }
        }
        Ok(outcome)
    }

    async fn sync_context(&self, job_id: Uuid) -> ContextSync {
        let Some(manager) = &self.context_manager else {
            return ContextSync::Unavailable("job context manager is not available".to_string());
        };
        let result = manager
            .update_context(job_id, |context| {
                let state = context.state;
                if state == JobState::Cancelled {
                    Ok(())
                } else if state.can_transition_to(JobState::Cancelled) {
                    context
                        .transition_to(JobState::Cancelled, Some(USER_CANCEL_REASON.to_string()))
                        .map_err(|_| state)
                } else {
                    Err(state)
                }
            })
            .await;
        match result {
            Ok(Ok(())) => ContextSync::Synced,
            Ok(Err(state)) => ContextSync::Conflict(state),
            Err(error) => ContextSync::Unavailable(error.to_string()),
        }
    }

    async fn persist_terminal_status(&self, job_id: Uuid, report: &mut CancelReport) {
        let Some(store) = &self.store else {
            report.persisted = true;
            return;
        };
        // WI#1262 BIA-2/BIF-1: use the same guarded write as the deferred waiter
        // so the two cancellation paths cannot both land. Whichever writes first
        // keeps the reason; the other is skipped instead of overwriting it.
        match store
            .update_sandbox_job_status_if_active(
                job_id,
                "cancelled",
                Some(false),
                Some(USER_CANCEL_REASON),
                None,
                Some(Utc::now()),
            )
            .await
        {
            Ok(true) => report.persisted = true,
            // Skipped: the row is already terminal. The cancellation is durable
            // only when the stored outcome agrees (BIF-1) — a genuine
            // completion or a claimed stop must not be reported as a persisted
            // cancellation.
            Ok(false) => {
                report.persisted = store
                    .get_sandbox_job(job_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|record| record.status == "cancelled");
            }
            Err(error) => {
                tracing::warn!(job_id = %job_id, %error, "Failed to persist job cancellation");
                report.persistence_error = Some(error.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn in_progress_job(manager: &Arc<ContextManager>) -> Uuid {
        let job_id = manager
            .create_job_for_user("default", "Cancel job", "track cancellation")
            .await
            .unwrap(); // safety: test-only
        manager
            .update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap() // safety: test-only
            .unwrap(); // safety: test-only
        job_id
    }

    #[tokio::test]
    async fn context_only_cancel_synchronizes_when_no_runtime_is_configured() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = in_progress_job(&manager).await;

        let report = JobCanceller::new(Some(Arc::clone(&manager)))
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap(); // safety: test-only

        assert!(!report.delivered);
        assert!(report.persisted);
        assert!(report.context_synced);
        assert_eq!(
            manager.get_context(job_id).await.unwrap().state, // safety: test-only
            JobState::Cancelled
        );
    }

    #[tokio::test]
    async fn require_runtime_refuses_a_context_only_cancel() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = in_progress_job(&manager).await;

        let error = JobCanceller::new(Some(Arc::clone(&manager)))
            .cancel(job_id, CancelPolicy::RequireRuntime)
            .await
            .unwrap_err(); // safety: test-only

        assert!(matches!(error, JobCancelError::NoActiveRuntime { .. }));
        assert_eq!(
            manager.get_context(job_id).await.unwrap().state, // safety: test-only
            JobState::InProgress
        );
    }

    #[tokio::test]
    async fn terminal_context_conflict_preserves_the_completion_state() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = in_progress_job(&manager).await;
        manager
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Completed, None))
            .await
            .unwrap() // safety: test-only
            .unwrap(); // safety: test-only

        let error = JobCanceller::new(Some(Arc::clone(&manager)))
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap_err(); // safety: test-only

        assert!(matches!(
            error,
            JobCancelError::ContextConflict {
                state: JobState::Completed,
                ..
            }
        ));
        assert_eq!(
            manager.get_context(job_id).await.unwrap().state, // safety: test-only
            JobState::Completed
        );
    }

    #[tokio::test]
    async fn cancelled_context_allows_a_persistence_retry_without_runtime() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = in_progress_job(&manager).await;
        manager
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
            .await
            .unwrap() // safety: test-only
            .unwrap(); // safety: test-only

        let report = JobCanceller::new(Some(Arc::clone(&manager)))
            .cancel(job_id, CancelPolicy::RequireRuntime)
            .await
            .unwrap(); // safety: test-only

        assert!(!report.delivered);
        assert!(report.persisted);
        assert!(report.context_synced);
    }

    /// WI#1262 BIU: a preflight store read failure refuses cancellation before
    /// the handle is claimed or the context is changed. Treating `Err` as no
    /// record would let a later acknowledgement overwrite an unseen outcome.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn failed_store_preflight_refuses_cancellation_before_delivery() {
        use crate::orchestrator::auth::TokenStore;
        use crate::orchestrator::job_manager::{ContainerJobConfig, ContainerJobManager};

        let contexts = Arc::new(ContextManager::new(5));
        let job_manager = Arc::new(ContainerJobManager::new(
            ContainerJobConfig::default(),
            TokenStore::new(),
        ));
        let job_id = running_container_job(&contexts, &job_manager).await;
        let db = crate::testing::FaultInjectingTestDb::new().await;
        // Force the next SELECT of agent_jobs to fail without touching the
        // canceller's update path or any other runtime.
        db.execute_batch("ALTER TABLE agent_jobs RENAME TO agent_jobs_unavailable")
            .await;
        let error = JobCanceller::new(Some(Arc::clone(&contexts)))
            .with_container_jobs(Arc::clone(&job_manager))
            .with_store(db.database())
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap_err();

        assert!(matches!(error, JobCancelError::StoreRead { .. }));
        let handle = job_manager.get_handle(job_id).await.unwrap();
        assert_eq!(
            handle.state,
            crate::orchestrator::job_manager::ContainerState::Running
        );
        assert!(!handle.stop_claimed);
        assert_eq!(
            contexts.get_context(job_id).await.unwrap().state,
            JobState::InProgress
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn skipped_cancellation_write_must_be_confirmed() {
        let contexts = Arc::new(ContextManager::new(5));
        let job_id = in_progress_job(&contexts).await;
        let db = crate::testing::FaultInjectingTestDb::new().await;
        let store = db.database();
        store
            .save_sandbox_job(&crate::history::SandboxJobRecord {
                id: job_id,
                task: "skipped cancellation".into(),
                status: "running".into(),
                user_id: "default".into(),
                project_dir: String::new(),
                success: None,
                failure_reason: None,
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                completed_at: None,
                credential_grants_json: "[]".into(),
                job_mode: "worker".into(),
            })
            .await
            .unwrap();
        db.execute_batch("CREATE TRIGGER skip_cancel BEFORE UPDATE OF status ON agent_jobs BEGIN SELECT RAISE(IGNORE); END;").await;
        let report = JobCanceller::new(Some(contexts))
            .with_store(store)
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap();
        assert!(!report.persisted);
        assert!(report.persistence_error.is_some());
    }

    /// A running handle for a job whose context the canceller can still move.
    async fn running_container_job(
        contexts: &Arc<ContextManager>,
        job_manager: &Arc<ContainerJobManager>,
    ) -> Uuid {
        let job_id = in_progress_job(contexts).await;
        let mut containers = job_manager.containers.write().await;
        containers.insert(
            job_id,
            crate::orchestrator::job_manager::ContainerHandle {
                job_id,
                container_id: "cancel-test-container".to_string(),
                state: crate::orchestrator::job_manager::ContainerState::Running,
                mode: crate::orchestrator::job_manager::JobMode::Worker,
                owner_id: "default".to_string(),
                mcp_servers: Vec::new(),
                created_at: Utc::now(),
                project_dir: None,
                task_description: "cancel regression".to_string(),
                last_worker_status: None,
                worker_iteration: 0,
                completion_event: None,
                completion_result: None,
                stop_claimed: false,
                harness: None,
            },
        );
        drop(containers);
        job_id
    }

    /// WI#1262 (checklist item 4): a worker result that already owns the
    /// handle wins. Cancellation must refuse before any runtime call, so
    /// neither the context nor the store can claim `cancelled` over the
    /// worker outcome.
    #[tokio::test]
    async fn worker_result_on_the_handle_refuses_cancellation_before_any_stop() {
        use crate::orchestrator::auth::TokenStore;
        use crate::orchestrator::job_manager::{
            CompletionResult, ContainerJobConfig, ContainerJobManager,
        };

        let contexts = Arc::new(ContextManager::new(5));
        let job_manager = Arc::new(ContainerJobManager::new(
            ContainerJobConfig::default(),
            TokenStore::new(),
        ));
        let job_id = running_container_job(&contexts, &job_manager).await;
        // The callback recorded its result but has not persisted it yet.
        job_manager
            .complete_job(
                job_id,
                CompletionResult {
                    success: false,
                    message: Some("Awaiting approval".to_string()),
                },
            )
            .await
            .unwrap(); // safety: test-only

        let error = JobCanceller::new(Some(Arc::clone(&contexts)))
            .with_container_jobs(Arc::clone(&job_manager))
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap_err(); // safety: test-only

        assert!(
            matches!(error, JobCancelError::CompletionConflict { .. }),
            "unexpected error: {error}"
        );
        let handle = job_manager.get_handle(job_id).await.unwrap(); // safety: test-only
        assert!(!handle.stop_claimed, "no synthetic stop may be claimed");
        assert_eq!(
            contexts.get_context(job_id).await.unwrap().state, // safety: test-only
            JobState::InProgress,
            "a refused cancellation must not move the context"
        );
    }

    /// WI#1262 (checklist item 4): the live-worker control. An idle `Stuck`
    /// context with a running handle and no worker result stays cancellable.
    #[tokio::test]
    async fn idle_stuck_context_with_a_live_worker_stays_cancellable() {
        use crate::orchestrator::auth::TokenStore;
        use crate::orchestrator::job_manager::{ContainerJobConfig, ContainerJobManager};

        let contexts = Arc::new(ContextManager::new(5));
        let job_manager = Arc::new(ContainerJobManager::new(
            ContainerJobConfig::default(),
            TokenStore::new(),
        ));
        let job_id = running_container_job(&contexts, &job_manager).await;
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Stuck, None))
            .await
            .unwrap() // safety: test-only
            .unwrap(); // safety: test-only

        // No container runtime is reachable: stop still claims the terminal
        // handle and revokes credentials before it needs Docker, so the
        // cancellation is delivered with deferred teardown. `delivered` is the
        // control — a refusal would return an error instead of a report.
        let report = JobCanceller::new(Some(Arc::clone(&contexts)))
            .with_container_jobs(Arc::clone(&job_manager))
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap(); // safety: test-only

        assert!(report.delivered, "a live worker must still be cancellable");
        assert_eq!(
            contexts.get_context(job_id).await.unwrap().state, // safety: test-only
            JobState::Cancelled
        );
    }
}
