//! Job scheduler for parallel execution.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedMutexGuard, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

const CLEANUP_MAX_POLLS: u32 = 1800; // 30 minutes at 1s intervals

use crate::agent::task::{Task, TaskContext, TaskOutput};
use crate::config::AgentConfig;
use crate::context::{ContextManager, JobContext, JobState};
use crate::db::Database;
use crate::error::{Error, JobError};
use crate::extensions::ExtensionManager;
use crate::hooks::HookRegistry;
use crate::llm::LlmProvider;
use crate::safety::SafetyLayer;
use crate::tools::{
    ApprovalContext, ToolRegistry, autonomous_allowed_tool_names, autonomous_unavailable_error,
    prepare_tool_params,
};
use crate::worker::job::{Worker, WorkerDeps};

/// Message to send to a worker.
#[derive(Debug)]
pub enum WorkerMessage {
    /// Start working on the job.
    Start,
    /// Stop the job.
    Stop,
    /// Check health.
    Ping,
    /// Inject a follow-up user message into the worker's reasoning context.
    UserMessage(String),
}

/// Status of a scheduled job.
#[derive(Debug)]
pub struct ScheduledJob {
    pub handle: JoinHandle<()>,
    pub tx: mpsc::Sender<WorkerMessage>,
}

/// Status of a scheduled sub-task.
struct ScheduledSubtask {
    handle: JoinHandle<Result<TaskOutput, Error>>,
}

/// Shared scheduler-owned dependencies that are forwarded into autonomous runs.
pub struct SchedulerDeps {
    pub tools: Arc<ToolRegistry>,
    pub extension_manager: Option<Arc<ExtensionManager>>,
    pub store: Option<Arc<dyn Database>>,
    pub hooks: Arc<HookRegistry>,
}

/// Job metadata key holding the caller-supplied replay key (WI#1330).
pub const DISPATCH_KEY_METADATA: &str = "dispatch_key";
/// Job metadata key holding the request fingerprint a replay must match.
pub const DISPATCH_FINGERPRINT_METADATA: &str = "dispatch_fingerprint";
/// Set only on a keyed record created before the scheduler was available.
pub(crate) const UNSCHEDULED_DISPATCH: &str = "dispatch_unscheduled";
/// Prefix of the cancellation reason written when activation definitely failed,
/// so a replay can tell a released dispatch from an accepted one.
const DISPATCH_RELEASED_REASON_PREFIX: &str = "job dispatch failed:";
/// (Backoff, write timeout) in seconds. Bound recovery to three attempts
/// while giving a consistently slow store longer than the initial five seconds.
const DISPATCH_CANCELLATION_ATTEMPTS: [(u64, u64); 3] = [(0, 5), (1, 10), (2, 20)];
/// Provenance the guarded cancellation update requires (`agent_jobs.source`).
/// A locally dispatched job is `direct`; the recheck mirrors that predicate.
const DIRECT_JOB_SOURCE: &str = "direct";

/// Result of a keyed dispatch: the job it created, or the one an earlier call
/// with the same key already created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    /// The job this logical submission resolves to.
    pub job_id: Uuid,
    /// True when an earlier call with the same key already created the job.
    pub replayed: bool,
    /// The job's state as observed when the acknowledgement was produced.
    pub state: JobState,
}

/// Only a new reservation needs to survive the caller dropping its future.
enum DispatchAdmission {
    Replay(DispatchOutcome),
    Reserved {
        job_id: Uuid,
        replayed: bool,
        approval: ApprovalContext,
        guard: Option<OwnedMutexGuard<()>>,
    },
}

fn dispatch_expired(id: Uuid) -> JobError {
    JobError::Failed {
        id,
        reason: "dispatch deadline expired before activation".into(),
    }
}

/// Use one absolute deadline across admission, persistence and activation.
/// Tokio polls a ready future even at expiry, so also check before starting
/// each phase and at the state transition under the scheduler lock.
async fn within_dispatch_deadline<T>(
    deadline: Option<Instant>,
    id: Uuid,
    operation: impl Future<Output = Result<T, JobError>>,
) -> Result<T, JobError> {
    let Some(deadline) = deadline else {
        return operation.await;
    };
    if Instant::now() >= deadline {
        return Err(dispatch_expired(id));
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(dispatch_expired(id)),
        result = operation => result,
    }
}

fn is_unscheduled_dispatch(ctx: &JobContext) -> bool {
    ctx.state == JobState::Pending && ctx.metadata[UNSCHEDULED_DISPATCH] == true
}

/// Fingerprint one dispatch request so a replay can be told apart from a new
/// submission that happens to reuse the same key.
///
/// Only the fields that identify the request are hashed; `dispatch_key` and the
/// fingerprint itself are excluded so the value is stable across replays.
pub(crate) fn dispatch_fingerprint(
    title: &str,
    description: &str,
    metadata: Option<&serde_json::Value>,
) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update([0u8]);
    hasher.update(description.as_bytes());
    hasher.update([0u8]);
    if let Some(metadata) = metadata
        && let Some(object) = metadata.as_object()
    {
        let mut keys: Vec<&String> = object
            .keys()
            .filter(|key| {
                key.as_str() != DISPATCH_KEY_METADATA
                    && key.as_str() != DISPATCH_FINGERPRINT_METADATA
            })
            .collect();
        keys.sort();
        for key in keys {
            hasher.update(key.as_bytes());
            hasher.update([0u8]);
            hasher.update(object[key].to_string().as_bytes());
            hasher.update([0u8]);
        }
    }
    hex::encode(hasher.finalize())
}

/// Unit-test helpers shared with sibling modules (WI#1330).
#[cfg(all(test, feature = "libsql"))]
pub(crate) mod test_support {
    use super::*;
    use crate::config::SafetyConfig;
    use crate::llm::{
        CompletionRequest, CompletionResponse, LlmError, LlmProvider, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use crate::safety::SafetyLayer;
    use crate::tools::ToolRegistry;

    /// Minimal LLM provider stub; a dispatched worker fails instantly.
    struct StubLlm;

    #[async_trait::async_trait]
    impl LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (rust_decimal::Decimal, rust_decimal::Decimal) {
            (rust_decimal::Decimal::ZERO, rust_decimal::Decimal::ZERO)
        }
        async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
        async fn complete_with_tools(
            &self,
            _req: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
    }

    /// Scheduler over a supplied store, for the WI#1330 persistence tests.
    ///
    /// The context manager allows `context_max_jobs` and the scheduler
    /// `max_parallel_jobs`: the two caps are independent, so a test can fill one
    /// while the other still has room.
    fn scheduler_with_store(
        store: Arc<dyn Database>,
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> Scheduler {
        let mut config = AgentConfig::for_testing();
        config.max_parallel_jobs = max_parallel_jobs;
        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));
        Scheduler::new(
            config,
            Arc::new(ContextManager::new(context_max_jobs.max(1))),
            Arc::new(StubLlm) as Arc<dyn LlmProvider>,
            safety,
            SchedulerDeps {
                tools: Arc::new(ToolRegistry::new()),
                extension_manager: None,
                store: Some(store),
                hooks: Arc::new(HookRegistry::default()),
            },
        )
    }

