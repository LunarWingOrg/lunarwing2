//! Thread manager — top-level orchestrator for thread lifecycle.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::capability::lease::LeaseManager;
use crate::capability::planner::LeasePlanner;
use crate::capability::policy::PolicyEngine;
use crate::capability::registry::CapabilityRegistry;
use crate::executor::ExecutionLoop;
use crate::executor::loop_engine::{
    INFLIGHT_EFFECT_METADATA_KEY, INITIAL_PERSISTED_STATE_METADATA_KEY,
    RUNTIME_CHECKPOINT_METADATA_KEY, thread_has_safe_checkpoint,
};
use crate::executor::orchestrator::RECOVERY_STATE_KEY;
use crate::runtime::messaging::{
    self, SignalSender, ThreadFailureKind, ThreadOutcome, ThreadSignal,
};
use crate::runtime::tree::ThreadTree;
use crate::traits::effect::EffectExecutor;
use crate::traits::llm::LlmBackend;
use crate::traits::store::Store;
use crate::types::capability::{Capability, LeaseId};
use crate::types::error::EngineError;
use crate::types::event::{EventKind, ThreadEvent};
use crate::types::message::{MessageRole, ThreadMessage};
use crate::types::project::ProjectId;
use crate::types::thread::{Thread, ThreadConfig, ThreadId, ThreadState, ThreadType};

/// Poll interval of [`ThreadManager::wait_thread_or_stop`] while a run is live.
const WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Poll interval while a stopped run settles inside its grace period.
const STOP_SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Covers the longest current waiter budget (21 minutes 10 seconds). After
/// expiry, store recovery creates a fresh unclaimed entry; claims are not a
/// durable exactly-once mechanism for arbitrary later joiners.
const COMPLETED_OUTCOME_RETENTION: std::time::Duration = std::time::Duration::from_secs(22 * 60);

type RunStartedAt = chrono::DateTime<chrono::Utc>;
type SharedJoin = Shared<BoxFuture<'static, RunCompletion>>;
type CompletedOutcomes = HashMap<ThreadId, HashMap<RunStartedAt, CompletedOutcome>>;

#[derive(Clone)]
enum RunCompletion {
    Outcome(Box<ThreadOutcome>),
    TaskPanicked,
}

struct CompletedOutcome {
    outcome: ThreadOutcome,
    finished_at: tokio::time::Instant,
    completion_claimed: bool,
}

/// Handle to one incarnation of a running thread.
#[derive(Clone)]
struct RunningThread {
    signal_tx: SignalSender,
    /// Cancels this run's in-flight LLM or tool work. A fresh token is created
    /// for every `start_thread` call (including resumes) and never reused.
    cancellation: CancellationToken,
    /// `created_at` changes when a caller re-adopts an id for a new turn, and
    /// stays stable when the same logical turn resumes from a gate.
    run_started_at: RunStartedAt,
    completion: SharedJoin,
    finished: Arc<AtomicBool>,
}

async fn unregister_running_generation(
    running: &RwLock<HashMap<ThreadId, RunningThread>>,
    thread_id: ThreadId,
    run_started_at: RunStartedAt,
) {
    let mut registry = running.write().await;
    if registry
        .get(&thread_id)
        .is_some_and(|current| current.run_started_at == run_started_at)
    {
        registry.remove(&thread_id);
    }
}

fn shared_completion(
    thread_id: ThreadId,
    run_started_at: RunStartedAt,
    handle: tokio::task::JoinHandle<Result<ThreadOutcome, EngineError>>,
    completed: Arc<RwLock<CompletedOutcomes>>,
    running: Arc<RwLock<HashMap<ThreadId, RunningThread>>>,
) -> (SharedJoin, Arc<AtomicBool>) {
    let finished = Arc::new(AtomicBool::new(false));
    let completion = {
        let finished = Arc::clone(&finished);
        async move {
            let completion = match handle.await {
                Ok(Ok(outcome)) => RunCompletion::Outcome(Box::new(outcome)),
                Ok(Err(error)) => {
                    let outcome = ThreadOutcome::Failed {
                        kind: ThreadFailureKind::Unknown,
                        error: error.to_string(),
                    };
                    remember_completed_outcome(
                        &mut *completed.write().await,
                        thread_id,
                        run_started_at,
                        outcome.clone(),
                    );
                    unregister_running_generation(&running, thread_id, run_started_at).await;
                    RunCompletion::Outcome(Box::new(outcome))
                }
                Err(error) => {
                    error!(thread_id = %thread_id, "thread task panicked: {error}");
                    unregister_running_generation(&running, thread_id, run_started_at).await;
                    RunCompletion::TaskPanicked
                }
            };
            finished.store(true, Ordering::Release);
            completion
        }
        .boxed()
        .shared()
    };
    let _driver = tokio::spawn(completion.clone());
    (completion, finished)
}

fn prune_completed_outcomes(completed: &mut CompletedOutcomes) {
    let now = tokio::time::Instant::now();
    completed.retain(|_, outcomes| {
        outcomes.retain(|_, completed| {
            now.duration_since(completed.finished_at) < COMPLETED_OUTCOME_RETENTION
        });
        !outcomes.is_empty()
    });
}

fn remember_completed_outcome(
    completed: &mut CompletedOutcomes,
    thread_id: ThreadId,
    run_started_at: RunStartedAt,
    outcome: ThreadOutcome,
) {
    prune_completed_outcomes(completed);
    completed.entry(thread_id).or_default().insert(
        run_started_at,
        CompletedOutcome {
            outcome,
            finished_at: tokio::time::Instant::now(),
            completion_claimed: false,
        },
    );
}

fn remove_completed_outcome(
    completed: &mut CompletedOutcomes,
    thread_id: ThreadId,
    run_started_at: RunStartedAt,
) {
    if let Some(outcomes) = completed.get_mut(&thread_id) {
        outcomes.remove(&run_started_at);
        if outcomes.is_empty() {
            completed.remove(&thread_id);
        }
    }
}

fn clear_waiting_checkpoint_preserving_recovery(
    metadata: &mut serde_json::Map<String, serde_json::Value>,
) {
    let recovery = metadata
        .get(RUNTIME_CHECKPOINT_METADATA_KEY)
        .and_then(|checkpoint| checkpoint.get("persisted_state"))
        .and_then(|state| state.get(RECOVERY_STATE_KEY))
        .cloned();
    metadata.remove(RUNTIME_CHECKPOINT_METADATA_KEY);

    let Some(recovery) = recovery else {
        return;
    };
    let initial_state = metadata
        .entry(INITIAL_PERSISTED_STATE_METADATA_KEY)
        .or_insert_with(|| serde_json::json!({}));
    if !initial_state.is_object() {
        *initial_state = serde_json::json!({});
    }
    if let Some(initial_state) = initial_state.as_object_mut() {
        initial_state.insert(RECOVERY_STATE_KEY.to_string(), recovery);
    }
}

/// Top-level orchestrator for thread lifecycle.
///
/// Manages thread spawning, supervision, signaling, and tree relationships.
pub struct ThreadManager {
    llm: Arc<dyn LlmBackend>,
    effects: Arc<dyn EffectExecutor>,
    store: Arc<dyn Store>,
    pub capabilities: Arc<CapabilityRegistry>,
    pub leases: Arc<LeaseManager>,
    pub policy: Arc<PolicyEngine>,
    lease_planner: LeasePlanner,
    tree: RwLock<ThreadTree>,
    resume_locks: AsyncMutex<HashMap<ThreadId, Weak<AsyncMutex<()>>>>,
    running: Arc<RwLock<HashMap<ThreadId, RunningThread>>>,
    /// Outcomes are retained per thread incarnation so every joiner can read
    /// its own run, even after another turn adopts the same thread id.
    completed: Arc<RwLock<CompletedOutcomes>>,
    /// Threads whose approved gate action is executing inline in the
    /// approval-handling task (the "resolving" window between gate removal
    /// and thread resume). Lets interrupt see and cancel that window instead
    /// of reporting "nothing to interrupt" while a side effect runs.
    resolving: Arc<RwLock<HashMap<ThreadId, CancellationToken>>>,
    /// Broadcast channel for thread events (for live status updates).
    event_tx: tokio::sync::broadcast::Sender<crate::types::event::ThreadEvent>,
    /// Direct-context identity/persona preamble (from workspace
    /// IDENTITY.md/SOUL.md/AGENTS.md + MEMORY.md), supplied by the host and
    /// prepended only to direct threads' system prompts.
    identity_preamble: Option<String>,
    /// Group-aware variant of [`Self::identity_preamble`]: the workspace's
    /// prompt for shared conversations, which omits MEMORY.md, the profile and
    /// assistant directives. Room threads use this one when present and no
    /// identity preamble otherwise; the direct variant would leak the owner's
    /// private context to every actor (WI#940, WI#951).
    identity_preamble_group: Option<String>,
    /// Whether terminal skill feedback is active. Captured at construction
    /// so the background task does not re-read the environment mid-flight.
    skill_feedback_enabled: bool,
}

impl ThreadManager {
    pub fn new(
        llm: Arc<dyn LlmBackend>,
        effects: Arc<dyn EffectExecutor>,
        store: Arc<dyn Store>,
        capabilities: Arc<CapabilityRegistry>,
        leases: Arc<LeaseManager>,
        policy: Arc<PolicyEngine>,
    ) -> Self {
        let (event_tx, _) = tokio::sync::broadcast::channel(256);
        Self {
            llm,
            effects,
            store,
            capabilities,
            leases,
            policy,
            lease_planner: LeasePlanner::new(),
            tree: RwLock::new(ThreadTree::new()),
            resume_locks: AsyncMutex::new(HashMap::new()),
            running: Arc::new(RwLock::new(HashMap::new())),
            completed: Arc::new(RwLock::new(HashMap::new())),
            resolving: Arc::new(RwLock::new(HashMap::new())),
            event_tx,
            identity_preamble: None,
            identity_preamble_group: None,
            skill_feedback_enabled: crate::skill_self_improvement_enabled(),
        }
    }

    /// Set the direct-context identity/persona preamble for direct threads.
    /// Host-supplied (the engine crate has no workspace/filesystem access).
    pub fn set_identity_preamble(&mut self, identity: Option<String>) {
        self.identity_preamble = identity.filter(|s| !s.trim().is_empty());
    }

    /// Set the group-aware identity/persona preamble applied to threads whose
    /// [`crate::types::thread::ThreadConfig::shared_conversation`] is true.
    ///
    /// Host-supplied, like [`Self::set_identity_preamble`]. The host builds it
    /// from the workspace's group prompt (no MEMORY.md / profile), keeping the
    /// workspace the single owner of prompt composition.
    pub fn set_identity_preamble_group(&mut self, identity: Option<String>) {
        self.identity_preamble_group = identity.filter(|s| !s.trim().is_empty());
    }

    /// Preamble for a thread, selected by its host-stamped shared flag.
    ///
    /// Returns the text plus whether it is the group variant. A shared thread
    /// uses only the group variant; without one it gets no identity preamble
    /// rather than the direct variant's private context (WI#951).
    fn preamble_for(&self, shared_conversation: bool) -> Option<(&str, bool)> {
        if shared_conversation {
            self.identity_preamble_group
                .as_deref()
                .map(|group| (group, true))
        } else {
            self.identity_preamble
                .as_deref()
                .map(|direct| (direct, false))
        }
    }

    #[cfg(test)]
    pub(crate) fn with_skill_feedback_enabled(mut self, enabled: bool) -> Self {
        self.skill_feedback_enabled = enabled;
        self
    }

    /// Subscribe to thread events for live status updates.
    pub fn subscribe_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::types::event::ThreadEvent> {
        self.event_tx.subscribe()
    }

    /// Mark a thread as resolving (approved gate action executing inline in
    /// the approval task). Returns the token an interrupt can cancel.
    pub async fn begin_resolving(&self, thread_id: ThreadId) -> CancellationToken {
        let token = CancellationToken::new();
        self.resolving
            .write()
            .await
            .insert(thread_id, token.clone());
        token
    }

    /// Clear a thread's resolving marker after its inline action completes.
    pub async fn end_resolving(&self, thread_id: ThreadId) {
        self.resolving.write().await.remove(&thread_id);
    }

    /// Whether a thread is currently resolving a gate action inline.
    pub async fn is_resolving(&self, thread_id: ThreadId) -> bool {
        self.resolving.read().await.contains_key(&thread_id)
    }

    /// Cancel a thread's resolving window. Returns true when a marker existed.
    pub async fn cancel_resolving(&self, thread_id: ThreadId) -> bool {
        if let Some(token) = self.resolving.read().await.get(&thread_id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Persist and broadcast an event produced while a thread awaits a gate.
    pub async fn record_waiting_event(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        kind: EventKind,
    ) -> Result<(), EngineError> {
        let mut thread = self
            .store
            .load_thread(thread_id)
            .await?
            .ok_or(EngineError::ThreadNotFound(thread_id))?;

        if !thread.is_owned_by(user_id) {
            return Err(EngineError::AccessDenied {
                user_id: user_id.to_string(),
                entity: format!("thread {thread_id}"),
            });
        }
        if thread.state != ThreadState::Waiting {
            return Err(EngineError::Store {
                reason: format!("thread {thread_id} is not waiting"),
            });
        }

        let event = ThreadEvent::new(thread_id, kind);
        thread.events.push(event.clone());
        thread.updated_at = chrono::Utc::now();
        self.store.save_thread(&thread).await?;
        let _ = self.event_tx.send(event);
        Ok(())
    }

    /// Spawn a new thread and start executing it.
    ///
    /// Grants default capability leases for all registered capabilities.
    /// Returns the thread ID immediately; the thread runs in a background task.
    ///
    /// `initial_messages` provides conversation history from prior threads
    /// (for context continuity across turns in the same conversation).
    pub async fn spawn_thread(
        &self,
        goal: impl Into<String>,
        thread_type: ThreadType,
        project_id: ProjectId,
        config: ThreadConfig,
        parent_id: Option<ThreadId>,
        user_id: impl Into<String>,
    ) -> Result<ThreadId, EngineError> {
        self.spawn_thread_with_history(
            goal,
            thread_type,
            project_id,
            config,
            parent_id,
            user_id,
            Vec::new(),
            None,
            None,
        )
        .await
    }

    /// Spawn a thread with initial conversation history and optional persisted state.
    ///
    /// `initial_state`, when present, seeds the orchestrator's `state` dict via
    /// the runtime-checkpoint metadata key (read by
    /// `ExecutionLoop::load_runtime_checkpoint`). Mission threads use this to
    /// receive their `trigger_payload`.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_thread_with_history(
        &self,
        goal: impl Into<String>,
        thread_type: ThreadType,
        project_id: ProjectId,
        config: ThreadConfig,
        parent_id: Option<ThreadId>,
        user_id: impl Into<String>,
        initial_messages: Vec<crate::types::message::ThreadMessage>,
        preferred_thread_id: Option<ThreadId>,
        initial_state: Option<serde_json::Value>,
    ) -> Result<ThreadId, EngineError> {
        self.spawn_thread_with_history_and_metadata(
            goal,
            thread_type,
            project_id,
            config,
            parent_id,
            user_id,
            initial_messages,
            preferred_thread_id,
            initial_state,
            Vec::new(),
        )
        .await
    }

    /// [`Self::spawn_thread_with_history`] plus caller-supplied top-level
    /// thread metadata stamped on the record *before* its first persistence
    /// (WI#1221).
    ///
    /// The executor owns the thread record it runs and saves its own copy on
    /// every initial/running/waiting/checkpoint/terminal write. Metadata
    /// written by a *separate* load-and-save after the spawn therefore races
    /// those writes and is silently dropped by the executor's next save. A
    /// stamp applied here rides the record from birth, so it survives every
    /// later executor write and the whole thread lifecycle.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_thread_with_history_and_metadata(
        &self,
        goal: impl Into<String>,
        thread_type: ThreadType,
        project_id: ProjectId,
        config: ThreadConfig,
        parent_id: Option<ThreadId>,
        user_id: impl Into<String>,
        initial_messages: Vec<crate::types::message::ThreadMessage>,
        preferred_thread_id: Option<ThreadId>,
        initial_state: Option<serde_json::Value>,
        initial_metadata: Vec<(String, serde_json::Value)>,
    ) -> Result<ThreadId, EngineError> {
        let current_message = ThreadMessage::generated_goal(goal.into());
        self.spawn_thread_with_history_and_message_seeded(
            current_message,
            thread_type,
            project_id,
            config,
            parent_id,
            user_id,
            initial_messages,
            preferred_thread_id,
            initial_state,
            initial_metadata,
        )
        .await
    }

