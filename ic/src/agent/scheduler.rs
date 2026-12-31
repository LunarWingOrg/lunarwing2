//! Job scheduler for parallel execution.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;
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
/// Prefix of the cancellation reason written when activation definitely failed,
/// so a replay can tell a released dispatch from an accepted one.
const DISPATCH_RELEASED_REASON_PREFIX: &str = "job dispatch failed:";
/// Prefix of the cancellation reason written when a caller abandoned its
/// dispatch request before the job was ever admitted (WI#1330 BNT-3).
const DISPATCH_EXPIRED_REASON_PREFIX: &str = "job dispatch expired:";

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

/// One admitted dispatch: its job and the deadline admission was bounded by.
///
/// A keyed dispatch holds the replay lock while it waits for approval,
/// storage and activation, so a request that outlives its deadline must be
/// refused at the admission gate rather than start a worker long after the
/// caller stopped waiting (WI#1330 BNT-3). `None` means the caller set no
/// deadline and admission is never refused.
#[derive(Debug, Clone, Copy)]
struct AdmittedDispatch {
    job_id: Uuid,
    deadline: Option<tokio::time::Instant>,
}

/// A previously recorded dispatch located by its replay key.
struct DispatchRecord {
    job_id: Uuid,
    fingerprint: String,
    /// Recorded but never activated, so a replay must dispatch afresh.
    released: bool,
    /// The recorded job's state, reported verbatim to a replaying caller.
    state: JobState,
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
#[cfg(test)]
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
    pub(crate) fn scheduler_with_store(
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
    #[cfg(feature = "libsql")]
    pub(crate) async fn make_faulting_scheduler(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> (
        Scheduler,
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
        (sched, faulting, dir)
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
    /// Serializes keyed dispatch lookup-and-record so two concurrent calls with
    /// the same `dispatch_key` cannot both miss the replay check (WI#1330).
    keyed_dispatch: Mutex<()>,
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
            keyed_dispatch: Mutex::new(()),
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
        self.dispatch_job_until(user_id, title, description, metadata, None)
            .await
    }

    /// Dispatch a job whose admission must finish before `deadline`.
    ///
    /// A request that is still being recorded when the caller stops waiting is
    /// refused and released, so work nobody is waiting for cannot start later
    /// (WI#1330 BNT-3).
    pub async fn dispatch_job_until(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Uuid, JobError> {
        let approval_context = self.autonomous_approval_context(user_id).await;
        self.dispatch_job_inner(
            user_id,
            title,
            description,
            metadata,
            Some(approval_context),
            deadline,
        )
        .await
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
        self.dispatch_job_inner(
            user_id,
            title,
            description,
            metadata,
            Some(approval_context),
            None,
        )
        .await
    }

    /// Shared implementation for `dispatch_job` and `dispatch_job_with_context`.
    async fn dispatch_job_inner(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        approval_context: Option<ApprovalContext>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Uuid, JobError> {
        let admitted = self
            .record_dispatch(user_id, title, description, metadata, deadline, None)
            .await?;
        if let Some(expired) = self.refuse_expired_dispatch(admitted).await {
            return Err(expired);
        }
        self.activate_dispatch(admitted.job_id, approval_context)
            .await?;
        Ok(admitted.job_id)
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
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        dispatch_key: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<DispatchOutcome, JobError> {
        let fingerprint = dispatch_fingerprint(title, description, metadata.as_ref());
        // Waiting for the replay lock is part of admission: a request whose
        // caller already gave up must not start work once the lock frees.
        let _guard = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, self.keyed_dispatch.lock())
                .await
                .map_err(|_| JobError::Failed {
                    id: Uuid::nil(),
                    reason: "dispatch deadline expired while queued for admission".to_string(),
                })?,
            None => self.keyed_dispatch.lock().await,
        };

        if let Some(existing) = self.find_dispatch_by_key(user_id, dispatch_key).await?
            && let Some(record) = self
                .replay_dispatch(existing, dispatch_key, &fingerprint)
                .await?
        {
            return Ok(DispatchOutcome {
                job_id: record.job_id,
                replayed: true,
                state: record.state,
            });
        }

        // The replay key must land in the recorded metadata, so a keyed dispatch
        // always carries a metadata object. A non-object value cannot hold it,
        // and silently dropping the key would disable replay protection.
        let mut metadata = match metadata {
            Some(value) if value.is_object() => value,
            Some(_) => {
                return Err(JobError::Failed {
                    id: Uuid::nil(),
                    reason: "a keyed dispatch requires object metadata".to_string(),
                });
            }
            None => serde_json::json!({}),
        };
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                DISPATCH_KEY_METADATA.to_string(),
                serde_json::json!(dispatch_key),
            );
            object.insert(
                DISPATCH_FINGERPRINT_METADATA.to_string(),
                serde_json::json!(fingerprint),
            );
        }

        let approval_context = self.autonomous_approval_context(user_id).await;
        let admitted = self
            .record_dispatch(
                user_id,
                title,
                description,
                Some(metadata),
                deadline,
                Some(dispatch_key),
            )
            .await?;
        if let Some(expired) = self.refuse_expired_dispatch(admitted).await {
            return Err(expired);
        }
        self.activate_dispatch(admitted.job_id, Some(approval_context))
            .await?;
        Ok(DispatchOutcome {
            job_id: admitted.job_id,
            replayed: false,
            state: self.observed_state(admitted.job_id).await,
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
        existing: DispatchRecord,
        dispatch_key: &str,
        fingerprint: &str,
    ) -> Result<Option<DispatchRecord>, JobError> {
        if existing.fingerprint != fingerprint {
            return Err(JobError::Failed {
                id: existing.job_id,
                reason: format!(
                    "dispatch_key '{dispatch_key}' was already used for a different job request"
                ),
            });
        }
        if existing.released {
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

    /// Look up a recorded dispatch by its replay key, scoped to the owner.
    async fn find_dispatch_by_key(
        &self,
        user_id: &str,
        dispatch_key: &str,
    ) -> Result<Option<DispatchRecord>, JobError> {
        let job_id = self
            .context_manager
            .find_job_by_metadata(user_id, DISPATCH_KEY_METADATA, dispatch_key)
            .await;
        let Some(job_id) = job_id else {
            return Ok(None);
        };
        let ctx = self.context_manager.get_context(job_id).await?;
        let fingerprint = ctx
            .metadata
            .get(DISPATCH_FINGERPRINT_METADATA)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Some(DispatchRecord {
            job_id,
            fingerprint,
            released: Self::is_released_dispatch(&ctx),
            state: ctx.state,
        }))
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

    /// Create the job context, apply metadata and budget, and persist the row.
    ///
    /// This is the half of dispatch that must survive a cancelled caller: it
    /// leaves the job durably recorded so a replay can find it again.
    async fn record_dispatch(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        deadline: Option<tokio::time::Instant>,
        dispatch_key: Option<&str>,
    ) -> Result<AdmittedDispatch, JobError> {
        // A keyed dispatch reserves the key in the same locked step that
        // creates the job, so the record can never be visible without the key
        // (WI#1330 BNT-4). The replay lock already serializes keyed callers, so
        // this never rejects a key that was just cleared for a fresh attempt.
        let job_id = match (dispatch_key, metadata.as_ref()) {
            (Some(key), Some(meta)) => {
                let (job_id, replayed) = self
                    .context_manager
                    .create_job_for_user_keyed(user_id, title, description, meta.clone(), key)
                    .await?;
                if replayed {
                    // `dispatch_job_keyed` answers a replay before it gets here,
                    // so a record appearing now is a lost race. Activating it
                    // would start a second worker for one submission.
                    return Err(JobError::Failed {
                        id: job_id,
                        reason: format!(
                            "dispatch_key '{key}' already has a record; refusing to dispatch twice"
                        ),
                    });
                }
                job_id
            }
            _ => {
                self.context_manager
                    .create_job_for_user(user_id, title, description)
                    .await?
            }
        };

        // Apply metadata and token budget in a single atomic update.
        // This prevents concurrent workers from observing partial state.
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

        // Apply both metadata and token budget in one closure (Issue #813: atomic update).
        // Use update_context_and_get to ensure atomicity: no gap where concurrent workers
        // can modify the context between update and DB persist (Issue #807).
        let ctx = self
            .context_manager
            .update_context_and_get(job_id, |ctx| {
                if let Some(meta) = metadata {
                    ctx.metadata = meta;
                }
                if max_tokens > 0 {
                    ctx.max_tokens = max_tokens;
                }
                if let Some(estimate) = job_estimate {
                    ctx.estimated_duration = Some(estimate.duration);
                }
            })
            .await?;

        // Persist to DB before scheduling so the worker's FK references are valid.
        // The context was read under the same lock as the update (atomic), preventing
        // concurrent worker interference (Issue #807: non-transactional context updates).
        if let Some(ref store) = self.store {
            let saved = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, store.save_job(&ctx)).await,
                None => Ok(store.save_job(&ctx).await),
            };
            match saved {
                Ok(Ok(())) => {}
                // A save that reported an error may still have landed. The
                // caller is still waiting, so ask the store by ID rather than
                // trusting the key: a row means the job really was recorded,
                // and activating it is the recovery a replay is entitled to.
                Ok(Err(error)) => {
                    if !self.save_landed(job_id).await {
                        return Err(self
                            .fail_recorded_dispatch(
                                job_id,
                                format!("failed to persist job: {error}"),
                            )
                            .await);
                    }
                    tracing::warn!(
                        job_id = %job_id,
                        "save_job reported an error but the row exists; treating the job as recorded: {error}"
                    );
                }
                // The deadline passed mid-write, so nothing may start this
                // late — the record is released whether or not the row landed.
                Err(_) => {
                    self.release_recorded_dispatch(
                        job_id,
                        format!(
                            "{DISPATCH_EXPIRED_REASON_PREFIX} save_job outlived the dispatch deadline"
                        ),
                    )
                    .await;
                    return Err(JobError::Failed {
                        id: job_id,
                        reason: "dispatch deadline expired while persisting the job".to_string(),
                    });
                }
            }
        }

        Ok(AdmittedDispatch { job_id, deadline })
    }

    /// Release a recorded job whose dispatch failed for a definite reason.
    ///
    /// The caller already knows the job never reached a worker, so the record
    /// is driven terminal here — otherwise a Pending context would keep holding
    /// a `max_jobs` slot with no way for the owner to see or cancel it.
    async fn fail_recorded_dispatch(&self, job_id: Uuid, reason: String) -> JobError {
        // The prefix is what `is_released_dispatch` reads, so a replay of this
        // key dispatches afresh instead of handing back a job that never ran.
        let reason = format!("{DISPATCH_RELEASED_REASON_PREFIX} {reason}");
        self.release_recorded_dispatch(job_id, reason.clone()).await;
        JobError::Failed { id: job_id, reason }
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

    /// Refuse a dispatch whose caller already stopped waiting.
    ///
    /// Returns the expiry error and releases the recorded job when the deadline
    /// has passed; returns `None` when admission may still proceed.
    async fn refuse_expired_dispatch(&self, admitted: AdmittedDispatch) -> Option<JobError> {
        // No deadline means the caller is still waiting for as long as it takes.
        let deadline = admitted.deadline?;
        if tokio::time::Instant::now() < deadline {
            return None;
        }
        self.release_recorded_dispatch(
            admitted.job_id,
            format!("{DISPATCH_EXPIRED_REASON_PREFIX} caller stopped waiting before admission"),
        )
        .await;
        Some(JobError::Failed {
            id: admitted.job_id,
            reason: "dispatch deadline expired before the job was admitted".to_string(),
        })
    }

    /// Hand a recorded job to a worker, releasing its capacity slot when
    /// activation definitely fails.
    ///
    /// WI#1330: a definite pre-dispatch failure (capacity, invalid transition)
    /// must not leave a Pending context consuming a `max_jobs` slot forever, so
    /// the job is driven to a terminal state before the error propagates.
    /// `Pending` only reaches `InProgress` or `Cancelled`, so an undispatched
    /// job is cancelled — `Failed` is reachable only from a state the job never
    /// entered.
    async fn activate_dispatch(
        &self,
        job_id: Uuid,
        approval_context: Option<ApprovalContext>,
    ) -> Result<(), JobError> {
        let Err(error) = self.schedule_with_context(job_id, approval_context).await else {
            return Ok(());
        };

        self.release_recorded_dispatch(job_id, format!("job dispatch failed: {error}"))
            .await;
        tracing::warn!(job_id = %job_id, "Job dispatch failed: {error}");
        Err(error)
    }

    /// True when a keyed dispatch recorded this job but never activated it
    /// (`activate_dispatch` released it, or admission expired), so a replay
    /// must create a new job rather than hand back one that will never run.
    fn is_released_dispatch(ctx: &JobContext) -> bool {
        ContextManager::dispatch_key_of(ctx).is_some()
            && ctx.state.is_terminal()
            && ctx.transitions.last().is_some_and(|transition| {
                transition.reason.as_deref().is_some_and(|reason| {
                    reason.starts_with(DISPATCH_RELEASED_REASON_PREFIX)
                        || reason.starts_with(DISPATCH_EXPIRED_REASON_PREFIX)
                })
            })
    }

    /// Drive a recorded-but-never-activated job to a terminal state so it stops
    /// holding a `max_jobs` slot, and persist that for the audit trail.
    ///
    /// `Pending` only reaches `InProgress` or `Cancelled`, so an undispatched
    /// job is cancelled — `Failed` is reachable only from a state the job never
    /// entered. The reason prefix is what `is_released_dispatch` reads.
    async fn release_recorded_dispatch(&self, job_id: Uuid, reason: String) {
        let persisted = self
            .context_manager
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::Cancelled, Some(reason.clone()))
            })
            .await;
        if let Err(transition_error) = persisted {
            tracing::warn!(
                job_id = %job_id,
                "Failed to release undispatched job: {transition_error}"
            );
        }
        if let Some(ref store) = self.store
            && let Err(persist_error) = store
                .update_job_status(job_id, JobState::Cancelled, Some(&reason))
                .await
        {
            tracing::warn!(
                job_id = %job_id,
                "Failed to persist undispatched job cancellation: {persist_error}"
            );
        }
    }

    async fn autonomous_approval_context(&self, user_id: &str) -> ApprovalContext {
        ApprovalContext::autonomous_with_tools(
            autonomous_allowed_tool_names(&self.tools, self.extension_manager.as_ref(), user_id)
                .await,
        )
    }

    /// Schedule a job for execution.
    pub async fn schedule(&self, job_id: Uuid) -> Result<(), JobError> {
        self.schedule_with_context(job_id, None).await
    }

    /// Schedule a job with an optional approval context.
    async fn schedule_with_context(
        &self,
        job_id: Uuid,
        approval_context: Option<ApprovalContext>,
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

            // Transition job to in_progress
            self.context_manager
                .update_context(job_id, |ctx| {
                    ctx.transition_to(
                        JobState::InProgress,
                        Some("Scheduled for execution".to_string()),
                    )
                })
                .await?
                .map_err(|s| JobError::ContextError {
                    id: job_id,
                    reason: s,
                })?;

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

            // Start the worker
            if tx.send(WorkerMessage::Start).await.is_err() {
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
    fn make_test_scheduler(max_tokens_per_job: u64) -> Scheduler {
        make_test_scheduler_with_limits(5, 5, max_tokens_per_job)
    }

    /// Scheduler with independent context-manager and scheduler capacity caps
    /// (WI#1330 capacity tests).
    fn make_test_scheduler_with_capacity(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> Scheduler {
        make_test_scheduler_with_limits(context_max_jobs, max_parallel_jobs, 0)
    }

    fn make_test_scheduler_with_limits(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
        max_tokens_per_job: u64,
    ) -> Scheduler {
        make_test_scheduler_with_store(
            context_max_jobs,
            max_parallel_jobs,
            max_tokens_per_job,
            None,
        )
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

    /// A scheduler over a libSQL store behind the WI#1330 job-store fault
    /// injector, plus the injector handle and the temp dir guard.
    #[cfg(feature = "libsql")]
    async fn make_faulting_scheduler(
        context_max_jobs: usize,
        max_parallel_jobs: usize,
    ) -> (
        Scheduler,
        Arc<crate::db::recording::FaultingJobStoreDb>,
        tempfile::TempDir,
    ) {
        test_support::make_faulting_scheduler(context_max_jobs, max_parallel_jobs).await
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
        let sched = Arc::new(make_test_scheduler(0));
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
        let sched = Arc::new(make_test_scheduler(0));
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

    /// WI#1330: cancelling the caller mid-dispatch must not leave an orphan
    /// Pending context holding a slot — the detached dispatch still activates.
    #[tokio::test(start_paused = true)]
    async fn cancelled_caller_does_not_orphan_a_pending_job() {
        let sched = Arc::new(make_test_scheduler(0));
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let dispatch = {
            let sched = Arc::clone(&sched);
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed("user1", "build", "run the build", meta, "submit-1", None)
                    .await
            })
        };
        tokio::time::advance(Duration::from_secs(1)).await;
        dispatch.abort();
        let _ = dispatch.await;

        // The detached dispatch either completed or is still running; either
        // way no job may be left Pending with no worker behind it.
        for job_id in sched.context_manager.all_jobs().await {
            let ctx = sched.context_manager.get_context(job_id).await.unwrap(); // safety: test-only setup
            assert_ne!(
                ctx.state,
                JobState::Pending,
                "cancelled dispatch left an orphan Pending job"
            ); // safety: test-only assertion
        }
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

    /// WI#1330 BNT-3: a request that is still queued for admission when its
    /// caller stops waiting must never start later, and must leave no job.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn queued_request_that_expired_never_launches() {
        let (sched, store, _dir) = make_faulting_scheduler(5, 5).await;
        // A is admitted first and then held inside its own save, so B has to
        // queue behind A for the replay lock.
        store.close_gate();
        let sched = Arc::new(sched);
        let meta = Some(serde_json::json!({ "max_iterations": 200 }));

        let holder = {
            let sched = Arc::clone(&sched);
            let meta = meta.clone();
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed("user1", "slow", "slow dispatch", meta, "key-a", None)
                    .await
            })
        };
        // A recorded a job, so it holds the replay lock.
        for _ in 0..1_000 {
            if !sched.context_manager.all_jobs().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!sched.context_manager.all_jobs().await.is_empty()); // safety: test-only assertion

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let queued = {
            let sched = Arc::clone(&sched);
            let meta = meta.clone();
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed(
                        "user2",
                        "queued",
                        "queued dispatch",
                        meta,
                        "key-b",
                        Some(deadline),
                    )
                    .await
            })
        };
        tokio::task::yield_now().await;

        // B's deadline passes while A still holds the lock.
        tokio::time::advance(Duration::from_secs(11)).await;
        let refused = queued.await.expect("join").expect_err("expired request"); // safety: test-only setup
        assert!(matches!(refused, JobError::Failed { .. })); // safety: test-only assertion
        assert!(
            sched
                .context_manager
                .find_job_by_metadata("user2", DISPATCH_KEY_METADATA, "key-b")
                .await
                .is_none(),
            "a request refused before admission must leave no job"
        ); // safety: test-only assertion
        assert!(!holder.is_finished(), "A must still be inside its save"); // safety: test-only assertion

        // A was admitted while its caller was waiting, so it still completes.
        // B must not start even once the lock frees.
        store.open_gate();
        holder.await.expect("join").expect("A was admitted"); // safety: test-only setup
        assert!(
            sched
                .context_manager
                .find_job_by_metadata("user2", DISPATCH_KEY_METADATA, "key-b")
                .await
                .is_none(),
            "an expired request must never launch later"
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
        let sched = Arc::new(sched);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let call = {
            let sched = Arc::clone(&sched);
            let meta = meta.clone();
            tokio::spawn(async move {
                sched
                    .dispatch_job_keyed(
                        "user1",
                        "slow",
                        "slow dispatch",
                        meta,
                        "key-slow",
                        Some(deadline),
                    )
                    .await
            })
        };
        tokio::time::advance(Duration::from_secs(46)).await;

        let refused = call.await.expect("join").expect_err("expired dispatch"); // safety: test-only setup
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