    /// A scheduler over a libSQL store behind the WI#1330 job-store fault
    /// injector, plus the injector handle and the temp dir guard.
    pub(crate) async fn make_faulting_scheduler(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> (
        Arc<Scheduler>,
        Arc<crate::db::recording::FaultingJobStoreDb>,
        tempfile::TempDir,
    ) {
        let (inner, dir) = crate::testing::test_db().await;
        let faulting = Arc::new(crate::db::recording::FaultingJobStoreDb::new(inner));
        let sched = scheduler_with_store(
            faulting.clone() as Arc<dyn Database>,
            context_max_jobs,
            max_parallel_jobs,
        );
        (Arc::new(sched), faulting, dir)
    }
}

/// Schedules and manages parallel job execution.
pub struct Scheduler {
    config: AgentConfig,
    context_manager: Arc<ContextManager>,
    llm: Arc<dyn LlmProvider>,
    safety: Arc<SafetyLayer>,
    tools: Arc<ToolRegistry>,
    extension_manager: Option<Arc<ExtensionManager>>,
    store: Option<Arc<dyn Database>>,
    hooks: Arc<HookRegistry>,
    /// SSE manager for live job event streaming.
    sse_tx: Option<Arc<crate::channels::web::sse::SseManager>>,
    /// HTTP interceptor for trace recording/replay (propagated to workers).
    http_interceptor: Option<Arc<dyn crate::llm::recording::HttpInterceptor>>,
    /// Running jobs (main LLM-driven jobs).
    jobs: Arc<RwLock<HashMap<Uuid, ScheduledJob>>>,
    /// Running sub-tasks (tool executions, background tasks).
    subtasks: Arc<RwLock<HashMap<Uuid, ScheduledSubtask>>>,
}

impl Scheduler {
    /// Create a new scheduler.
    pub fn new(
        config: AgentConfig,
        context_manager: Arc<ContextManager>,
        llm: Arc<dyn LlmProvider>,
        safety: Arc<SafetyLayer>,
        deps: SchedulerDeps,
    ) -> Self {
        Self {
            config,
            context_manager,
            llm,
            safety,
            tools: deps.tools,
            extension_manager: deps.extension_manager,
            store: deps.store,
            hooks: deps.hooks,
            sse_tx: None,
            http_interceptor: None,
            jobs: Arc::new(RwLock::new(HashMap::new())),
            subtasks: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Set the SSE manager for live job event streaming.
    pub fn set_sse_sender(&mut self, sse: Arc<crate::channels::web::sse::SseManager>) {
        self.sse_tx = Some(sse);
    }

    /// Set the HTTP interceptor for trace recording/replay.
    pub fn set_http_interceptor(
        &mut self,
        interceptor: Arc<dyn crate::llm::recording::HttpInterceptor>,
    ) {
        self.http_interceptor = Some(interceptor);
    }

    /// Create, persist, and schedule a job in one shot.
    ///
    /// This is the preferred entry point for dispatching new jobs. It:
    /// 1. Creates the job context via `ContextManager`
    /// 2. Optionally applies metadata (e.g. `max_iterations`)
    /// 3. Persists the job to the database (so FK references from
    ///    `job_actions` / `llm_calls` work immediately)
    /// 4. Schedules the job for worker execution
    ///
    /// Returns the new job ID.
    pub async fn dispatch_job(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<Uuid, JobError> {
        let approval = self.autonomous_approval_context(user_id).await;
        self.dispatch_job_with_context(user_id, title, description, metadata, approval)
            .await
    }

    /// Dispatch a job whose admission must finish before `deadline`.
    ///
    /// A dropped caller withdraws a queued request. A reserved job may finish
    /// dispatch until the deadline, after which the scheduler releases it.
    pub async fn dispatch_job_until(
        self: &Arc<Self>,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        deadline: Option<Instant>,
    ) -> Result<Uuid, JobError> {
        self.dispatch_local(user_id, title, description, metadata, None, deadline)
            .await
            .map(|outcome| outcome.job_id)
    }

    /// Dispatch a job with an explicit approval context for autonomous execution.
    ///
    /// Same as `dispatch_job`, but the worker will use the given `ApprovalContext`
    /// to determine the explicit autonomous allowlist for that job.
    pub async fn dispatch_job_with_context(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        approval_context: ApprovalContext,
    ) -> Result<Uuid, JobError> {
        let job_id = self
            .reserve_dispatch(user_id, title, description, metadata, None, None)
            .await?;
        self.finish_dispatch(job_id, approval_context, None).await?;
        Ok(job_id)
    }

    /// WI#1330: dispatch a job that a caller may replay after losing the
    /// acknowledgement.
    ///
    /// `dispatch_key` identifies one logical submission. The first call records
    /// the job and returns its ID; every later call with the same key and the
    /// same request returns that ID again without creating a second job. A key
    /// that was already used for a different request is rejected rather than
    /// silently reusing the wrong job. Callers that cannot supply a key get the
    /// plain `dispatch_job` behaviour.
    ///
    /// The lookup and the record are serialized so two concurrent calls with
    /// one key cannot both create a job. `deadline` bounds admission: a request
    /// that is still queued when the caller stops waiting is refused instead of
    /// starting work nobody is waiting for.
    pub async fn dispatch_job_keyed(
        self: &Arc<Self>,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        dispatch_key: &str,
        deadline: Option<Instant>,
    ) -> Result<DispatchOutcome, JobError> {
        self.dispatch_local(
            user_id,
            title,
            description,
            metadata,
            Some(dispatch_key),
            deadline,
        )
        .await
    }

    /// Wait inline until the slot is reserved. Dropping a queued tool then
    /// cancels its wait. Once reserved, the scheduler owns the slot and must
    /// either start the worker or release it even if the caller goes away.
    pub(crate) async fn dispatch_local(
        self: &Arc<Self>,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        key: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<DispatchOutcome, JobError> {
        let admission = within_dispatch_deadline(
            deadline,
            Uuid::nil(),
            self.admit_dispatch(user_id, title, description, metadata, key),
        )
        .await?;
        let (job_id, replayed, approval, guard) = match admission {
            DispatchAdmission::Replay(outcome) => return Ok(outcome),
            DispatchAdmission::Reserved {
                job_id,
                replayed,
                approval,
                guard,
            } => (job_id, replayed, approval, guard),
        };

        let scheduler = Arc::clone(self);
        let finish = async move {
            let _guard = guard;
            scheduler
                .finish_dispatch(job_id, approval, deadline)
                .await?;
            Ok(DispatchOutcome {
                job_id,
                replayed,
                state: scheduler.observed_state(job_id).await,
            })
        };
        if deadline.is_none() {
            return finish.await;
        }
        tokio::spawn(finish)
            .await
            .map_err(|error| JobError::Failed {
                id: job_id,
                reason: format!("local job dispatch task failed: {error}"),
            })?
    }

    async fn admit_dispatch(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        mut metadata: Option<serde_json::Value>,
        key: Option<&str>,
    ) -> Result<DispatchAdmission, JobError> {
        let mut guard = None;
        let mut fallback_id = None;
        if let Some(key) = key {
            guard = Some(self.context_manager.lock_dispatch(user_id, key).await);
            let fingerprint = dispatch_fingerprint(title, description, metadata.as_ref());
            if let Some(record) = self.replay_dispatch(user_id, key, &fingerprint).await? {
                if !is_unscheduled_dispatch(&record) {
                    return Ok(DispatchAdmission::Replay(DispatchOutcome {
                        job_id: record.job_id,
                        replayed: true,
                        state: record.state,
                    }));
                }
                // The fallback already holds a slot. Admit that exact ID
                // once, with the same approval and limits as a fresh job.
                fallback_id = Some(record.job_id);
            }
            let value = metadata.get_or_insert_with(|| serde_json::json!({}));
            let object = value.as_object_mut().ok_or_else(|| JobError::Failed {
                id: Uuid::nil(),
                reason: "a keyed dispatch requires object metadata".into(),
            })?;
            object.insert(DISPATCH_KEY_METADATA.into(), key.into());
            object.insert(DISPATCH_FINGERPRINT_METADATA.into(), fingerprint.into());
        }

        let approval = self.autonomous_approval_context(user_id).await;
        let job_id = self
            .reserve_dispatch(user_id, title, description, metadata, key, fallback_id)
            .await?;
        Ok(DispatchAdmission::Reserved {
            job_id,
            replayed: fallback_id.is_some(),
            approval,
            guard,
        })
    }

    /// Check a replay of a key that already has a record against the request.
    ///
    /// Returns the record to reuse, or `None` when it was released before it
    /// ever ran: the caller never received an acknowledgement for it, so the
    /// key is cleared and the same call dispatches afresh. Handing back a job
    /// that will never run would be a false success.
    async fn replay_dispatch(
        &self,
        user_id: &str,
        dispatch_key: &str,
        fingerprint: &str,
    ) -> Result<Option<JobContext>, JobError> {
        let Some(job_id) = self
            .context_manager
            .find_job_by_metadata(user_id, DISPATCH_KEY_METADATA, dispatch_key)
            .await
        else {
            return Ok(None);
        };
        let existing = self.context_manager.get_context(job_id).await?;
        if existing.metadata[DISPATCH_FINGERPRINT_METADATA] != fingerprint {
            return Err(JobError::Failed {
                id: existing.job_id,
                reason: format!(
                    "dispatch_key '{dispatch_key}' was already used for a different job request"
                ),
            });
        }
        if Self::is_released_dispatch(&existing) {
            self.release_dispatch_record(existing.job_id).await;
            return Ok(None);
        }
        Ok(Some(existing))
    }

    /// The job's state as the caller should see it in an acknowledgement.
    async fn observed_state(&self, job_id: Uuid) -> JobState {
        self.context_manager
            .get_context(job_id)
            .await
            .map(|ctx| ctx.state)
            .unwrap_or(JobState::Pending)
    }

    /// Forget a released dispatch so its key can be reused for a fresh attempt.
    ///
    /// The context is terminal and was never dispatched, so removing it only
    /// clears the replay record; the persisted row stays as the audit trail.
    async fn release_dispatch_record(&self, job_id: Uuid) {
        if let Err(error) = self.context_manager.remove_job(job_id).await {
            tracing::warn!(
                job_id = %job_id,
                "Failed to clear released dispatch record: {error}"
            );
        }
    }

    /// Set the budget and metadata before publishing the context. The insert
    /// is the last await before the scheduler takes ownership of the slot.
    async fn reserve_dispatch(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        dispatch_key: Option<&str>,
        fallback_id: Option<Uuid>,
    ) -> Result<Uuid, JobError> {
        // Cap user-supplied max_tokens at the configured limit (Issue #815).
        let user_max_tokens = metadata
            .as_ref()
            .and_then(|m| m.get("max_tokens"))
            .and_then(|v| v.as_u64());

        let max_tokens = user_max_tokens
            .map(|user_val| {
                if self.config.max_tokens_per_job == 0 {
                    // Config is "unlimited": use the user-supplied value directly.
                    user_val
                } else {
                    std::cmp::min(user_val, self.config.max_tokens_per_job)
                }
            })
            .unwrap_or(self.config.max_tokens_per_job);

        // WI#318 C1: freeze one advisory historical duration before the first
        // persist, so `job_status` and the gateway detail view can show it
        // without a live learner lookup. Duration only — no job declares a
        // cost baseline, so `estimated_cost` stays unset. Sandbox and
        // external-worker jobs do not pass through here and are never given
        // a local-job estimate (C2). Routine-fired runs and user-started jobs
        // use separate models; the worker reads the same kind from the same
        // metadata when it records the terminal observation.
        let job_kind = crate::estimation::LocalJobKind::from_metadata(metadata.as_ref());
        let job_estimate = self.tools.estimates().estimate_job(user_id, job_kind);

        let configure = |ctx: &mut JobContext| {
            if let Some(meta) = metadata {
                ctx.metadata = meta;
            }
            if max_tokens > 0 {
                ctx.max_tokens = max_tokens;
            }
            if let Some(estimate) = job_estimate {
                ctx.estimated_duration = Some(estimate.duration);
            }
        };
        if let Some(id) = fallback_id {
            return self
                .context_manager
                .update_context(id, |ctx| {
                    if !is_unscheduled_dispatch(ctx) {
                        return Err(JobError::Failed {
                            id,
                            reason: "job is no longer waiting for the scheduler".into(),
                        });
                    }
                    // Replacing fallback metadata consumes the handoff marker.
                    configure(ctx);
                    Ok(id)
                })
                .await?;
        }
        let mut ctx = JobContext::with_user(user_id, title, description);
        configure(&mut ctx);
        let (job_id, replayed) = self
            .context_manager
            .insert_context(ctx, dispatch_key)
            .await?;
        if replayed {
            return Err(JobError::Failed {
                id: job_id,
                reason: "dispatch_key already has a record; refusing to dispatch twice".into(),
            });
        }
        Ok(job_id)
    }

    /// Bound both sides of an uncertain save (write and read-back), and all
    /// waits up to the worker's InProgress transition, with the same deadline.
    async fn finish_dispatch(
        &self,
        job_id: Uuid,
        approval: ApprovalContext,
        deadline: Option<Instant>,
    ) -> Result<(), JobError> {
        let result = within_dispatch_deadline(deadline, job_id, async {
            if let Some(store) = &self.store {
                let ctx = self.context_manager.get_context(job_id).await?;
                if let Err(error) = store.save_job(&ctx).await {
                    if !self.save_landed(job_id).await {
                        return Err(JobError::Failed {
                            id: job_id,
                            reason: format!("failed to persist job: {error}"),
                        });
                    }
                    tracing::warn!(%job_id, "Recovered a committed job after save_job failed: {error}");
                }
            }
            self.schedule_with_context(job_id, Some(approval), deadline).await
        })
        .await;
        if let Err(error) = &result {
            self.release_recorded_dispatch(
                job_id,
                format!("{DISPATCH_RELEASED_REASON_PREFIX} {error}"),
            )
            .await;
            tracing::warn!(%job_id, "Job dispatch failed: {error}");
        }
        result
    }

    /// Whether a `save_job` whose result was not acknowledged left a row.
    ///
    /// The write may or may not have landed, so a replay key alone cannot
    /// establish acceptance. An unreadable store answers "no": no worker was
    /// ever started for this ID, so releasing the record cannot duplicate work.
    async fn save_landed(&self, job_id: Uuid) -> bool {
        let Some(ref store) = self.store else {
            return false;
        };
        match store.get_job(job_id).await {
            Ok(landed) => landed.is_some(),
            Err(error) => {
                tracing::warn!(
                    job_id = %job_id,
                    "Cannot tell whether save_job landed; releasing the record: {error}"
                );
                false
            }
        }
    }

    /// True when a keyed dispatch recorded this job but never activated it
    /// (persistence or activation failed, or admission expired), so a replay
    /// must create a new job rather than hand back one that will never run.
    fn is_released_dispatch(ctx: &JobContext) -> bool {
        ContextManager::dispatch_key_of(ctx).is_some()
            && ctx.state == JobState::Cancelled
            && ctx.started_at.is_none()
            && ctx.transitions.last().is_some_and(|transition| {
                transition
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with(DISPATCH_RELEASED_REASON_PREFIX))
            })
    }

    /// Drive a recorded-but-never-activated job to a terminal state so it stops
    /// holding a `max_jobs` slot, and persist that for the audit trail.
    ///
    /// `Pending` only reaches `InProgress` or `Cancelled`, so an undispatched
    /// job is cancelled — `Failed` is reachable only from a state the job never
    /// entered. The reason prefix is what `is_released_dispatch` reads.
    async fn release_recorded_dispatch(&self, job_id: Uuid, reason: String) {
        let released = self
            .context_manager
            .update_context(job_id, |ctx| {
                // An owner cancellation must retain its own reason and key.
                if ctx.state != JobState::Pending {
                    return None;
                }
                ctx.transition_to(JobState::Cancelled, Some(reason.clone()))
                    .ok()?;
                ctx.completed_at
            })
            .await;
        let completed_at = match released {
            Ok(Some(at)) => at,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%job_id, "Failed to release undispatched job: {error}");
                return;
            }
        };

        // Recovery owns only the original ID and its terminal details. The
        // caller may immediately reuse the slot and key for a different ID.
        if let Some(store) = self.store.clone() {
            tokio::spawn(Self::persist_dispatch_cancellation(
                store,
                job_id,
                reason,
                completed_at,
            ));
        }
    }

    /// Persist a released dispatch's cancellation, bounding both the writes and
    /// the rechecks to `DISPATCH_CANCELLATION_ATTEMPTS`.
    ///
    /// A guarded update that matches no row is not final on its own: the
    /// dispatch may have expired while `save_job` was still in flight, so the
    /// insert can become visible after this update ran (WI#1332). Every such
    /// result therefore re-reads the original job ID inside the same attempt,
    /// and the next attempt re-runs the guarded update. Stopping stays bounded:
    /// a row that never appears costs the whole budget and nothing more, while
    /// a row the guard would refuse settles immediately.
    async fn persist_dispatch_cancellation(
        store: Arc<dyn Database>,
        job_id: Uuid,
        reason: String,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) {
        for (backoff, timeout) in DISPATCH_CANCELLATION_ATTEMPTS {
            if backoff > 0 {
                tokio::time::sleep(Duration::from_secs(backoff)).await;
            }
            let write = store.cancel_pending_dispatch(job_id, &reason, completed_at);
            match tokio::time::timeout(Duration::from_secs(timeout), write).await {
                Ok(Ok(true)) => return,
                Ok(Ok(false)) => {
                    if Self::dispatch_cancellation_settled(&store, job_id, timeout).await {
                        return;
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(%job_id, "Failed to persist dispatch cancellation: {error}");
                }
                Err(_) => {
                    tracing::warn!(%job_id, timeout, "Timed out persisting dispatch cancellation")
                }
            }
        }
        tracing::warn!(%job_id, "Dispatch cancellation retries exhausted; history may still show pending");
    }

    /// Re-read the original job ID after a cancellation write matched no row.
    ///
    /// `true` means history needs no further writes: a row exists that the
    /// guarded update would refuse anyway, because it already carries a newer
    /// state or a start or completion timestamp. `false` means the outcome is
    /// still open — no row yet, an unreadable store, or a read that timed out —
    /// so the next attempt re-runs the guarded update. The `timeout` bounds the
    /// read like the write it follows.
    async fn dispatch_cancellation_settled(
        store: &Arc<dyn Database>,
        job_id: Uuid,
        timeout: u64,
    ) -> bool {
        let read = store.get_job(job_id);
        let row = match tokio::time::timeout(Duration::from_secs(timeout), read).await {
            Ok(Ok(row)) => row,
            Ok(Err(error)) => {
                tracing::warn!(%job_id, "Cannot recheck dispatch cancellation: {error}");
                return false;
            }
            Err(_) => {
                tracing::warn!(%job_id, timeout, "Timed out rechecking dispatch cancellation");
                return false;
            }
        };
        match row {
            // Still the original never-started dispatch: the next attempt owns it.
            Some(ctx) if Self::is_cancellable_dispatch_row(&ctx) => false,
            Some(_) => {
                tracing::debug!(%job_id, "Dispatch cancellation recheck found a settled row");
                true
            }
            // No row yet is exactly the late-insert window, so keep the budget.
            None => {
                tracing::debug!(%job_id, "Dispatch cancellation recheck found no row yet");
                false
            }
        }
    }

    /// Whether a row is still the original never-started dispatch the guarded
    /// update targets: `direct` provenance, `pending`, and neither a start nor a
    /// completion timestamp. Mirrors the SQL predicate in both backends, so a
    /// newer state or a replacement job reads as settled.
    fn is_cancellable_dispatch_row(ctx: &JobContext) -> bool {
        ctx.source == DIRECT_JOB_SOURCE
            && ctx.state == JobState::Pending
            && ctx.started_at.is_none()
            && ctx.completed_at.is_none()
    }

    async fn autonomous_approval_context(&self, user_id: &str) -> ApprovalContext {
        ApprovalContext::autonomous_with_tools(
            autonomous_allowed_tool_names(&self.tools, self.extension_manager.as_ref(), user_id)
                .await,
        )
    }

    /// Schedule a job for execution.
    pub async fn schedule(&self, job_id: Uuid) -> Result<(), JobError> {
        self.schedule_with_context(job_id, None, None).await
    }

    /// Schedule a job with an optional approval context.
    async fn schedule_with_context(
        &self,
        job_id: Uuid,
        approval_context: Option<ApprovalContext>,
        deadline: Option<Instant>,
    ) -> Result<(), JobError> {
        // Hold write lock for the entire check-insert sequence to prevent
        // TOCTOU races where two concurrent calls both pass the checks.
        {
            let mut jobs = self.jobs.write().await;

            if jobs.contains_key(&job_id) {
                return Ok(());
            }

            if jobs.len() >= self.config.max_parallel_jobs {
                return Err(JobError::MaxJobsExceeded {
                    max: self.config.max_parallel_jobs,
                });
            }

            // Both locks can delay admission. Check time while holding both,
            // then commit the transition, spawn and register without yielding.
            self.context_manager
                .update_context(job_id, |ctx| {
                    if deadline.is_some_and(|end| Instant::now() >= end) {
                        return Err(dispatch_expired(job_id));
                    }
                    ctx.transition_to(
                        JobState::InProgress,
                        Some("Scheduled for execution".to_string()),
                    )
                    .map_err(|reason| JobError::ContextError { id: job_id, reason })
                })
                .await??;

            // Create worker channel
            let (tx, rx) = mpsc::channel(16);

            // Create worker with shared dependencies
            let deps = WorkerDeps {
                context_manager: self.context_manager.clone(),
                llm: self.llm.clone(),
                safety: self.safety.clone(),
                tools: self.tools.clone(),
                store: self.store.clone(),
                hooks: self.hooks.clone(),
                timeout: self.config.job_timeout,
                use_planning: self.config.use_planning,
                sse_tx: self.sse_tx.clone(),
                approval_context,
                http_interceptor: self.http_interceptor.clone(),
            };
            let worker = Worker::new(job_id, deps);

            // Spawn worker task
            let handle = tokio::spawn(async move {
                if let Err(e) = worker.run(rx).await {
                    tracing::error!("Worker for job {} failed: {}", job_id, e);
                }
            });

            // The new channel has capacity and no other senders.
            if tx.try_send(WorkerMessage::Start).is_err() {
                tracing::error!(job_id = %job_id, "Worker died before receiving Start message");
            }

            // Insert while still holding the write lock
            jobs.insert(job_id, ScheduledJob { handle, tx });
        }

        // Cleanup task for this job to avoid capacity leaks
        let jobs = Arc::clone(&self.jobs);
        tokio::spawn(async move {
            let mut polls = 0u32;
            loop {
                let finished = {
                    let jobs_read = jobs.read().await;
                    match jobs_read.get(&job_id) {
                        Some(scheduled) => scheduled.handle.is_finished(),
                        None => true,
                    }
                };

                if finished {
                    jobs.write().await.remove(&job_id);
                    break;
                }

                polls += 1;
                if polls >= CLEANUP_MAX_POLLS {
                    tracing::warn!(job_id = %job_id, "cleanup timed out after 30 min, force-removing");
                    jobs.write().await.remove(&job_id);
                    break;
                }

                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });

        tracing::info!("Scheduled job {} for execution", job_id);
        Ok(())
    }

    /// Schedule a sub-task from within a worker.
    ///
    /// Sub-tasks are lightweight tasks that don't go through the full job lifecycle.
    /// They're used for parallel tool execution and background computations.
    ///
    /// Returns a oneshot receiver to get the result.
    pub async fn spawn_subtask(
        &self,
        parent_id: Uuid,
        task: Task,
    ) -> Result<oneshot::Receiver<Result<TaskOutput, Error>>, JobError> {
        let task_id = Uuid::new_v4();
        let (result_tx, result_rx) = oneshot::channel();

        let handle = match task {
            Task::Job { .. } => {
                // Jobs should go through schedule(), not spawn_subtask
                return Err(JobError::ContextError {
                    id: parent_id,
                    reason: "Use schedule() for Job tasks, not spawn_subtask()".to_string(),
                });
            }

            Task::ToolExec {
                parent_id: tool_parent_id,
                tool_name,
                params,
            } => {
                let tools = self.tools.clone();
                let context_manager = self.context_manager.clone();
                let safety = self.safety.clone();

                // TODO: propagate parent job's ApprovalContext here when subtasks
                // are used in autonomous/routine paths (currently only used in tests).
                tokio::spawn(async move {
                    let result = Self::execute_tool_task(
                        tools,
                        context_manager,
                        safety,
                        None,
                        tool_parent_id,
                        &tool_name,
                        params,
                    )
                    .await;

                    // Send result (ignore if receiver dropped)
                    let _ = result_tx.send(result);
                })
            }

            Task::Background { id: _, handler } => {
                let ctx = TaskContext::new(task_id).with_parent(parent_id);

                tokio::spawn(async move {
                    let result = handler.run(ctx).await;
                    let _ = result_tx.send(result);
                })
            }
        };

        // Track the subtask
        self.subtasks.write().await.insert(
            task_id,
            ScheduledSubtask {
                handle: tokio::spawn(async move {
                    // Wrap the handle to get its result
                    match handle.await {
                        Ok(()) => Err(Error::Job(JobError::ContextError {
                            id: task_id,
                            reason: "Subtask completed but result not captured".to_string(),
                        })),
                        Err(e) => Err(Error::Job(JobError::ContextError {
                            id: task_id,
                            reason: format!("Subtask panicked: {}", e),
                        })),
                    }
                }),
            },
        );

        // Cleanup task for subtask tracking
        let subtasks = Arc::clone(&self.subtasks);
        tokio::spawn(async move {
            let mut polls = 0u32;
            loop {
                let finished = {
                    let subtasks_read = subtasks.read().await;
                    match subtasks_read.get(&task_id) {
                        Some(scheduled) => scheduled.handle.is_finished(),
                        None => true,
                    }
                };

                if finished {
                    subtasks.write().await.remove(&task_id);
                    break;
                }

                polls += 1;
                if polls >= CLEANUP_MAX_POLLS {
                    tracing::warn!(task_id = %task_id, "subtask cleanup timed out after 30 min, force-removing");
                    subtasks.write().await.remove(&task_id);
                    break;
                }

                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });

        tracing::debug!(
            parent_id = %parent_id,
            task_id = %task_id,
            "Spawned subtask"
        );

        Ok(result_rx)
    }

    /// Schedule multiple tasks in parallel and wait for all to complete.
    ///
    /// Returns results in the same order as the input tasks.
    pub async fn spawn_batch(
        &self,
        parent_id: Uuid,
        tasks: Vec<Task>,
    ) -> Vec<Result<TaskOutput, Error>> {
        if tasks.is_empty() {
            return Vec::new();
        }

        let mut receivers = Vec::with_capacity(tasks.len());

        // Spawn all tasks
        for task in tasks {
            match self.spawn_subtask(parent_id, task).await {
                Ok(rx) => receivers.push(Some(rx)),
                Err(e) => {
                    // Store the error directly
                    receivers.push(None);
                    tracing::warn!(
                        parent_id = %parent_id,
                        error = %e,
                        "Failed to spawn subtask in batch"
                    );
                }
            }
        }

        // Collect results
        let mut results = Vec::with_capacity(receivers.len());
        for rx in receivers {
            let result = match rx {
                Some(receiver) => match receiver.await {
                    Ok(task_result) => task_result,
                    Err(_) => Err(Error::Job(JobError::ContextError {
                        id: parent_id,
                        reason: "Subtask channel closed unexpectedly".to_string(),
                    })),
                },
                None => Err(Error::Job(JobError::ContextError {
                    id: parent_id,
                    reason: "Subtask failed to spawn".to_string(),
                })),
            };
            results.push(result);
        }

        results
    }

    /// Execute a single tool as a subtask.
    ///
    /// Performs scheduler-specific checks (approval, cancellation) then
    /// delegates to the shared `execute_tool_with_safety` pipeline.
    async fn execute_tool_task(
        tools: Arc<ToolRegistry>,
        context_manager: Arc<ContextManager>,
        safety: Arc<SafetyLayer>,
        approval_context: Option<ApprovalContext>,
        job_id: Uuid,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<TaskOutput, Error> {
        let start = std::time::Instant::now();

        // Get the tool for approval check
        let tool = tools.get(tool_name).await.ok_or_else(|| {
            Error::Tool(crate::error::ToolError::NotFound {
                name: tool_name.to_string(),
            })
        })?;

        // Get job context
        let job_ctx: JobContext = context_manager.get_context(job_id).await?;
        if job_ctx.state == JobState::Cancelled {
            return Err(crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: "Job is cancelled".to_string(),
            }
            .into());
        }

        let normalized_params = prepare_tool_params(tool.as_ref(), &params);

        // Scheduler-specific approval check
        let requirement = tool.requires_approval(&normalized_params);
        let blocked = !tool.allows_autonomous_execution()
            || ApprovalContext::is_blocked_or_default(&approval_context, tool_name, requirement);
        if blocked {
            return Err(autonomous_unavailable_error(tool_name, &job_ctx.user_id).into());
        }

        // Delegate to shared tool execution pipeline
        let output_str = crate::tools::execute::execute_tool_with_safety(
            &tools, &safety, tool_name, params, &job_ctx,
        )
        .await?;

        // Parse back to Value for TaskOutput; this should be infallible given
        // `execute_tool_with_safety` uses `serde_json::to_string_pretty`, but if it
        // ever fails we surface a clear error instead of silently changing types.
        let result_value: serde_json::Value = serde_json::from_str(&output_str).map_err(|e| {
            Error::Tool(crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: format!("Failed to parse tool output as JSON: {}", e),
            })
        })?;

        Ok(TaskOutput::new(result_value, start.elapsed()))
    }

    /// Stop a running job.
    pub async fn stop(&self, job_id: Uuid) -> Result<bool, JobError> {
        let mut jobs = self.jobs.write().await;

        if let Some(scheduled) = jobs.remove(&job_id) {
            // Send stop signal
            let _ = scheduled.tx.send(WorkerMessage::Stop).await;

            // Give it a moment to clean up
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            // Abort if still running
            if !scheduled.handle.is_finished() {
                scheduled.handle.abort();
            }

            // Update job state
            self.context_manager
                .update_context(job_id, |ctx| {
                    if let Err(e) = ctx.transition_to(
                        JobState::Cancelled,
                        Some("Stopped by scheduler".to_string()),
                    ) {
                        tracing::warn!(
                            job_id = %job_id,
                            error = %e,
                            "Failed to transition job to Cancelled state"
                        );
                    }
                })
                .await?;

            // Persist cancellation (fire-and-forget)
            if let Some(ref store) = self.store {
                let store = store.clone();
                tokio::spawn(async move {
                    if let Err(e) = store
                        .update_job_status(
                            job_id,
                            JobState::Cancelled,
                            Some("Stopped by scheduler"),
                        )
                        .await
                    {
                        tracing::warn!("Failed to persist cancellation for job {}: {}", job_id, e);
                    }
                });
            }

            tracing::info!("Stopped job {}", job_id);
            return Ok(true);
        }

        Ok(false)
    }

    /// Send a follow-up user message to a running job.
    ///
    /// Returns `Ok(())` if the message was queued, `Err` if the job is not running.
    pub async fn send_message(&self, job_id: Uuid, content: String) -> Result<(), JobError> {
        // Clone the sender while holding the lock, then release before the
        // async send to avoid blocking scheduler writes during backpressure.
        let tx = {
            let jobs = self.jobs.read().await;
            let scheduled = jobs.get(&job_id).ok_or(JobError::NotFound { id: job_id })?;
            scheduled.tx.clone()
        };
        tx.send(WorkerMessage::UserMessage(content))
            .await
            .map_err(|_| JobError::Failed {
                id: job_id,
                reason: "Worker channel closed".to_string(),
            })?;
        Ok(())
    }

    /// Check if a job is running.
    pub async fn is_running(&self, job_id: Uuid) -> bool {
        self.jobs.read().await.contains_key(&job_id)
    }

    /// Get count of running jobs.
    pub async fn running_count(&self) -> usize {
        self.jobs.read().await.len()
    }

    /// Get count of running subtasks.
    pub async fn subtask_count(&self) -> usize {
        self.subtasks.read().await.len()
    }

    /// Get all running job IDs.
    pub async fn running_jobs(&self) -> Vec<Uuid> {
        self.jobs.read().await.keys().cloned().collect()
    }

    /// Clean up finished jobs and subtasks.
    pub async fn cleanup_finished(&self) {
        // Clean up jobs
        {
            let mut jobs = self.jobs.write().await;
            let mut finished = Vec::new();

            for (id, scheduled) in jobs.iter() {
                if scheduled.handle.is_finished() {
                    finished.push(*id);
                }
            }

            for id in finished {
                jobs.remove(&id);
                tracing::debug!("Cleaned up finished job {}", id);
            }
        }

        // Clean up subtasks
        {
            let mut subtasks = self.subtasks.write().await;
            let mut finished = Vec::new();

            for (id, scheduled) in subtasks.iter() {
                if scheduled.handle.is_finished() {
                    finished.push(*id);
                }
            }

            for id in finished {
                subtasks.remove(&id);
                tracing::trace!("Cleaned up finished subtask {}", id);
            }
        }
    }

    /// Stop all jobs.
    pub async fn stop_all(&self) {
        let job_ids: Vec<Uuid> = self.jobs.read().await.keys().cloned().collect();

        for job_id in job_ids {
            let _ = self.stop(job_id).await;
        }

        // Abort all subtasks
        let mut subtasks = self.subtasks.write().await;
        for (_, scheduled) in subtasks.drain() {
            scheduled.handle.abort();
        }
    }

    /// Get access to the tools registry.
    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// Get access to the context manager.
    pub fn context_manager(&self) -> &Arc<ContextManager> {
        &self.context_manager
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "libsql")]
    use super::test_support::make_faulting_scheduler;
    use super::*;
    use crate::config::SafetyConfig;
    use crate::llm::{
        CompletionRequest, CompletionResponse, LlmError, LlmProvider, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use crate::safety::SafetyLayer;
    use crate::tools::{ApprovalRequirement, Tool, ToolError, ToolOutput};
    use rust_decimal_macros::dec;

    /// Minimal LLM provider stub for scheduler tests that don't exercise LLM calls.
    struct StubLlm;

    #[async_trait::async_trait]
    impl LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (rust_decimal::Decimal, rust_decimal::Decimal) {
            (dec!(0), dec!(0))
        }
        async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
        async fn complete_with_tools(
            &self,
            _req: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
    }

    /// Create a Scheduler for token-budget tests. The LLM stub will fail if a
    /// worker actually tries to call it, but `dispatch_job` sets the token
    /// budget *before* spawning the worker so we can inspect the context
    /// immediately after dispatch.
    fn make_test_scheduler(max_tokens_per_job: u64) -> Arc<Scheduler> {
        make_test_scheduler_with_limits(5, 5, max_tokens_per_job)
    }

    /// Scheduler with independent context-manager and scheduler capacity caps
    /// (WI#1330 capacity tests).
    fn make_test_scheduler_with_capacity(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> Arc<Scheduler> {
        make_test_scheduler_with_limits(context_max_jobs, max_parallel_jobs, 0)
    }

    fn make_test_scheduler_with_limits(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
        max_tokens_per_job: u64,
    ) -> Arc<Scheduler> {
        Arc::new(make_test_scheduler_with_store(
            context_max_jobs,
            max_parallel_jobs,
            max_tokens_per_job,
            None,
        ))
    }

    /// Scheduler over a supplied store, so persistence faults can be injected.
    fn make_test_scheduler_with_store(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
        max_tokens_per_job: u64,
        store: Option<Arc<dyn Database>>,
    ) -> Scheduler {
        let config = AgentConfig {
            name: "test".to_string(),
            max_parallel_jobs,
            job_timeout: std::time::Duration::from_secs(30),
            stuck_threshold: std::time::Duration::from_secs(300),
            external_stuck_threshold: std::time::Duration::from_secs(1800),
            repair_check_interval: std::time::Duration::from_secs(3600),
            max_repair_attempts: 0,
            use_planning: false,
            session_idle_timeout: std::time::Duration::from_secs(3600),
            allow_local_tools: true,
            max_cost_per_day_cents: None,
            max_actions_per_hour: None,
            max_tool_iterations: 10,
            auto_approve_tools: true,
            supervised_mode: crate::config::SupervisedModeConfig::default(),
            default_timezone: "UTC".to_string(),
            max_tokens_per_job,
            // WI#380: derive from the production settings default so this
            // helper cannot drift from `AgentConfig::resolve`.
            handle_message_timeout: std::time::Duration::from_secs(
                crate::settings::AgentSettings::default().handle_message_timeout_secs,
            ),
            self_repair_op_timeout: std::time::Duration::from_secs(60),
            session_prune_timeout: std::time::Duration::from_secs(30),
            pending_gate_expiry_secs: 1800,
            lorebook: crate::config::LorebookConfig {
                enabled: false,
                ..crate::config::LorebookConfig::default()
            },
            reflex: crate::config::ReflexConfig::default(),
        };
        let cm = Arc::new(ContextManager::new(context_max_jobs.max(1)));
        let llm: Arc<dyn LlmProvider> = Arc::new(StubLlm);
        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));
        let tools = Arc::new(ToolRegistry::new());
        let hooks = Arc::new(HookRegistry::default());

        Scheduler::new(
            config,
            cm,
            llm,
            safety,
            SchedulerDeps {
                tools,
                extension_manager: None,
                store,
                hooks,
            },
        )
    }

    /// WI#380 guard: the test helper's `handle_message_timeout` must track the
    /// production default (`AgentSettings::default().handle_message_timeout_secs`,
    /// consumed by `AgentConfig::resolve`). Fails if the helper is re-hardcoded
    /// or the two otherwise drift apart.
    #[test]
    fn test_helper_handle_message_timeout_matches_production_default() {
        let sched = make_test_scheduler(0);
        assert_eq!(
            sched.config.handle_message_timeout,
            std::time::Duration::from_secs(
                crate::settings::AgentSettings::default().handle_message_timeout_secs
            ),
            "make_test_scheduler drifted from the production handle_message_timeout default"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_caps_user_max_tokens() {
        let sched = make_test_scheduler(1000);
        let meta = serde_json::json!({ "max_tokens": 5000 });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(ctx.max_tokens, 1000, "should cap at configured limit");
    }

    #[tokio::test]
    async fn test_dispatch_job_unlimited_config_preserves_user_tokens() {
        let sched = make_test_scheduler(0); // 0 = unlimited
        let meta = serde_json::json!({ "max_tokens": 5000 });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.max_tokens, 5000,
            "unlimited config should preserve user value"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_no_user_tokens_uses_config() {
        let sched = make_test_scheduler(2000);
        let job_id = sched
            .dispatch_job("user1", "test", "desc", None)
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.max_tokens, 2000,
            "should use config default when no user value"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_atomic_metadata_and_tokens() {
        let sched = make_test_scheduler(10_000);
        let meta = serde_json::json!({
            "max_tokens": 3000,
            "custom_key": "custom_value"
        });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(ctx.max_tokens, 3000, "should use user value within limit");
        assert_eq!(
            ctx.metadata.get("custom_key").and_then(|v| v.as_str()),
            Some("custom_value"),
            "metadata should be set atomically with token budget"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_no_metadata_no_user_tokens_edge_case() {
        // Edge case coverage: when metadata=None AND max_tokens=0 (config),
        // the else branch calls get_context() directly (not update_context_and_get).
        // This test verifies that path works correctly (Issue #807: full branch coverage).
        let sched = make_test_scheduler(0); // 0 = unlimited, but user provides None
        let job_id = sched
            .dispatch_job("user1", "test", "desc", None) // None metadata
            .await
            .unwrap(); // safety: test code

        let ctx = sched.context_manager.get_context(job_id).await.unwrap(); // safety: test code
        // No metadata was set, should have default empty metadata
        assert!(ctx.metadata.is_null() || ctx.metadata == serde_json::json!({})); // safety: test code
        // No user tokens AND unlimited config means max_tokens stays at default
        assert_eq!(ctx.max_tokens, 0, "unlimited config"); // safety: test code
    }

    #[test]
    fn test_scheduler_creation() {
        // Would need to mock dependencies for proper testing
    }

    /// WI#1330: a replay of the same logical submission resolves to the job the
    /// first call created, so a lost acknowledgement cannot create a duplicate.
    #[tokio::test]
    async fn keyed_dispatch_replay_returns_original_job() {
        let sched = make_test_scheduler(0);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let first = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                meta.clone(),
                "submit-1",
                None,
            )
            .await
            .unwrap(); // safety: test-only setup
        assert!(!first.replayed); // safety: test-only assertion

        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
            .await
            .unwrap(); // safety: test-only setup
        assert!(replay.replayed); // safety: test-only assertion
        assert_eq!(replay.job_id, first.job_id); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 1); // safety: test-only assertion
    }

    /// WI#1330: an intentional second submission with identical text but no key
    /// still gets its own job — the replay guard must not collapse real work.
    #[tokio::test]
    async fn separate_submission_with_identical_text_gets_its_own_job() {
        let sched = make_test_scheduler(0);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let keyed = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                meta.clone(),
                "submit-1",
                None,
            )
            .await
            .unwrap(); // safety: test-only setup
        let separate = sched
            .dispatch_job("user1", "build", "run the build", meta)
            .await
            .unwrap(); // safety: test-only setup

        assert_ne!(separate, keyed.job_id); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 2); // safety: test-only assertion
    }

    /// WI#1330: reusing a key for a different request is rejected rather than
    /// silently returning the wrong job.
    #[tokio::test]
    async fn keyed_dispatch_rejects_key_reused_for_different_request() {
        let sched = make_test_scheduler(0);

        sched
            .dispatch_job_keyed("user1", "build", "run the build", None, "submit-1", None)
            .await
            .unwrap(); // safety: test-only setup

        let conflict = sched
            .dispatch_job_keyed("user1", "deploy", "ship it", None, "submit-1", None)
            .await;
        assert!(conflict.is_err()); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 1); // safety: test-only assertion
    }

    /// WI#1330: two concurrent calls carrying one key create exactly one job.
    #[tokio::test]
    async fn concurrent_keyed_dispatch_creates_one_job() {
        let sched = make_test_scheduler(0);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let sched = Arc::clone(&sched);
            let meta = meta.clone();
            handles.push(tokio::spawn(async move {
                sched
                    .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
                    .await
            }));
        }

        let mut ids = std::collections::HashSet::new();
        for handle in handles {
            let outcome = handle.await.unwrap().unwrap(); // safety: test-only setup
            ids.insert(outcome.job_id);
        }
        assert_eq!(ids.len(), 1, "one key must resolve to one job"); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 1); // safety: test-only assertion
    }

    /// WI#1330: when the context manager refuses a record, nothing is created,
    /// so the key stays free for a later attempt.
    #[tokio::test]
    async fn rejected_record_leaves_no_job_and_keeps_the_key_free() {
        let sched = make_test_scheduler_with_capacity(1, 1);

        let blocker = sched
            .dispatch_job("user1", "blocker", "holds the slot", None)
            .await
            .unwrap(); // safety: test-only setup

        let rejected = sched
            .dispatch_job_keyed("user1", "build", "run the build", None, "submit-1", None)
            .await;
        assert!(matches!(rejected, Err(JobError::MaxJobsExceeded { .. }))); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 1); // safety: test-only assertion

        sched.stop(blocker).await.unwrap(); // safety: test-only setup

        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", None, "submit-1", None)
            .await
            .unwrap(); // safety: test-only setup
        assert!(!replay.replayed); // safety: test-only assertion
    }