    /// Spawn a thread with history, a current user message, and optional persisted state.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_thread_with_history_and_message(
        &self,
        current_message: ThreadMessage,
        thread_type: ThreadType,
        project_id: ProjectId,
        config: ThreadConfig,
        parent_id: Option<ThreadId>,
        user_id: impl Into<String>,
        initial_messages: Vec<crate::types::message::ThreadMessage>,
        preferred_thread_id: Option<ThreadId>,
        initial_state: Option<serde_json::Value>,
    ) -> Result<ThreadId, EngineError> {
        self.spawn_thread_with_history_and_message_seeded(
            current_message,
            thread_type,
            project_id,
            config,
            parent_id,
            user_id,
            initial_messages,
            preferred_thread_id,
            initial_state,
            Vec::new(),
        )
        .await
    }

    /// [`Self::spawn_thread_with_history_and_message`] plus caller-supplied
    /// top-level thread metadata stamped on the record before its first
    /// persistence (WI#1221) — see
    /// [`Self::spawn_thread_with_history_and_metadata`].
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_thread_with_history_and_message_seeded(
        &self,
        current_message: ThreadMessage,
        thread_type: ThreadType,
        project_id: ProjectId,
        config: ThreadConfig,
        parent_id: Option<ThreadId>,
        user_id: impl Into<String>,
        initial_messages: Vec<crate::types::message::ThreadMessage>,
        preferred_thread_id: Option<ThreadId>,
        initial_state: Option<serde_json::Value>,
        initial_metadata: Vec<(String, serde_json::Value)>,
    ) -> Result<ThreadId, EngineError> {
        if current_message.role != MessageRole::User {
            return Err(EngineError::Store {
                reason: "initial thread message must have the user role".to_string(),
            });
        }
        if initial_state
            .as_ref()
            .is_some_and(|state| !state.is_object())
        {
            return Err(EngineError::Store {
                reason: "initial thread state must be a JSON object".to_string(),
            });
        }

        let user_id = user_id.into();
        let mut thread = Thread::new(
            current_message.content.clone(),
            thread_type,
            project_id,
            &user_id,
            config,
        );
        if let Some(pid) = parent_id {
            thread = thread.with_parent(pid);
            if let Some(parent) = self.store.load_thread(pid).await?
                && parent.project_id == thread.project_id
                && parent.is_owned_by(&thread.user_id)
                && parent.config.mission_context.is_conversation_insights()
            {
                thread.config.mission_context = parent.config.mission_context;
            }
        }
        // Adopt a caller-supplied thread id (e.g. the gateway UI's thread_id) so
        // downstream event/SSE routing lands on the thread the client is already
        // subscribed to.
        //
        // WI#502: the id is caller-controlled, so it is an ownership boundary.
        // A record owned by somebody else is refused here (same shape as the v1
        // `FORGED_THREAD_ID_ERROR` path) — adopting it would overwrite the
        // victim's record and register the attacker's live thread under their
        // id. Overwriting the caller's *own* record stays allowed: the gateway
        // reuses one UI thread id across turns, so each new turn legitimately
        // replaces the previous completed thread record of that same user.
        if let Some(pid) = preferred_thread_id {
            if let Some(existing) = self.store.load_thread(pid).await?
                && !existing.is_owned_by(&user_id)
            {
                debug!(
                    thread_id = %pid,
                    user_id = %user_id,
                    "refusing to adopt a preferred thread id owned by another user"
                );
                return Err(EngineError::AccessDenied {
                    user_id: user_id.clone(),
                    entity: format!("thread {pid}"),
                });
            }
            thread.id = pid;
        }
        // Seed initial orchestrator state (e.g. a mission's trigger_payload).
        // `INITIAL_PERSISTED_STATE_METADATA_KEY` is the durable copy that
        // survives a gate-pause resume discarding the live checkpoint;
        // `RUNTIME_CHECKPOINT_METADATA_KEY` is what
        // `ExecutionLoop::load_runtime_checkpoint` reads on the first step.
        if let Some(initial_state) = initial_state
            && let Some(metadata) = thread.metadata.as_object_mut()
        {
            metadata.insert(
                INITIAL_PERSISTED_STATE_METADATA_KEY.into(),
                initial_state.clone(),
            );
            metadata.insert(
                RUNTIME_CHECKPOINT_METADATA_KEY.into(),
                serde_json::json!({
                    "persisted_state": initial_state,
                    "nudge_count": 0,
                    "consecutive_errors": 0,
                    "compaction_count": 0,
                }),
            );
        }
        let thread_id = thread.id;

        // WI#1221: caller-supplied top-level metadata rides the record from
        // birth, so the executor's own initial/running/waiting/checkpoint/
        // terminal saves — which persist this record in full — never drop it.
        if !initial_metadata.is_empty()
            && let Some(metadata) = thread.metadata.as_object_mut()
        {
            for (key, value) in initial_metadata {
                metadata.insert(key, value);
            }
        }

        // Grant explicit capability leases based on thread type.
        for grant in self
            .lease_planner
            .plan_for_thread(thread_type, &self.capabilities)
        {
            let lease = match self
                .leases
                .grant(
                    thread_id,
                    grant.capability_name,
                    grant.granted_actions,
                    None,
                    None,
                )
                .await
            {
                Ok(lease) => lease,
                Err(error) => {
                    self.revoke_lease_ids(
                        &thread.capability_leases,
                        "thread spawn failed while granting leases",
                    )
                    .await;
                    return Err(error);
                }
            };
            if let Err(error) = self.store.save_lease(&lease).await {
                let mut rollback_ids = thread.capability_leases.clone();
                rollback_ids.push(lease.id);
                self.revoke_lease_ids(&rollback_ids, "thread spawn failed while persisting leases")
                    .await;
                return Err(error);
            }
            thread.capability_leases.push(lease.id);
        }

        // Tool registries can gain actions after engine construction (notably
        // recovered MCP servers). Lease every action the executor advertises
        // now, so model-visible actions are executable by this new thread.
        if let Err(error) = self.refresh_live_action_leases(&mut thread).await {
            self.revoke_lease_ids(
                &thread.capability_leases,
                "thread spawn failed while refreshing live tool leases",
            )
            .await;
            return Err(error);
        }

        // Add conversation history from prior threads (for context continuity).
        // Queued steer notes are fresh user evidence rather than inherited history.
        for msg in initial_messages {
            if msg.provenance == crate::types::provenance::Provenance::Steered {
                thread.add_message(msg);
            } else {
                thread.messages.push(msg);
            }
        }

        // Add the goal as the current user message so the LLM has context.
        thread.add_message(current_message);

        // Serialize persistence + registration with joins of the previous
        // incarnation. Otherwise a stale joiner could observe the new Created
        // record before its running entry exists and finalize live work.
        let resume_lock = self.resume_lock(thread_id).await;
        let _resume_guard = resume_lock.lock().await;
        if self.is_running(thread_id).await {
            self.revoke_lease_ids(
                &thread.capability_leases,
                "thread spawn collided with a live incarnation",
            )
            .await;
            return Err(EngineError::Thread(
                crate::types::error::ThreadError::AlreadyRunning(thread_id),
            ));
        }

        // Persist before publishing tree state or starting execution. If this
        // fails, revoke every lease granted for the uncreated thread.
        if let Err(error) = self.store.save_thread(&thread).await {
            self.revoke_lease_ids(
                &thread.capability_leases,
                "thread spawn failed before persistence",
            )
            .await;
            return Err(error);
        }

        if let Some(pid) = parent_id {
            self.tree.write().await.add_child(pid, thread_id);
        }

        let lease_ids = thread.capability_leases.clone();
        match self.start_thread(thread, user_id, false).await {
            Ok(thread_id) => Ok(thread_id),
            Err(error) => {
                self.tree.write().await.remove(thread_id);
                self.revoke_lease_ids(&lease_ids, "thread failed to start")
                    .await;
                Err(error)
            }
        }
    }

    /// Resume a persisted waiting or suspended thread.
    pub async fn resume_thread(
        &self,
        thread_id: ThreadId,
        user_id: impl Into<String>,
        injected_message: Option<ThreadMessage>,
        approval_event: Option<(String, bool)>,
        resolved_call_id: Option<String>,
    ) -> Result<(), EngineError> {
        let resume_lock = self.resume_lock(thread_id).await;
        let _resume_guard = resume_lock.lock().await;
        if self.is_running(thread_id).await {
            return Err(EngineError::Thread(
                crate::types::error::ThreadError::AlreadyRunning(thread_id),
            ));
        }

        let mut thread = self
            .store
            .load_thread(thread_id)
            .await?
            .ok_or(EngineError::ThreadNotFound(thread_id))?;

        // Tenant isolation: verify the requesting user owns this thread.
        let uid: String = user_id.into();
        if !thread.is_owned_by(&uid) {
            return Err(EngineError::AccessDenied {
                user_id: uid,
                entity: format!("thread {thread_id}"),
            });
        }

        if !matches!(
            thread.state,
            crate::types::thread::ThreadState::Waiting
                | crate::types::thread::ThreadState::Suspended
        ) {
            return Err(EngineError::Store {
                reason: format!(
                    "thread {thread_id} is not resumable from {:?}",
                    thread.state
                ),
            });
        }

        let refreshed_lease_ids = self.refresh_resumed_thread_leases(&mut thread).await?;

        let approval_event = if let Some((call_id, approved)) = approval_event {
            let event = crate::types::event::ThreadEvent::new(
                thread_id,
                crate::types::event::EventKind::ApprovalReceived { call_id, approved },
            );
            thread.events.push(event.clone());
            thread.updated_at = chrono::Utc::now();
            Some(event)
        } else {
            None
        };

        if let Some(ref call_id) = resolved_call_id {
            thread
                .messages
                .retain(|existing| !is_resolved_call_message(existing, call_id));
        }

        if let Some(message) = injected_message {
            if message.role == MessageRole::ActionResult {
                thread.config.require_action_attempt = false;
            }
            // Once the orchestrator has materialized an internal transcript, it
            // becomes the inference source on resume. Keep injected context in
            // both transcripts so the model sees it and the visible history
            // retains the existing resume semantics.
            if !thread.internal_messages.is_empty() {
                thread.add_internal_message(message.clone());
            }
            thread.add_message(message);
        }

        // Waiting threads paused on approval/auth should resume from the
        // newly injected context rather than replaying the old checkpointed
        // interrupt. Suspended threads keep their checkpoint for restart.
        if thread.state == crate::types::thread::ThreadState::Waiting
            && let Some(metadata) = thread.metadata.as_object_mut()
        {
            clear_waiting_checkpoint_preserving_recovery(metadata);
        }

        if let Err(error) = self.store.save_thread(&thread).await {
            self.revoke_lease_ids(
                &refreshed_lease_ids,
                "thread resume failed before persistence",
            )
            .await;
            return Err(error);
        }
        if let Some(event) = approval_event {
            let _ = self.event_tx.send(event);
        }
        if let Err(error) = self.start_thread(thread, uid, true).await {
            self.revoke_lease_ids(&refreshed_lease_ids, "thread failed to resume")
                .await;
            return Err(error);
        }
        Ok(())
    }

    async fn refresh_resumed_thread_leases(
        &self,
        thread: &mut Thread,
    ) -> Result<Vec<LeaseId>, EngineError> {
        self.refresh_live_action_leases(thread).await
    }

    async fn refresh_live_action_leases(
        &self,
        thread: &mut Thread,
    ) -> Result<Vec<LeaseId>, EngineError> {
        let registered_actions = self.effects.registered_actions().await?;
        let mut missing_actions = Vec::new();
        for action in registered_actions {
            if self
                .leases
                .find_lease_for_action(thread.id, &action.name)
                .await
                .is_none()
            {
                missing_actions.push(action);
            }
        }
        if missing_actions.is_empty() {
            return Ok(Vec::new());
        }

        let mut resumed_capabilities = CapabilityRegistry::new();
        resumed_capabilities.register(Capability {
            name: "live_tools".into(),
            description: "Tools activated after engine initialization".into(),
            actions: missing_actions,
            knowledge: Vec::new(),
            policies: Vec::new(),
        });
        let mut refreshed_lease_ids = Vec::new();
        for grant in self
            .lease_planner
            .plan_for_thread(thread.thread_type, &resumed_capabilities)
        {
            let lease = match self
                .leases
                .grant(
                    thread.id,
                    grant.capability_name,
                    grant.granted_actions,
                    None,
                    None,
                )
                .await
            {
                Ok(lease) => lease,
                Err(error) => {
                    self.revoke_lease_ids(
                        &refreshed_lease_ids,
                        "thread resume failed while granting leases",
                    )
                    .await;
                    return Err(error);
                }
            };
            if let Err(error) = self.store.save_lease(&lease).await {
                refreshed_lease_ids.push(lease.id);
                self.revoke_lease_ids(
                    &refreshed_lease_ids,
                    "thread resume failed while persisting leases",
                )
                .await;
                return Err(error);
            }
            thread.capability_leases.push(lease.id);
            refreshed_lease_ids.push(lease.id);
        }
        Ok(refreshed_lease_ids)
    }

    async fn revoke_lease_ids(&self, lease_ids: &[LeaseId], reason: &str) {
        for lease_id in lease_ids.iter().copied() {
            self.leases.revoke(lease_id, reason).await;
            if let Err(error) = self.store.revoke_lease(lease_id, reason).await {
                debug!(?lease_id, %error, "failed to persist lease rollback");
            }
        }
        self.leases.expire_stale().await;
    }

    async fn resume_lock(&self, thread_id: ThreadId) -> Arc<AsyncMutex<()>> {
        let mut locks = self.resume_locks.lock().await;
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&thread_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(thread_id, Arc::downgrade(&lock));
        lock
    }

    async fn start_thread(
        &self,
        thread: Thread,
        user_id: String,
        is_resume: bool,
    ) -> Result<ThreadId, EngineError> {
        let thread_id = thread.id;
        let run_started_at = thread.created_at;
        let shared_conversation = thread.config.shared_conversation;

        // Create signal channel
        let (tx, rx) = messaging::signal_channel(32);

        // Create a fresh cancellation token for this run. Resumes and new turns
        // never reuse a cancelled token. A clone cancels in-flight LLM and tool
        // work inside the execution loop; the original stays here for stop requests.
        let cancellation = CancellationToken::new();

        // Build execution loop
        let llm = Arc::clone(&self.llm);
        let effects = Arc::clone(&self.effects);
        let leases = Arc::clone(&self.leases);
        let policy = Arc::clone(&self.policy);

        let store_for_retrieval = Arc::clone(&self.store);
        let retrieval = crate::memory::RetrievalEngine::new(store_for_retrieval);

        let mut exec_loop = ExecutionLoop::new(thread, llm, effects, leases, policy, rx, user_id)
            .with_cancellation_token(cancellation.clone())
            .with_capabilities(Arc::clone(&self.capabilities))
            .with_event_tx(self.event_tx.clone())
            .with_retrieval(retrieval)
            .with_store(Arc::clone(&self.store));
        // The thread's own host-stamped shared flag picks the preamble; room
        // turns must never receive the direct (MEMORY/profile) variant.
        if let Some((identity, is_group)) = self.preamble_for(shared_conversation) {
            exec_loop = if is_group {
                exec_loop.with_group_identity_preamble(identity.to_string())
            } else {
                exec_loop.with_identity_preamble(identity.to_string())
            };
        }

        // Spawn background task
        let store_for_task = Arc::clone(&self.store);
        let leases_for_task = Arc::clone(&self.leases);
        let running = Arc::clone(&self.running);
        let completed = Arc::clone(&self.completed);
        let event_tx = self.event_tx.clone();
        let skill_feedback_enabled = self.skill_feedback_enabled;
        // Keep the task's terminal unregister from racing the initial insert.
        // The guard is held only across spawn + registration, never across run.
        let mut running_registry = self.running.write().await;
        let handle = tokio::spawn(async move {
            let mut exec = exec_loop;
            let result = exec.run().await;
            debug!(thread_id = %thread_id, "thread execution finished");

            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    let (kind, message) = match &error {
                        EngineError::Llm { kind, .. } => (
                            ThreadFailureKind::Model(*kind),
                            kind.terminal_message().to_string(),
                        ),
                        _ => (ThreadFailureKind::Unknown, error.to_string()),
                    };
                    ThreadOutcome::Failed {
                        kind,
                        error: message,
                    }
                }
            };

            // ExecutionLoop can return an infrastructure error before it makes
            // the thread terminal. Close that lifecycle here so leases and
            // learning events cannot be stranded on a dead background task.
            if let ThreadOutcome::Failed { error, .. } = &outcome
                && !exec.thread.state.is_terminal()
                && let Err(transition_error) = exec
                    .thread
                    .transition_to(ThreadState::Failed, Some(error.clone()))
            {
                tracing::debug!(
                    thread_id = %thread_id,
                    "failed to transition errored thread to Failed: {transition_error}"
                );
            }

            // Transition Completed → Done
            if exec.thread.state == ThreadState::Completed
                && let Err(e) = exec.thread.transition_to(ThreadState::Done, None)
            {
                tracing::debug!(thread_id = %thread_id, "failed to transition to Done: {e}");
            }
            if exec.thread.state.is_terminal()
                && let Some(metadata) = exec.thread.metadata.as_object_mut()
            {
                metadata.remove(RUNTIME_CHECKPOINT_METADATA_KEY);
                metadata.remove(INITIAL_PERSISTED_STATE_METADATA_KEY);
                metadata.remove(INFLIGHT_EFFECT_METADATA_KEY);
            }
            let terminal_event = exec.thread.events.iter().rev().find_map(|event| {
                matches!(
                    event.kind,
                    EventKind::StateChanged {
                        to: ThreadState::Done | ThreadState::Failed,
                        ..
                    }
                )
                .then(|| event.clone())
            });

            // Run retrospective trace analysis (non-LLM, always runs).
            // Issues are picked up by the self-improvement mission via event listener.
            let trace = crate::executor::trace::build_trace(&exec.thread);
            if !trace.issues.is_empty() {
                crate::executor::trace::log_trace_summary(&trace);
            }

            // Write trace file if enabled
            if crate::executor::trace::is_trace_enabled() {
                crate::executor::trace::log_trace_summary(&trace);
                crate::executor::trace::write_trace(&trace);
            }

            crate::runtime::skill_feedback::record_terminal_skill_usage(
                &mut exec.thread,
                &outcome,
                &store_for_task,
                skill_feedback_enabled,
            )
            .await;

            if exec.thread.state.is_terminal() {
                const TERMINAL_LEASE_REASON: &str = "owning thread reached terminal state";
                for lease_id in exec.thread.capability_leases.iter().copied() {
                    leases_for_task
                        .revoke(lease_id, TERMINAL_LEASE_REASON)
                        .await;
                    if let Err(e) = store_for_task
                        .revoke_lease(lease_id, TERMINAL_LEASE_REASON)
                        .await
                    {
                        tracing::debug!(
                            thread_id = %thread_id,
                            ?lease_id,
                            "failed to persist terminal lease revocation: {e}"
                        );
                    }
                }
                leases_for_task.expire_stale().await;
            }

            if let Err(e) = store_for_task.append_events(&exec.thread.events).await {
                tracing::debug!(
                    thread_id = %thread_id,
                    "failed to persist thread events: {e}"
                );
            }

            let record_is_current = match store_for_task.load_thread(thread_id).await {
                Ok(Some(stored)) => stored.created_at == run_started_at,
                Ok(None) => false,
                Err(error) => {
                    tracing::debug!(
                        thread_id = %thread_id,
                        "failed to verify final thread generation: {error}"
                    );
                    false
                }
            };
            let thread_saved = if !record_is_current {
                tracing::debug!(
                    thread_id = %thread_id,
                    "skipping final save over a different thread generation"
                );
                false
            } else {
                match store_for_task.save_thread(&exec.thread).await {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::debug!(
                            thread_id = %thread_id,
                            "failed to save final thread state: {e}"
                        );
                        false
                    }
                }
            };
            if thread_saved && let Some(event) = terminal_event {
                let _ = event_tx.send(event);
            }

            remember_completed_outcome(
                &mut *completed.write().await,
                thread_id,
                run_started_at,
                outcome.clone(),
            );
            unregister_running_generation(&running, thread_id, run_started_at).await;
            Ok(outcome)
        });

        let (completion, finished) = shared_completion(
            thread_id,
            run_started_at,
            handle,
            Arc::clone(&self.completed),
            Arc::clone(&self.running),
        );
        running_registry.insert(
            thread_id,
            RunningThread {
                signal_tx: tx,
                cancellation,
                run_started_at,
                completion,
                finished,
            },
        );
        drop(running_registry);

        if is_resume {
            debug!(thread_id = %thread_id, "resumed thread");
        }

        Ok(thread_id)
    }

    /// Cancel a running thread's in-flight work and request a stop.
    ///
    /// Cancels the run's `CancellationToken` first so any active provider stream
    /// or tool future is dropped immediately, then sends the between-step
    /// `ThreadSignal::Stop`. The map lock is released before awaiting the signal.
    async fn request_stop(&self, thread_id: ThreadId) -> Result<(), EngineError> {
        self.request_stop_inner(thread_id, None).await
    }

    async fn request_stop_for_run(
        &self,
        thread_id: ThreadId,
        run_started_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), EngineError> {
        self.request_stop_inner(thread_id, Some(run_started_at))
            .await
    }

    async fn request_stop_inner(
        &self,
        thread_id: ThreadId,
        run_started_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), EngineError> {
        let (signal_tx, cancellation) = {
            let running = self.running.read().await;
            let running_thread = running
                .get(&thread_id)
                .filter(|current| {
                    run_started_at.is_none_or(|expected| current.run_started_at == expected)
                })
                .filter(|current| running_thread_is_live(current))
                .ok_or(EngineError::ThreadNotFound(thread_id))?;
            (
                running_thread.signal_tx.clone(),
                running_thread.cancellation.clone(),
            )
        };

        cancellation.cancel();
        let _ = signal_tx.send(ThreadSignal::Stop).await;
        Ok(())
    }

    /// Stop a running thread (cancel in-flight work and signal stop).
    pub async fn stop_thread(&self, thread_id: ThreadId, user_id: &str) -> Result<(), EngineError> {
        // Validate ownership before allowing stop.
        if let Some(thread) = self.store.load_thread(thread_id).await?
            && !thread.is_owned_by(user_id)
        {
            return Err(EngineError::AccessDenied {
                user_id: user_id.to_string(),
                entity: format!("thread {thread_id}"),
            });
        }
        self.request_stop(thread_id).await
    }

    /// Stop only the incarnation a waiter belongs to. A stale waiter must
    /// never cancel a newer turn that has adopted the same thread id.
    pub async fn stop_thread_for_run(
        &self,
        thread_id: ThreadId,
        run_started_at: chrono::DateTime<chrono::Utc>,
        user_id: &str,
    ) -> Result<(), EngineError> {
        if let Some(thread) = self.store.load_thread(thread_id).await?
            && !thread.is_owned_by(user_id)
        {
            return Err(EngineError::AccessDenied {
                user_id: user_id.to_string(),
                entity: format!("thread {thread_id}"),
            });
        }
        self.request_stop_for_run(thread_id, run_started_at).await
    }

    /// Finalize a persisted waiting/suspended thread when external policy stops it.
    pub async fn finalize_waiting_thread_as_stopped(
        &self,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<(), EngineError> {
        let resume_lock = self.resume_lock(thread_id).await;
        let _resume_guard = resume_lock.lock().await;
        if self.is_running(thread_id).await {
            return Err(EngineError::Thread(
                crate::types::error::ThreadError::AlreadyRunning(thread_id),
            ));
        }

        let mut thread = self
            .store
            .load_thread(thread_id)
            .await?
            .ok_or(EngineError::ThreadNotFound(thread_id))?;
        if !thread.is_owned_by(user_id) {
            return Err(EngineError::AccessDenied {
                user_id: user_id.to_string(),
                entity: format!("thread {thread_id}"),
            });
        }
        if thread.state.is_terminal() {
            return Ok(());
        }
        if !matches!(thread.state, ThreadState::Waiting | ThreadState::Suspended) {
            return Err(EngineError::Store {
                reason: format!(
                    "thread {thread_id} cannot be externally stopped from {:?}",
                    thread.state
                ),
            });
        }

        let new_event_start = thread.events.len();
        // WI#302: an externally stopped thread did not finish its work —
        // record Failed with the stop reason rather than Completed → Done,
        // which listed the thread as a success and made it insight-eligible.
        thread.transition_to(
            ThreadState::Failed,
            Some(crate::types::thread::EXECUTION_STOPPED_REASON.into()),
        )?;
        if let Some(metadata) = thread.metadata.as_object_mut() {
            metadata.remove(RUNTIME_CHECKPOINT_METADATA_KEY);
            metadata.remove(INITIAL_PERSISTED_STATE_METADATA_KEY);
            metadata.remove(INFLIGHT_EFFECT_METADATA_KEY);
        }
        self.store.save_thread(&thread).await?;
        if let Err(error) = self
            .store
            .append_events(&thread.events[new_event_start..])
            .await
        {
            debug!(thread_id = %thread_id, %error, "failed to append external-stop events");
        }
        self.revoke_lease_ids(
            &thread.capability_leases,
            "owning thread externally stopped",
        )
        .await;
        remove_completed_outcome(
            &mut *self.completed.write().await,
            thread_id,
            thread.created_at,
        );
        if let Some(event) = thread.events.last().cloned() {
            let _ = self.event_tx.send(event);
        }
        Ok(())
    }

    /// Finalize a waiting thread as Failed (gate expiry/orphan reconciliation).
    ///
    /// Terminal transition with checkpoint strip, lease revocation, event
    /// persistence, and broadcast — the same cleanup the stopped variant
    /// performs, which direct store writes historically skipped (leaking
    /// no-TTL leases and stale conversation tracking). Returns `Ok(false)`
    /// when the thread is missing, not owned by `user_id`, not `Waiting`,
    /// or currently running.
    pub async fn finalize_waiting_thread_as_failed(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        reason: &str,
    ) -> Result<bool, EngineError> {
        self.finalize_inactive_as_failed(thread_id, reason, |thread| {
            thread.is_owned_by(user_id) && thread.state == ThreadState::Waiting
        })
        .await
    }

    /// A mission watcher recorded an interruption while both terminal thread
    /// writes failed. Recheck the swept generation under the resume lock so
    /// recovery cannot overwrite a later run or an answerable gate.
    pub(super) async fn finalize_interrupted_mission_thread(
        &self,
        snapshot: &Thread,
    ) -> Result<bool, EngineError> {
        let reason = "mission recorded an interruption before restart";
        self.finalize_inactive_as_failed(snapshot.id, reason, |thread| {
            thread.id == snapshot.id
                && thread.thread_type == ThreadType::Mission
                && thread.state == ThreadState::Suspended
                && thread.created_at == snapshot.created_at
                && thread.user_id == snapshot.user_id
                && thread.project_id == snapshot.project_id
        })
        .await
    }

    async fn finalize_inactive_as_failed(
        &self,
        thread_id: ThreadId,
        reason: &str,
        eligible: impl FnOnce(&Thread) -> bool,
    ) -> Result<bool, EngineError> {
        let resume_lock = self.resume_lock(thread_id).await;
        let _resume_guard = resume_lock.lock().await;
        if self.is_running(thread_id).await {
            return Ok(false);
        }

        let mut thread = match self.store.load_thread(thread_id).await? {
            Some(thread) => thread,
            None => return Ok(false),
        };
        if !eligible(&thread) {
            return Ok(false);
        }

        let new_event_start = thread.events.len();
        thread.transition_to(ThreadState::Failed, Some(reason.to_string()))?;
        if let Some(metadata) = thread.metadata.as_object_mut() {
            metadata.remove(RUNTIME_CHECKPOINT_METADATA_KEY);
            metadata.remove(INITIAL_PERSISTED_STATE_METADATA_KEY);
            metadata.remove(INFLIGHT_EFFECT_METADATA_KEY);
        }
        self.store.save_thread(&thread).await?;
        if let Err(error) = self
            .store
            .append_events(&thread.events[new_event_start..])
            .await
        {
            debug!(thread_id = %thread_id, %error, "failed to append finalize-failed events");
        }
        self.revoke_lease_ids(
            &thread.capability_leases,
            "owning thread finalized as failed",
        )
        .await;
        remove_completed_outcome(
            &mut *self.completed.write().await,
            thread_id,
            thread.created_at,
        );
        if let Some(event) = thread.events.last().cloned() {
            let _ = self.event_tx.send(event);
        }
        Ok(true)
    }

    /// Stop a running thread without ownership check (system operations).
    pub async fn stop_thread_system(&self, thread_id: ThreadId) -> Result<(), EngineError> {
        self.request_stop(thread_id).await
    }

    /// Inject a user message into a running thread.
    pub async fn inject_message(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        message: ThreadMessage,
    ) -> Result<(), EngineError> {
        // Validate ownership before allowing injection.
        if let Some(thread) = self.store.load_thread(thread_id).await?
            && !thread.is_owned_by(user_id)
        {
            return Err(EngineError::AccessDenied {
                user_id: user_id.to_string(),
                entity: format!("thread {thread_id}"),
            });
        }
        self.send_injected_message(thread_id, message).await
    }

    /// Inject a message without ownership check (system operations).
    pub async fn inject_message_system(
        &self,
        thread_id: ThreadId,
        mut message: ThreadMessage,
    ) -> Result<(), EngineError> {
        message.provenance = crate::types::provenance::Provenance::System;
        self.send_injected_message(thread_id, message).await
    }

    async fn send_injected_message(
        &self,
        thread_id: ThreadId,
        message: ThreadMessage,
    ) -> Result<(), EngineError> {
        let signal_tx = {
            let running = self.running.read().await;
            let thread = running
                .get(&thread_id)
                .ok_or(EngineError::ThreadNotFound(thread_id))?;
            if thread.cancellation.is_cancelled() || !running_thread_is_live(thread) {
                return Err(EngineError::ThreadNotFound(thread_id));
            }
            thread.signal_tx.clone()
        };
        signal_tx
            .send(ThreadSignal::InjectMessage(message))
            .await
            .map_err(|_| EngineError::ThreadNotFound(thread_id))
    }

    /// Set a metadata key on a thread (best-effort, for tagging).
    pub async fn set_thread_metadata(&self, thread_id: ThreadId, key: &str, value: &str) {
        if let Ok(Some(mut thread)) = self.store.load_thread(thread_id).await {
            if let Some(obj) = thread.metadata.as_object_mut() {
                obj.insert(
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                );
            }
            let _ = self.store.save_thread(&thread).await;
        }
    }

    /// Check if any incarnation of a thread is still running.
    pub async fn is_running(&self, thread_id: ThreadId) -> bool {
        let running = self.running.read().await;
        running.get(&thread_id).is_some_and(running_thread_is_live)
    }

    /// Check whether the waiter's own incarnation is still running. A newer
    /// turn on the same id does not keep an old waiter alive.
    pub async fn is_run_running(
        &self,
        thread_id: ThreadId,
        run_started_at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let running = self.running.read().await;
        running
            .get(&thread_id)
            .filter(|current| current.run_started_at == run_started_at)
            .is_some_and(running_thread_is_live)
    }

    /// Wait for a thread to finish without taking it out of the running set,
    /// stopping it if `shutdown` fires first (WI#276).
    ///
    /// The thread stays registered while it runs (the router's turn-wait
    /// pattern) and is joined only once finished, so a later stop request,
    /// [`Self::is_running`] or an injected message can always reach it.
    /// On `shutdown` the run is stopped and given `grace` to settle
    /// so its real outcome can still be recorded; the stop request itself
    /// shares the grace budget, so a wedged signal channel cannot stall the
    /// shutdown wait past `grace`. `Ok(None)`: it did not settle in time; it
    /// stays registered and nothing is joined, so no caller writes over a
    /// still-running thread.
    pub async fn wait_thread_or_stop(
        &self,
        thread_id: ThreadId,
        shutdown: &CancellationToken,
        grace: std::time::Duration,
    ) -> Result<Option<ThreadOutcome>, EngineError> {
        let mut poll = tokio::time::interval(WAIT_POLL);
        while self.is_running(thread_id).await {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    // A run that finished meanwhile is no longer registered;
                    // its stop request is a harmless miss.
                    let settled = tokio::time::timeout(grace, async {
                        let _ = self.request_stop(thread_id).await;
                        while self.is_running(thread_id).await {
                            tokio::time::sleep(STOP_SETTLE_POLL).await;
                        }
                    })
                    .await;
                    if settled.is_err() {
                        return Ok(None);
                    }
                    break;
                }
                _ = poll.tick() => {}
            }
        }
        self.join_thread(thread_id).await.map(Some)
    }

    /// Wait for the current incarnation of a thread and return its outcome.
    /// Every joiner receives the outcome; none unregisters live work.
    pub async fn join_thread(&self, thread_id: ThreadId) -> Result<ThreadOutcome, EngineError> {
        let run_started_at = {
            let resume_lock = self.resume_lock(thread_id).await;
            let _resume_guard = resume_lock.lock().await;
            self.current_run_started_at(thread_id).await?
        };
        let Some(run_started_at) = run_started_at else {
            return Err(EngineError::ThreadNotFound(thread_id));
        };
        self.join_thread_for_run(thread_id, run_started_at).await
    }

    /// Join one particular thread incarnation. Detached waiters use this so a
    /// newer turn adopting the same id cannot steal their outcome or be failed
    /// by their durable-store fallback (WI#532/WI#534).
    pub async fn join_thread_for_run(
        &self,
        thread_id: ThreadId,
        run_started_at: RunStartedAt,
    ) -> Result<ThreadOutcome, EngineError> {
        let resume_lock = self.resume_lock(thread_id).await;
        let running = {
            let _resume_guard = resume_lock.lock().await;
            self.running_for_run(thread_id, run_started_at).await
        };
        if let Some(running) = running {
            return self.await_running_outcome(thread_id, running).await;
        }

        let resume_guard = resume_lock.lock().await;
        if let Some(outcome) = self.completed_outcome(thread_id, run_started_at).await {
            return Ok(outcome);
        }
        if let Some(running) = self.running_for_run(thread_id, run_started_at).await {
            drop(resume_guard);
            return self.await_running_outcome(thread_id, running).await;
        }
        self.recover_and_remember_outcome(thread_id, run_started_at)
            .await
    }

    /// Identify the incarnation returned by the current spawn/resume path.
    pub async fn thread_run_started_at(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<RunStartedAt>, EngineError> {
        let resume_lock = self.resume_lock(thread_id).await;
        let _resume_guard = resume_lock.lock().await;
        self.current_run_started_at(thread_id).await
    }

    async fn current_run_started_at(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<RunStartedAt>, EngineError> {
        if let Some(run_started_at) = self
            .running
            .read()
            .await
            .get(&thread_id)
            .map(|current| current.run_started_at)
        {
            return Ok(Some(run_started_at));
        }
        if let Some(thread) = self.store.load_thread(thread_id).await? {
            return Ok(Some(thread.created_at));
        }
        let latest_completed = self
            .completed
            .read()
            .await
            .get(&thread_id)
            .and_then(|outcomes| outcomes.keys().max().copied());
        Ok(latest_completed)
    }

    async fn running_for_run(
        &self,
        thread_id: ThreadId,
        run_started_at: RunStartedAt,
    ) -> Option<RunningThread> {
        self.running
            .read()
            .await
            .get(&thread_id)
            .filter(|current| current.run_started_at == run_started_at)
            .cloned()
    }

    async fn await_running_outcome(
        &self,
        thread_id: ThreadId,
        running: RunningThread,
    ) -> Result<ThreadOutcome, EngineError> {
        let run_started_at = running.run_started_at;
        match running.completion.await {
            RunCompletion::Outcome(outcome) => Ok(*outcome),
            RunCompletion::TaskPanicked => {
                let resume_lock = self.resume_lock(thread_id).await;
                let _resume_guard = resume_lock.lock().await;
                let mut registry = self.running.write().await;
                if registry
                    .get(&thread_id)
                    .is_some_and(|current| current.run_started_at == run_started_at)
                {
                    registry.remove(&thread_id);
                }
                drop(registry);
                if let Some(outcome) = self.completed_outcome(thread_id, run_started_at).await {
                    return Ok(outcome);
                }
                self.recover_and_remember_outcome(thread_id, run_started_at)
                    .await
            }
        }
    }

    async fn completed_outcome(
        &self,
        thread_id: ThreadId,
        run_started_at: RunStartedAt,
    ) -> Option<ThreadOutcome> {
        let mut completed = self.completed.write().await;
        prune_completed_outcomes(&mut completed);
        completed
            .get(&thread_id)
            .and_then(|outcomes| outcomes.get(&run_started_at))
            .map(|completed| completed.outcome.clone())
    }

    /// Claim the single channel-delivery/history-completion pass for one run.
    /// Other joiners still receive the outcome, but must not complete it again.
    pub async fn claim_thread_completion(
        &self,
        thread_id: ThreadId,
        run_started_at: RunStartedAt,
    ) -> bool {
        let mut completed = self.completed.write().await;
        prune_completed_outcomes(&mut completed);
        let Some(completed) = completed
            .get_mut(&thread_id)
            .and_then(|outcomes| outcomes.get_mut(&run_started_at))
        else {
            return false;
        };
        if completed.completion_claimed {
            return false;
        }
        completed.completion_claimed = true;
        true
    }

    async fn recover_and_remember_outcome(
        &self,
        thread_id: ThreadId,
        run_started_at: RunStartedAt,
    ) -> Result<ThreadOutcome, EngineError> {
        let outcome = self
            .recover_stored_outcome(thread_id, run_started_at)
            .await?;
        remember_completed_outcome(
            &mut *self.completed.write().await,
            thread_id,
            run_started_at,
            outcome.clone(),
        );
        Ok(outcome)
    }

    async fn recover_stored_outcome(
        &self,
        thread_id: ThreadId,
        run_started_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<ThreadOutcome, EngineError> {
        let Some(thread) = self.store.load_thread(thread_id).await? else {
            return Err(EngineError::ThreadNotFound(thread_id));
        };
        if thread.created_at != run_started_at {
            return Err(EngineError::ThreadNotFound(thread_id));
        }
        self.stored_thread_outcome(thread).await
    }

    async fn stored_thread_outcome(
        &self,
        mut thread: Thread,
    ) -> Result<ThreadOutcome, EngineError> {
        let thread_id = thread.id;
        match thread.state {
            ThreadState::Done | ThreadState::Completed => {
                debug!(thread_id = %thread_id, "join recovered a completed outcome from the store");
                Ok(ThreadOutcome::Completed {
                    response: Some(last_assistant_response(&thread).unwrap_or_default()),
                })
            }
            ThreadState::Failed => {
                debug!(thread_id = %thread_id, "join recovered a failed outcome from the store");
                if crate::types::thread::is_host_stop_reason(
                    terminal_failure_reason(&thread).as_deref(),
                ) {
                    Ok(ThreadOutcome::Stopped)
                } else {
                    Ok(ThreadOutcome::Failed {
                        kind: ThreadFailureKind::Unknown,
                        error: RECOVERED_FAILURE_ERROR.into(),
                    })
                }
            }
            ThreadState::Waiting => Err(EngineError::Thread(
                crate::types::error::ThreadError::Waiting(thread_id),
            )),
            ThreadState::Suspended => Ok(ThreadOutcome::Failed {
                kind: ThreadFailureKind::Unknown,
                error: INTERRUPTED_TURN_ERROR.into(),
            }),
            ThreadState::Created | ThreadState::Running => {
                self.finalize_orphaned_thread(&mut thread).await?;
                Ok(ThreadOutcome::Failed {
                    kind: ThreadFailureKind::Unknown,
                    error: INTERRUPTED_TURN_ERROR.into(),
                })
            }
        }
    }

    async fn finalize_orphaned_thread(&self, thread: &mut Thread) -> Result<(), EngineError> {
        let thread_id = thread.id;
        let new_event_start = thread.events.len();
        thread.transition_to(ThreadState::Failed, Some(ORPHANED_JOIN_REASON.into()))?;
        if let Some(metadata) = thread.metadata.as_object_mut() {
            metadata.remove(RUNTIME_CHECKPOINT_METADATA_KEY);
            metadata.remove(INITIAL_PERSISTED_STATE_METADATA_KEY);
            metadata.remove(INFLIGHT_EFFECT_METADATA_KEY);
        }
        self.store.save_thread(thread).await?;
        if let Err(error) = self
            .store
            .append_events(&thread.events[new_event_start..])
            .await
        {
            debug!(thread_id = %thread_id, %error, "failed to append orphaned-join events");
        }
        self.revoke_lease_ids(&thread.capability_leases, "joined without a live task")
            .await;
        if let Some(event) = thread.events.last().cloned() {
            let _ = self.event_tx.send(event);
        }
        debug!(thread_id = %thread_id, "join finalized an orphaned thread as failed");
        Ok(())
    }

    /// Get children of a thread.
    pub async fn children_of(&self, thread_id: ThreadId) -> Vec<ThreadId> {
        let tree = self.tree.read().await;
        tree.children_of(thread_id).to_vec()
    }

    /// Get the parent of a thread.
    pub async fn parent_of(&self, thread_id: ThreadId) -> Option<ThreadId> {
        let tree = self.tree.read().await;
        tree.parent_of(thread_id)
    }

    /// Clean up finished threads from the running set.
    pub async fn cleanup_finished(&self) -> Vec<ThreadId> {
        let mut running = self.running.write().await;
        let finished: Vec<ThreadId> = running
            .iter()
            .filter(|(_, running)| !running_thread_is_live(running))
            .map(|(id, _)| *id)
            .collect();
        for id in &finished {
            running.remove(id);
        }
        finished
    }

    /// Automatically resume checkpointed non-foreground threads.
    ///
    /// WI#1215: a spawn-seed checkpoint is not resumable progress, so a
    /// suspended thread holding only a seed is left alone rather than
    /// replayed.
    pub async fn resume_background_threads(
        &self,
        project_id: ProjectId,
    ) -> Result<Vec<ThreadId>, EngineError> {
        // System operation: resume all suspended research threads regardless of user.
        let threads = self.store.list_all_threads(project_id).await?;
        let mut resumed = Vec::new();

        for thread in threads {
            if thread.state != ThreadState::Suspended {
                continue;
            }
            if thread.thread_type != ThreadType::Research {
                continue;
            }
            if !thread_has_safe_checkpoint(&thread.metadata) {
                continue;
            }
            if thread.user_id.is_empty() {
                continue;
            }

            self.resume_thread(thread.id, thread.user_id.clone(), None, None, None)
                .await?;
            resumed.push(thread.id);
        }

        Ok(resumed)
    }

    /// Reconcile persisted non-terminal threads after process startup,
    /// across every project (WI#301).
    ///
    /// Suspend runs with a safe checkpoint for the appropriate manager to
    /// reconcile. A mission can still veto continuation when its watcher
    /// recorded an interruption after the last successful thread write.
    /// The sweep covers all projects so a non-owner project's `Running`
    /// threads are also reconciled.
    ///
    /// `Waiting` threads are spared unconditionally: pending-gate recovery
    /// owns them — `reconcile_pending_gate_state` (bridge router) restores
    /// the persisted gate or fails gateless Waiting threads itself, so the
    /// sweep must not race it by failing a thread whose approval is still
    /// answerable. Threads the sweep transitions to `Failed` are stamped
    /// with [`crate::types::thread::RESTART_FAILURE_METADATA_KEY`] so
    /// recovery/refire policy can distinguish "interrupted by restart"
    /// from "failed by error".
    ///
    /// WI#1215: only a checkpoint a live run wrote is treated as resumable.
    /// A spawn-time seed (`{trigger_payload: ...}`) describes work that had
    /// not started when the process died, so a thread holding nothing else
    /// is failed as interrupted instead of suspended — resuming it would
    /// replay every action the run had already performed.
    pub async fn recover_all_threads_global(&self) -> Result<Vec<ThreadId>, EngineError> {
        // System operation: recover all non-terminal threads regardless of user.
        let threads = self.store.list_all_threads_global().await?;
        let mut recovered = Vec::new();

        for mut thread in threads {
            if thread.state.is_terminal() || thread.state == ThreadState::Completed {
                continue;
            }

            // Gate-paused threads: pending-gate reconciliation owns these —
            // it restores the persisted gate or fails the gateless ones.
            if thread.state == ThreadState::Waiting {
                continue;
            }

            if thread_has_safe_checkpoint(&thread.metadata)
                && matches!(thread.state, ThreadState::Running | ThreadState::Suspended)
            {
                if thread.state == ThreadState::Running {
                    thread.transition_to(
                        ThreadState::Suspended,
                        Some("engine restart; resumable from checkpoint".into()),
                    )?;
                }
                self.store.append_events(&thread.events).await?;
                self.store.save_thread(&thread).await?;
                recovered.push(thread.id);
                continue;
            }

            if thread
                .transition_to(
                    ThreadState::Failed,
                    Some("engine restart before thread completion".into()),
                )
                .is_ok()
            {
                thread.mark_failed_by_restart();
                self.store.append_events(&thread.events).await?;
                self.store.save_thread(&thread).await?;
                recovered.push(thread.id);
            }
        }

        Ok(recovered)
    }
}

const INTERRUPTED_TURN_ERROR: &str =
    "The turn was interrupted before it finished. Please send your request again.";
const RECOVERED_FAILURE_ERROR: &str = "The turn failed before it finished. Please try again.";
const ORPHANED_JOIN_REASON: &str = "engine task absent when its outcome was joined";

fn running_thread_is_live(running: &RunningThread) -> bool {
    !running.finished.load(Ordering::Acquire)
}

fn last_assistant_response(thread: &Thread) -> Option<String> {
    thread
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant)
        .map(|message| message.content.clone())
}

fn terminal_failure_reason(thread: &Thread) -> Option<String> {
    thread
        .events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            EventKind::StateChanged {
                to: ThreadState::Failed,
                reason,
                ..
            } => reason.clone(),
            _ => None,
        })
}