    /// WI#1330: an activation failure that happens after the job is recorded
    /// (scheduler capacity, not context capacity) must drive the record to a
    /// terminal state so it stops consuming a `max_jobs` slot, and a replay must
    /// dispatch afresh instead of returning the dead job.
    #[tokio::test]
    async fn activation_failure_after_record_releases_the_slot_and_replays_fresh() {
        // The context manager allows 5 jobs; the scheduler allows only 1.
        let sched = make_test_scheduler_with_capacity(5, 1);

        let blocker = sched
            .dispatch_job("user1", "blocker", "holds the slot", None)
            .await
            .unwrap(); // safety: test-only setup

        let rejected = sched
            .dispatch_job_keyed("user1", "build", "run the build", None, "submit-1", None)
            .await;
        assert!(matches!(rejected, Err(JobError::MaxJobsExceeded { .. }))); // safety: test-only assertion

        let recorded = sched
            .context_manager
            .find_job_by_metadata("user1", DISPATCH_KEY_METADATA, "submit-1")
            .await
            .expect("rejected dispatch must leave a record"); // safety: test-only setup
        let released = sched.context_manager.get_context(recorded).await.unwrap(); // safety: test-only setup
        assert!(released.state.is_terminal()); // safety: test-only assertion
        assert!(!released.state.is_parallel_blocking()); // safety: test-only assertion
        assert!(Scheduler::is_released_dispatch(&released)); // safety: test-only assertion

        sched.stop(blocker).await.unwrap(); // safety: test-only setup

        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", None, "submit-1", None)
            .await
            .unwrap(); // safety: test-only setup
        assert!(!replay.replayed, "a released record must re-dispatch"); // safety: test-only assertion
        assert_ne!(replay.job_id, recorded); // safety: test-only assertion
    }