fn is_resolved_call_message(message: &ThreadMessage, call_id: &str) -> bool {
    if message.role == MessageRole::ActionResult
        && message.action_call_id.as_deref() == Some(call_id)
    {
        return true;
    }

    message.role == MessageRole::Assistant
        && message
            .action_calls
            .as_ref()
            .is_some_and(|calls| calls.iter().any(|call| call.id == call_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::llm::{LlmCallConfig, LlmOutput, LlmStream, LlmStreamChunk};
    use crate::types::capability::{ActionDef, Capability, CapabilityLease, EffectType};
    use crate::types::event::{EventKind, ThreadEvent};
    use crate::types::memory::{DocId, MemoryDoc};
    use crate::types::message::MessageRole;
    use crate::types::project::Project;
    use crate::types::step::{ActionResult, LlmResponse, Step, StepId, TokenUsage};
    use crate::types::thread::ThreadState;
    use futures::{Stream, StreamExt};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::sync::Notify;

    #[test]
    fn waiting_checkpoint_reset_preserves_failure_recovery_state() {
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            INITIAL_PERSISTED_STATE_METADATA_KEY.into(),
            serde_json::json!({"trigger_payload": {"issue": 42}}),
        );
        metadata.insert(
            RUNTIME_CHECKPOINT_METADATA_KEY.into(),
            serde_json::json!({
                "persisted_state": {
                    "_failure_recovery": {
                        "schema_version": 1,
                        "terminal_attempted": ["no_progress"],
                        "active_terminal": "no_progress",
                        "gate_paused": true
                    }
                }
            }),
        );

        clear_waiting_checkpoint_preserving_recovery(&mut metadata);

        assert!(metadata.get(RUNTIME_CHECKPOINT_METADATA_KEY).is_none());
        let metadata = serde_json::Value::Object(metadata);
        assert_eq!(
            metadata.pointer(&format!(
                "/{INITIAL_PERSISTED_STATE_METADATA_KEY}/{RECOVERY_STATE_KEY}/active_terminal"
            )),
            Some(&serde_json::json!("no_progress"))
        );
        assert_eq!(
            metadata.pointer(&format!(
                "/{INITIAL_PERSISTED_STATE_METADATA_KEY}/trigger_payload/issue"
            )),
            Some(&serde_json::json!(42))
        );
    }

    // ── Mocks ───────────────────────────────────────────────

    struct MockLlm {
        responses: Mutex<Vec<LlmOutput>>,
    }

    impl MockLlm {
        fn text(msg: &str) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(vec![LlmOutput {
                    response: LlmResponse::Text(msg.into()),
                    usage: TokenUsage::default(),
                    finish_reason: "stop".to_string(),
                }]),
            })
        }
    }

    #[async_trait::async_trait]
    impl LlmBackend for MockLlm {
        async fn complete(
            &self,
            _: &[crate::types::message::ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmOutput, EngineError> {
            let mut r = self.responses.lock().unwrap();
            if r.is_empty() {
                Ok(LlmOutput {
                    response: LlmResponse::Text("done".into()),
                    usage: TokenUsage::default(),
                    finish_reason: "stop".to_string(),
                })
            } else {
                Ok(r.remove(0))
            }
        }

        fn model_name(&self) -> &str {
            "mock"
        }
    }

    struct ControlledLlm {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for ControlledLlm {
        async fn complete(
            &self,
            _: &[crate::types::message::ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmOutput, EngineError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(LlmOutput {
                response: LlmResponse::Text("FINAL(\"done\")".into()),
                usage: TokenUsage::default(),
                finish_reason: "stop".to_string(),
            })
        }

        fn model_name(&self) -> &str {
            "controlled"
        }
    }

    struct MockEffects;

    #[async_trait::async_trait]
    impl EffectExecutor for MockEffects {
        async fn execute_action(
            &self,
            _: &str,
            _: serde_json::Value,
            _: &CapabilityLease,
            _: &crate::traits::effect::ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            Ok(ActionResult {
                call_id: String::new(),
                action_name: String::new(),
                output: serde_json::json!({}),
                is_error: false,
                duration: Duration::from_millis(1),
            })
        }

        async fn available_actions(
            &self,
            _: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![])
        }
    }

    struct ListingEffects;

    #[async_trait::async_trait]
    impl EffectExecutor for ListingEffects {
        async fn execute_action(
            &self,
            _: &str,
            _: serde_json::Value,
            _: &CapabilityLease,
            _: &crate::traits::effect::ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            Ok(ActionResult {
                call_id: String::new(),
                action_name: String::new(),
                output: serde_json::json!({}),
                is_error: false,
                duration: Duration::from_millis(1),
            })
        }

        async fn available_actions(
            &self,
            _: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![ActionDef {
                name: "resumed_tool".into(),
                description: "resumed tool".into(),
                parameters_schema: serde_json::json!({}),
                effects: vec![EffectType::ReadLocal],
                requires_approval: false,
            }])
        }
    }

    struct MockStore {
        threads: RwLock<HashMap<ThreadId, Thread>>,
        events: RwLock<HashMap<ThreadId, Vec<ThreadEvent>>>,
        revoked_leases: RwLock<Vec<LeaseId>>,
        fail_next_thread_save: AtomicBool,
    }

    impl MockStore {
        fn new() -> Self {
            Self {
                threads: RwLock::new(HashMap::new()),
                events: RwLock::new(HashMap::new()),
                revoked_leases: RwLock::new(Vec::new()),
                fail_next_thread_save: AtomicBool::new(false),
            }
        }
    }

    #[async_trait::async_trait]
    impl Store for MockStore {
        async fn save_thread(&self, thread: &Thread) -> Result<(), EngineError> {
            if self.fail_next_thread_save.swap(false, Ordering::SeqCst) {
                return Err(EngineError::Store {
                    reason: "injected thread save failure".into(),
                });
            }
            self.threads.write().await.insert(thread.id, thread.clone());
            Ok(())
        }
        async fn load_thread(&self, id: ThreadId) -> Result<Option<Thread>, EngineError> {
            Ok(self.threads.read().await.get(&id).cloned())
        }
        async fn list_threads(
            &self,
            project_id: ProjectId,
            user_id: &str,
        ) -> Result<Vec<Thread>, EngineError> {
            Ok(self
                .threads
                .read()
                .await
                .values()
                .filter(|thread| thread.project_id == project_id && thread.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn list_all_threads(
            &self,
            project_id: ProjectId,
        ) -> Result<Vec<Thread>, EngineError> {
            Ok(self
                .threads
                .read()
                .await
                .values()
                .filter(|thread| thread.project_id == project_id)
                .cloned()
                .collect())
        }
        async fn list_all_threads_global(&self) -> Result<Vec<Thread>, EngineError> {
            Ok(self.threads.read().await.values().cloned().collect())
        }
        async fn update_thread_state(
            &self,
            _: ThreadId,
            _: ThreadState,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn save_step(&self, _: &Step) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_steps(&self, _: ThreadId) -> Result<Vec<Step>, EngineError> {
            Ok(vec![])
        }
        async fn append_events(&self, events: &[ThreadEvent]) -> Result<(), EngineError> {
            let mut stored = self.events.write().await;
            for event in events {
                stored
                    .entry(event.thread_id)
                    .or_default()
                    .push(event.clone());
            }
            Ok(())
        }
        async fn load_events(&self, thread_id: ThreadId) -> Result<Vec<ThreadEvent>, EngineError> {
            Ok(self
                .events
                .read()
                .await
                .get(&thread_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn save_project(&self, _: &Project) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_project(&self, _: ProjectId) -> Result<Option<Project>, EngineError> {
            Ok(None)
        }
        async fn save_memory_doc(&self, _: &MemoryDoc) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_memory_doc(&self, _: DocId) -> Result<Option<MemoryDoc>, EngineError> {
            Ok(None)
        }
        async fn list_memory_docs(
            &self,
            _: ProjectId,
            _: &str,
        ) -> Result<Vec<MemoryDoc>, EngineError> {
            Ok(vec![])
        }
        async fn save_lease(&self, _: &CapabilityLease) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_active_leases(
            &self,
            _: ThreadId,
        ) -> Result<Vec<CapabilityLease>, EngineError> {
            Ok(vec![])
        }
        async fn revoke_lease(
            &self,
            lease_id: crate::types::capability::LeaseId,
            _: &str,
        ) -> Result<(), EngineError> {
            self.revoked_leases.write().await.push(lease_id);
            Ok(())
        }
        async fn save_mission(
            &self,
            _: &crate::types::mission::Mission,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_mission(
            &self,
            _: crate::types::mission::MissionId,
        ) -> Result<Option<crate::types::mission::Mission>, EngineError> {
            Ok(None)
        }
        async fn list_missions(
            &self,
            _: ProjectId,
            _: &str,
        ) -> Result<Vec<crate::types::mission::Mission>, EngineError> {
            Ok(vec![])
        }
        async fn update_mission_status(
            &self,
            _: crate::types::mission::MissionId,
            _: crate::types::mission::MissionStatus,
        ) -> Result<(), EngineError> {
            Ok(())
        }
    }

    fn make_manager(llm: Arc<dyn LlmBackend>) -> ThreadManager {
        let mut caps = CapabilityRegistry::new();
        caps.register(Capability {
            name: "test".into(),
            description: "Test capability".into(),
            actions: vec![ActionDef {
                name: "test_tool".into(),
                description: "Test".into(),
                parameters_schema: serde_json::json!({}),
                effects: vec![EffectType::ReadLocal],
                requires_approval: false,
            }],
            knowledge: vec![],
            policies: vec![],
        });

        ThreadManager::new(
            llm,
            Arc::new(MockEffects),
            Arc::new(MockStore::new()),
            Arc::new(caps),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        )
    }

    fn make_manager_with_store(llm: Arc<dyn LlmBackend>, store: Arc<MockStore>) -> ThreadManager {
        let mut caps = CapabilityRegistry::new();
        caps.register(Capability {
            name: "test".into(),
            description: "Test capability".into(),
            actions: vec![ActionDef {
                name: "test_tool".into(),
                description: "Test".into(),
                parameters_schema: serde_json::json!({}),
                effects: vec![EffectType::ReadLocal],
                requires_approval: false,
            }],
            knowledge: vec![],
            policies: vec![],
        });

        ThreadManager::new(
            llm,
            Arc::new(MockEffects),
            store,
            Arc::new(caps),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        )
    }

    // ── Tests ───────────────────────────────────────────────

    #[test]
    fn preamble_selection_follows_the_thread_shared_flag() {
        // WI#940: the room preamble must be the group variant, and a shared
        // thread must never fall back to the direct (MEMORY/profile) one when
        // the host supplied a group variant.
        let mut mgr = make_manager(MockLlm::text("unused"));
        mgr.set_identity_preamble(Some("DIRECT MEMORY PROFILE".into()));
        mgr.set_identity_preamble_group(Some("GROUP IDENTITY ONLY".into()));

        assert_eq!(mgr.preamble_for(true), Some(("GROUP IDENTITY ONLY", true)));
        assert_eq!(
            mgr.preamble_for(false),
            Some(("DIRECT MEMORY PROFILE", false))
        );
    }

    #[test]
    fn shared_preamble_does_not_fall_back_to_direct_when_host_omits_group_variant() {
        // WI#951: the engine and host ship together, so there is no older-host
        // compatibility reason to expose the direct preamble in a room.
        let mut mgr = make_manager(MockLlm::text("unused"));
        mgr.set_identity_preamble(Some("DIRECT".into()));

        assert_eq!(mgr.preamble_for(true), None);
        assert_eq!(mgr.preamble_for(false), Some(("DIRECT", false)));

        mgr.set_identity_preamble_group(Some("GROUP".into()));
        assert_eq!(mgr.preamble_for(true), Some(("GROUP", true)));
        assert_eq!(mgr.preamble_for(false), Some(("DIRECT", false)));
    }

    #[tokio::test]
    async fn finalize_waiting_thread_as_stopped_persists_terminal_state() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "waiting",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Waiting, None).unwrap();
        thread.metadata[RUNTIME_CHECKPOINT_METADATA_KEY] = serde_json::json!({"step": 1});
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();

        mgr.finalize_waiting_thread_as_stopped(thread_id, "user")
            .await
            .unwrap();

        let saved = store.load_thread(thread_id).await.unwrap().unwrap();
        // WI#302: an externally stopped thread persists Failed("execution
        // stopped") — terminal, but not a success record.
        assert_eq!(saved.state, ThreadState::Failed);
        assert!(saved.completed_at.is_none());
        assert!(
            saved
                .metadata
                .get(RUNTIME_CHECKPOINT_METADATA_KEY)
                .is_none()
        );
        assert!(!mgr.is_running(thread_id).await);
    }

    #[tokio::test]
    async fn resolving_window_tracks_cancellation() {
        let mgr = make_manager(MockLlm::text("done"));
        let tid = ThreadId::new();
        assert!(!mgr.is_resolving(tid).await);
        let token = mgr.begin_resolving(tid).await;
        assert!(mgr.is_resolving(tid).await);
        assert!(!token.is_cancelled());
        assert!(mgr.cancel_resolving(tid).await);
        assert!(token.is_cancelled());
        mgr.end_resolving(tid).await;
        assert!(!mgr.is_resolving(tid).await);
        assert!(!mgr.cancel_resolving(tid).await);
    }

    #[tokio::test]
    async fn inject_message_rejects_thread_after_stop_requested() {
        let mgr = make_manager(MockLlm::text("done"));
        let thread_id = ThreadId::new();
        let run_started_at = chrono::Utc::now();
        let (signal_tx, _signal_rx) = messaging::signal_channel(1);
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let handle = tokio::spawn(async {
            std::future::pending::<Result<ThreadOutcome, EngineError>>().await
        });
        let (completion, finished) = shared_completion(
            thread_id,
            run_started_at,
            handle,
            Arc::clone(&mgr.completed),
            Arc::clone(&mgr.running),
        );
        mgr.running.write().await.insert(
            thread_id,
            RunningThread {
                signal_tx,
                cancellation,
                run_started_at,
                completion,
                finished,
            },
        );

        let result = mgr
            .inject_message_system(thread_id, ThreadMessage::user("steer"))
            .await;
        assert!(matches!(result, Err(EngineError::ThreadNotFound(id)) if id == thread_id));
    }

    #[tokio::test]
    async fn inject_message_reports_closed_signal_channel() {
        let mgr = make_manager(MockLlm::text("done"));
        let thread_id = ThreadId::new();
        let run_started_at = chrono::Utc::now();
        let (signal_tx, signal_rx) = messaging::signal_channel(1);
        drop(signal_rx);
        let handle = tokio::spawn(async {
            std::future::pending::<Result<ThreadOutcome, EngineError>>().await
        });
        let (completion, finished) = shared_completion(
            thread_id,
            run_started_at,
            handle,
            Arc::clone(&mgr.completed),
            Arc::clone(&mgr.running),
        );
        mgr.running.write().await.insert(
            thread_id,
            RunningThread {
                signal_tx,
                cancellation: CancellationToken::new(),
                run_started_at,
                completion,
                finished,
            },
        );

        let result = mgr
            .inject_message_system(thread_id, ThreadMessage::user("steer"))
            .await;
        assert!(matches!(result, Err(EngineError::ThreadNotFound(id)) if id == thread_id));
    }

    #[tokio::test]
    async fn panicked_run_is_not_reported_live_or_stoppable() {
        let mgr = make_manager(MockLlm::text("done"));
        let thread_id = ThreadId::new();
        let run_started_at = chrono::Utc::now();
        let (signal_tx, _signal_rx) = messaging::signal_channel(1);
        let handle: tokio::task::JoinHandle<Result<ThreadOutcome, EngineError>> =
            tokio::spawn(async { panic!("test panic") });
        let mut running = mgr.running.write().await;
        let (completion, finished) = shared_completion(
            thread_id,
            run_started_at,
            handle,
            Arc::clone(&mgr.completed),
            Arc::clone(&mgr.running),
        );
        running.insert(
            thread_id,
            RunningThread {
                signal_tx,
                cancellation: CancellationToken::new(),
                run_started_at,
                completion,
                finished,
            },
        );
        drop(running);

        tokio::time::timeout(Duration::from_secs(1), async {
            while mgr.is_run_running(thread_id, run_started_at).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!mgr.running.read().await.contains_key(&thread_id));
        assert!(matches!(
            mgr.request_stop(thread_id).await,
            Err(EngineError::ThreadNotFound(seen)) if seen == thread_id
        ));
    }

    #[tokio::test]
    async fn task_error_outcome_is_claimable() {
        let mgr = make_manager(MockLlm::text("done"));
        let thread_id = ThreadId::new();
        let run_started_at = chrono::Utc::now();
        let (signal_tx, _signal_rx) = messaging::signal_channel(1);
        let handle: tokio::task::JoinHandle<Result<ThreadOutcome, EngineError>> =
            tokio::spawn(async {
                Err(EngineError::Store {
                    reason: "injected task error".into(),
                })
            });
        let mut running = mgr.running.write().await;
        let (completion, finished) = shared_completion(
            thread_id,
            run_started_at,
            handle,
            Arc::clone(&mgr.completed),
            Arc::clone(&mgr.running),
        );
        running.insert(
            thread_id,
            RunningThread {
                signal_tx,
                cancellation: CancellationToken::new(),
                run_started_at,
                completion,
                finished,
            },
        );
        drop(running);

        let outcome = mgr
            .join_thread_for_run(thread_id, run_started_at)
            .await
            .unwrap();
        assert!(matches!(outcome, ThreadOutcome::Failed { .. }));
        assert!(!mgr.running.read().await.contains_key(&thread_id));
        assert!(mgr.claim_thread_completion(thread_id, run_started_at).await);
        assert!(!mgr.claim_thread_completion(thread_id, run_started_at).await);
    }

    #[tokio::test]
    async fn spawn_refuses_a_preferred_thread_id_owned_by_another_user() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"ok\")"), Arc::clone(&store));
        let project = ProjectId::new();

        let mut victim = Thread::new(
            "victim goal",
            ThreadType::Foreground,
            project,
            "victim",
            ThreadConfig::default(),
        );
        victim.state = ThreadState::Done;
        let victim_id = victim.id;
        victim.add_message(ThreadMessage::user("victim private question"));
        store.save_thread(&victim).await.unwrap();
        let before = serde_json::to_value(store.load_thread(victim_id).await.unwrap().unwrap())
            .expect("serialize victim thread");

        let error = mgr
            .spawn_thread_with_history_and_message(
                ThreadMessage::user("attacker message"),
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "attacker",
                Vec::new(),
                Some(victim_id),
                None,
            )
            .await
            .expect_err("a foreign preferred thread id must be refused");
        match error {
            EngineError::AccessDenied { user_id, entity } => {
                assert_eq!(user_id, "attacker");
                assert!(
                    entity.contains(&victim_id.to_string()),
                    "the refusal names the collided thread: {entity}"
                );
            }
            other => panic!("expected AccessDenied, got {other:?}"),
        }

        let after = serde_json::to_value(store.load_thread(victim_id).await.unwrap().unwrap())
            .expect("serialize victim thread");
        assert_eq!(after, before, "the victim's thread record is untouched");
        assert!(
            !mgr.is_running(victim_id).await,
            "no live thread was registered under the victim's id"
        );
    }

    #[tokio::test]
    async fn spawn_adopts_a_preferred_thread_id_the_caller_owns() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"ok\")"), Arc::clone(&store));
        let project = ProjectId::new();

        // The gateway reuses one UI thread id across turns, so overwriting the
        // caller's own previous record must keep working.
        let mut mine = Thread::new(
            "earlier goal",
            ThreadType::Foreground,
            project,
            "alice",
            ThreadConfig::default(),
        );
        mine.state = ThreadState::Done;
        let id = mine.id;
        store.save_thread(&mine).await.unwrap();

        let tid = mgr
            .spawn_thread_with_history_and_message(
                ThreadMessage::user("next turn"),
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "alice",
                Vec::new(),
                Some(id),
                None,
            )
            .await
            .expect("owning the preferred id allows adoption");
        assert_eq!(tid, id);
        assert_eq!(
            store.load_thread(id).await.unwrap().unwrap().user_id,
            "alice"
        );
        let _ = mgr.join_thread(tid).await;
    }

    #[tokio::test]
    async fn spawn_adopts_an_unused_preferred_thread_id() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"ok\")"), Arc::clone(&store));
        let preferred = ThreadId::new();

        let tid = mgr
            .spawn_thread_with_history_and_message(
                ThreadMessage::user("fresh"),
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "alice",
                Vec::new(),
                Some(preferred),
                None,
            )
            .await
            .expect("a free preferred id is adopted");
        assert_eq!(tid, preferred);
        let _ = mgr.join_thread(tid).await;
    }

    #[tokio::test]
    async fn spawn_and_join() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"Hello!\")"), Arc::clone(&store));
        let project = ProjectId::new();
        let mut events = mgr.subscribe_events();

        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        let outcome = mgr.join_thread(tid).await.unwrap();
        assert!(matches!(outcome, ThreadOutcome::Completed { response: Some(r) } if r == "Hello!"));
        assert!(mgr.leases.active_for_thread(tid).await.is_empty());

        let terminal_event = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events
                    .recv()
                    .await
                    .expect("event channel should remain open");
                if matches!(
                    event.kind,
                    EventKind::StateChanged {
                        to: ThreadState::Done,
                        ..
                    }
                ) {
                    break event;
                }
            }
        })
        .await
        .expect("terminal event should be broadcast");
        let stored = store
            .load_thread(terminal_event.thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, ThreadState::Done);
    }

    #[tokio::test]
    async fn spawn_leases_live_executor_actions_missing_from_registry() {
        let store = Arc::new(MockStore::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let manager = ThreadManager::new(
            Arc::new(ControlledLlm {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            Arc::new(ListingEffects),
            Arc::clone(&store) as Arc<dyn Store>,
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        );

        let thread_id = manager
            .spawn_thread(
                "use recovered tool",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("thread should start");

        let lease = manager
            .leases
            .find_lease_for_action(thread_id, "resumed_tool")
            .await;
        assert!(
            lease.is_some(),
            "model-advertised live tool must be leaseable"
        );

        release.notify_one();
        manager.join_thread(thread_id).await.unwrap();
    }

    #[tokio::test]
    async fn spawn_persistence_failure_rolls_back_granted_leases() {
        let store = Arc::new(MockStore::new());
        store.fail_next_thread_save.store(true, Ordering::SeqCst);
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));

        let error = mgr
            .spawn_thread(
                "cannot persist",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("injected thread save failure"));
        assert_eq!(store.revoked_leases.read().await.len(), 1);
    }

    #[tokio::test]
    async fn execution_error_terminalizes_thread_and_revokes_leases() {
        let store = Arc::new(MockStore::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let llm = Arc::new(ControlledLlm {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let mut events = mgr.subscribe_events();
        let thread_id = mgr
            .spawn_thread(
                "fail final persistence",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("LLM should start after initial thread persistence");
        store.fail_next_thread_save.store(true, Ordering::SeqCst);
        release.notify_one();

        let outcome = mgr.join_thread(thread_id).await.unwrap();
        assert!(matches!(outcome, ThreadOutcome::Failed { .. }));
        assert!(mgr.leases.active_for_thread(thread_id).await.is_empty());

        let terminal_event = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events
                    .recv()
                    .await
                    .expect("event channel should remain open");
                if matches!(
                    event.kind,
                    EventKind::StateChanged {
                        to: ThreadState::Failed,
                        ..
                    }
                ) {
                    break event;
                }
            }
        })
        .await
        .expect("failed terminal event should be broadcast");
        let stored = store
            .load_thread(terminal_event.thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, ThreadState::Failed);
    }

    #[tokio::test]
    async fn concurrent_resume_starts_only_one_execution() {
        let store = Arc::new(MockStore::new());
        let mut thread = Thread::new(
            "resume once",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Waiting, None).unwrap();
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mgr = make_manager_with_store(
            Arc::new(ControlledLlm {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            Arc::clone(&store),
        );

        let (first, second) = tokio::join!(
            mgr.resume_thread(thread_id, "user", None, None, None),
            mgr.resume_thread(thread_id, "user", None, None, None)
        );

        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        assert!(
            matches!(first, Err(EngineError::Thread(crate::types::error::ThreadError::AlreadyRunning(id))) if id == thread_id)
                || matches!(second, Err(EngineError::Thread(crate::types::error::ThreadError::AlreadyRunning(id))) if id == thread_id)
        );
        release.notify_one();
        mgr.join_thread(thread_id).await.unwrap();
    }

    #[tokio::test]
    async fn resume_persistence_failure_rolls_back_leases_without_broadcasting_approval() {
        let store = Arc::new(MockStore::new());
        let mut thread = Thread::new(
            "resume failure",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Waiting, None).unwrap();
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mgr = ThreadManager::new(
            MockLlm::text("unused"),
            Arc::new(ListingEffects),
            Arc::clone(&store) as Arc<dyn Store>,
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        );
        let mut events = mgr.subscribe_events();
        store.fail_next_thread_save.store(true, Ordering::SeqCst);

        let error = mgr
            .resume_thread(thread_id, "user", None, Some(("call-1".into(), true)), None)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("injected thread save failure"));
        assert!(mgr.leases.active_for_thread(thread_id).await.is_empty());
        assert_eq!(store.revoked_leases.read().await.len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "unpersisted approval must not be broadcast"
        );
    }

    #[tokio::test]
    async fn terminal_done_event_is_broadcast() {
        let mgr = make_manager(MockLlm::text("done"));
        let project = ProjectId::new();
        let mut receiver = mgr.subscribe_events();

        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        // The mission event listener depends on this broadcast: without it,
        // learning missions never fire on thread completion.
        let seen = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = receiver.recv().await.unwrap();
                if event.thread_id == tid
                    && matches!(
                        event.kind,
                        EventKind::StateChanged {
                            to: ThreadState::Done,
                            ..
                        }
                    )
                {
                    break;
                }
            }
        })
        .await;
        assert!(seen.is_ok(), "expected terminal Done broadcast");
        let _ = mgr.join_thread(tid).await;
    }

    #[tokio::test]
    async fn leases_revoked_on_terminal_transition() {
        let store = Arc::new(MockStore::new());
        let leases = Arc::new(LeaseManager::new());
        let mut caps = CapabilityRegistry::new();
        caps.register(Capability {
            name: "test".into(),
            description: "Test capability".into(),
            actions: vec![ActionDef {
                name: "test_tool".into(),
                description: "Test".into(),
                parameters_schema: serde_json::json!({}),
                effects: vec![EffectType::ReadLocal],
                requires_approval: false,
            }],
            knowledge: vec![],
            policies: vec![],
        });
        let mgr = ThreadManager::new(
            MockLlm::text("done"),
            Arc::new(MockEffects),
            Arc::clone(&store) as Arc<dyn Store>,
            Arc::new(caps),
            Arc::clone(&leases),
            Arc::new(PolicyEngine::new()),
        );

        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        let outcome = mgr.join_thread(tid).await.unwrap();
        assert!(matches!(outcome, ThreadOutcome::Completed { .. }));

        // Leases were granted at spawn (recorded on the thread) and must all be
        // revoked once the thread is terminal — no permanent-lease leak.
        let saved = store.load_thread(tid).await.unwrap().unwrap();
        assert!(
            !saved.capability_leases.is_empty(),
            "thread should have recorded granted leases"
        );
        assert!(
            leases.active_for_thread(tid).await.is_empty(),
            "terminal thread must hold no active leases"
        );
    }

    #[tokio::test]
    async fn spawn_with_initial_state_seeds_runtime_checkpoint() {
        // Blocks inside complete() until released, so the thread cannot reach
        // the terminal cleanup (which consumes the checkpoint) mid-assertion.
        struct BlockingLlm {
            release: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl LlmBackend for BlockingLlm {
            async fn complete(
                &self,
                _: &[crate::types::message::ThreadMessage],
                _: &[ActionDef],
                _: &LlmCallConfig,
            ) -> Result<LlmOutput, EngineError> {
                self.release.notified().await;
                Ok(LlmOutput {
                    response: LlmResponse::Text("FINAL(\"done\")".into()),
                    usage: TokenUsage::default(),
                    finish_reason: "stop".to_string(),
                })
            }

            fn model_name(&self) -> &str {
                "blocking"
            }
        }

        let store = Arc::new(MockStore::new());
        let llm = Arc::new(BlockingLlm {
            release: tokio::sync::Notify::new(),
        });
        let mgr = make_manager_with_store(llm.clone(), Arc::clone(&store));

        let seed = serde_json::json!({"trigger_payload": {"issue": 42}});
        let tid = mgr
            .spawn_thread_with_history(
                "mission goal",
                ThreadType::Mission,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
                Vec::new(),
                None,
                Some(seed.clone()),
            )
            .await
            .unwrap();

        // While the run is blocked, the seed must be visible in the persisted
        // runtime-checkpoint metadata — exactly where
        // `ExecutionLoop::load_runtime_checkpoint` reads it on first run.
        let saved = store.load_thread(tid).await.unwrap().unwrap();
        assert_eq!(
            saved.metadata["runtime_checkpoint"]["persisted_state"],
            seed
        );

        llm.release.notify_one();
        let outcome = mgr.join_thread(tid).await.unwrap();
        assert!(matches!(outcome, ThreadOutcome::Completed { .. }));
    }

    #[tokio::test]
    async fn record_waiting_event_persists_and_broadcasts_once() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("done"), Arc::clone(&store));
        let mut thread = Thread::new(
            "approved action",
            ThreadType::Foreground,
            ProjectId::new(),
            "alice",
            ThreadConfig::default(),
        );
        thread.state = ThreadState::Waiting;
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mut receiver = mgr.subscribe_events();
        mgr.record_waiting_event(
            thread_id,
            "alice",
            EventKind::ActionExecuted {
                step_id: StepId::new(),
                action_name: "ssh".into(),
                call_id: "call-approved".into(),
                duration_ms: 4,
                params_summary: None,
                result_preview: Some("ok".into()),
            },
        )
        .await
        .unwrap();

        let delivered = receiver.recv().await.unwrap();
        let saved = store.load_thread(thread_id).await.unwrap().unwrap();
        assert_eq!(
            saved
                .events
                .iter()
                .filter(|event| event.id == delivered.id)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn record_waiting_event_rejects_wrong_owner_and_non_waiting_thread() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("done"), Arc::clone(&store));
        let mut thread = Thread::new(
            "approved action",
            ThreadType::Foreground,
            ProjectId::new(),
            "alice",
            ThreadConfig::default(),
        );
        thread.state = ThreadState::Waiting;
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let event = || EventKind::ActionExecuted {
            step_id: StepId::new(),
            action_name: "ssh".into(),
            call_id: "call-approved".into(),
            duration_ms: 4,
            params_summary: None,
            result_preview: Some("ok".into()),
        };
        let mut receiver = mgr.subscribe_events();

        let wrong_owner = mgr.record_waiting_event(thread_id, "bob", event()).await;
        assert!(matches!(wrong_owner, Err(EngineError::AccessDenied { .. })));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), receiver.recv())
                .await
                .is_err()
        );

        thread.state = ThreadState::Running;
        store.save_thread(&thread).await.unwrap();
        let wrong_state = mgr.record_waiting_event(thread_id, "alice", event()).await;
        assert!(matches!(wrong_state, Err(EngineError::Store { .. })));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), receiver.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stop_thread_works() {
        // A stop during an active provider stream deterministically yields
        // `Stopped` (not a race against completion or max-iterations).
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let mgr = make_manager(llm);
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        wait_for_delta(&mut events).await;
        mgr.stop_thread(tid, "user").await.unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(tid))
            .await
            .expect("stop should be prompt")
            .expect("thread should join");
        assert!(matches!(outcome, ThreadOutcome::Stopped));
    }

    // ── Join across registry loss and id re-adoption (WI#532/WI#534) ──

    #[tokio::test]
    async fn join_recovers_completed_outcome_after_registry_loss() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"Hello!\")"), Arc::clone(&store));
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        assert!(matches!(
            mgr.join_thread(tid).await.unwrap(),
            ThreadOutcome::Completed { .. }
        ));

        mgr.completed.write().await.clear();
        mgr.running.write().await.clear();
        let recovered = mgr.join_thread(tid).await.unwrap();
        assert!(
            matches!(recovered, ThreadOutcome::Completed { response: Some(ref text) } if text == "Hello!"),
            "got {recovered:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_joiners_share_one_live_outcome() {
        let store = Arc::new(MockStore::new());
        let llm = Arc::new(ControlledLlm {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        });
        let mgr = Arc::new(make_manager_with_store(llm.clone(), store));
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let run = mgr.thread_run_started_at(tid).await.unwrap().unwrap();
        let first = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.join_thread_for_run(tid, run).await }
        });
        let second = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.join_thread_for_run(tid, run).await }
        });

        tokio::time::timeout(Duration::from_secs(5), llm.entered.notified())
            .await
            .unwrap();
        llm.release.notify_one();
        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        for outcome in [first, second] {
            assert!(
                matches!(outcome, ThreadOutcome::Completed { response: Some(ref text) } if text == "done"),
                "got {outcome:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn joined_outcomes_expire_after_retention() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("FINAL(\"done\")"), store);
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let run = mgr.thread_run_started_at(tid).await.unwrap().unwrap();
        mgr.join_thread_for_run(tid, run).await.unwrap();
        assert!(mgr.completed_outcome(tid, run).await.is_some());

        tokio::time::advance(COMPLETED_OUTCOME_RETENTION + Duration::from_secs(1)).await;
        assert!(mgr.completed_outcome(tid, run).await.is_none());
        assert!(mgr.completed.read().await.is_empty());
    }

    #[tokio::test]
    async fn dropped_live_join_keeps_the_run_addressable() {
        let llm = Arc::new(ControlledLlm {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        });
        let mgr = Arc::new(make_manager_with_store(
            llm.clone(),
            Arc::new(MockStore::new()),
        ));
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let run = mgr.thread_run_started_at(tid).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), llm.entered.notified())
            .await
            .unwrap();
        let join = tokio::spawn({
            let mgr = Arc::clone(&mgr);
            async move { mgr.join_thread_for_run(tid, run).await }
        });
        tokio::task::yield_now().await;
        join.abort();
        let _ = join.await;

        assert!(mgr.is_run_running(tid, run).await);
        let current =
            tokio::time::timeout(Duration::from_millis(100), mgr.thread_run_started_at(tid))
                .await
                .expect("a dropped join must not hold the lifecycle lock")
                .unwrap();
        assert_eq!(current, Some(run));
        llm.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), mgr.join_thread_for_run(tid, run))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn completion_claim_is_single_consumer_per_run() {
        let mgr = make_manager(MockLlm::text("FINAL(\"done\")"));
        let tid = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                ProjectId::new(),
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let run = mgr.thread_run_started_at(tid).await.unwrap().unwrap();
        mgr.join_thread_for_run(tid, run).await.unwrap();
        assert!(mgr.claim_thread_completion(tid, run).await);
        assert!(!mgr.claim_thread_completion(tid, run).await);
    }

    #[tokio::test]
    async fn completed_record_without_assistant_recovers_an_empty_response() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "empty",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Completed, None).unwrap();
        thread.transition_to(ThreadState::Done, None).unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let outcome = mgr.join_thread(id).await.unwrap();
        assert!(
            matches!(outcome, ThreadOutcome::Completed { response: Some(ref text) } if text.is_empty())
        );
    }

    #[tokio::test]
    async fn spawn_refuses_readoption_while_the_previous_run_is_live() {
        let llm = Arc::new(ControlledLlm {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm.clone(), Arc::clone(&store));
        let project = ProjectId::new();
        let id = ThreadId::new();
        mgr.spawn_thread_with_history_and_message(
            ThreadMessage::user("first"),
            ThreadType::Foreground,
            project,
            ThreadConfig::default(),
            None,
            "user",
            Vec::new(),
            Some(id),
            None,
        )
        .await
        .unwrap();
        let first_run = mgr.thread_run_started_at(id).await.unwrap().unwrap();

        let error = mgr
            .spawn_thread_with_history_and_message(
                ThreadMessage::user("second"),
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
                Vec::new(),
                Some(id),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Thread(crate::types::error::ThreadError::AlreadyRunning(seen)) if seen == id
        ));
        let stored = store.load_thread(id).await.unwrap().unwrap();
        assert_eq!(stored.created_at, first_run);
        llm.release.notify_one();
        mgr.join_thread_for_run(id, first_run).await.unwrap();
    }

    #[tokio::test]
    async fn join_recovers_failure_without_raw_engine_reason() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "failed",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread
            .transition_to(
                ThreadState::Failed,
                Some("private store path and uuid".into()),
            )
            .unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let outcome = mgr.join_thread(id).await.unwrap();
        assert!(
            matches!(outcome, ThreadOutcome::Failed { ref error, .. } if error == RECOVERED_FAILURE_ERROR),
            "got {outcome:?}"
        );
        let ThreadOutcome::Failed { error, .. } = outcome else {
            unreachable!()
        };
        assert!(!error.contains("private store path"));
    }

    #[tokio::test]
    async fn join_recovers_a_host_stop_as_stopped() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "stopped",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread
            .transition_to(
                ThreadState::Failed,
                Some(crate::types::thread::EXECUTION_STOPPED_REASON.into()),
            )
            .unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();
        assert!(matches!(
            mgr.join_thread(id).await.unwrap(),
            ThreadOutcome::Stopped
        ));
    }

    #[tokio::test]
    async fn join_never_fails_a_gate_paused_thread() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "waiting",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Waiting, None).unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let error = mgr.join_thread(id).await.unwrap_err();
        assert!(matches!(
            error,
            EngineError::Thread(crate::types::error::ThreadError::Waiting(seen)) if seen == id
        ));
        assert_eq!(
            store.load_thread(id).await.unwrap().unwrap().state,
            ThreadState::Waiting
        );
    }

    #[tokio::test]
    async fn join_finalizes_an_orphan_and_replays_the_same_outcome() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "orphan",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();

        let first = mgr.join_thread(id).await.unwrap();
        assert!(matches!(first, ThreadOutcome::Failed { .. }));
        assert_eq!(
            store.load_thread(id).await.unwrap().unwrap().state,
            ThreadState::Failed
        );
        let second = mgr.join_thread(id).await.unwrap();
        assert_eq!(format!("{first:?}"), format!("{second:?}"));

        mgr.completed.write().await.clear();
        let recovered = mgr.join_thread(id).await.unwrap();
        assert!(matches!(recovered, ThreadOutcome::Failed { .. }));
        let saved = store.load_thread(id).await.unwrap().unwrap();
        assert!(!crate::types::thread::is_host_stop_reason(
            terminal_failure_reason(&saved).as_deref()
        ));
    }

    #[tokio::test]
    async fn join_leaves_a_resumable_suspended_thread_untouched() {
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::clone(&store));
        let mut thread = Thread::new(
            "suspended",
            ThreadType::Foreground,
            ProjectId::new(),
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.transition_to(ThreadState::Suspended, None).unwrap();
        let id = thread.id;
        store.save_thread(&thread).await.unwrap();

        assert!(matches!(
            mgr.join_thread(id).await.unwrap(),
            ThreadOutcome::Failed { .. }
        ));
        assert_eq!(
            store.load_thread(id).await.unwrap().unwrap().state,
            ThreadState::Suspended
        );
    }

    #[tokio::test]
    async fn join_of_an_unknown_thread_is_still_thread_not_found() {
        let mgr = make_manager_with_store(MockLlm::text("unused"), Arc::new(MockStore::new()));
        let id = ThreadId::new();
        assert!(matches!(
            mgr.join_thread(id).await,
            Err(EngineError::ThreadNotFound(seen)) if seen == id
        ));
    }

    #[tokio::test]
    async fn stale_waiter_cannot_consume_or_finalize_a_readopted_run() {
        let store = Arc::new(MockStore::new());
        let llm = Arc::new(ControlledLlm {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        });
        let mgr = make_manager_with_store(llm.clone(), Arc::clone(&store));
        let project = ProjectId::new();
        let mut previous = Thread::new(
            "previous",
            ThreadType::Foreground,
            project,
            "user",
            ThreadConfig::default(),
        );
        previous.transition_to(ThreadState::Running, None).unwrap();
        previous
            .transition_to(ThreadState::Completed, None)
            .unwrap();
        previous.transition_to(ThreadState::Done, None).unwrap();
        previous.add_message(ThreadMessage::assistant("old"));
        let id = previous.id;
        let old_run = previous.created_at;
        store.save_thread(&previous).await.unwrap();

        let adopted = mgr
            .spawn_thread_with_history_and_message(
                ThreadMessage::user("next turn"),
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
                Vec::new(),
                Some(id),
                None,
            )
            .await
            .unwrap();
        let new_run = mgr.thread_run_started_at(id).await.unwrap().unwrap();
        assert_eq!(adopted, id);
        assert_ne!(old_run, new_run);

        let error = mgr.join_thread_for_run(id, old_run).await.unwrap_err();
        assert!(matches!(
            error,
            EngineError::ThreadNotFound(seen) if seen == id
        ));
        assert!(mgr.is_run_running(id, new_run).await);
        assert_ne!(
            store.load_thread(id).await.unwrap().unwrap().state,
            ThreadState::Failed,
            "the stale join must not finalize the live new turn"
        );

        llm.release.notify_one();
        let new =
            tokio::time::timeout(Duration::from_secs(5), mgr.join_thread_for_run(id, new_run))
                .await
                .unwrap()
                .unwrap();
        assert!(
            matches!(new, ThreadOutcome::Completed { response: Some(ref text) } if text == "done"),
            "got {new:?}"
        );
    }

    // ── Streaming cancellation mocks ─────────────────────────

    /// Wraps an inner engine stream and records when it is dropped, proving a
    /// stop request drops the active provider stream rather than draining it.
    struct DropProbeStream {
        inner: LlmStream<'static>,
        drop_count: Arc<AtomicUsize>,
    }

    impl Stream for DropProbeStream {
        type Item = Result<LlmStreamChunk, EngineError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.inner.as_mut().poll_next(cx)
        }
    }

    impl Drop for DropProbeStream {
        fn drop(&mut self) {
            self.drop_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Backend whose stream emits one delta then stays pending forever, so a
    /// stop must interrupt an already-open stream. `drop_count` counts every
    /// dropped stream so isolation tests can prove only the target dropped.
    struct PendingStreamLlm {
        opened: Notify,
        drop_count: Arc<AtomicUsize>,
        stream_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmBackend for PendingStreamLlm {
        async fn complete(
            &self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmOutput, EngineError> {
            Err(EngineError::Llm {
                kind: crate::types::error::ModelFailureKind::Internal,
                reason: "blocking completion must not be called".into(),
            })
        }

        async fn complete_stream<'a>(
            &'a self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmStream<'a>, EngineError> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            self.opened.notify_one();
            let inner =
                futures::stream::iter([Ok(LlmStreamChunk::TextDelta("before-cancel".into()))])
                    .chain(futures::stream::pending())
                    .boxed();
            Ok(Box::pin(DropProbeStream {
                inner,
                drop_count: Arc::clone(&self.drop_count),
            }))
        }

        fn model_name(&self) -> &str {
            "pending-stream"
        }
    }

    /// Dropped when the acquisition future is dropped, proving a stop before
    /// response headers cancels `complete_stream().await` itself.
    struct AcquisitionProbe {
        dropped: Arc<AtomicBool>,
    }

    impl Drop for AcquisitionProbe {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// Backend whose `complete_stream` never resolves, so a stop must cancel
    /// the acquisition future before any stream exists.
    struct AcquisitionPendingLlm {
        opened: Arc<Notify>,
        dropped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for AcquisitionPendingLlm {
        async fn complete(
            &self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmOutput, EngineError> {
            Err(EngineError::Llm {
                kind: crate::types::error::ModelFailureKind::Internal,
                reason: "blocking completion must not be called".into(),
            })
        }

        async fn complete_stream<'a>(
            &'a self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmStream<'a>, EngineError> {
            let _probe = AcquisitionProbe {
                dropped: Arc::clone(&self.dropped),
            };
            self.opened.notify_one();
            // Never resolves; the probe drops only when this future is dropped.
            futures::future::pending::<Result<LlmStream<'a>, EngineError>>().await
        }

        fn model_name(&self) -> &str {
            "acquisition-pending"
        }
    }

    // ── WI#276: waiting without hiding the thread from stop requests ──

    fn pending_acquisition_llm() -> (Arc<AcquisitionPendingLlm>, Arc<Notify>) {
        let opened = Arc::new(Notify::new());
        let llm = Arc::new(AcquisitionPendingLlm {
            opened: Arc::clone(&opened),
            dropped: Arc::new(AtomicBool::new(false)),
        });
        (llm, opened)
    }

    async fn spawn_mission_thread(mgr: &ThreadManager) -> ThreadId {
        mgr.spawn_thread(
            "mission goal",
            ThreadType::Mission,
            ProjectId::new(),
            ThreadConfig::default(),
            None,
            "user",
        )
        .await
        .unwrap()
    }

    /// The thread stays registered (and so stoppable) while it is waited on —
    /// `join_thread` took it out of the running set, which is why the mission
    /// watcher's shutdown stop never landed — and on shutdown the stop lands
    /// and the real `Stopped` outcome comes back.
    #[tokio::test]
    async fn wait_thread_or_stop_keeps_thread_registered_and_stops_on_shutdown() {
        let (llm, opened) = pending_acquisition_llm();
        let mgr = Arc::new(make_manager(llm));
        let tid = spawn_mission_thread(&mgr).await;
        opened.notified().await;

        let shutdown = CancellationToken::new();
        let waiter = {
            let mgr = Arc::clone(&mgr);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                mgr.wait_thread_or_stop(tid, &shutdown, Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            mgr.is_running(tid).await,
            "waiting must not take the handle out of the running set"
        );

        shutdown.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the shutdown stop must land promptly")
            .expect("waiter task")
            .expect("wait result");
        assert!(
            matches!(outcome, Some(ThreadOutcome::Stopped)),
            "{outcome:?}"
        );
        assert!(!mgr.is_running(tid).await);
    }

    #[tokio::test]
    async fn wait_thread_or_stop_returns_the_outcome_of_a_finished_run() {
        let mgr = make_manager(MockLlm::text("done"));
        let tid = spawn_mission_thread(&mgr).await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            mgr.wait_thread_or_stop(tid, &CancellationToken::new(), Duration::from_secs(1)),
        )
        .await
        .expect("run finishes")
        .expect("wait result");
        assert!(
            matches!(outcome, Some(ThreadOutcome::Completed { .. })),
            "{outcome:?}"
        );
    }

    /// A run that has not settled when the grace runs out is not joined: the
    /// waiter reports `None` and leaves the outcome for its owner, so no
    /// caller writes over a still-live thread.
    #[tokio::test]
    async fn wait_thread_or_stop_does_not_join_an_unsettled_run() {
        let (llm, opened) = pending_acquisition_llm();
        let mgr = make_manager(llm);
        let tid = spawn_mission_thread(&mgr).await;
        opened.notified().await;

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let outcome = mgr
            .wait_thread_or_stop(tid, &shutdown, Duration::ZERO)
            .await
            .expect("wait result");
        assert!(outcome.is_none(), "{outcome:?}");

        // Waiting never removes the live handle, so the stop request still
        // lands and the outcome remains available to every joiner.
        let stopped = tokio::time::timeout(Duration::from_secs(2), mgr.join_thread(tid))
            .await
            .expect("the stop request still lands")
            .expect("outcome left for the owner");
        assert!(matches!(stopped, ThreadOutcome::Stopped), "{stopped:?}");
    }

    #[tokio::test]
    async fn stop_during_llm_stream_is_prompt_and_drops_stream() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();

        let thread_id = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        // Wait for the first streamed delta so the stream is provably active.
        let wait_delta = async {
            while let Ok(event) = events.recv().await {
                if let EventKind::ResponseDelta { content } = &event.kind
                    && content == "before-cancel"
                {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(1), wait_delta)
            .await
            .expect("stream should emit a delta before stop");

        mgr.stop_thread(thread_id, "user").await.unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(thread_id))
            .await
            .expect("cancelled stream should stop promptly")
            .expect("thread should join");

        assert!(matches!(outcome, ThreadOutcome::Stopped));
        assert_eq!(drop_count.load(Ordering::SeqCst), 1);

        let stored = store
            .load_thread(thread_id)
            .await
            .expect("thread lookup should work")
            .expect("thread should be persisted");
        // WI#302: a stopped thread persists Failed("execution stopped"), not
        // Completed/Done — it must not be listed as a success.
        assert_eq!(stored.state, ThreadState::Failed);
        assert_eq!(stored.total_tokens_used, 0);
        assert!(!stored.messages.iter().any(|message| {
            message.role == MessageRole::Assistant && message.content.contains("before-cancel")
        }));
    }

    #[tokio::test]
    async fn stop_during_stream_acquisition_is_prompt_and_drops_future() {
        let dropped = Arc::new(AtomicBool::new(false));
        let opened = Arc::new(Notify::new());
        let llm = Arc::new(AcquisitionPendingLlm {
            opened: Arc::clone(&opened),
            dropped: Arc::clone(&dropped),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();

        let thread_id = mgr
            .spawn_thread(
                "test",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        // Acquisition started but no stream (and therefore no delta) exists yet.
        tokio::time::timeout(Duration::from_secs(1), opened.notified())
            .await
            .expect("stream acquisition should start");

        mgr.stop_thread(thread_id, "user").await.unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(thread_id))
            .await
            .expect("cancelled acquisition should stop promptly")
            .expect("thread should join");

        assert!(matches!(outcome, ThreadOutcome::Stopped));
        assert!(dropped.load(Ordering::SeqCst));

        let mut saw_delta = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event.kind, EventKind::ResponseDelta { .. }) {
                saw_delta = true;
            }
        }
        assert!(
            !saw_delta,
            "no delta should exist before acquisition resolves"
        );

        let stored = store
            .load_thread(thread_id)
            .await
            .expect("thread lookup should work")
            .expect("thread should be persisted");
        // WI#302: a stopped thread persists Failed("execution stopped"), not
        // Completed/Done — it must not be listed as a success.
        assert_eq!(stored.state, ThreadState::Failed);
        assert_eq!(stored.total_tokens_used, 0);
        assert!(
            !stored
                .messages
                .iter()
                .any(|message| message.role == MessageRole::Assistant)
        );
    }

    /// First stream is pending (for the cancelled thread); every later stream
    /// completes with the text "recovered", proving a fresh token runs normally.
    struct PendingThenRecoveredLlm {
        calls: AtomicUsize,
        drop_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for PendingThenRecoveredLlm {
        async fn complete(
            &self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmOutput, EngineError> {
            Err(EngineError::Llm {
                kind: crate::types::error::ModelFailureKind::Internal,
                reason: "blocking completion must not be called".into(),
            })
        }

        async fn complete_stream<'a>(
            &'a self,
            _: &[ThreadMessage],
            _: &[ActionDef],
            _: &LlmCallConfig,
        ) -> Result<LlmStream<'a>, EngineError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                let inner =
                    futures::stream::iter([Ok(LlmStreamChunk::TextDelta("before-cancel".into()))])
                        .chain(futures::stream::pending())
                        .boxed();
                Ok(Box::pin(DropProbeStream {
                    inner,
                    drop_count: Arc::clone(&self.drop_count),
                }))
            } else {
                Ok(futures::stream::iter([
                    Ok(LlmStreamChunk::TextDelta("recovered".into())),
                    Ok(LlmStreamChunk::Done {
                        usage: Some(TokenUsage::default()),
                        finish_reason: "stop".into(),
                    }),
                ])
                .boxed())
            }
        }

        fn model_name(&self) -> &str {
            "pending-then-recovered"
        }
    }

    /// Wait until one `ResponseDelta` is observed, proving a stream is active.
    async fn wait_for_delta(events: &mut tokio::sync::broadcast::Receiver<ThreadEvent>) {
        let fut = async {
            while let Ok(event) = events.recv().await {
                if matches!(event.kind, EventKind::ResponseDelta { .. }) {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .expect("a response delta should arrive");
    }

    /// Wait until `n` `ResponseDelta`s are observed (one per active stream).
    async fn wait_for_deltas(events: &mut tokio::sync::broadcast::Receiver<ThreadEvent>, n: usize) {
        let fut = async {
            let mut seen = 0;
            while let Ok(event) = events.recv().await {
                if matches!(event.kind, EventKind::ResponseDelta { .. }) {
                    seen += 1;
                    if seen >= n {
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), fut)
            .await
            .expect("expected response deltas");
    }

    #[tokio::test]
    async fn stop_only_cancels_the_target_thread() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let mgr = make_manager(llm);
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();
        let first = mgr
            .spawn_thread(
                "a",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let second = mgr
            .spawn_thread(
                "b",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        // Both streams are open.
        wait_for_deltas(&mut events, 2).await;

        mgr.stop_thread(first, "user").await.unwrap();
        let first_outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(first))
            .await
            .expect("target stop should be prompt")
            .expect("thread should join");
        assert!(matches!(first_outcome, ThreadOutcome::Stopped));
        // Only the target's stream dropped; the other is still running.
        assert_eq!(drop_count.load(Ordering::SeqCst), 1);
        assert!(mgr.is_running(second).await);

        // Clean up the second thread so no task is left behind.
        mgr.stop_thread(second, "user").await.unwrap();
        let second_outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(second))
            .await
            .expect("second stop should be prompt")
            .expect("thread should join");
        assert!(matches!(second_outcome, ThreadOutcome::Stopped));
        assert_eq!(drop_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn new_thread_after_cancel_gets_fresh_token() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingThenRecoveredLlm {
            calls: AtomicUsize::new(0),
            drop_count: Arc::clone(&drop_count),
        });
        let mgr = make_manager(llm);
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();
        let cancelled = mgr
            .spawn_thread(
                "first",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        wait_for_delta(&mut events).await;
        mgr.stop_thread(cancelled, "user").await.unwrap();
        let cancelled_outcome =
            tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(cancelled))
                .await
                .expect("stop should be prompt")
                .expect("thread should join");
        assert!(matches!(cancelled_outcome, ThreadOutcome::Stopped));

        // A brand-new thread gets a fresh, non-cancelled token and completes.
        let recovered = mgr
            .spawn_thread(
                "second",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();
        let recovered_outcome =
            tokio::time::timeout(Duration::from_secs(2), mgr.join_thread(recovered))
                .await
                .expect("fresh thread should finish")
                .expect("thread should join");
        assert!(matches!(
            recovered_outcome,
            ThreadOutcome::Completed { response: Some(r) } if r == "recovered"
        ));
    }

    #[tokio::test]
    async fn resumed_thread_gets_fresh_token() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let project = ProjectId::new();

        // Persist a Waiting thread owned by "user".
        let mut thread = Thread::new(
            "resume me",
            ThreadType::Foreground,
            project,
            "user",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread
            .transition_to(ThreadState::Waiting, Some("await input".into()))
            .unwrap();
        let tid = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mut events = mgr.subscribe_events();
        mgr.resume_thread(tid, "user", None, None, None)
            .await
            .unwrap();
        wait_for_delta(&mut events).await;

        mgr.stop_thread(tid, "user").await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(tid))
            .await
            .expect("resumed stop should be prompt")
            .expect("thread should join");
        assert!(matches!(outcome, ThreadOutcome::Stopped));
    }

    #[tokio::test]
    async fn resuming_with_action_result_consumes_action_requirement() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let project = ProjectId::new();

        let config = ThreadConfig {
            require_action_attempt: true,
            ..ThreadConfig::default()
        };
        let mut thread = Thread::new(
            "perform one action",
            ThreadType::Foreground,
            project,
            "user",
            config,
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread
            .transition_to(ThreadState::Waiting, Some("approval".into()))
            .unwrap();
        let tid = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mut events = mgr.subscribe_events();
        mgr.resume_thread(
            tid,
            "user",
            Some(ThreadMessage::action_result(
                "call-http",
                "http",
                "approved output",
            )),
            Some(("call-http".into(), true)),
            Some("call-http".into()),
        )
        .await
        .unwrap();

        let resumed = store.load_thread(tid).await.unwrap().unwrap();
        assert!(
            !resumed.config.require_action_attempt,
            "the approved action result must satisfy the one-shot action requirement"
        );

        wait_for_delta(&mut events).await;
        mgr.stop_thread(tid, "user").await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(tid))
            .await
            .expect("resumed stop should be prompt")
            .expect("thread should join");
        assert!(matches!(outcome, ThreadOutcome::Stopped));
    }

    #[tokio::test]
    async fn wrong_owner_cannot_cancel_stream() {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let llm = Arc::new(PendingStreamLlm {
            opened: Notify::new(),
            drop_count: Arc::clone(&drop_count),
            stream_calls: AtomicUsize::new(0),
        });
        let store = Arc::new(MockStore::new());
        let mgr = make_manager_with_store(llm, Arc::clone(&store));
        let project = ProjectId::new();

        let mut events = mgr.subscribe_events();
        let tid = mgr
            .spawn_thread(
                "t",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "owner",
            )
            .await
            .unwrap();
        wait_for_delta(&mut events).await;

        // A different user cannot stop the thread; the stream keeps running.
        let denied = mgr.stop_thread(tid, "intruder").await.unwrap_err();
        assert!(matches!(denied, EngineError::AccessDenied { .. }));
        assert!(mgr.is_running(tid).await);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);

        // The owning user can stop it.
        mgr.stop_thread(tid, "owner").await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(1), mgr.join_thread(tid))
            .await
            .expect("owner stop should be prompt")
            .expect("thread should join");
        assert!(matches!(outcome, ThreadOutcome::Stopped));
    }

    #[tokio::test]
    async fn parent_child_tree() {
        let mgr = make_manager(MockLlm::text("parent done"));
        let project = ProjectId::new();

        let parent = mgr
            .spawn_thread(
                "parent",
                ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "user",
            )
            .await
            .unwrap();

        let child = mgr
            .spawn_thread(
                "child",
                ThreadType::Research,
                project,
                ThreadConfig::default(),
                Some(parent),
                "user",
            )
            .await
            .unwrap();

        assert_eq!(mgr.parent_of(child).await, Some(parent));
        assert_eq!(mgr.children_of(parent).await, vec![child]);
    }

    #[tokio::test]
    async fn recover_all_threads_global_marks_non_terminal_as_failed_by_restart() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut running = Thread::new(
            "running",
            ThreadType::Foreground,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        running.transition_to(ThreadState::Running, None).unwrap();
        store.save_thread(&running).await.unwrap();

        let mut completed = Thread::new(
            "done",
            ThreadType::Foreground,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        completed
            .transition_to(ThreadState::Failed, Some("already terminal".into()))
            .unwrap();
        store.save_thread(&completed).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert_eq!(recovered, vec![running.id]);
        let saved = store.load_thread(running.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Failed);
        assert!(
            saved.is_failed_by_restart(),
            "sweep-failed thread must carry the restart marker (WI#301)"
        );
        assert!(
            !saved.is_restart_failure_recorded(),
            "the sweep marks only; the mission-side pass records"
        );
        let events = store.load_events(running.id).await.unwrap();
        assert!(!events.is_empty());
    }

    #[tokio::test]
    async fn recover_all_threads_global_covers_threads_outside_the_owner_project() {
        // WI#301: the per-project sweep left non-owner projects' in-flight
        // threads as permanent `Running` zombies.
        let store = Arc::new(MockStore::new());

        let mut foreign = Thread::new(
            "foreign running",
            ThreadType::Mission,
            ProjectId::new(),
            "other-user",
            ThreadConfig::default(),
        );
        foreign.transition_to(ThreadState::Running, None).unwrap();
        store.save_thread(&foreign).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert_eq!(recovered, vec![foreign.id]);
        let saved = store.load_thread(foreign.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Failed);
        assert!(saved.is_failed_by_restart());
    }

    #[tokio::test]
    async fn recover_all_threads_global_spares_waiting_threads_without_approval_key() {
        // WI#301 review: the old `pending_approval` metadata guard was dead
        // (written nowhere in production), so real gate-paused threads were
        // failed by the sweep before gate reconciliation could restore
        // them. Waiting threads are now spared unconditionally; gateless
        // ones are failed by `reconcile_pending_gate_state` instead.
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut waiting = Thread::new(
            "awaiting approval",
            ThreadType::Foreground,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        waiting.transition_to(ThreadState::Running, None).unwrap();
        waiting
            .transition_to(ThreadState::Waiting, Some("approval".into()))
            .unwrap();
        store.save_thread(&waiting).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert!(recovered.is_empty());
        let saved = store.load_thread(waiting.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Waiting);
        assert!(!saved.is_failed_by_restart());
    }

    #[tokio::test]
    async fn recover_all_threads_global_suspends_checkpointed_threads_without_marker() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut running = Thread::new(
            "resume me",
            ThreadType::Foreground,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        running.transition_to(ThreadState::Running, None).unwrap();
        running.metadata = serde_json::json!({
            "runtime_checkpoint": {
                "persisted_state": {"last_return": 7},
                "nudge_count": 0,
                "consecutive_errors": 0,
                "compaction_count": 0,
                "origin": "in_run"
            }
        });
        store.save_thread(&running).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert_eq!(recovered, vec![running.id]);
        let saved = store.load_thread(running.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Suspended);
        assert!(
            !saved.is_failed_by_restart(),
            "checkpoint-resumable threads are not restart failures"
        );
    }

    // WI#1215: a thread whose only checkpoint is the spawn seed never
    // recorded any progress. Resuming it would replay whatever the dead
    // process had already done, so the sweep must fail it as interrupted.
    #[tokio::test]
    async fn recover_all_threads_global_fails_a_payload_seed_instead_of_resuming_it() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut seeded = Thread::new(
            "seeded",
            ThreadType::Mission,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        seeded.transition_to(ThreadState::Running, None).unwrap();
        seeded.metadata = serde_json::json!({
            "runtime_checkpoint": {
                "persisted_state": {"trigger_payload": {"source_thread_id": "src-1"}},
                "nudge_count": 0,
                "consecutive_errors": 0,
                "compaction_count": 0
            }
        });
        store.save_thread(&seeded).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert_eq!(recovered, vec![seeded.id]);
        let saved = store.load_thread(seeded.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Failed);
        assert!(saved.is_failed_by_restart());
    }

    // WI#1215: an effect that started but was never recorded leaves the
    // thread's outcome unknown. Even a run-progress checkpoint must not
    // resume such a thread.
    #[tokio::test]
    async fn recover_all_threads_global_fails_a_thread_with_an_unrecorded_effect() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut in_flight = Thread::new(
            "in flight",
            ThreadType::Mission,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        in_flight.transition_to(ThreadState::Running, None).unwrap();
        in_flight.metadata = serde_json::json!({
            "inflight_effect": true,
            "runtime_checkpoint": {
                "persisted_state": {"last_return": 7},
                "origin": "in_run"
            }
        });
        store.save_thread(&in_flight).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("ignored"), Arc::clone(&store));
        let recovered = mgr.recover_all_threads_global().await.unwrap();

        assert_eq!(recovered, vec![in_flight.id]);
        let saved = store.load_thread(in_flight.id).await.unwrap().unwrap();
        assert_eq!(saved.state, ThreadState::Failed);
        assert!(saved.is_failed_by_restart());
    }

    #[tokio::test]
    async fn resume_background_threads_restarts_suspended_research_threads() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut research = Thread::new(
            "background research",
            ThreadType::Research,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        research.transition_to(ThreadState::Running, None).unwrap();
        research.metadata = serde_json::json!({
            "user_id": "owner",
            "runtime_checkpoint": {
                "persisted_state": {"last_return": 3},
                "nudge_count": 0,
                "consecutive_errors": 0,
                "compaction_count": 0,
                "origin": "in_run"
            }
        });
        research
            .transition_to(
                ThreadState::Suspended,
                Some("engine restart; resumable from checkpoint".into()),
            )
            .unwrap();
        store.save_thread(&research).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("done"), Arc::clone(&store));
        let resumed = mgr.resume_background_threads(project).await.unwrap();
        assert_eq!(resumed, vec![research.id]);

        let outcome = mgr.join_thread(research.id).await.unwrap();
        assert!(matches!(outcome, ThreadOutcome::Completed { .. }));
    }

    // WI#1215: a suspended research thread holding only a spawn seed has no
    // recorded progress to continue from.
    #[tokio::test]
    async fn resume_background_threads_skips_a_suspended_seed_only_thread() {
        let store = Arc::new(MockStore::new());
        let project = ProjectId::new();

        let mut research = Thread::new(
            "background research",
            ThreadType::Research,
            project,
            "test-user",
            ThreadConfig::default(),
        );
        research.transition_to(ThreadState::Running, None).unwrap();
        research.metadata = serde_json::json!({
            "runtime_checkpoint": {
                "persisted_state": {"trigger_payload": {"source_thread_id": "src-1"}},
            }
        });
        research
            .transition_to(ThreadState::Suspended, None)
            .unwrap();
        store.save_thread(&research).await.unwrap();

        let mgr = make_manager_with_store(MockLlm::text("done"), Arc::clone(&store));
        let resumed = mgr.resume_background_threads(project).await.unwrap();
        assert!(resumed.is_empty());
    }

    // Skill selection and injection tests are in tests/engine_v2_skill_codeact.rs
    // (skill selection happens in the Python orchestrator, not in Rust).

    // ── Skill feedback integration tests ──────────────────────

    fn make_manager_with_dyn_store(
        llm: Arc<dyn LlmBackend>,
        store: Arc<dyn Store>,
    ) -> ThreadManager {
        let mut caps = CapabilityRegistry::new();
        caps.register(Capability {
            name: "test".into(),
            description: "Test capability".into(),
            actions: vec![],
            knowledge: vec![],
            policies: vec![],
        });
        ThreadManager::new(
            llm,
            Arc::new(MockEffects),
            store,
            Arc::new(caps),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        )
        .with_skill_feedback_enabled(true)
    }

    fn make_feedback_skill_doc(project_id: ProjectId) -> MemoryDoc {
        use lunarwing_skills::SkillTrust;
        use lunarwing_skills::types::ActivationCriteria;
        use lunarwing_skills::v2::{SkillMetrics, V2SkillMetadata, V2SkillSource};

        let metadata = V2SkillMetadata {
            name: "feedback-skill".into(),
            activation: ActivationCriteria {
                keywords: vec!["feedback".into()],
                ..Default::default()
            },
            source: V2SkillSource::Extracted,
            trust: SkillTrust::Trusted,
            metrics: SkillMetrics::default(),
            ..serde_json::from_str::<V2SkillMetadata>("{}").unwrap()
        };
        let mut doc = MemoryDoc::new(
            project_id,
            "test-user",
            crate::types::memory::DocType::Skill,
            "skill:feedback-skill",
            "Use this deterministic feedback skill.",
        );
        doc.metadata = serde_json::to_value(metadata).unwrap();
        doc
    }

    #[tokio::test]
    async fn completed_thread_records_selected_skill_once() {
        let project_id = ProjectId::new();
        let skill = make_feedback_skill_doc(project_id);
        let skill_id = skill.id;
        let store: Arc<dyn Store> = Arc::new(crate::tests::InMemoryStore::with_docs(vec![skill]));
        let manager =
            make_manager_with_dyn_store(MockLlm::text("FINAL('done')"), Arc::clone(&store));

        let thread_id = manager
            .spawn_thread(
                "feedback task",
                ThreadType::Foreground,
                project_id,
                ThreadConfig::default(),
                None,
                "test-user",
            )
            .await
            .unwrap();
        let outcome = manager.join_thread(thread_id).await.unwrap();

        assert!(matches!(outcome, ThreadOutcome::Completed { .. }));
        let skill = store.load_memory_doc(skill_id).await.unwrap().unwrap();
        let metadata: lunarwing_skills::v2::V2SkillMetadata =
            serde_json::from_value(skill.metadata).unwrap();
        assert_eq!(metadata.metrics.usage_count, 1);
        assert_eq!(metadata.metrics.success_count, 1);
        assert_eq!(metadata.metrics.failure_count, 0);
        let thread = store.load_thread(thread_id).await.unwrap().unwrap();
        assert!(
            thread
                .metadata
                .get(crate::runtime::skill_feedback::ACTIVE_SKILL_DOC_IDS_METADATA_KEY)
                .is_none()
        );
    }
}