    /// WI#1330: a dispatch delayed past the removed 30-second tool ceiling still
    /// resolves with a job ID and an observable status. Tokio time is paused, so
    /// the delay costs no real seconds.
    #[tokio::test(start_paused = true)]
    async fn dispatch_delayed_past_thirty_seconds_still_acknowledges() {
        let sched = make_test_scheduler(0);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let delayed = {
            let sched = Arc::clone(&sched);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(45)).await;
                sched
                    .dispatch_job_keyed("user1", "slow", "slow dispatch", meta, "submit-slow", None)
                    .await
            })
        };

        tokio::time::advance(Duration::from_secs(46)).await;
        // A dispatch that outlives the old 30-second mark still returns an
        // acknowledgement instead of being cut off.
        let outcome = delayed.await.unwrap().unwrap(); // safety: test-only setup
        assert!(!outcome.replayed); // safety: test-only assertion

        let ctx = sched
            .context_manager
            .get_context(outcome.job_id)
            .await
            .unwrap(); // safety: test-only setup
        // The job left Pending, so activation ran; it was not released by a
        // failed activation. The stub LLM fails instantly, so the worker may
        // already have driven the job terminal by now.
        assert_ne!(ctx.state, JobState::Pending, "activation must have run"); // safety: test-only assertion
        assert!(!Scheduler::is_released_dispatch(&ctx)); // safety: test-only assertion
    }

    /// Expiry at the transition must win even when the lock is immediately
    /// available and a timeout wrapper would poll its inner future first.
    #[tokio::test(start_paused = true)]
    async fn activation_checks_deadline_inside_the_lock() {
        let sched = make_test_scheduler(0);
        let id = sched
            .context_manager
            .create_job("build", "test")
            .await
            .unwrap();
        let result = sched
            .schedule_with_context(id, None, Some(Instant::now()))
            .await;
        assert!(matches!(result, Err(JobError::Failed { .. })));
        assert_eq!(sched.running_count().await, 0);
        assert!(
            sched
                .context_manager
                .get_context(id)
                .await
                .unwrap()
                .started_at
                .is_none()
        );
    }

    /// WI#1330 BNT-1: a `save_job` that definitely fails must release the
    /// record, so it stops holding a `max_jobs` slot and a replay dispatches
    /// afresh instead of reporting a job that never started.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn failed_save_releases_the_slot_and_replays_fresh() {
        let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));
        store.fail_next_save();

        let rejected = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                meta.clone(),
                "submit-1",
                None,
            )
            .await;
        assert!(rejected.is_err(), "a rejected save must not acknowledge"); // safety: test-only assertion
        assert_eq!(store.save_attempts(), 1); // safety: test-only assertion

        // The record is terminal, so it no longer holds the only slot.
        let released = sched
            .context_manager
            .find_job_by_metadata("user1", DISPATCH_KEY_METADATA, "submit-1")
            .await
            .expect("the attempt leaves an audit record"); // safety: test-only setup
        let ctx = sched
            .context_manager
            .get_context(released)
            .await
            .expect("ctx"); // safety: test-only setup
        assert!(
            !ctx.state.is_parallel_blocking(),
            "a failed save must not keep holding a slot"
        ); // safety: test-only assertion
        assert!(Scheduler::is_released_dispatch(&ctx)); // safety: test-only assertion

        // The one slot is free again, so a different submission is admitted.
        let other = sched
            .dispatch_job("user1", "other", "different work", None)
            .await
            .expect("the released slot must be usable"); // safety: test-only setup
        sched.stop(other).await.expect("stop"); // safety: test-only setup

        // And the replayed key dispatches a NEW job rather than handing back
        // the dead one.
        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
            .await
            .expect("a fresh attempt after a definite failure"); // safety: test-only setup
        assert_ne!(
            replay.job_id, released,
            "a released record must not be reported as the job"
        ); // safety: test-only assertion
        // One save per admitted attempt: the rejected one, the intervening
        // unkeyed job, and the fresh keyed one.
        assert_eq!(store.save_attempts(), 3); // safety: test-only assertion
    }

    /// WI#1330 BNT-1: a `save_job` that committed but lost its acknowledgement
    /// must be reconciled by job ID. The job really was recorded, so the replay
    /// recovers the original ID and launches exactly one worker.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn lost_save_ack_recovers_the_original_id() {
        let (sched, store, _dir) = make_faulting_scheduler(5, 5).await;
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));
        store.lose_next_save_ack();

        let first = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                meta.clone(),
                "submit-1",
                None,
            )
            .await
            .expect("a row that landed is a recorded job"); // safety: test-only setup
        assert!(!first.replayed); // safety: test-only assertion

        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
            .await
            .expect("replay"); // safety: test-only setup
        assert!(replay.replayed); // safety: test-only assertion
        assert_eq!(replay.job_id, first.job_id, "recover by the original ID"); // safety: test-only assertion
        assert_eq!(store.save_attempts(), 1, "one save, one launch"); // safety: test-only assertion
        assert_eq!(sched.context_manager.all_jobs().await.len(), 1); // safety: test-only assertion
    }

    /// WI#1330 BNT-2: a replay reports the job's state as observed, so a job
    /// that has since finished is not described as still running.
    #[tokio::test]
    async fn replay_reports_the_observed_state() {
        let sched = make_test_scheduler(0);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let first = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                meta.clone(),
                "submit-1",
                None,
            )
            .await
            .expect("first dispatch"); // safety: test-only setup

        // The stub LLM fails instantly, so the worker may already have driven
        // the job out of `InProgress`; drive it to a known state first.
        sched
            .context_manager
            .update_context(first.job_id, |ctx| {
                if ctx.state == JobState::Pending {
                    let _ = ctx.transition_to(JobState::InProgress, None);
                }
                let _ = ctx.transition_to(JobState::Stuck, Some("pinned".to_string()));
            })
            .await
            .expect("update"); // safety: test-only setup

        let replay = sched
            .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
            .await
            .expect("replay"); // safety: test-only setup
        assert!(replay.replayed); // safety: test-only assertion
        assert_eq!(replay.job_id, first.job_id); // safety: test-only assertion
        assert_eq!(replay.state, JobState::Stuck); // safety: test-only assertion

        // And a job cancelled by its owner is reported as cancelled, not as
        // a dispatch that is still running.
        sched
            .context_manager
            .update_context(first.job_id, |ctx| {
                let _ = ctx.transition_to(JobState::Cancelled, Some("owner".to_string()));
            })
            .await
            .expect("update"); // safety: test-only setup
        let replay = sched
            .dispatch_job_keyed(
                "user1",
                "build",
                "run the build",
                Some(serde_json::json!({ "max_iterations": 200 })),
                "submit-1",
                None,
            )
            .await
            .expect("replay"); // safety: test-only setup
        assert_eq!(replay.state, JobState::Cancelled); // safety: test-only assertion
    }

    /// A retry waiting for an in-flight save expires without a new record.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn queued_request_that_expired_never_launches() {
        let (sched, store, _dir) = make_faulting_scheduler(5, 5).await;
        store.close_gate();
        let holder = {
            let sched = Arc::clone(&sched);
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed("user1", "slow", "slow dispatch", None, "key-a", None)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), store.wait_for_save())
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let refused = sched
            .dispatch_job_keyed(
                "user1",
                "slow",
                "slow dispatch",
                None,
                "key-a",
                Some(deadline),
            )
            .await
            .expect_err("expired request");
        assert!(refused.to_string().contains("deadline expired"));
        assert!(!holder.is_finished());
        assert_eq!(store.save_attempts(), 1);

        store.open_gate();
        let first = holder.await.unwrap().unwrap();
        assert_eq!(sched.context_manager.all_jobs().await, vec![first.job_id]);
        assert_eq!(store.save_attempts(), 1);
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn slow_save_does_not_serialize_other_owners_or_keys() {
        let (sched, store, _dir) = make_faulting_scheduler(3, 3).await;
        store.delay_saves(Duration::from_secs(45));
        let first = {
            let sched = Arc::clone(&sched);
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed("alice", "slow", "build", None, "key", None)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), store.wait_for_save())
            .await
            .unwrap();
        store.delay_saves(Duration::ZERO);
        let deadline = Instant::now() + Duration::from_secs(5);
        for (owner, key) in [("bob", "key"), ("alice", "other")] {
            let result = sched
                .dispatch_job_keyed(owner, "fast", "build", None, key, Some(deadline))
                .await
                .unwrap();
            assert!(!result.replayed);
        }
        assert!(!first.is_finished());
        first.await.unwrap().unwrap();
        assert_eq!(store.save_attempts(), 3);
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn stalled_save_reconciliation_releases_capacity_at_the_deadline() {
        let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        store.fail_next_save();
        store.delay_next_get_job(Duration::from_secs(1400));
        let start = Instant::now();
        let end = start + Duration::from_secs(659);
        let error = sched
            .dispatch_job_keyed("alice", "slow", "build", None, "key", Some(end))
            .await
            .expect_err("read-back must expire");
        assert!(error.to_string().contains("deadline expired"));
        assert!(Instant::now() >= end && start.elapsed() < Duration::from_secs(660));
        let id = sched.context_manager.all_jobs().await[0];
        let released = sched.context_manager.get_context(id).await.unwrap();
        assert!(Scheduler::is_released_dispatch(&released));
        assert!(released.started_at.is_none());

        let other = sched
            .dispatch_job("bob", "other", "build", None)
            .await
            .unwrap();
        assert_ne!(other, id);
        assert_eq!(store.save_attempts(), 2);
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn stalled_cancellation_write_does_not_hold_admission_or_the_slot() {
        let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        store.fail_next_save();
        store.delay_next_cancellation(Duration::from_secs(1400));
        let start = Instant::now();
        let end = start + Duration::from_secs(659);
        let error = sched
            .dispatch_job_keyed("alice", "slow", "build", None, "key", Some(end))
            .await
            .expect_err("rejected insert");
        assert!(error.to_string().contains("failed to persist"));
        tokio::task::yield_now().await;
        assert_eq!(store.cancellation_attempts(), 1);
        let other = sched
            .dispatch_job_keyed("bob", "other", "build", None, "key", Some(end))
            .await
            .unwrap();
        assert!(!other.replayed);
        assert_eq!(store.save_attempts(), 2);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// A stop can hold the jobs write lock across a blocked channel send.
    /// Both timed paths must release the saved job while that lock is held.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn blocked_activation_expires_without_starting_keyed_or_unkeyed_workers() {
        use crate::db::JobStore;
        use crate::tools::builtin::CreateJobTool;
        use crate::tools::execute::execute_timed_tool;

        for (key, delay, attempts) in [
            (None, 0, 1),
            (Some("submit"), 4, 1),
            (Some("submit"), 6, 2),
            (None, 1400, 2),
        ] {
            let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
            let slot = Arc::new(RwLock::new(Some(sched.clone())));
            let tool = CreateJobTool::new(sched.context_manager.clone()).with_scheduler_slot(slot);
            let owner = JobContext::with_user("alice", "caller", "caller");
            let params = serde_json::json!({
                "title": "work", "description": "build", "dispatch_key": key
            });
            store.delay_saves(Duration::from_secs(658));
            store.delay_next_cancellation(Duration::from_secs(delay));
            let lock = sched.jobs.write().await;
            let (result, elapsed) = execute_timed_tool(
                sched.tools(),
                &tool,
                params.clone(),
                &owner,
                tool.execution_timeout(),
            )
            .await;
            let output = result.expect("release before the tool timeout").unwrap();
            assert!(
                output.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("deadline expired")
            );
            assert!(elapsed >= Duration::from_secs(659) && elapsed < Duration::from_secs(660));
            let id = sched.context_manager.all_jobs().await[0];
            let ctx = sched.context_manager.get_context(id).await.unwrap();
            assert_eq!(ctx.state, JobState::Cancelled);
            assert!(ctx.started_at.is_none());
            drop(lock);
            tokio::task::yield_now().await;
            assert_eq!(sched.running_count().await, 0);
            if delay > 0 {
                assert_eq!(
                    store.get_job(id).await.unwrap().unwrap().state,
                    JobState::Pending
                );
            }

            // BOC-1: reuse the only slot and the same key while the old
            // cancellation is outstanding. Recovery must target the old ID.
            store.delay_saves(Duration::ZERO);
            let retry = tokio::time::timeout(Duration::from_secs(1), tool.execute(params, &owner))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retry.result["replayed"], false);
            assert_ne!(retry.result["job_id"], id.to_string());
            assert_eq!(store.save_attempts(), 2);
            tokio::time::sleep(Duration::from_secs(7)).await;
            assert_eq!(store.cancellation_attempts(), attempts);
            let saved = store.get_job(id).await.unwrap().unwrap();
            assert_eq!(saved.state, JobState::Cancelled);
            assert!(saved.started_at.is_none());
            assert_eq!(
                saved.completed_at.unwrap().timestamp_millis(),
                ctx.completed_at.unwrap().timestamp_millis()
            );
            assert_eq!(
                store.get_agent_job_failure_reason(id).await.unwrap(),
                ctx.transitions.last().unwrap().reason
            );
        }
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn delayed_dispatch_cancellation_preserves_a_newer_status_and_reason() {
        use crate::db::JobStore;

        let (_sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        for (state, delay, attempts) in [
            (JobState::InProgress, 4, 1),
            (JobState::Completed, 6, 2),
            (JobState::Cancelled, 1400, 2),
        ] {
            let job = JobContext::with_user("alice", "work", "build");
            store.save_job(&job).await.unwrap();
            let before = store.cancellation_attempts();
            store.delay_next_cancellation(Duration::from_secs(delay));
            let cancel = Scheduler::persist_dispatch_cancellation(
                store.clone(),
                job.job_id,
                "expired".into(),
                chrono::Utc::now(),
            );
            let newer = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                store
                    .update_job_status(job.job_id, state, Some("newer"))
                    .await
                    .unwrap();
            };
            tokio::join!(cancel, newer);
            assert_eq!(store.cancellation_attempts() - before, attempts);
            assert_eq!(
                store.get_job(job.job_id).await.unwrap().unwrap().state,
                state
            );
            assert_eq!(
                store
                    .get_agent_job_failure_reason(job.job_id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("newer")
            );
        }
    }

    /// WI#1332: a cancellation whose first guarded update finds no row must
    /// recheck the original ID. The insert commits before the next attempt, so
    /// the original row ends `cancelled` with the reason and completion time
    /// recovery recorded, and no further writes are needed.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn late_insert_after_a_zero_row_cancellation_is_cancelled() {
        use crate::db::JobStore;

        let (_sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        let job = JobContext::with_user("alice", "work", "build");
        let id = job.job_id;
        let completed_at = chrono::Utc::now();
        store.arm_late_insert(job).await;

        Scheduler::persist_dispatch_cancellation(store.clone(), id, "expired".into(), completed_at)
            .await;

        assert_eq!(store.cancellation_attempts(), 2); // safety: test-only assertion
        let saved = store.get_job(id).await.unwrap().unwrap(); // safety: test-only setup
        assert_eq!(saved.state, JobState::Cancelled); // safety: test-only assertion
        assert!(saved.started_at.is_none()); // safety: test-only assertion
        // libSQL stores millisecond precision, so compare at that resolution.
        assert_eq!(
            saved.completed_at.unwrap().timestamp_millis(),
            completed_at.timestamp_millis()
        ); // safety: test-only assertion
        assert_eq!(
            store.get_agent_job_failure_reason(id).await.unwrap(),
            Some("expired".to_string())
        ); // safety: test-only assertion
    }

    /// WI#1332: a recheck that cannot read the row leaves the outcome open, so
    /// recovery still cancels an insert that lands after the failing read.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn unreadable_recheck_still_cancels_a_later_insert() {
        use crate::db::JobStore;

        let (_sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        let job = JobContext::with_user("alice", "work", "build");
        let id = job.job_id;
        let completed_at = chrono::Utc::now();
        store.arm_late_insert(job).await;
        store.fail_next_read();

        Scheduler::persist_dispatch_cancellation(store.clone(), id, "expired".into(), completed_at)
            .await;

        assert_eq!(store.cancellation_attempts(), 3); // safety: test-only assertion
        let saved = store.get_job(id).await.unwrap().unwrap(); // safety: test-only setup
        assert_eq!(saved.state, JobState::Cancelled); // safety: test-only assertion
        assert_eq!(
            store.get_agent_job_failure_reason(id).await.unwrap(),
            Some("expired".to_string())
        ); // safety: test-only assertion
    }

    /// WI#1332: a row that never appears must not extend the budget. Recovery
    /// stops after the three configured attempts and leaves history alone.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn cancellation_stops_within_the_budget_when_no_row_ever_appears() {
        use crate::db::JobStore;

        let (_sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        let id = Uuid::new_v4();
        let started = Instant::now();

        Scheduler::persist_dispatch_cancellation(
            store.clone(),
            id,
            "expired".into(),
            chrono::Utc::now(),
        )
        .await;

        assert_eq!(store.cancellation_attempts(), 3); // safety: test-only assertion
        assert_eq!(store.read_attempts(), 3); // safety: test-only assertion
        // The backoff is 0 + 1 + 2 seconds, so the budget ends well inside the
        // 5 + 10 + 20 second write limits it also bounds.
        assert!(started.elapsed() < Duration::from_secs(4)); // safety: test-only assertion
        assert!(store.get_job(id).await.unwrap().is_none()); // safety: test-only assertion
    }

    /// WI#1332: the recheck reads only the original ID, so a replacement job
    /// that reused the slot and the replay key is never touched.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn recheck_preserves_a_replacement_job() {
        use crate::db::JobStore;

        let (_sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        let original = JobContext::with_user("alice", "work", "build");
        let original_id = original.job_id;
        store.arm_late_insert(original).await;

        // The slot and key are already free, so an explicit retry starts a
        // replacement while recovery still owns the original ID.
        let replacement = JobContext::with_user("alice", "work", "build");
        let replacement_id = replacement.job_id;
        store.save_job(&replacement).await.unwrap(); // safety: test-only setup

        Scheduler::persist_dispatch_cancellation(
            store.clone(),
            original_id,
            "expired".into(),
            chrono::Utc::now(),
        )
        .await;

        let saved = store.get_job(original_id).await.unwrap().unwrap(); // safety: test-only setup
        assert_eq!(saved.state, JobState::Cancelled); // safety: test-only assertion
        let untouched = store.get_job(replacement_id).await.unwrap().unwrap(); // safety: test-only setup
        assert_eq!(untouched.state, JobState::Pending); // safety: test-only assertion
        assert!(untouched.started_at.is_none()); // safety: test-only assertion
        assert!(untouched.completed_at.is_none()); // safety: test-only assertion
    }

    /// WI#1332: the recheck must not delay the slot or the replay key. The
    /// expired job never starts, an explicit retry with the same key starts
    /// exactly one replacement worker, and recovery still cancels the original
    /// row once its insert becomes visible.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn expired_dispatch_rechecks_while_a_retry_reuses_slot_and_key() {
        use crate::db::JobStore;

        let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        store
            .arm_late_insert(JobContext::with_user("alice", "slow", "build"))
            .await;
        store.delay_saves(Duration::from_secs(45));
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));
        let deadline = Instant::now() + Duration::from_secs(10);
        let refused = sched
            .dispatch_job_keyed(
                "alice",
                "slow",
                "build",
                meta.clone(),
                "key",
                Some(deadline),
            )
            .await
            .expect_err("expired dispatch");
        assert!(refused.to_string().contains("deadline expired")); // safety: test-only assertion
        let id = sched.context_manager.all_jobs().await[0];
        let released = sched.context_manager.get_context(id).await.unwrap(); // safety: test-only setup
        assert!(Scheduler::is_released_dispatch(&released)); // safety: test-only assertion
        assert!(released.started_at.is_none()); // safety: test-only assertion

        // The slot and the key are free immediately, while recovery is still
        // rechecking the original ID.
        store.delay_saves(Duration::ZERO);
        let retry = sched
            .dispatch_job_keyed("alice", "slow", "build", meta, "key", None)
            .await
            .expect("the released slot and key must be reusable");
        assert!(!retry.replayed); // safety: test-only assertion
        assert_ne!(retry.job_id, id); // safety: test-only assertion
        assert_eq!(sched.running_count().await, 1, "exactly one worker"); // safety: test-only assertion
        assert!(sched.is_running(retry.job_id).await); // safety: test-only assertion
        assert!(!sched.is_running(id).await, "the expired job never starts"); // safety: test-only assertion

        // Recovery stays on the original ID and cancels the late insert.
        tokio::time::sleep(Duration::from_secs(7)).await;
        let saved = store.get_job(id).await.unwrap().unwrap(); // safety: test-only setup
        assert_eq!(saved.state, JobState::Cancelled); // safety: test-only assertion
        assert!(saved.started_at.is_none()); // safety: test-only assertion
        assert_eq!(
            store.get_agent_job_failure_reason(id).await.unwrap(),
            released.transitions.last().and_then(|t| t.reason.clone())
        ); // safety: test-only assertion
    }

    /// WI#1330 BNT-3: admission past the deadline is refused, and the recorded
    /// job is released so it stops holding a slot. Paused Tokio time means the
    /// 45-second delay inside `save_job` costs no real seconds.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn expired_dispatch_releases_the_record_and_never_launches() {
        let (sched, store, _dir) = make_faulting_scheduler(1, 1).await;
        store.delay_saves(Duration::from_secs(45));
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let refused = sched
            .dispatch_job_keyed(
                "user1",
                "slow",
                "slow dispatch",
                meta,
                "key-slow",
                Some(deadline),
            )
            .await
            .expect_err("expired dispatch");
        assert!(matches!(refused, JobError::Failed { .. })); // safety: test-only assertion
        assert_eq!(
            store.save_attempts(),
            1,
            "the save was started, then abandoned"
        ); // safety: test-only assertion

        // The record is terminal, so it no longer holds the only slot, and no
        // worker was ever started for it.
        for job_id in sched.context_manager.all_jobs().await {
            let ctx = sched
                .context_manager
                .get_context(job_id)
                .await
                .expect("ctx"); // safety: test-only setup
            assert!(!ctx.state.is_parallel_blocking(), "slot must be released"); // safety: test-only assertion
            assert_ne!(ctx.state, JobState::InProgress, "no worker may have run"); // safety: test-only assertion
        }
        let other = sched
            .dispatch_job("user1", "other", "different work", None)
            .await
            .expect("the released slot must be usable"); // safety: test-only setup
        sched.stop(other).await.expect("stop"); // safety: test-only setup
    }

    #[tokio::test]
    async fn test_spawn_batch_empty() {
        // This test would need mock dependencies.
        // For now just verify the empty case doesn't panic.
    }

    /// A tool that returns `UnlessAutoApproved`.
    struct SoftApprovalTool;

    #[async_trait::async_trait]
    impl Tool for SoftApprovalTool {
        fn name(&self) -> &str {
            "soft_gate"
        }
        fn description(&self) -> &str {
            "needs soft approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "soft_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
            ApprovalRequirement::UnlessAutoApproved
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    /// A tool that returns `Always`.
    struct HardApprovalTool;

    #[async_trait::async_trait]
    impl Tool for HardApprovalTool {
        fn name(&self) -> &str {
            "hard_gate"
        }
        fn description(&self) -> &str {
            "needs hard approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "hard_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
            ApprovalRequirement::Always
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    async fn setup_tools_and_job() -> (
        Arc<ToolRegistry>,
        Arc<ContextManager>,
        Arc<SafetyLayer>,
        Uuid,
    ) {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(SoftApprovalTool)).await;
        registry.register(Arc::new(HardApprovalTool)).await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm.create_job("test", "approval test").await.unwrap();
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();

        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));

        (Arc::new(registry), cm, safety, job_id)
    }

    #[tokio::test]
    async fn test_execute_tool_task_blocks_without_context() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Without approval context, UnlessAutoApproved is blocked
        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            None,
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "soft_gate should be blocked without context"
        );

        // Always is also blocked
        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            None,
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "hard_gate should be blocked without context"
        );
    }

    #[tokio::test]
    async fn test_execute_tool_task_autonomous_unblocks_soft() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Autonomous execution only allows tools explicitly in scope.
        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            Some(ApprovalContext::autonomous_with_tools([
                "soft_gate".to_string()
            ])),
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_ok(),
            "soft_gate should pass with autonomous context"
        );

        // But still blocks Always
        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            Some(ApprovalContext::autonomous()),
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "hard_gate should still be blocked without explicit permission"
        );
    }

    #[tokio::test]
    async fn test_execute_tool_task_autonomous_with_permissions() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Autonomous context with explicit permission for both tools.
        let ctx = ApprovalContext::autonomous_with_tools([
            "soft_gate".to_string(),
            "hard_gate".to_string(),
        ]);

        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            Some(ctx.clone()),
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(result.is_ok(), "soft_gate should pass");

        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            Some(ctx),
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_ok(),
            "hard_gate should pass with explicit permission"
        );
    }

    struct NormalizedApprovalTool;

    #[async_trait::async_trait]
    impl Tool for NormalizedApprovalTool {
        fn name(&self) -> &str {
            "normalized_gate"
        }
        fn description(&self) -> &str {
            "approval depends on normalized params"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "safe": { "type": "boolean" }
                }
            })
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "normalized_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, params: &serde_json::Value) -> ApprovalRequirement {
            if params.get("safe").and_then(|v| v.as_bool()) == Some(true) {
                ApprovalRequirement::Never
            } else {
                ApprovalRequirement::Always
            }
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn test_execute_tool_task_normalizes_params_before_approval() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(NormalizedApprovalTool)).await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm.create_job("test", "normalized approval").await.unwrap(); // safety: test-only setup
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap() // safety: test-only setup
            .unwrap(); // safety: test-only setup

        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));

        let result = Scheduler::execute_tool_task(
            Arc::new(registry),
            cm,
            safety,
            None,
            job_id,
            "normalized_gate",
            serde_json::json!({"safe": "true"}),
        )
        .await;

        #[rustfmt::skip]
        assert!( // safety: test-only assertion
            result.is_ok(),
            "stringified boolean should normalize before approval: {result:?}"
        );
    }
}
