//! Main agent loop.
//!
//! Contains the `Agent` struct, `AgentDeps`, and the core event loop (`run`).
//! The heavy lifting is delegated to sibling modules:
//!
//! - `dispatcher` - Tool dispatch (agentic loop, tool execution)
//! - `commands` - System commands and job handlers
//! - `thread_ops` - Thread/session operations (user input, undo, approval, persistence)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Duration as ChronoDuration;
use futures::StreamExt;
use uuid::Uuid;

use crate::agent::context_monitor::ContextMonitor;
use crate::agent::dispatch::{
    DEFERRED_QUEUE_FULL_RESPONSE, DispatchTicket, LaneKey, MessageScheduler,
    allows_parallel_dispatch, is_priority_control,
};
use crate::agent::heartbeat::spawn_heartbeat_with_sweep;
use crate::agent::routine_engine::{RoutineEngine, spawn_cron_ticker};
use crate::agent::self_repair::{DefaultSelfRepair, RepairResult, SelfRepair};
use crate::agent::session::ThreadState;
use crate::agent::session_manager::SessionManager;
use crate::agent::submission::{Submission, SubmissionParser, SubmissionResult};
use crate::agent::{HeartbeatConfig as AgentHeartbeatConfig, Router, Scheduler, SchedulerDeps};
use crate::channels::wasm::{SEND_AUTH_HEALTH_REASON, SEND_AUTH_PARKED_MARKER};
use crate::channels::{
    ChannelManager, IncomingMessage, MessageLifecycle, OutgoingResponse, TurnOutcome,
};
use crate::config::clamp_pending_gate_expiry_secs;
use crate::config::{AgentConfig, HeartbeatConfig, RoutineConfig, SkillsConfig};
use crate::context::ContextManager;
use crate::db::Database;
use crate::error::{ChannelError, Error};
use crate::extensions::ExtensionManager;
use crate::hooks::HookRegistry;
use crate::llm::LlmProvider;
use crate::safety::SafetyLayer;
use crate::skills::SkillRegistry;
use crate::tools::ToolRegistry;
use crate::workspace::Workspace;

/// Grace period after soft timeout before the hard-kill timer aborts
/// the orphaned task and force-resets thread state. Kept short to
/// minimize the window where new messages queue indefinitely.
///
/// Single source of truth for the hard-kill grace: `AppBuilder` reads this
/// (via `crate::agent::HARD_KILL_GRACE_SECS`) to size the LLM turn-budget
/// margin, so the `TimeoutProvider` is guaranteed to fire before this grace
/// elapses. Keeping one constant prevents the two files from drifting.
pub(crate) const HARD_KILL_GRACE_SECS: u64 = 30;

enum MessageLoopControl {
    Continue,
    Shutdown,
}

enum ActiveMessageResult {
    Completed(Result<Result<Option<String>, Error>, tokio::task::JoinError>),
    TimedOut,
    Cancelled,
}

struct ActiveTaskAbortGuard(Option<tokio::task::AbortHandle>);

impl ActiveTaskAbortGuard {
    fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ActiveTaskAbortGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

#[cfg(unix)]
type SigtermReceiver = Option<tokio::signal::unix::Signal>;

#[cfg(not(unix))]
type SigtermReceiver = ();

#[cfg(unix)]
fn register_sigterm() -> SigtermReceiver {
    use tokio::signal::unix::{SignalKind, signal};

    match signal(SignalKind::terminate()) {
        Ok(signal) => Some(signal),
        Err(error) => {
            tracing::warn!("Failed to register SIGTERM handler: {error}");
            None
        }
    }
}

#[cfg(not(unix))]
fn register_sigterm() -> SigtermReceiver {}

#[cfg(unix)]
async fn recv_sigterm(receiver: &mut SigtermReceiver) {
    if let Some(signal) = receiver {
        signal.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn recv_sigterm(_receiver: &mut SigtermReceiver) {
    std::future::pending::<()>().await;
}

async fn abort_and_wait<T>(handle: &mut tokio::task::JoinHandle<T>) {
    handle.abort();
    let _ = handle.await;
}

/// The outcome a V1 submission result implies beyond its reply text (TUI design 8.2.2):
/// the turn stopped at an approval gate, was interrupted, or ended in an `Error: ...`
/// reply.
fn submission_outcome_hint(result: &SubmissionResult) -> Option<TurnOutcome> {
    match result {
        SubmissionResult::NeedApproval { .. } => Some(TurnOutcome::Paused),
        SubmissionResult::Interrupted => Some(TurnOutcome::Interrupted),
        SubmissionResult::Error { .. } => Some(TurnOutcome::Failed),
        SubmissionResult::Response { .. }
        | SubmissionResult::Ok { .. }
        | SubmissionResult::Suppressed => None,
    }
}

/// DEC-1 guard (TUI design 8.4): `Ok(None)` stops the loop except on channels whose
/// clients attach to a running service. WI#550 maps both model-driven silent outcomes
/// to the empty-string sentinel instead; this remains a backstop for client channels.
/// To revert, give `Ok(None)` the `Shutdown` control in `deliver_message_result` again.
fn none_result_control(channel: &str) -> MessageLoopControl {
    if crate::agent::commands::quit_refusal(channel).is_some() {
        tracing::warn!(
            channel = %channel,
            "Refused a shutdown requested through a client channel"
        );
        MessageLoopControl::Continue
    } else {
        MessageLoopControl::Shutdown
    }
}

/// Static greeting persisted to DB and broadcast on first launch.
///
/// Sent before the LLM is involved so the user sees something immediately.
/// The conversational onboarding (profile building, channel setup) happens
/// organically in the subsequent turns driven by BOOTSTRAP.md.
const BOOTSTRAP_GREETING: &str = include_str!("../workspace/seeds/GREETING.md");

/// Collapse a tool output string into a single-line preview for display.
pub(crate) fn truncate_for_preview(output: &str, max_chars: usize) -> String {
    let collapsed: String = output
        .chars()
        .take(max_chars + 50)
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // char_indices gives us byte offsets at char boundaries, so the slice is always valid UTF-8.
    if collapsed.chars().count() > max_chars {
        let byte_offset = collapsed
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(collapsed.len());
        format!("{}...", &collapsed[..byte_offset])
    } else {
        collapsed
    }
}

#[cfg(test)]
fn resolve_routine_notification_user(metadata: &serde_json::Value) -> Option<String> {
    resolve_owner_scope_notification_user(
        metadata.get("notify_user").and_then(|value| value.as_str()),
        metadata.get("owner_id").and_then(|value| value.as_str()),
    )
}

fn trimmed_option(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn resolve_owner_scope_notification_user(
    explicit_user: Option<&str>,
    owner_fallback: Option<&str>,
) -> Option<String> {
    trimmed_option(explicit_user).or_else(|| trimmed_option(owner_fallback))
}

async fn resolve_channel_notification_user(
    extension_manager: Option<&Arc<ExtensionManager>>,
    channel: Option<&str>,
    explicit_user: Option<&str>,
    owner_fallback: Option<&str>,
) -> Option<String> {
    if let Some(user) = trimmed_option(explicit_user) {
        return Some(user);
    }

    if let Some(channel_name) = trimmed_option(channel)
        && let Some(extension_manager) = extension_manager
        && let Some(target) = extension_manager
            .notification_target_for_channel(&channel_name)
            .await
    {
        return Some(target);
    }

    resolve_owner_scope_notification_user(explicit_user, owner_fallback)
}

async fn resolve_routine_notification_target(
    extension_manager: Option<&Arc<ExtensionManager>>,
    metadata: &serde_json::Value,
) -> Option<String> {
    resolve_channel_notification_user(
        extension_manager,
        metadata
            .get("notify_channel")
            .and_then(|value| value.as_str()),
        metadata.get("notify_user").and_then(|value| value.as_str()),
        metadata.get("owner_id").and_then(|value| value.as_str()),
    )
    .await
}

pub(crate) fn chat_tool_execution_metadata(message: &IncomingMessage) -> serde_json::Value {
    serde_json::json!({
        "notify_channel": message.channel,
        "notify_user": message
            .routing_target()
            .unwrap_or_else(|| message.user_id.clone()),
        "notify_thread_id": message.thread_id,
        "notify_conversation_scope": message.conversation_scope(),
        "notify_metadata": message.metadata,
    })
}

fn should_fallback_routine_notification(error: &ChannelError) -> bool {
    !matches!(error, ChannelError::MissingRoutingTarget { .. })
}

/// Limit the relay-specific recovery advice to WeeChat authentication errors.
///
/// Two shapes reach the routine forwarder: a live rejection, which the
/// wrapper reports as a typed `AuthFailed` carrying the send-health reason,
/// and a skip of an already-parked broadcast, which reuses the same reason
/// text with the park marker appended (WI#1187). Both fragments come from
/// the wrapper that produces them, so the wording cannot drift apart.
fn is_credential_rejection(error: &ChannelError) -> bool {
    matches!(error, ChannelError::AuthFailed { name, reason, .. }
        if name == "weechat"
            && reason.contains(SEND_AUTH_HEALTH_REASON))
}

/// Log one routine-notification delivery failure at the right severity.
///
/// A credential rejection gets the operator's recovery command at error
/// severity. A rejection whose reason says the channel is already parked is a
/// skipped attempt rather than a new rejection — the one-shot escalation lives
/// in the channel wrapper — so it stays at debug and the hourly routine log
/// does not fill up with the same line (WI#1187 BBO-1).
fn log_routine_notification_failure(
    transient_log: impl FnOnce(),
    rejection_log: impl FnOnce(),
    error: &ChannelError,
) {
    if is_credential_rejection(error) {
        let parked_skip = matches!(error, ChannelError::AuthFailed { reason, .. }
            if reason.contains(SEND_AUTH_PARKED_MARKER));
        if parked_skip {
            tracing::debug!(
                error = %error,
                "Routine notification skipped: the channel credential is parked"
            );
        } else {
            rejection_log();
        }
    } else {
        transient_log();
    }
}

pub(crate) async fn forward_routine_notification(
    channels: &ChannelManager,
    notify_channel: Option<&str>,
    user: &str,
    fallback_user: Option<&str>,
    response: OutgoingResponse,
) {
    if let Some(channel) = notify_channel {
        let Err(e) = channels.broadcast(channel, user, response.clone()).await else {
            // Includes partial delivery. Replaying the whole response on
            // another route could duplicate already accepted content.
            return;
        };
        let should_fallback = should_fallback_routine_notification(&e);
        log_routine_notification_failure(
            || {
                tracing::warn!(
                    %channel, %user, error = %e, should_fallback,
                    "Failed to send routine notification to configured channel"
                )
            },
            || {
                tracing::error!(
                    %channel, %user, error = %e, should_fallback,
                    "Routine notification not delivered: the channel credential was rejected; verify with: sudo ic/scripts/lunarwing-weechat-preflight.sh <tenant>"
                )
            },
            &e,
        );
        if !should_fallback {
            return;
        }
    }
    let Some(user) = fallback_user else { return };
    for (channel, result) in channels.broadcast_all(user, response).await {
        if let Err(e) = result {
            log_routine_notification_failure(
                || {
                    tracing::warn!(
                        "Failed to broadcast routine notification to {}: {}",
                        channel,
                        e
                    )
                },
                || {
                    tracing::error!(
                        %channel, error = %e,
                        "Routine notification not delivered: the channel credential was rejected; verify with: sudo ic/scripts/lunarwing-weechat-preflight.sh <tenant>"
                    )
                },
                &e,
            );
        }
    }
}

/// Core dependencies for the agent.
///
/// Bundles the shared components to reduce argument count.
pub struct AgentDeps {
    /// Resolved durable owner scope for the instance.
    pub owner_id: String,
    /// Per-tenant vision/OCR sidecar URL (from Config.vision_service_url).
    /// Propagated into JobContext at dispatcher sites so the vision-analyze WASM
    /// tool receives it via Request.context with host-wins precedence.
    pub vision_service_url: Option<String>,
    pub store: Option<Arc<dyn Database>>,
    /// Container runtime used by `/cancel` for sandbox jobs.
    pub container_job_manager: Option<Arc<crate::orchestrator::ContainerJobManager>>,
    /// External worker runtime used by `/cancel` for persistent worker jobs.
    pub external_worker_manager: Option<Arc<crate::orchestrator::ExternalWorkerManager>>,
    pub llm: Arc<dyn LlmProvider>,
    /// Cheap/fast LLM for lightweight tasks (heartbeat, routing, evaluation).
    /// Falls back to the main `llm` if None.
    pub cheap_llm: Option<Arc<dyn LlmProvider>>,
    pub safety: Arc<SafetyLayer>,
    pub tools: Arc<ToolRegistry>,
    pub workspace: Option<Arc<Workspace>>,
    pub extension_manager: Option<Arc<ExtensionManager>>,
    pub skill_registry: Option<Arc<std::sync::RwLock<SkillRegistry>>>,
    pub skill_catalog: Option<Arc<crate::skills::catalog::SkillCatalog>>,
    pub skills_config: SkillsConfig,
    pub hooks: Arc<HookRegistry>,
    /// Cost enforcement guardrails (daily budget, hourly rate limits).
    pub cost_guard: Arc<crate::agent::cost_guard::CostGuard>,
    /// SSE manager for live job event streaming to the web gateway.
    pub sse_tx: Option<Arc<crate::channels::web::sse::SseManager>>,
    /// HTTP interceptor for trace recording/replay.
    pub http_interceptor: Option<Arc<dyn crate::llm::recording::HttpInterceptor>>,
    /// Audio transcription middleware for voice messages.
    pub transcription: Option<Arc<crate::llm::transcription::TranscriptionMiddleware>>,
    /// Document text extraction middleware for PDF, DOCX, PPTX, etc.
    pub document_extraction: Option<Arc<crate::document_extraction::DocumentExtractionMiddleware>>,
    /// Automatic LunarVision enrichment for inbound XMPP images.
    pub vision_enrichment: Option<Arc<crate::vision_enrichment::VisionEnrichmentMiddleware>>,
    /// Live (TTL-cached) sandbox readiness for full-job routine dispatch.
    pub sandbox_readiness: Arc<crate::agent::routine_engine::SandboxReadinessProbe>,
    /// Software builder for self-repair tool rebuilding.
    pub builder: Option<Arc<dyn crate::tools::SoftwareBuilder>>,
    /// Resolved LLM backend identifier (e.g., "lunarwing_cloud", "openai_compatible", "ollama").
    /// Used by `/model` persistence to determine which env var to update.
    pub llm_backend: String,
    /// Coordination gate shared with the hooks' violation store. When set,
    /// the engine v2 effect adapter blocks tool execution for disabled
    /// agents (ISSUE-003).
    pub coordination_gate: Option<Arc<crate::gate::coordination::CoordinationGate>>,
    /// Host-authored response-format instruction for configured coordination
    /// destinations. Keeps persona/style prompts from causing schema strikes.
    pub coordination_prompt_policy: Option<crate::hooks::CoordinationPromptPolicy>,
    /// Shared outbound coalesce buffer for coordination channels (Phase 4,
    /// ISSUE-002). Transport-independent: lives at the agent's outbound
    /// boundary so native and installable WASM channels coalesce alike.
    pub coordination_coalesce: Option<crate::channels::coalesce::CoalesceBuffer>,
}

/// The main agent that coordinates all components.
pub struct Agent {
    pub(super) config: AgentConfig,
    pub(crate) deps: AgentDeps,
    pub(crate) channels: Arc<ChannelManager>,
    pub(super) context_manager: Arc<ContextManager>,
    pub(super) scheduler: Arc<Scheduler>,
    pub(super) router: Router,
    pub(super) session_manager: Arc<SessionManager>,
    pub(super) context_monitor: ContextMonitor,
    pub(super) heartbeat_config: Option<HeartbeatConfig>,
    pub(super) hygiene_config: Option<crate::config::HygieneConfig>,
    pub(super) knowledge_sweep_config: Option<crate::config::KnowledgeSweepConfig>,
    pub(super) routine_config: Option<RoutineConfig>,
    /// Shared routine-engine slot used for internal event matching and for exposing
    /// the engine to gateway/manual trigger entry points.
    pub(super) routine_engine_slot:
        Arc<tokio::sync::RwLock<Option<Arc<crate::agent::routine_engine::RoutineEngine>>>>,
    /// Engine v2 mission manager slot (set after engine init).
    pub(crate) mission_manager_slot:
        Arc<tokio::sync::RwLock<Option<Arc<lunarwing_engine::MissionManager>>>>,
    /// Reflex router for fast-path pattern matching.
    pub(super) reflex_router: Arc<crate::agent::reflex::ReflexRouter>,
    /// Non-blocking write-behind counter for successful reflex routes.
    pub(super) reflex_hits: Arc<crate::agent::reflex::ReflexHitAccumulator>,
    /// Live mid-turn interrupt tokens (per-thread chat turns).
    pub(super) turn_interrupts: crate::agent::interrupt::TurnInterrupts,
}

impl Agent {
    pub(super) fn owner_id(&self) -> &str {
        if let Some(workspace) = self.deps.workspace.as_ref() {
            debug_assert_eq!(
                workspace.user_id(),
                self.deps.owner_id,
                "workspace.user_id() must stay aligned with deps.owner_id"
            );
        }

        &self.deps.owner_id
    }

    pub(crate) fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub(crate) fn auto_approve_tools(&self) -> bool {
        self.config.auto_approve_tools
    }

    /// Pending-gate expiry (WI#111): resolved from
    /// `AGENT_PENDING_GATE_EXPIRY_SECS` env / `agent.pending_gate_expiry_secs`
    /// settings via `AgentConfig::resolve`, with config-layer lower and upper
    /// bounds applied (see `clamp_pending_gate_expiry_secs`).
    pub(crate) fn pending_gate_expiry(&self) -> ChronoDuration {
        ChronoDuration::seconds(
            clamp_pending_gate_expiry_secs(self.config.pending_gate_expiry_secs) as i64,
        )
    }

    /// Create a new agent.
    ///
    /// Optionally accepts pre-created `ContextManager` and `SessionManager` for sharing
    /// with external components (job tools, web gateway). Creates new ones if not provided.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: AgentConfig,
        deps: AgentDeps,
        channels: Arc<ChannelManager>,
        heartbeat_config: Option<HeartbeatConfig>,
        hygiene_config: Option<crate::config::HygieneConfig>,
        routine_config: Option<RoutineConfig>,
        context_manager: Option<Arc<ContextManager>>,
        session_manager: Option<Arc<SessionManager>>,
    ) -> Self {
        let context_manager = context_manager
            .unwrap_or_else(|| Arc::new(ContextManager::new(config.max_parallel_jobs)));

        let session_manager = session_manager.unwrap_or_else(|| Arc::new(SessionManager::new()));

        let mut scheduler = Scheduler::new(
            config.clone(),
            context_manager.clone(),
            deps.llm.clone(),
            deps.safety.clone(),
            SchedulerDeps {
                tools: deps.tools.clone(),
                extension_manager: deps.extension_manager.clone(),
                store: deps.store.clone(),
                hooks: deps.hooks.clone(),
            },
        );
        if let Some(ref sse) = deps.sse_tx {
            scheduler.set_sse_sender(Arc::clone(sse));
        }
        if let Some(ref interceptor) = deps.http_interceptor {
            scheduler.set_http_interceptor(Arc::clone(interceptor));
        }
        let scheduler = Arc::new(scheduler);

        // Extract the embedding provider before moving `deps` into the struct.
        let embedding_provider = deps
            .workspace
            .as_ref()
            .and_then(|ws| ws.embedding_provider());

        let reflex_router = {
            let mut router = crate::agent::reflex::ReflexRouter::new()
                .with_fuzzy_config(crate::agent::reflex::FuzzyConfig {
                    threshold: config.reflex.fuzzy_threshold,
                    ..Default::default()
                })
                .with_semantic_enabled(config.reflex.semantic_enabled)
                .with_semantic_threshold(config.reflex.semantic_threshold);
            if let Some(provider) = embedding_provider {
                router = router.with_embedding_provider(provider);
            }
            Arc::new(router)
        };

        Self {
            config,
            deps,
            channels,
            context_manager,
            scheduler,
            router: Router::new(),
            session_manager,
            context_monitor: ContextMonitor::new(),
            heartbeat_config,
            hygiene_config,
            knowledge_sweep_config: None,
            routine_config,
            routine_engine_slot: Arc::new(tokio::sync::RwLock::new(None)),
            mission_manager_slot: Arc::new(tokio::sync::RwLock::new(None)),
            reflex_router,
            reflex_hits: Arc::new(crate::agent::reflex::ReflexHitAccumulator::default()),
            turn_interrupts: crate::agent::interrupt::TurnInterrupts::default(),
        }
    }

    /// Replace the routine-engine slot with a shared one so the gateway and
    /// agent reference the same engine.
    pub fn set_routine_engine_slot(
        &mut self,
        slot: Arc<tokio::sync::RwLock<Option<Arc<crate::agent::routine_engine::RoutineEngine>>>>,
    ) {
        self.routine_engine_slot = slot;
    }

    /// Set the study-notes stale-sweep configuration (called after construction
    /// to avoid growing the `Agent::new` parameter list).
    pub fn set_knowledge_sweep_config(&mut self, config: crate::config::KnowledgeSweepConfig) {
        self.knowledge_sweep_config = Some(config);
    }

    async fn routine_engine(&self) -> Option<Arc<crate::agent::routine_engine::RoutineEngine>> {
        self.routine_engine_slot.read().await.clone()
    }

    /// Set the engine v2 mission manager (called after engine init).
    pub async fn set_mission_manager(&self, mgr: Arc<lunarwing_engine::MissionManager>) {
        *self.mission_manager_slot.write().await = Some(mgr);
    }

    // Read side of the slot set via set_mission_manager(); reserved for engine-side use.
    #[allow(dead_code)]
    pub(crate) async fn mission_manager(&self) -> Option<Arc<lunarwing_engine::MissionManager>> {
        self.mission_manager_slot.read().await.clone()
    }

    // Convenience accessors

    /// Get the scheduler (for external wiring, e.g. CreateJobTool).
    pub fn scheduler(&self) -> Arc<Scheduler> {
        Arc::clone(&self.scheduler)
    }

    pub(super) fn store(&self) -> Option<&Arc<dyn Database>> {
        self.deps.store.as_ref()
    }

    pub(crate) fn llm(&self) -> &Arc<dyn LlmProvider> {
        &self.deps.llm
    }

    /// Get the cheap/fast LLM provider, falling back to the main one.
    pub(crate) fn cheap_llm(&self) -> &Arc<dyn LlmProvider> {
        self.deps.cheap_llm.as_ref().unwrap_or(&self.deps.llm)
    }

    pub(crate) fn safety(&self) -> &Arc<SafetyLayer> {
        &self.deps.safety
    }

    pub(crate) fn tools(&self) -> &Arc<ToolRegistry> {
        &self.deps.tools
    }

    pub(crate) fn workspace(&self) -> Option<&Arc<Workspace>> {
        self.deps.workspace.as_ref()
    }

    pub(crate) fn hooks(&self) -> &Arc<HookRegistry> {
        &self.deps.hooks
    }

    pub(super) fn cost_guard(&self) -> &Arc<crate::agent::cost_guard::CostGuard> {
        &self.deps.cost_guard
    }

    pub(super) fn skill_registry(&self) -> Option<&Arc<std::sync::RwLock<SkillRegistry>>> {
        self.deps.skill_registry.as_ref()
    }

    pub(super) fn skill_catalog(&self) -> Option<&Arc<crate::skills::catalog::SkillCatalog>> {
        self.deps.skill_catalog.as_ref()
    }

    pub(super) async fn resolve_cavepony_activation(
        &self,
        message: &IncomingMessage,
    ) -> crate::skills::cavepony::CaveponyActivation {
        use crate::skills::cavepony::{
            CAVEPONY_MODE_SETTING_KEY, CaveponyActivation, CaveponyDirective, CaveponyMode,
        };

        if let Some(directive) = CaveponyDirective::parse(&message.content) {
            return CaveponyActivation::from_directive(directive);
        }

        // Persistent preferences are created by the authenticated web UI. External
        // channel user_id values can represent rooms or channel-specific actors.
        if message.channel != "gateway" {
            return CaveponyActivation::Automatic;
        }

        let Some(store) = self.store() else {
            return CaveponyActivation::Automatic;
        };

        match store
            .get_setting(&message.user_id, CAVEPONY_MODE_SETTING_KEY)
            .await
        {
            Ok(Some(value)) => match CaveponyMode::from_setting_value(&value) {
                Some(mode) => CaveponyActivation::Persistent(mode),
                None => {
                    tracing::warn!(
                        user_id = %message.user_id,
                        setting = CAVEPONY_MODE_SETTING_KEY,
                        "Ignoring invalid Cavepony mode setting"
                    );
                    CaveponyActivation::Automatic
                }
            },
            Ok(None) => CaveponyActivation::Automatic,
            Err(error) => {
                tracing::warn!(
                    user_id = %message.user_id,
                    setting = CAVEPONY_MODE_SETTING_KEY,
                    %error,
                    "Could not load Cavepony mode setting"
                );
                CaveponyActivation::Automatic
            }
        }
    }

    /// Select active skills for a message using deterministic prefiltering.
    pub(super) fn select_active_skills(
        &self,
        message_content: &str,
        cavepony_activation: crate::skills::cavepony::CaveponyActivation,
    ) -> Vec<crate::skills::LoadedSkill> {
        if let Some(registry) = self.skill_registry() {
            let guard = match registry.read() {
                Ok(g) => g,
                Err(e) => {
                    tracing::error!("Skill registry lock poisoned: {}", e);
                    return vec![];
                }
            };
            let available = guard.skills();
            let skills_cfg = &self.deps.skills_config;
            let selected = crate::skills::cavepony::select_with_activation(
                message_content,
                available,
                skills_cfg.max_active_skills,
                skills_cfg.max_context_tokens,
                cavepony_activation,
            );

            if !selected.is_empty() {
                tracing::debug!(
                    "Selected {} skill(s) for message: {}",
                    selected.len(),
                    selected
                        .iter()
                        .map(|s| s.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }

            selected.into_iter().cloned().collect()
        } else {
            vec![]
        }
    }

    /// Run the agent main loop.
    pub async fn run(self: Arc<Self>) -> Result<(), Error> {
        // Proactive bootstrap: persist the static greeting to DB *before*
        // starting channels so the first web client sees it via history.
        let bootstrap_thread_id = if self
            .workspace()
            .is_some_and(|ws| ws.take_bootstrap_pending())
        {
            tracing::debug!(
                "Fresh workspace detected — persisting static bootstrap greeting to DB"
            );
            if let Some(store) = self.store() {
                let thread_id = store
                    .get_or_create_assistant_conversation("default", "gateway")
                    .await
                    .ok();
                if let Some(id) = thread_id {
                    self.persist_assistant_response(id, "gateway", "default", BOOTSTRAP_GREETING)
                        .await;
                }
                thread_id
            } else {
                None
            }
        } else {
            None
        };

        // Start channels
        let mut message_stream = self.channels.start_all().await?;

        // Engine V2: initialize the engine eagerly at startup. Initialization
        // was previously lazy-only (first engine-routed message), which left
        // cron/webhook/event-driven missions dead after a restart until a chat
        // message happened to arrive — the mission webhook endpoint even 500s
        // (work item #69). Runs in the background so a slow engine bootstrap
        // does not delay channel readiness; handlers keep their lazy fallback
        // and `init_engine` is idempotent.
        if crate::bridge::is_engine_v2_enabled() {
            let agent = Arc::clone(&self);
            tokio::spawn(async move {
                if let Err(error) = crate::bridge::init_engine(&agent).await {
                    tracing::warn!(
                        %error,
                        "engine v2: eager initialization failed; engine handlers will retry lazily"
                    );
                }
            });
        }

        // Start self-repair task with notification forwarding
        let mut self_repair = DefaultSelfRepair::new(
            self.context_manager.clone(),
            self.config.stuck_threshold,
            self.config.max_repair_attempts,
        )
        .with_external_stuck_threshold(self.config.external_stuck_threshold);
        if let Some(ref store) = self.deps.store {
            self_repair = self_repair.with_store(Arc::clone(store));
        }
        if let Some(ref builder) = self.deps.builder {
            self_repair = self_repair.with_builder(Arc::clone(builder), Arc::clone(self.tools()));
        }
        let repair = Arc::new(self_repair);

        // Fresh repair cycle per boot (work item #73): tool repair-attempt
        // counters persist in the DB, so without a reset a tool that
        // exhausted repairs before a restart would stay ManualRequired
        // forever instead of getting a fresh cycle.
        if let Some(ref store) = self.deps.store {
            match store.reset_tool_repair_attempts().await {
                Ok(0) => {}
                Ok(n) => tracing::info!("Reset tool repair-attempt counters for {} tool(s)", n),
                Err(e) => tracing::warn!("Failed to reset tool repair-attempt counters: {}", e),
            }
        }
        let repair_interval = self.config.repair_check_interval;
        let repair_channels = self.channels.clone();
        let repair_op_timeout = self.config.self_repair_op_timeout;
        let repair_owner_id = self.owner_id().to_string();
        let max_repair_attempts = self.config.max_repair_attempts;
        let repair_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(repair_interval).await;

                // Check stuck jobs
                let stuck_jobs =
                    match tokio::time::timeout(repair_op_timeout, repair.detect_stuck_jobs()).await
                    {
                        Ok(jobs) => jobs,
                        Err(_) => {
                            tracing::warn!("detect_stuck_jobs timed out, skipping cycle");
                            continue;
                        }
                    };
                for job in stuck_jobs {
                    tracing::info!("Attempting to repair stuck job {}", job.job_id);
                    let result = match tokio::time::timeout(
                        repair_op_timeout,
                        repair.repair_stuck_job(&job),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => {
                            tracing::warn!(job_id = %job.job_id, "repair_stuck_job timed out");
                            continue;
                        }
                    };
                    let notification = match &result {
                        Ok(RepairResult::Success { message }) => {
                            tracing::info!("Repair succeeded: {}", message);
                            Some(format!(
                                "Job {} was stuck for {}s, recovery succeeded: {}",
                                job.job_id,
                                job.stuck_duration.as_secs(),
                                message
                            ))
                        }
                        Ok(RepairResult::Failed { message }) => {
                            tracing::error!("Repair failed: {}", message);
                            Some(format!(
                                "Job {} was stuck for {}s, recovery failed permanently: {}",
                                job.job_id,
                                job.stuck_duration.as_secs(),
                                message
                            ))
                        }
                        Ok(RepairResult::ManualRequired { message }) => {
                            tracing::warn!("Manual intervention needed: {}", message);
                            Some(format!(
                                "Job {} needs manual intervention: {}",
                                job.job_id, message
                            ))
                        }
                        Ok(RepairResult::Retry { message }) => {
                            tracing::warn!("Repair needs retry: {}", message);
                            None // Don't spam the user on retries
                        }
                        Err(e) => {
                            tracing::error!("Repair error: {}", e);
                            None
                        }
                    };

                    if let Some(msg) = notification {
                        let response = OutgoingResponse::text(format!("Self-Repair: {}", msg));
                        let _ = repair_channels
                            .broadcast_all(&repair_owner_id, response)
                            .await;
                    }
                }

                // Check broken tools
                let broken_tools =
                    match tokio::time::timeout(repair_op_timeout, repair.detect_broken_tools())
                        .await
                    {
                        Ok(tools) => tools,
                        Err(_) => {
                            tracing::warn!("detect_broken_tools timed out, skipping cycle");
                            continue;
                        }
                    };
                for tool in broken_tools {
                    // Counter-terminal tools arrive here exactly once so the
                    // ManualRequired arm below can alert; nothing is rebuilt.
                    let terminal = tool.repair_attempts >= max_repair_attempts;
                    if terminal {
                        tracing::info!(tool = %tool.name, "Broken tool is terminal; alerting once");
                    } else {
                        tracing::info!("Attempting to repair broken tool: {}", tool.name);
                    }
                    match tokio::time::timeout(repair_op_timeout, repair.repair_broken_tool(&tool))
                        .await
                    {
                        Err(_) => {
                            tracing::warn!(tool = %tool.name, "repair_broken_tool timed out");
                            continue;
                        }
                        Ok(Err(e)) => {
                            tracing::error!("Tool repair error: {}", e);
                            continue;
                        }
                        Ok(Ok(RepairResult::Success { message })) => {
                            let response = OutgoingResponse::text(format!(
                                "Self-Repair: Tool '{}' repaired: {}",
                                tool.name, message
                            ));
                            let _ = repair_channels
                                .broadcast_all(&repair_owner_id, response)
                                .await;
                        }
                        Ok(Ok(RepairResult::ManualRequired { message })) => {
                            // Terminal state: surfaced once per boot by
                            // detect_broken_tools; alert the owner.
                            tracing::warn!(
                                "Tool '{}' repair requires manual intervention: {}",
                                tool.name,
                                message
                            );
                            let response = OutgoingResponse::text(format!(
                                "Self-Repair: Tool '{}' needs manual intervention: {}",
                                tool.name, message
                            ));
                            let _ = repair_channels
                                .broadcast_all(&repair_owner_id, response)
                                .await;
                        }
                        Ok(Ok(result)) => {
                            tracing::info!("Tool repair result: {:?}", result);
                        }
                    }
                }
            }
        });

        // Spawn session pruning task
        let session_mgr = self.session_manager.clone();
        let session_idle_timeout = self.config.session_idle_timeout;
        let prune_timeout = self.config.session_prune_timeout;
        let pruning_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(600)); // Every 10 min
            interval.tick().await; // Skip immediate first tick
            loop {
                interval.tick().await;
                if tokio::time::timeout(
                    prune_timeout,
                    session_mgr.prune_stale_sessions(session_idle_timeout),
                )
                .await
                .is_err()
                {
                    tracing::warn!(
                        timeout_secs = prune_timeout.as_secs(),
                        "session pruning timed out"
                    );
                }
            }
        });

        // Spawn heartbeat if enabled
        let heartbeat_handle = if let Some(ref hb_config) = self.heartbeat_config {
            if hb_config.enabled {
                if let Some(workspace) = self.workspace() {
                    let mut config = AgentHeartbeatConfig::default()
                        .with_interval(std::time::Duration::from_secs(hb_config.interval_secs));
                    config.quiet_hours_start = hb_config.quiet_hours_start;
                    config.quiet_hours_end = hb_config.quiet_hours_end;
                    config.timezone = hb_config
                        .timezone
                        .clone()
                        .or_else(|| Some(self.config.default_timezone.clone()));
                    let heartbeat_notify_user = resolve_owner_scope_notification_user(
                        hb_config.notify_user.as_deref(),
                        Some(self.owner_id()),
                    );
                    if let Some(channel) = &hb_config.notify_channel
                        && let Some(user) = heartbeat_notify_user.as_deref()
                    {
                        config = config.with_notify(user, channel);
                    }

                    // Set up notification channel
                    let (notify_tx, mut notify_rx) =
                        tokio::sync::mpsc::channel::<OutgoingResponse>(16);

                    // Spawn notification forwarder that routes through channel manager
                    let notify_channel = hb_config.notify_channel.clone();
                    let notify_target = resolve_channel_notification_user(
                        self.deps.extension_manager.as_ref(),
                        hb_config.notify_channel.as_deref(),
                        hb_config.notify_user.as_deref(),
                        Some(self.owner_id()),
                    )
                    .await;
                    let notify_user = heartbeat_notify_user;
                    let channels = self.channels.clone();
                    tokio::spawn(async move {
                        while let Some(response) = notify_rx.recv().await {
                            // Try the configured channel first, fall back to
                            // broadcasting on all channels.
                            let targeted_ok = if let Some(ref channel) = notify_channel
                                && let Some(ref user) = notify_target
                            {
                                channels
                                    .broadcast(channel, user, response.clone())
                                    .await
                                    .is_ok()
                            } else {
                                false
                            };

                            if !targeted_ok && let Some(ref user) = notify_user {
                                let results = channels.broadcast_all(user, response).await;
                                for (ch, result) in results {
                                    if let Err(e) = result {
                                        tracing::warn!(
                                            "Failed to broadcast heartbeat to {}: {}",
                                            ch,
                                            e
                                        );
                                    }
                                }
                            }
                        }
                    });

                    let hygiene = self
                        .hygiene_config
                        .as_ref()
                        .map(|h| h.to_workspace_config())
                        .unwrap_or_default();

                    let knowledge_sweep = self
                        .knowledge_sweep_config
                        .as_ref()
                        .map(|k| k.to_workspace_config())
                        .unwrap_or_default();

                    Some(spawn_heartbeat_with_sweep(
                        config,
                        hygiene,
                        knowledge_sweep,
                        workspace.clone(),
                        self.cheap_llm().clone(),
                        Some(notify_tx),
                        self.store().map(Arc::clone),
                    ))
                } else {
                    tracing::warn!("Heartbeat enabled but no workspace available");
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Spawn reflex compiler, cache refresh, and evictor if enabled
        let (reflex_compiler_handle, reflex_cache_handle, reflex_evictor_handle) =
            if self.config.reflex.enabled {
                let compiler_handle = if let (Some(store), Some(builder)) =
                    (self.store(), self.deps.builder.clone())
                {
                    tracing::info!(
                        "Reflex compiler enabled: checking every {}s, min {} matches",
                        self.config.reflex.check_interval.as_secs(),
                        self.config.reflex.min_match_count
                    );
                    Some(crate::agent::reflex::spawn_reflex_compiler(
                        builder,
                        Arc::clone(store),
                        self.owner_id().to_string(),
                        self.config.reflex.check_interval,
                        self.config.reflex.min_match_count,
                        self.config.reflex.max_patterns_per_run,
                        self.config.reflex.max_patterns_per_user,
                    ))
                } else {
                    tracing::warn!("Reflex compiler enabled but store or builder not available");
                    None
                };

                let cache_handle = if let Some(store) = self.store() {
                    tracing::debug!(
                        "Reflex cache refresh enabled: refreshing every {}s",
                        self.config.reflex.check_interval.as_secs()
                    );
                    Some(crate::agent::reflex::spawn_reflex_cache_refresh(
                        Arc::clone(&self.reflex_router),
                        Arc::clone(store),
                        self.owner_id().to_string(),
                        self.config.reflex.check_interval,
                    ))
                } else {
                    None
                };

                let evictor_handle = if let Some(store) = self.store() {
                    tracing::info!(
                        "Spawning reflex evictor (stale_after_days: {}, check_interval: {}s)",
                        self.config.reflex.eviction_stale_days,
                        self.config.reflex.eviction_check_interval.as_secs()
                    );
                    Some(crate::agent::reflex::spawn_reflex_evictor(
                        Arc::clone(store),
                        crate::agent::reflex::EvictionConfig::new(
                            self.config.reflex.eviction_check_interval,
                            self.config.reflex.eviction_stale_days,
                        ),
                    ))
                } else {
                    None
                };

                (compiler_handle, cache_handle, evictor_handle)
            } else {
                (None, None, None)
            };

        let reflex_hit_flusher = if self.config.reflex.enabled {
            self.store().map(|store| {
                crate::agent::reflex::spawn_reflex_hit_flusher(
                    Arc::clone(&self.reflex_hits),
                    Arc::clone(store),
                    crate::agent::reflex::REFLEX_HIT_FLUSH_INTERVAL,
                )
            })
        } else {
            None
        };

        // Spawn routine engine if enabled
        let routine_handle = if let Some(ref rt_config) = self.routine_config {
            if rt_config.enabled {
                if let (Some(store), Some(workspace)) = (self.store(), self.workspace()) {
                    // Set up notification channel (same pattern as heartbeat)
                    let (notify_tx, mut notify_rx) =
                        tokio::sync::mpsc::channel::<OutgoingResponse>(32);

                    let engine = Arc::new(RoutineEngine::with_sandbox_readiness_probe(
                        rt_config.clone(),
                        Arc::clone(store),
                        self.llm().clone(),
                        Arc::clone(workspace),
                        notify_tx,
                        Some(self.scheduler.clone()),
                        self.deps.extension_manager.clone(),
                        self.tools().clone(),
                        self.safety().clone(),
                        Arc::clone(&self.deps.sandbox_readiness),
                    ));

                    // Register routine tools
                    self.deps
                        .tools
                        .register_routine_tools(Arc::clone(store), Arc::clone(&engine));

                    // Load initial event cache
                    engine.refresh_event_cache().await;

                    // Spawn notification forwarder (mirrors heartbeat pattern)
                    let channels = self.channels.clone();
                    let extension_manager = self.deps.extension_manager.clone();
                    tokio::spawn(async move {
                        while let Some(response) = notify_rx.recv().await {
                            let notify_channel = response
                                .metadata
                                .get("notify_channel")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            let fallback_user = resolve_owner_scope_notification_user(
                                response
                                    .metadata
                                    .get("notify_user")
                                    .and_then(|v| v.as_str()),
                                response.metadata.get("owner_id").and_then(|v| v.as_str()),
                            );
                            let Some(user) = resolve_routine_notification_target(
                                extension_manager.as_ref(),
                                &response.metadata,
                            )
                            .await
                            else {
                                tracing::warn!(
                                    notify_channel = ?notify_channel,
                                    "Skipping routine notification with no explicit target or owner scope"
                                );
                                continue;
                            };

                            forward_routine_notification(
                                &channels,
                                notify_channel.as_deref(),
                                &user,
                                fallback_user.as_deref(),
                                response,
                            )
                            .await;
                        }
                    });

                    // Spawn cron ticker
                    let cron_interval =
                        std::time::Duration::from_secs(rt_config.cron_check_interval_secs);
                    let cron_handle = spawn_cron_ticker(Arc::clone(&engine), cron_interval);

                    // Store engine reference for event trigger checking
                    // Safety: we're in run() which takes self, no other reference exists
                    let engine_ref = Arc::clone(&engine);
                    // SAFETY: self is consumed by run(), we can smuggle the engine in
                    // via a local to use in the message loop below.

                    // Expose engine to gateway for manual triggering
                    *self.routine_engine_slot.write().await = Some(Arc::clone(&engine));

                    tracing::debug!(
                        "Routines enabled: cron ticker every {}s, max {} concurrent",
                        rt_config.cron_check_interval_secs,
                        rt_config.max_concurrent_routines
                    );

                    Some((cron_handle, engine_ref))
                } else {
                    tracing::warn!("Routines enabled but store/workspace not available");
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Bootstrap phase 2: register the thread in session manager and
        // broadcast the greeting via SSE for any clients already connected.
        // The greeting was already persisted to DB before start_all(), so
        // clients that connect after this point will see it via history.
        if let Some(id) = bootstrap_thread_id {
            // Use get_or_create_session (not resolve_thread) to avoid creating
            // an orphan thread. Then insert the DB-sourced thread directly.
            let session = self.session_manager.get_or_create_session("default").await;
            {
                use crate::agent::session::Thread;
                let mut sess = session.lock().await;
                let thread = Thread::with_id(id, sess.id);
                sess.active_thread = Some(id);
                sess.threads.entry(id).or_insert(thread);
            }
            self.session_manager
                .register_thread("default", "gateway", id, session)
                .await;

            let mut out = OutgoingResponse::text(BOOTSTRAP_GREETING.to_string());
            out.thread_id = Some(id.to_string());
            let _ = self.channels.broadcast("gateway", "default", out).await;
        }

        // Main message loop
        tracing::info!("Agent {} ready and listening", self.config.name);

        let mut sigterm = register_sigterm();
        let mut scheduler = MessageScheduler::new();
        let mut active_tasks = tokio::task::JoinSet::new();
        let mut active_tickets = std::collections::HashMap::new();
        let message_shutdown = tokio_util::sync::CancellationToken::new();
        let mut channels_open = true;

        'message_loop: loop {
            self.spawn_ready_messages(
                &mut scheduler,
                &mut active_tasks,
                &mut active_tickets,
                &message_shutdown,
            )
            .await;

            if !channels_open && scheduler.is_drained() {
                tracing::warn!("All channel streams ended, shutting down...");
                break;
            }

            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Ctrl+C received, shutting down...");
                    break 'message_loop;
                }
                _ = recv_sigterm(&mut sigterm) => {
                    tracing::warn!("SIGTERM received, shutting down gracefully...");
                    break 'message_loop;
                }
                completed = active_tasks.join_next_with_id(), if !active_tasks.is_empty() => {
                    let Some(completed) = completed else {
                        continue 'message_loop;
                    };
                    let (task_id, control) = match completed {
                        Ok(completed) => completed,
                        Err(join_error) => {
                            let task_id = join_error.id();
                            tracing::error!(
                                %task_id,
                                error = %join_error,
                                "supervised message task panicked"
                            );
                            (task_id, MessageLoopControl::Continue)
                        }
                    };
                    if let Some(ticket) = active_tickets.remove(&task_id) {
                        scheduler.complete(&ticket);
                    } else {
                        tracing::error!(%task_id, "missing dispatch ticket for completed message");
                    }
                    if matches!(control, MessageLoopControl::Shutdown) {
                        tracing::info!("Shutdown command received, exiting...");
                        break 'message_loop;
                    }
                }
                // Leave completed jobs in their reserved slots while full. The
                // scheduler has a single writer, so admission cannot race this
                // check. Append after earlier turns, before taking new ingress.
                Some(reply) = self.channels.recv_job_result(), if scheduler.has_capacity() => {
                    self.defer_message(&mut scheduler, reply).await;
                }
                incoming = message_stream.next(), if channels_open => {
                    match incoming {
                        Some(incoming) if is_priority_control(&incoming) => {
                            self.handle_priority_control(&mut scheduler, incoming).await;
                        }
                        Some(incoming) => self.defer_message(&mut scheduler, incoming).await,
                        None => channels_open = false,
                    }
                }
            }
        }

        message_shutdown.cancel();
        while active_tasks.join_next().await.is_some() {}

        // Cleanup
        tracing::info!("Agent shutting down...");
        repair_handle.abort();
        pruning_handle.abort();
        if let Some(handle) = heartbeat_handle {
            handle.abort();
        }
        if let Some((cron_handle, _)) = routine_handle {
            cron_handle.abort();
        }
        for handle in [
            reflex_compiler_handle,
            reflex_cache_handle,
            reflex_evictor_handle,
        ]
        .into_iter()
        .flatten()
        {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(flusher) = reflex_hit_flusher {
            flusher
                .shutdown(crate::agent::reflex::REFLEX_HIT_SHUTDOWN_TIMEOUT)
                .await;
        }
        // Flush pending coalesced coordination messages before channels go
        // away so buffered content is not lost on shutdown (ISSUE-002).
        if let Some(buffer) = &self.deps.coordination_coalesce {
            buffer.flush_all().await;
        }
        self.scheduler.stop_all().await;
        self.channels.shutdown_all().await?;

        Ok(())
    }

    async fn spawn_ready_messages(
        self: &Arc<Self>,
        scheduler: &mut MessageScheduler,
        active_tasks: &mut tokio::task::JoinSet<MessageLoopControl>,
        active_tickets: &mut std::collections::HashMap<tokio::task::Id, DispatchTicket>,
        shutdown: &tokio_util::sync::CancellationToken,
    ) {
        while let Some(scheduled) = scheduler.next_ready() {
            let message = self.prepare_message(scheduled.message).await;
            let agent = Arc::clone(self);
            let task_shutdown = shutdown.clone();
            let task = active_tasks
                .spawn(async move { agent.supervise_message(message, task_shutdown).await });
            active_tickets.insert(task.id(), scheduled.ticket);
        }
    }

    /// Runs one dequeued message under the soft timeout and reports its lifecycle: `Started`
    /// first, then exactly one `Finished` with the outcome of whichever arm ends it, after
    /// that arm's reply or notice (TUI design 8.2.2).
    async fn supervise_message(
        self: Arc<Self>,
        message: IncomingMessage,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> MessageLoopControl {
        self.report_started(&message).await;
        let suppressed = Arc::new(AtomicBool::new(false));
        let agent = Arc::clone(&self);
        let task_message = message.clone();
        let task_suppressed = Arc::clone(&suppressed);
        let mut handle =
            tokio::spawn(
                async move { agent.handle_message(&task_message, &task_suppressed).await },
            );
        let mut abort_guard = ActiveTaskAbortGuard::new(handle.abort_handle());
        let abort_handle = handle.abort_handle();
        let soft_timeout = self.config.handle_message_timeout;
        let deadline = tokio::time::sleep(soft_timeout);
        tokio::pin!(deadline);

        let active_result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => ActiveMessageResult::Cancelled,
            result = &mut handle => ActiveMessageResult::Completed(result),
            _ = &mut deadline => ActiveMessageResult::TimedOut,
        };

        let (control, outcome) = match active_result {
            ActiveMessageResult::Completed(Ok(result)) => {
                self.deliver_message_result(&message, result).await
            }
            ActiveMessageResult::Completed(Err(join_error)) => {
                self.handle_message_panic(&message, &join_error).await;
                (MessageLoopControl::Continue, TurnOutcome::Failed)
            }
            ActiveMessageResult::TimedOut => {
                self.handle_soft_timeout(&message, &suppressed, soft_timeout, abort_handle)
                    .await;
                abort_guard.disarm();
                (MessageLoopControl::Continue, TurnOutcome::TimedOut)
            }
            ActiveMessageResult::Cancelled => {
                abort_and_wait(&mut handle).await;
                (MessageLoopControl::Continue, TurnOutcome::Cancelled)
            }
        };
        self.report_finished(&message, outcome).await;
        control
    }

    async fn prepare_message(&self, mut message: IncomingMessage) -> IncomingMessage {
        if let Some(ref transcription) = self.deps.transcription {
            transcription.process(&mut message).await;
        }
        if let Some(ref document_extraction) = self.deps.document_extraction {
            document_extraction.process(&mut message).await;
        }
        self.store_extracted_documents(&message).await;
        if let Some(workspace) = &self.deps.workspace {
            crate::agent::attachment_store::store_attachments(workspace, &message).await;
        }
        message
    }

    /// Handles a priority control (`/interrupt`, `/steer`) on the main loop instead of
    /// deferring it behind the scheduler.
    ///
    /// Priority controls overtake the message scheduler by design. An interrupt that
    /// overtakes a queued prompt must also cancel that prompt in the scheduler, or the
    /// user gets "Nothing to interrupt." followed by the very turn they cancelled (goal #9
    /// documented-not-fixed race). A lane with an active turn keeps its queued follow-ups:
    /// the interrupt stops the running turn and the follow-ups still run afterward (pinned
    /// by `queued_same_thread_message_starts_after_interrupt_acknowledgement`).
    async fn handle_priority_control(
        &self,
        scheduler: &mut MessageScheduler,
        incoming: IncomingMessage,
    ) {
        if matches!(
            SubmissionParser::parse(&incoming.content),
            Submission::Interrupt
        ) {
            let lane = LaneKey::from_message(&incoming);
            let cancelled = scheduler.cancel_lane(&lane);
            if !cancelled.is_empty() {
                tracing::debug!(
                    channel = %incoming.channel,
                    user = %incoming.user_id,
                    cancelled = cancelled.len(),
                    "priority interrupt cancelled queued prompt(s)"
                );
                self.acknowledge_cancelled_lane(&incoming, &cancelled).await;
                return;
            }
        }
        self.handle_priority_interrupt(incoming).await;
    }

    /// Lifecycle of an interrupt that removed queued prompts: each removed prompt never
    /// ran and finishes `Cancelled`; the interrupt itself is answered `Interrupted.`.
    async fn acknowledge_cancelled_lane(
        &self,
        interrupt: &IncomingMessage,
        cancelled: &[IncomingMessage],
    ) {
        for dropped in cancelled {
            self.report_finished(dropped, TurnOutcome::Cancelled).await;
        }
        self.report_started(interrupt).await;
        let result = Ok(Some(crate::bridge::INTERRUPTED_RESPONSE.to_string()));
        let (_, outcome) = self.deliver_message_result(interrupt, result).await;
        self.report_finished(interrupt, outcome).await;
    }

    /// Queues an ordinary message. When the deferred queue is full the message is
    /// answered with a busy notice and finishes `Cancelled`, since it never ran.
    async fn defer_message(&self, scheduler: &mut MessageScheduler, incoming: IncomingMessage) {
        let allow_parallel = allows_parallel_dispatch(&incoming);
        if let Some(rejected) = scheduler.defer(incoming, allow_parallel) {
            let result = Ok(Some(DEFERRED_QUEUE_FULL_RESPONSE.to_string()));
            let _ = self.deliver_message_result(&rejected, result).await;
            self.report_finished(&rejected, TurnOutcome::Cancelled)
                .await;
        }
    }

    async fn handle_priority_interrupt(&self, message: IncomingMessage) {
        self.report_started(&message).await;
        let suppressed = AtomicBool::new(false);
        let result = self.handle_message(&message, &suppressed).await;
        let (_, outcome) = self.deliver_message_result(&message, result).await;
        self.report_finished(&message, outcome).await;
    }

    /// Reports that the agent started handling `message` (TUI design 8.2.2).
    async fn report_started(&self, message: &IncomingMessage) {
        self.channels
            .message_lifecycle(message, MessageLifecycle::Started)
            .await;
    }

    /// Reports how `message` finished; called after any reply was handed to `respond()`.
    /// `ChannelManager::message_lifecycle` applies a recorded outcome hint first.
    async fn report_finished(&self, message: &IncomingMessage, outcome: TurnOutcome) {
        self.channels
            .message_lifecycle(message, MessageLifecycle::Finished(outcome))
            .await;
    }

    /// Delivers a handler result and rates how the message finished (TUI design 8.2.2).
    ///
    /// A non-empty reply is `replied` once it reached `respond()` or the coalescing
    /// buffer, and `no_reply` when a `BeforeOutbound` hook suppressed it. An empty reply
    /// (the suppression sentinels: approval prompt, inbound hook rejection, stale
    /// approval) and `Ok(None)` are `no_reply`; an error is `failed`. Outcome hints
    /// recorded with `ChannelManager::note_turn_outcome` refine `replied` and `no_reply`
    /// when the outcome is reported.
    async fn deliver_message_result(
        &self,
        message: &IncomingMessage,
        result: Result<Option<String>, Error>,
    ) -> (MessageLoopControl, TurnOutcome) {
        match result {
            Ok(Some(response)) if !response.is_empty() => {
                let delivery = self.deliver_outbound_with_hooks(message, response).await;
                (MessageLoopControl::Continue, delivery.outcome())
            }
            Ok(Some(empty)) => {
                tracing::debug!(
                    channel = %message.channel,
                    user = %message.user_id,
                    empty_len = empty.len(),
                    "Suppressed empty response (not sent to channel)"
                );
                (MessageLoopControl::Continue, TurnOutcome::NoReply)
            }
            // DEC-1 (TUI design 8.4): the control was `MessageLoopControl::Shutdown`.
            Ok(None) => (none_result_control(&message.channel), TurnOutcome::NoReply),
            Err(error) => {
                tracing::error!("Error handling message: {error}");
                if let Err(send_error) = self
                    .channels
                    .respond(message, OutgoingResponse::text(error.user_facing_message()))
                    .await
                {
                    tracing::error!(
                        channel = %message.channel,
                        error = %send_error,
                        "Failed to send error response to channel"
                    );
                }
                (MessageLoopControl::Continue, TurnOutcome::Failed)
            }
        }
    }

    async fn deliver_outbound_with_hooks(
        &self,
        message: &IncomingMessage,
        response: String,
    ) -> super::response_delivery::Delivery {
        self.response_delivery().deliver(message, response).await
    }

    pub(crate) fn response_delivery(&self) -> super::response_delivery::ResponseDelivery {
        super::response_delivery::ResponseDelivery {
            channels: Arc::clone(&self.channels),
            hooks: Arc::clone(self.hooks()),
            owner_id: self.deps.owner_id.clone(),
            coalesce: self.deps.coordination_coalesce.clone(),
        }
    }

    async fn handle_message_panic(
        &self,
        message: &IncomingMessage,
        join_error: &tokio::task::JoinError,
    ) {
        tracing::error!(
            channel = %message.channel,
            user = %message.user_id,
            error = %join_error,
            "handle_message task panicked"
        );

        let (session, thread_id) = self
            .session_manager
            .resolve_thread(
                &message.user_id,
                &message.channel,
                message.conversation_scope(),
            )
            .await;
        {
            let mut session = session.lock().await;
            if let Some(thread) = session.threads.get_mut(&thread_id)
                && thread.state == ThreadState::Processing
            {
                thread.fail_turn("handle_message panicked");
                tracing::warn!(thread_id = %thread_id, "Reset stuck thread after panic");
            }
        }

        let _ = self
            .channels
            .respond(
                message,
                OutgoingResponse::text(
                    "Sorry, something went wrong. Please try again.".to_string(),
                ),
            )
            .await;
    }

    async fn handle_soft_timeout(
        self: &Arc<Self>,
        message: &IncomingMessage,
        suppressed: &AtomicBool,
        soft_timeout: Duration,
        abort_handle: tokio::task::AbortHandle,
    ) {
        suppressed.store(true, Ordering::SeqCst);
        tracing::error!(
            timeout_secs = soft_timeout.as_secs(),
            channel = %message.channel,
            user = %message.user_id,
            "handle_message soft timeout — response suppressed, task continues"
        );

        let (session, thread_id) = self
            .session_manager
            .resolve_thread(
                &message.user_id,
                &message.channel,
                message.conversation_scope(),
            )
            .await;
        {
            let session = session.lock().await;
            if let Some(thread) = session.threads.get(&thread_id) {
                tracing::warn!(
                    %thread_id,
                    state = ?thread.state,
                    pending_messages = thread.pending_messages.len(),
                    "SOFT TIMEOUT: thread state snapshot"
                );
            }
        }

        let _ = self
            .channels
            .respond(
                message,
                OutgoingResponse::text(
                    "Sorry, your request timed out. Please try again.".to_string(),
                ),
            )
            .await;

        let hard_agent = Arc::clone(self);
        let hard_user = message.user_id.clone();
        let hard_channel = message.channel.clone();
        let hard_scope = message.conversation_scope().map(String::from);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(HARD_KILL_GRACE_SECS)).await;
            abort_handle.abort();

            let (session, thread_id) = hard_agent
                .session_manager
                .resolve_thread(&hard_user, &hard_channel, hard_scope.as_deref())
                .await;
            let mut session = session.lock().await;
            if let Some(thread) = session.threads.get_mut(&thread_id) {
                let pre_state = thread.state;
                if thread.state == ThreadState::Processing {
                    let preserved = thread.pending_messages.len();
                    thread.fail_turn("handle_message hard timeout");
                    tracing::warn!(
                        thread_id = %thread_id,
                        ?pre_state,
                        new_state = ?thread.state,
                        preserved_pending = preserved,
                        "HARD TIMEOUT: aborted task, reset thread, preserved pending messages for next turn"
                    );
                } else {
                    tracing::debug!(
                        thread_id = %thread_id,
                        ?pre_state,
                        pending_messages = thread.pending_messages.len(),
                        "HARD TIMEOUT: thread not in Processing, no action taken"
                    );
                }
            }
        });
    }

    /// Store extracted document text in workspace memory for future search/recall.
    async fn store_extracted_documents(&self, message: &IncomingMessage) {
        let workspace = match self.workspace() {
            Some(ws) => ws,
            None => return,
        };

        for attachment in &message.attachments {
            if attachment.kind != crate::channels::AttachmentKind::Document {
                continue;
            }
            let text = match &attachment.extracted_text {
                Some(t) if !t.starts_with('[') => t, // skip error messages like "[Failed to..."
                _ => continue,
            };

            // Sanitize filename: strip path separators to prevent directory traversal
            let raw_name = attachment.filename.as_deref().unwrap_or("unnamed_document");
            let filename: String = raw_name
                .chars()
                .map(|c| {
                    if c == '/' || c == '\\' || c == '\0' {
                        '_'
                    } else {
                        c
                    }
                })
                .collect();
            let filename = filename.trim_start_matches('.');
            let filename = if filename.is_empty() {
                "unnamed_document"
            } else {
                filename
            };
            let date = chrono::Utc::now().format("%Y-%m-%d");
            let path = format!("documents/{date}/{filename}");

            let header = format!(
                "# {filename}\n\n\
                 > Uploaded by **{}** via **{}** on {date}\n\
                 > MIME: {} | Size: {} bytes\n\n---\n\n",
                message.user_id,
                message.channel,
                attachment.mime_type,
                attachment.size_bytes.unwrap_or(0),
            );
            let content = format!("{header}{text}");

            match workspace.write(&path, &content).await {
                Ok(_) => {
                    tracing::info!(
                        path = %path,
                        text_len = text.len(),
                        "Stored extracted document in workspace memory"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        path = %path,
                        error = %e,
                        "Failed to store extracted document in workspace"
                    );
                }
            }
        }
    }

    async fn handle_message(
        &self,
        message: &IncomingMessage,
        suppressed: &AtomicBool,
    ) -> Result<Option<String>, Error> {
        // Log sensitive details at debug level for troubleshooting
        tracing::debug!(
            message_id = %message.id,
            user_id = %message.user_id,
            channel = %message.channel,
            thread_id = ?message.thread_id,
            "Message details"
        );

        // Internal messages (e.g. job-monitor notifications) are already
        // rendered text and should be forwarded directly to the user without
        // entering the normal user-input pipeline (LLM/tool loop).
        // The `is_internal` field and `into_internal()` setter are pub(crate),
        // so external channels cannot spoof this flag.
        if message.is_internal {
            tracing::debug!(
                message_id = %message.id,
                channel = %message.channel,
                "Forwarding internal message"
            );
            return Ok(Some(message.content.clone()));
        }

        // Enforce coordination auto-disable before every external execution
        // path. Engine V2 also checks immediately before each effect, but this
        // shared boundary closes legacy chat, reflex fast-path, and approval-
        // resume bypasses without exposing the silent deny reason.
        if coordination_activity_is_denied(self.deps.coordination_gate.as_deref(), message) {
            tracing::debug!(
                channel = %message.channel,
                sender = %message.sender_id,
                "Coordination-disabled activity silently suppressed"
            );
            return Ok(Some(String::new()));
        }

        // Dedicated HTTP credentials stay outside submission parsing, inbound
        // hooks and history, even if their gate expired while queued.
        if let Some(submission) = &message.auth_gate_submission {
            return crate::bridge::router::auth::submit(self, message, submission).await;
        }

        // Set message tool context for this turn (current channel and target)
        // For Signal, use signal_target from metadata (group:ID or phone number),
        // otherwise fall back to user_id
        let target = message
            .routing_target()
            .unwrap_or_else(|| message.user_id.clone());
        self.tools()
            .set_message_tool_context(Some(message.channel.clone()), Some(target))
            .await;

        // Parse submission type first
        let mut submission = SubmissionParser::parse(&message.content);
        tracing::trace!(
            "[agent_loop] Parsed submission: {:?}",
            std::any::type_name_of_val(&submission)
        );

        // Hook: BeforeInbound — allow hooks to modify or reject user input
        if let Submission::UserInput { ref content } = submission {
            let event = crate::hooks::HookEvent::Inbound {
                user_id: message.user_id.clone(),
                sender_id: Some(message.sender_id.clone()),
                channel: message.channel.clone(),
                content: content.clone(),
                thread_id: message.thread_id.clone(),
                policy_scope: crate::channels::routing_target_from_metadata(&message.metadata),
            };
            match self.hooks().run(&event).await {
                Err(crate::hooks::HookError::Rejected { reason }) => {
                    // Typed suppression (ISSUE-004): return the empty response,
                    // which the delivery layer drops, instead of manufacturing
                    // channel text that would re-enter outbound hooks and be
                    // mis-scored as this agent's own policy violation.
                    tracing::debug!(
                        channel = %message.channel,
                        user = %message.user_id,
                        reason = %reason,
                        "Inbound hook rejected message; suppressing response"
                    );
                    return Ok(Some(String::new()));
                }
                Err(err) => {
                    tracing::warn!(
                        channel = %message.channel,
                        user = %message.user_id,
                        error = %err,
                        "Inbound hook blocked message; suppressing response"
                    );
                    return Ok(Some(String::new()));
                }
                Ok(crate::hooks::HookOutcome::Continue {
                    modified: Some(new_content),
                }) => {
                    submission = Submission::UserInput {
                        content: new_content,
                    };
                }
                _ => {} // Continue, fail-open errors already logged in registry
            }
        }

        // Image analysis can involve remote VL inference. Keep it inside the
        // supervised message task and run it only after inbound hooks accept
        // ordinary user input, so the channel loop remains responsive.
        let mut enriched_message = None;
        if matches!(&submission, Submission::UserInput { .. })
            && let Some(vision_enrichment) = &self.deps.vision_enrichment
            && message
                .attachments
                .iter()
                .any(|attachment| attachment.kind == crate::channels::AttachmentKind::Image)
        {
            let mut candidate = message.clone();
            vision_enrichment.process(&mut candidate).await;
            enriched_message = Some(candidate);
        }
        let message = enriched_message.as_ref().unwrap_or(message);

        // Engine V2 (parallel deployment, Strategy C): when ENGINE_V2=true, route
        // eligible channels' user input and controls through the v2 engine
        // instead of the legacy loop. Eligibility is gateway-by-default plus the
        // exact opt-in allowlist (`ENGINE_V2_CHANNELS`); see
        // `should_route_to_engine_v2`. We branch BEFORE legacy session/thread
        // resolution because the engine manages its own threads via
        // conversation_scope.
        //
        // User input's terminal text is returned to the outer `Agent::run()`
        // outbound handler (BeforeOutbound + suppress-empty +
        // ChannelManager::respond once) — no direct terminal SSE. Approval,
        // interrupt, clear, and new-thread controls route to the matching engine
        // conversation. Approval/interrupt are guarded by read-only matchers so
        // that when no engine gate/thread matches, the borrowed submission falls
        // through (`_ => {}`) to the legacy path — this keeps legacy handling
        // reachable during rollout. Authentication tokens need no arm: while an
        // auth gate is pending they parse as `UserInput` and
        // `handle_with_engine_inner` resolves the credential before safety
        // scanning, history, or dual-write.
        if crate::bridge::should_route_to_engine_v2(&message.channel) {
            match &submission {
                Submission::UserInput { content } => {
                    tracing::debug!(
                        message_id = %message.id,
                        user_id = %message.user_id,
                        channel = %message.channel,
                        "routing user input through engine v2"
                    );
                    return crate::bridge::handle_with_engine(self, message, content).await;
                }
                Submission::ExecApproval {
                    request_id,
                    approved,
                    always,
                } if crate::bridge::has_matching_engine_approval(message, Some(*request_id))
                    .await =>
                {
                    return crate::bridge::handle_exec_approval(
                        self,
                        message,
                        *request_id,
                        *approved,
                        *always,
                    )
                    .await;
                }
                Submission::ApprovalResponse { approved, always }
                    if crate::bridge::has_matching_engine_approval(message, None).await =>
                {
                    return crate::bridge::handle_approval(self, message, *approved, *always).await;
                }
                Submission::Interrupt
                    if crate::bridge::has_interruptible_engine_state(message).await =>
                {
                    return crate::bridge::handle_interrupt(self, message).await;
                }
                // Steer is an Engine V2 control on routed channels: the bridge
                // answers authoritatively (injected into a running engine thread
                // or persisted for the next foreground turn) — no legacy fallthrough.
                Submission::Steer { content } => {
                    return crate::bridge::handle_steer(self, message, content).await;
                }
                Submission::Clear => {
                    return crate::bridge::handle_clear(self, message).await;
                }
                Submission::NewThread => {
                    return crate::bridge::handle_new_thread(self, message).await;
                }
                // WI#332: an approval on a routed channel that matched no
                // engine gate falls through to the legacy v1 path below. Log
                // the request/scope ids so an approval that was never matched
                // to an engine gate (the WI#320 symptom) is diagnosable from
                // logs instead of vanishing into the v1 stale-approval debug.
                // `scope` is conversation_scope(): a room or buffer id on
                // non-gateway channels, not necessarily an engine thread id.
                Submission::ExecApproval { request_id, .. } => {
                    tracing::warn!(
                        user_id = %message.user_id,
                        channel = %message.channel,
                        request_id = %request_id,
                        scope = message.conversation_scope().unwrap_or("none"),
                        "engine v2: approval matched no engine gate; falling through to legacy path"
                    );
                }
                Submission::ApprovalResponse { .. } => {
                    tracing::warn!(
                        user_id = %message.user_id,
                        channel = %message.channel,
                        scope = message.conversation_scope().unwrap_or("none"),
                        "engine v2: approval response matched no engine gate; falling through to legacy path"
                    );
                }
                _ => {}
            }
        }

        // Hydrate thread from DB if it's a historical thread not in memory
        if let Some(external_thread_id) = message.conversation_scope() {
            tracing::trace!(
                message_id = %message.id,
                thread_id = %external_thread_id,
                "Hydrating thread from DB"
            );
            if let Some(rejection) = self.maybe_hydrate_thread(message, external_thread_id).await {
                // An `Error: ...` reply like the `SubmissionResult::Error` arm below.
                self.channels
                    .note_turn_outcome(message.id, TurnOutcome::Failed);
                return Ok(Some(format!("Error: {}", rejection)));
            }
        }

        // Resolve session and thread. Approval submissions are allowed to
        // target an already-loaded owned thread by UUID across channels so the
        // web approval UI can approve work that originated from HTTP/other
        // owner-scoped channels.
        let approval_thread_uuid = if matches!(
            submission,
            Submission::ExecApproval { .. } | Submission::ApprovalResponse { .. }
        ) {
            message
                .conversation_scope()
                .and_then(|thread_id| Uuid::parse_str(thread_id).ok())
        } else {
            None
        };

        let (session, thread_id) = if let Some(target_thread_id) = approval_thread_uuid {
            let session = self
                .session_manager
                .get_or_create_session(&message.user_id)
                .await;
            let mut sess = session.lock().await;
            if sess.threads.contains_key(&target_thread_id) {
                sess.active_thread = Some(target_thread_id);
                sess.last_active_at = chrono::Utc::now();
                drop(sess);
                self.session_manager
                    .register_thread(
                        &message.user_id,
                        &message.channel,
                        target_thread_id,
                        Arc::clone(&session),
                    )
                    .await;
                (session, target_thread_id)
            } else {
                drop(sess);
                self.session_manager
                    .resolve_thread_with_parsed_uuid(
                        &message.user_id,
                        &message.channel,
                        message.conversation_scope(),
                        approval_thread_uuid,
                    )
                    .await
            }
        } else {
            self.session_manager
                .resolve_thread(
                    &message.user_id,
                    &message.channel,
                    message.conversation_scope(),
                )
                .await
        };
        tracing::debug!(
            message_id = %message.id,
            thread_id = %thread_id,
            "Resolved session and thread"
        );

        // Auth mode interception: if the thread is awaiting a token, route
        // the message directly to the credential store. Nothing touches
        // logs, turns, history, or compaction.
        let pending_auth = {
            let sess = session.lock().await;
            sess.threads
                .get(&thread_id)
                .and_then(|t| t.pending_auth.clone())
        };

        if let Some(pending) = pending_auth {
            if pending.is_expired() {
                // TTL exceeded — clear stale auth mode
                tracing::warn!(
                    extension = %pending.extension_name,
                    "Auth mode expired after TTL, clearing"
                );
                {
                    let mut sess = session.lock().await;
                    if let Some(thread) = sess.threads.get_mut(&thread_id) {
                        thread.pending_auth = None;
                    }
                }
                // If this was a user message (possibly a pasted token), return an
                // explicit error instead of forwarding it to the LLM/history.
                if matches!(submission, Submission::UserInput { .. }) {
                    return Ok(Some(format!(
                        "Authentication for **{}** expired. Please try again.",
                        pending.extension_name
                    )));
                }
                // Control submissions (interrupt, undo, etc.) fall through to normal handling
            } else {
                match &submission {
                    Submission::UserInput { content } => {
                        return self
                            .process_auth_token(message, &pending, content, session, thread_id)
                            .await;
                    }
                    _ => {
                        // Any control submission (interrupt, undo, etc.) cancels auth mode
                        let mut sess = session.lock().await;
                        if let Some(thread) = sess.threads.get_mut(&thread_id) {
                            thread.pending_auth = None;
                        }
                        // Fall through to normal handling
                    }
                }
            }
        }

        tracing::trace!(
            "Received message from {} on {} ({} chars)",
            message.user_id,
            message.channel,
            message.content.len()
        );

        if !message.is_internal
            && let Submission::UserInput { ref content } = submission
            && let Some(engine) = self.routine_engine().await
        {
            // Use post-hook content so that BeforeInbound hooks that rewrite
            // input are respected by event trigger matching.
            let fired = engine.check_event_triggers(message, content).await;
            if fired > 0 {
                tracing::debug!(
                    channel = %message.channel,
                    user = %message.user_id,
                    fired,
                    "Consumed inbound user message with matching event-triggered routine(s)"
                );
                return Ok(Some(String::new()));
            }
        }

        // Process based on submission type
        let result = match submission {
            Submission::UserInput { content } => {
                let mut result = self
                    .process_user_input(message, session.clone(), thread_id, &content, suppressed)
                    .await;

                // Drain any messages queued during processing.
                // Messages are merged (newline-separated) so the LLM receives
                // full context from rapid consecutive inputs instead of
                // processing each as a separate turn with partial context (#259).
                //
                // Only `Response` continues the drain — the user got a normal
                // reply and there may be more queued messages to process.
                //
                // Everything else stops the loop:
                // - `NeedApproval`: thread is blocked on user approval
                // - `Interrupted`: turn was cancelled
                // - `Ok`: control-command acknowledgment (including the "queued"
                //    ack returned when a message arrives during Processing)
                // - `Error`: soft error — draining more messages after an error
                //    would produce confusing interleaved output
                // - `Err(_)`: hard error
                while let Ok(SubmissionResult::Response { content: outgoing }) = &result {
                    if suppressed.load(Ordering::SeqCst) {
                        let (cleared, cleared_steer_notes) = {
                            let mut sess = session.lock().await;
                            if let Some(thread) = sess.threads.get_mut(&thread_id) {
                                discard_suppressed_pending_input(thread)
                            } else {
                                (0, 0)
                            }
                        };
                        tracing::debug!(
                            thread_id = %thread_id,
                            cleared_remaining = cleared,
                            cleared_steer_notes,
                            "Drain loop: response suppressed before drain, discarded queued input"
                        );
                        break;
                    }

                    let merged = {
                        let mut sess = session.lock().await;
                        sess.threads
                            .get_mut(&thread_id)
                            .and_then(|t| t.drain_pending_messages())
                    };
                    let Some(next_content) = merged else {
                        break;
                    };

                    tracing::debug!(
                        thread_id = %thread_id,
                        merged_len = next_content.len(),
                        "Drain loop: processing merged queued messages"
                    );

                    // If response delivery was suppressed (soft timeout fired),
                    // discard the already-drained content and clear any remaining
                    // queued messages and steer notes. The user already received a
                    // timeout message; processing stale input alongside a future
                    // retry would produce confusing context.
                    if suppressed.load(Ordering::SeqCst) {
                        let (cleared, cleared_steer_notes) = {
                            let mut sess = session.lock().await;
                            if let Some(thread) = sess.threads.get_mut(&thread_id) {
                                discard_suppressed_pending_input(thread)
                            } else {
                                (0, 0)
                            }
                        };
                        tracing::debug!(
                            thread_id = %thread_id,
                            discarded_drained_len = next_content.len(),
                            cleared_remaining = cleared,
                            cleared_steer_notes,
                            "Drain loop: response suppressed, discarded queued input"
                        );
                        break;
                    }

                    // Send the completed turn's response before starting the next.
                    //
                    // Known limitations:
                    // - One-shot channels (HttpChannel) consume the response
                    //   sender on the first respond() call keyed by msg.id.
                    //   Subsequent calls (including the outer handler's final
                    //   respond) are silently dropped. For one-shot channels
                    //   only this intermediate response is delivered.
                    // - All drain-loop responses are routed via the original
                    //   `message`, so channels that key routing on message
                    //   identity will attribute every response to the first
                    //   message. This is acceptable for the current
                    //   single-user-per-thread model.
                    if let Err(e) = self
                        .channels
                        .respond(message, OutgoingResponse::text(outgoing.clone()))
                        .await
                    {
                        tracing::warn!(
                            thread_id = %thread_id,
                            "Failed to send intermediate drain-loop response: {e}"
                        );
                    }

                    // Process merged queued messages as a single turn.
                    // Use a message clone with cleared attachments so
                    // augment_with_attachments doesn't re-apply the original
                    // message's attachments to unrelated queued text.
                    let mut queued_msg = message.clone();
                    queued_msg.attachments.clear();
                    result = self
                        .process_user_input(
                            &queued_msg,
                            session.clone(),
                            thread_id,
                            &next_content,
                            suppressed,
                        )
                        .await;

                    // If processing failed, re-queue the drained content so it
                    // isn't lost. It will be picked up on the next successful turn.
                    if !matches!(&result, Ok(SubmissionResult::Response { .. })) {
                        let mut sess = session.lock().await;
                        if let Some(thread) = sess.threads.get_mut(&thread_id) {
                            thread.requeue_drained(next_content);
                            tracing::debug!(
                                thread_id = %thread_id,
                                "Re-queued drained content after non-Response result"
                            );
                        }
                    }
                }

                result
            }
            Submission::SystemCommand { command, args } => {
                tracing::debug!(
                    "[agent_loop] SystemCommand: command={}, channel={}",
                    command,
                    message.channel
                );
                // Authorization checks (including restart channel check) are enforced in handle_system_command
                self.handle_system_command(&command, &args, &message.channel)
                    .await
            }
            Submission::Undo => self.process_undo(session, thread_id).await,
            Submission::Redo => self.process_redo(session, thread_id).await,
            Submission::Interrupt => self.process_interrupt(session, thread_id).await,
            Submission::Steer { content } => self.process_steer(session, thread_id, &content).await,
            Submission::Compact => self.process_compact(session, thread_id).await,
            Submission::Clear => self.process_clear(session, thread_id).await,
            Submission::NewThread => self.process_new_thread(message).await,
            Submission::Heartbeat => self.process_heartbeat().await,
            Submission::Summarize => self.process_summarize(session, thread_id).await,
            Submission::Suggest => self.process_suggest(session, thread_id).await,
            Submission::JobStatus { job_id } => {
                self.process_job_status(&message.user_id, job_id.as_deref())
                    .await
            }
            Submission::JobCancel { job_id } => {
                self.process_job_cancel(&message.user_id, &job_id).await
            }
            // TUI design 8.4: clients attached to a running service may not stop the
            // daemon; the refusal is delivered as `Error: ...` and finishes `Failed`.
            Submission::Quit => match crate::agent::commands::quit_refusal(&message.channel) {
                Some(reason) => {
                    tracing::warn!(
                        channel = %message.channel,
                        "Refused /quit from a channel that may not stop the daemon"
                    );
                    Ok(SubmissionResult::error(reason))
                }
                None => return Ok(None),
            },
            Submission::SwitchThread { thread_id: target } => {
                self.process_switch_thread(message, target).await
            }
            Submission::Resume { checkpoint_id } => {
                self.process_resume(session, thread_id, checkpoint_id).await
            }
            Submission::ExecApproval {
                request_id,
                approved,
                always,
            } => {
                self.process_approval(
                    message,
                    session,
                    thread_id,
                    Some(request_id),
                    approved,
                    always,
                )
                .await
            }
            Submission::ApprovalResponse { approved, always } => {
                self.process_approval(message, session, thread_id, None, approved, always)
                    .await
            }
        };

        let result = result?;
        // Record what the reply text alone cannot tell the agent loop (TUI design 8.2.2).
        // After a soft timeout the loop has already reported `TimedOut`, so a hint from
        // this late result would never be consumed.
        if let Some(hint) = submission_outcome_hint(&result)
            && !suppressed.load(Ordering::SeqCst)
        {
            self.channels.note_turn_outcome(message.id, hint);
        }

        // Convert SubmissionResult to response string
        match result {
            SubmissionResult::Response { content } => {
                // Suppress silent replies (e.g. from group chat "nothing to say" responses)
                if crate::llm::is_silent_reply(&content) {
                    tracing::debug!("Suppressing silent reply token");
                    Ok(Some(String::new()))
                } else {
                    Ok(Some(content))
                }
            }
            SubmissionResult::Suppressed => Ok(Some(String::new())),
            SubmissionResult::Ok { message } => Ok(message),
            SubmissionResult::Error { message } => Ok(Some(format!("Error: {}", message))),
            SubmissionResult::Interrupted => Ok(Some("Interrupted.".into())),
            SubmissionResult::NeedApproval { .. } => {
                // ApprovalNeeded status was already sent by thread_ops.rs before
                // returning this result. Empty string signals the caller to skip
                // respond() (no duplicate text).
                Ok(Some(String::new()))
            }
        }
    }
}

fn coordination_activity_is_denied(
    gate: Option<&crate::gate::coordination::CoordinationGate>,
    message: &IncomingMessage,
) -> bool {
    !message.is_internal && gate.is_some_and(|gate| gate.deny_reason(&message.sender_id).is_some())
}

fn discard_suppressed_pending_input(thread: &mut crate::agent::session::Thread) -> (usize, usize) {
    let pending_messages = thread.pending_messages.len();
    let steer_notes = thread.steer_notes.len();
    thread.pending_messages.clear();
    thread.steer_notes.clear();
    (pending_messages, steer_notes)
}

pub(super) fn coalesced_reply_context(message: &IncomingMessage) -> IncomingMessage {
    IncomingMessage {
        id: message.id,
        channel: message.channel.clone(),
        user_id: message.user_id.clone(),
        owner_id: message.owner_id.clone(),
        sender_id: message.sender_id.clone(),
        user_name: message.user_name.clone(),
        content: String::new(),
        thread_id: message.thread_id.clone(),
        conversation_scope_id: message.conversation_scope_id.clone(),
        received_at: message.received_at,
        metadata: message.metadata.clone(),
        timezone: message.timezone.clone(),
        attachments: Vec::new(),
        is_internal: message.is_internal,
        auth_gate_submission: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    #[cfg(feature = "libsql")]
    use super::Agent;
    use super::{
        MessageLoopControl, abort_and_wait, chat_tool_execution_metadata, coalesced_reply_context,
        coordination_activity_is_denied, discard_suppressed_pending_input, is_credential_rejection,
        log_routine_notification_failure, none_result_control, resolve_routine_notification_user,
        should_fallback_routine_notification, submission_outcome_hint, truncate_for_preview,
    };
    use crate::agent::submission::SubmissionResult;
    #[cfg(feature = "libsql")]
    use crate::channels::ChannelManager;
    use crate::channels::wasm::{SEND_AUTH_HEALTH_REASON, SEND_AUTH_PARKED_MARKER};
    use crate::channels::{AttachmentKind, IncomingAttachment, IncomingMessage, TurnOutcome};
    #[cfg(feature = "libsql")]
    use crate::config::AgentConfig;
    use crate::error::ChannelError;

    #[test]
    fn suppressed_timeout_discards_pending_messages_and_steer_notes() {
        let mut thread = crate::agent::session::Thread::new(uuid::Uuid::new_v4());
        assert!(thread.queue_message("queued follow-up".to_string()));
        assert!(thread.add_steer_note("stale steering".to_string()));

        let discarded = discard_suppressed_pending_input(&mut thread);

        assert_eq!(discarded, (1, 1));
        assert!(thread.pending_messages.is_empty());
        assert!(thread.steer_notes.is_empty());
    }

    #[test]
    fn coalesced_reply_context_drops_message_payload() {
        let mut message = IncomingMessage::new("xmpp", "owner", "large prompt");
        message.sender_id = "sender".into();
        message.thread_id = Some("thread-1".into());
        message.metadata = serde_json::json!({"xmpp_jid": "room@example.test"});
        message.attachments.push(IncomingAttachment {
            id: "large".into(),
            kind: AttachmentKind::Document,
            mime_type: "application/octet-stream".into(),
            filename: None,
            size_bytes: Some(1024 * 1024),
            source_url: None,
            storage_key: None,
            extracted_text: Some("extracted payload".into()),
            data: vec![7; 1024 * 1024],
            duration_secs: None,
        });

        let context = coalesced_reply_context(&message);

        assert_eq!(context.id, message.id);
        assert_eq!(context.channel, message.channel);
        assert_eq!(context.sender_id, message.sender_id);
        assert_eq!(context.thread_id, message.thread_id);
        assert_eq!(context.metadata, message.metadata);
        assert!(context.content.is_empty());
        assert!(context.attachments.is_empty());
    }

    #[test]
    fn coordination_gate_suppresses_external_activity_but_not_internal_delivery() {
        let dir = tempfile::tempdir().expect("temporary coordination gate directory");
        let store = Arc::new(crate::gate::violation_store::ViolationStore::new(
            dir.path().join("violations.json"),
            crate::gate::violation_store::ViolationStoreConfig {
                max_violations: 1,
                disable_duration_secs: 60,
                decay_secs: 600,
            },
        ));
        store.record_violation("local-agent", "test", "hook", "coord");
        let gate =
            crate::gate::coordination::CoordinationGate::new(store, "local-agent".to_string());
        let external =
            IncomingMessage::new("xmpp", "owner", "QUERY: status").with_sender_id("operator");
        assert!(coordination_activity_is_denied(Some(&gate), &external));

        let internal = external.clone().into_internal();
        assert!(!coordination_activity_is_denied(Some(&gate), &internal));
        assert!(!coordination_activity_is_denied(None, &external));
    }

    #[cfg(feature = "libsql")]
    async fn cavepony_test_agent() -> (Agent, Arc<dyn crate::db::Database>, tempfile::TempDir) {
        let (db, temp_dir) = crate::testing::test_db().await;
        let harness = crate::testing::TestHarnessBuilder::new()
            .with_db(Arc::clone(&db))
            .build()
            .await;
        let agent = Agent::new(
            AgentConfig::for_testing(),
            harness.deps,
            Arc::new(ChannelManager::new()),
            None,
            None,
            None,
            None,
            None,
        );
        (agent, db, temp_dir)
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn persistent_cavepony_mode_is_scoped_by_user() {
        use crate::skills::cavepony::{
            CAVEPONY_MODE_SETTING_KEY, CaveponyActivation, CaveponyMode,
        };

        let (agent, db, _temp_dir) = cavepony_test_agent().await;
        db.set_setting(
            "alice",
            CAVEPONY_MODE_SETTING_KEY,
            &serde_json::json!("full"),
        )
        .await
        .expect("persist Cavepony preference");

        let alice = IncomingMessage::new("gateway", "alice", "hello");
        let bob = IncomingMessage::new("gateway", "bob", "hello");
        let external = IncomingMessage::new("xmpp", "alice", "hello");
        assert_eq!(
            agent.resolve_cavepony_activation(&alice).await,
            CaveponyActivation::Persistent(CaveponyMode::Full)
        );
        assert_eq!(
            agent.resolve_cavepony_activation(&bob).await,
            CaveponyActivation::Automatic
        );
        assert_eq!(
            agent.resolve_cavepony_activation(&external).await,
            CaveponyActivation::Automatic
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn cavepony_turn_directive_overrides_persistent_mode() {
        use crate::skills::cavepony::{
            CAVEPONY_MODE_SETTING_KEY, CaveponyActivation, CaveponyMode,
        };

        let (agent, db, _temp_dir) = cavepony_test_agent().await;
        db.set_setting(
            "alice",
            CAVEPONY_MODE_SETTING_KEY,
            &serde_json::json!("full"),
        )
        .await
        .expect("persist Cavepony preference");

        let override_message = IncomingMessage::new("gateway", "alice", "/cavepony ultra");
        let bypass_message = IncomingMessage::new("gateway", "alice", "/normal");
        assert_eq!(
            agent.resolve_cavepony_activation(&override_message).await,
            CaveponyActivation::Turn(CaveponyMode::Ultra)
        );
        assert_eq!(
            agent.resolve_cavepony_activation(&bypass_message).await,
            CaveponyActivation::Bypass
        );
    }

    #[tokio::test]
    async fn abort_and_wait_drops_the_active_handler_before_returning() {
        struct DropFlag(Arc<AtomicBool>);

        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let task_dropped = Arc::clone(&dropped);
        let started = Arc::new(Notify::new());
        let task_started = Arc::clone(&started);
        let mut handle = tokio::spawn(async move {
            let _flag = DropFlag(task_dropped);
            task_started.notify_one();
            std::future::pending::<()>().await;
        });
        started.notified().await;

        abort_and_wait(&mut handle).await;

        assert!(handle.is_finished());
        assert!(dropped.load(Ordering::SeqCst));
    }

    /// Rejects every reply at `BeforeOutbound`.
    #[cfg(feature = "libsql")]
    struct RejectOutbound;

    #[cfg(feature = "libsql")]
    #[async_trait::async_trait]
    impl crate::hooks::Hook for RejectOutbound {
        fn name(&self) -> &str {
            "agent-loop-reject-outbound"
        }

        fn hook_points(&self) -> &[crate::hooks::HookPoint] {
            &[crate::hooks::HookPoint::BeforeOutbound]
        }

        async fn execute(
            &self,
            _event: &crate::hooks::HookEvent,
            _ctx: &crate::hooks::HookContext,
        ) -> Result<crate::hooks::HookOutcome, crate::hooks::HookError> {
            Ok(crate::hooks::HookOutcome::reject("blocked by the test"))
        }
    }

    /// Replies a `StubChannel` captured.
    #[cfg(feature = "libsql")]
    type StubReplies =
        Arc<std::sync::Mutex<Vec<(IncomingMessage, crate::channels::OutgoingResponse)>>>;

    /// An agent whose channels hold one `StubChannel` named `stub`, its replies, and the
    /// directory of its database (keep it alive while the agent is used).
    #[cfg(feature = "libsql")]
    async fn stub_channel_agent() -> (Agent, StubReplies, tempfile::TempDir) {
        let (db, db_dir) = crate::testing::test_db().await;
        let harness = crate::testing::TestHarnessBuilder::new()
            .with_db(db)
            .build()
            .await;
        let channels = Arc::new(ChannelManager::new());
        let (stub, _sender) = crate::testing::StubChannel::new("stub");
        let replies = stub.captured_responses_handle();
        channels.add(Box::new(stub)).await;
        let agent = Agent::new(
            AgentConfig::for_testing(),
            harness.deps,
            channels,
            None,
            None,
            None,
            None,
            None,
        );
        (agent, replies, db_dir)
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn full_backlog_keeps_deferred_job_reply_behind_earlier_turns() {
        use std::time::Duration;

        use crate::agent::dispatch::{DEFERRED_MESSAGE_LIMIT, DEFERRED_QUEUE_FULL_RESPONSE};
        use crate::agent::job_monitor::DeferredReply;
        use crate::context::{JobContext, JobState};
        use crate::hooks::{Hook, HookContext, HookError, HookEvent, HookOutcome, HookPoint};

        // Hold the exclusive lane at outbound delivery. The two busy replies
        // prove ingress is still running on either side of the job completion.
        struct HoldFirst {
            seen: tokio::sync::mpsc::Sender<String>,
            release: Notify,
        }
        #[async_trait::async_trait]
        impl Hook for HoldFirst {
            fn name(&self) -> &str {
                "hold-first"
            }
            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::BeforeOutbound]
            }
            fn timeout(&self) -> Duration {
                Duration::from_secs(60)
            }
            async fn execute(
                &self,
                event: &HookEvent,
                _: &HookContext,
            ) -> Result<HookOutcome, HookError> {
                if let HookEvent::Outbound { content, .. } = event {
                    self.seen.send(content.clone()).await.unwrap();
                    if content == "active" {
                        self.release.notified().await;
                    }
                }
                Ok(HookOutcome::ok())
            }
        }

        let (agent, replies, _dir) = stub_channel_agent().await;
        let (seen, mut outbound) = tokio::sync::mpsc::channel(8);
        let hook = Arc::new(HoldFirst {
            seen,
            release: Notify::new(),
        });
        agent.hooks().register(hook.clone()).await;
        let ingress = agent.channels.inject_sender();
        let message = |text: &str| IncomingMessage::new("stub", "alice", text).with_thread("one");
        let mut ctx = JobContext::with_user("alice", "chat", "test");
        ctx.metadata = chat_tool_execution_metadata(&message("dispatch"));
        let reply = DeferredReply::reserve(&ctx, &agent.channels.job_result_sender()).unwrap();
        let run = tokio::spawn(Arc::new(agent).run());
        tokio::time::timeout(Duration::from_secs(30), async {
            ingress
                .send(message("active").into_internal())
                .await
                .unwrap();
            assert_eq!(outbound.recv().await.unwrap(), "active");
            for i in 0..DEFERRED_MESSAGE_LIMIT {
                ingress
                    .send(message(&format!("earlier {i}")).into_internal())
                    .await
                    .unwrap();
            }
            ingress.send(message("overflow")).await.unwrap();
            assert_eq!(outbound.recv().await.unwrap(), DEFERRED_QUEUE_FULL_RESPONSE);
            reply.send(
                uuid::Uuid::new_v4(),
                JobState::Completed,
                "artifact: iris-417",
            );
            ingress.send(message("still full")).await.unwrap();
            assert_eq!(outbound.recv().await.unwrap(), DEFERRED_QUEUE_FULL_RESPONSE);
            hook.release.notify_one();
            for i in 0..DEFERRED_MESSAGE_LIMIT {
                assert_eq!(outbound.recv().await.unwrap(), format!("earlier {i}"));
            }
            assert!(
                outbound
                    .recv()
                    .await
                    .unwrap()
                    .ends_with("completed\nartifact: iris-417")
            );
            ingress
                .send(message("barrier").into_internal())
                .await
                .unwrap();
            assert_eq!(outbound.recv().await.unwrap(), "barrier");
        })
        .await
        .expect("backlog should drain");
        run.abort();
        let replies = replies.lock().unwrap();
        assert_eq!(
            replies
                .iter()
                .filter(|(_, r)| r.content.contains("iris-417"))
                .count(),
            1
        );
    }

    /// Delivers `result` for `message`: whether the loop continues, and the outcome.
    #[cfg(feature = "libsql")]
    async fn rate(
        agent: &Agent,
        message: &IncomingMessage,
        result: Result<Option<String>, crate::error::Error>,
    ) -> (bool, TurnOutcome) {
        let (control, outcome) = agent.deliver_message_result(message, result).await;
        (matches!(control, MessageLoopControl::Continue), outcome)
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn deliver_message_result_rates_what_reached_the_channel() {
        let (agent, replies, _db_dir) = stub_channel_agent().await;
        let message = IncomingMessage::new("stub", "alice", "hello");
        let reply_count = || replies.lock().map_or(0, |replies| replies.len());

        let reply = Ok(Some("hi there".to_string()));
        assert_eq!(
            rate(&agent, &message, reply).await,
            (true, TurnOutcome::Replied)
        );
        assert_eq!(reply_count(), 1);
        // Empty suppression sentinels (approval prompt, inbound hook rejection, stale
        // approval) are no reply.
        let empty = Ok(Some(String::new()));
        assert_eq!(
            rate(&agent, &message, empty).await,
            (true, TurnOutcome::NoReply)
        );
        // `Ok(None)` remains the explicit shutdown signal; silent replies use `Some("")`.
        assert_eq!(
            rate(&agent, &message, Ok(None)).await,
            (false, TurnOutcome::NoReply)
        );
        let error = crate::error::Error::from(crate::error::JobError::NotFound {
            id: uuid::Uuid::new_v4(),
        });
        assert_eq!(
            rate(&agent, &message, Err(error)).await,
            (true, TurnOutcome::Failed)
        );
        assert_eq!(reply_count(), 2, "the error reply");
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn completed_without_response_keeps_xmpp_agent_running() {
        let (agent, _stub_replies, _db_dir) = stub_channel_agent().await;
        let (channel, _sender) = crate::testing::StubChannel::new("xmpp");
        let replies = channel.captured_responses_handle();
        agent.channels.add(Box::new(channel)).await;
        let message = IncomingMessage::new("xmpp", "alice", "stay silent");

        let outcome = lunarwing_engine::ThreadOutcome::Completed { response: None };
        let result = Ok(crate::bridge::router::thread_outcome_response(&outcome));
        assert_eq!(
            rate(&agent, &message, result).await,
            (true, TurnOutcome::NoReply)
        );
        assert!(replies.lock().map_or(true, |replies| replies.is_empty()));

        let follow_up = Ok(Some("Still running.".to_string()));
        assert_eq!(
            rate(&agent, &message, follow_up).await,
            (true, TurnOutcome::Replied)
        );
        assert_eq!(replies.lock().map_or(0, |replies| replies.len()), 1);
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn legacy_command_non_replies_keep_xmpp_agent_running() {
        let (agent, _stub_replies, _db_dir) = stub_channel_agent().await;
        let (channel, _sender) = crate::testing::StubChannel::new("xmpp");
        let replies = channel.captured_responses_handle();
        agent.channels.add(Box::new(channel)).await;

        // Inject latent command outcomes at the adapter boundary: no system command
        // returns these yet. XMPP has no DEC-1 guard to mask a shutdown sentinel.
        for result in [
            SubmissionResult::Suppressed,
            SubmissionResult::Interrupted,
            SubmissionResult::Ok { message: None },
            SubmissionResult::NeedApproval {
                request_id: uuid::Uuid::new_v4(),
                tool_name: "shell".into(),
                description: "Run a command".into(),
                parameters: serde_json::json!({}),
                allow_always: false,
            },
        ] {
            let message = IncomingMessage::new("xmpp", "alice", "/command");
            let response = crate::agent::commands::legacy_command_response(result);
            assert_eq!(
                rate(&agent, &message, Ok(Some(response))).await,
                (true, TurnOutcome::NoReply)
            );
            assert!(replies.lock().unwrap().is_empty());
        }

        // Follow-up commands go through the real legacy router caller, preserving
        // ordinary responses, success messages and error formatting.
        for (index, (command, expected)) in [
            ("ping", "pong!"),
            ("debug", "Debug toggle is handled by your client."),
            ("unknown", "Error: Unknown command: unknown. Try /help"),
        ]
        .into_iter()
        .enumerate()
        {
            let message = IncomingMessage::new("xmpp", "alice", format!("/{command}"));
            let result = agent
                .handle_job_or_command(
                    crate::agent::MessageIntent::Command {
                        command: command.into(),
                        args: Vec::new(),
                    },
                    &message,
                )
                .await
                .unwrap();
            let SubmissionResult::Response { content } = result else {
                panic!("legacy command returned a non-response: {result:?}");
            };
            assert_eq!(content, expected);
            assert_eq!(
                rate(&agent, &message, Ok(Some(content))).await,
                (true, TurnOutcome::Replied)
            );
            let replies = replies.lock().unwrap();
            assert_eq!(replies.len(), index + 1);
            assert_eq!(replies[index].1.content, expected);
        }
    }

    /// A reply that a `BeforeOutbound` hook suppresses never reached `respond()`: the
    /// message finishes `no_reply`, not `replied`.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn deliver_message_result_rates_a_hook_suppressed_reply_no_reply() {
        let (agent, replies, _db_dir) = stub_channel_agent().await;
        agent.hooks().register(Arc::new(RejectOutbound)).await;
        let message = IncomingMessage::new("stub", "alice", "hello");

        let reply = Ok(Some("hi there".to_string()));
        assert_eq!(
            rate(&agent, &message, reply).await,
            (true, TurnOutcome::NoReply)
        );
        assert_eq!(replies.lock().map_or(0, |replies| replies.len()), 0);
    }

    #[test]
    fn submission_outcome_hints_cover_paused_interrupted_and_error() {
        let paused = SubmissionResult::NeedApproval {
            request_id: uuid::Uuid::new_v4(),
            tool_name: "shell".to_string(),
            description: "Run a command".to_string(),
            parameters: serde_json::json!({}),
            allow_always: true,
        };
        assert_eq!(submission_outcome_hint(&paused), Some(TurnOutcome::Paused));
        assert_eq!(
            submission_outcome_hint(&SubmissionResult::Interrupted),
            Some(TurnOutcome::Interrupted)
        );
        assert_eq!(
            submission_outcome_hint(&SubmissionResult::error("boom")),
            Some(TurnOutcome::Failed)
        );
        for plain in [
            SubmissionResult::response("hello"),
            SubmissionResult::ok_with_message(""),
            SubmissionResult::Ok { message: None },
            SubmissionResult::Suppressed,
        ] {
            assert_eq!(submission_outcome_hint(&plain), None);
        }
    }

    /// DEC-1 (TUI design 8.4): remove together with `none_result_control` if declined.
    #[test]
    fn none_result_is_continue_for_client_channels() {
        for channel in [
            crate::channels::GATEWAY_CHANNEL,
            crate::channels::UNIX_SOCKET_REPL_CHANNEL,
        ] {
            assert!(
                matches!(none_result_control(channel), MessageLoopControl::Continue),
                "{channel} must not stop the agent on Ok(None)"
            );
        }
        // The in-process REPL's `/quit` and every other channel keep stopping the agent.
        for channel in ["repl", "test", "xmpp", "http"] {
            assert!(
                matches!(none_result_control(channel), MessageLoopControl::Shutdown),
                "{channel} must keep Ok(None) as the shutdown signal"
            );
        }
    }

    #[test]
    fn test_truncate_short_input() {
        assert_eq!(truncate_for_preview("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_empty_input() {
        assert_eq!(truncate_for_preview("", 10), "");
    }

    #[test]
    fn test_truncate_exact_length() {
        assert_eq!(truncate_for_preview("hello", 5), "hello");
    }

    #[test]
    fn test_truncate_over_limit() {
        let result = truncate_for_preview("hello world, this is long", 10);
        assert!(result.ends_with("..."));
        // "hello worl" = 10 chars + "..."
        assert_eq!(result, "hello worl...");
    }

    #[test]
    fn test_truncate_collapses_newlines() {
        let result = truncate_for_preview("line1\nline2\nline3", 100);
        assert!(!result.contains('\n'));
        assert_eq!(result, "line1 line2 line3");
    }

    #[test]
    fn test_truncate_collapses_whitespace() {
        let result = truncate_for_preview("hello   world", 100);
        assert_eq!(result, "hello world");
    }

    #[test]
    fn test_truncate_multibyte_utf8() {
        // Each emoji is 4 bytes. Truncating at char boundary must not panic.
        let input = "😀😁😂🤣😃😄😅😆😉😊";
        let result = truncate_for_preview(input, 5);
        assert!(result.ends_with("..."));
        // First 5 chars = 5 emoji
        assert_eq!(result, "😀😁😂🤣😃...");
    }

    #[test]
    fn test_truncate_cjk_characters() {
        // CJK chars are 3 bytes each in UTF-8.
        let input = "你好世界测试数据很长的字符串";
        let result = truncate_for_preview(input, 4);
        assert_eq!(result, "你好世界...");
    }

    #[test]
    fn test_truncate_mixed_multibyte_and_ascii() {
        let input = "hello 世界 foo";
        let result = truncate_for_preview(input, 8);
        // 'h','e','l','l','o',' ','世','界' = 8 chars
        assert_eq!(result, "hello 世界...");
    }

    #[test]
    fn resolve_routine_notification_user_prefers_explicit_target() {
        let metadata = serde_json::json!({
            "notify_user": "12345",
            "owner_id": "owner-scope",
        });

        let resolved = resolve_routine_notification_user(&metadata);
        assert_eq!(resolved.as_deref(), Some("12345")); // safety: test-only assertion
    }

    #[test]
    fn resolve_routine_notification_user_falls_back_to_owner_scope() {
        let metadata = serde_json::json!({
            "notify_user": null,
            "owner_id": "owner-scope",
        });

        let resolved = resolve_routine_notification_user(&metadata);
        assert_eq!(resolved.as_deref(), Some("owner-scope")); // safety: test-only assertion
    }

    #[test]
    fn resolve_routine_notification_user_rejects_missing_values() {
        let metadata = serde_json::json!({
            "notify_user": "   ",
        });

        assert_eq!(resolve_routine_notification_user(&metadata), None); // safety: test-only assertion
    }

    #[test]
    fn chat_tool_execution_metadata_prefers_message_routing_target() {
        let message = IncomingMessage::new("xmpp", "owner-scope", "hello")
            .with_sender_id("xmpp-user")
            .with_thread("thread-7")
            .with_metadata(serde_json::json!({
                "chat_id": 424242,
                "chat_type": "private",
            }));

        let metadata = chat_tool_execution_metadata(&message);
        assert_eq!(
            metadata.get("notify_channel").and_then(|v| v.as_str()),
            Some("xmpp")
        ); // safety: test-only assertion
        assert_eq!(
            metadata.get("notify_user").and_then(|v| v.as_str()),
            Some("424242")
        ); // safety: test-only assertion
        assert_eq!(
            metadata.get("notify_thread_id").and_then(|v| v.as_str()),
            Some("thread-7")
        ); // safety: test-only assertion
    }

    #[test]
    fn chat_tool_execution_metadata_falls_back_to_user_scope_without_route() {
        let message = IncomingMessage::new("gateway", "owner-scope", "hello").with_sender_id("");

        let metadata = chat_tool_execution_metadata(&message);
        assert_eq!(
            metadata.get("notify_channel").and_then(|v| v.as_str()),
            Some("gateway")
        ); // safety: test-only assertion
        assert_eq!(
            metadata.get("notify_user").and_then(|v| v.as_str()),
            Some("owner-scope")
        ); // safety: test-only assertion
        assert_eq!(
            metadata.get("notify_thread_id"),
            Some(&serde_json::Value::Null)
        ); // safety: test-only assertion
    }

    #[test]
    fn targeted_routine_notifications_do_not_fallback_without_owner_route() {
        let error = ChannelError::MissingRoutingTarget {
            name: "xmpp".to_string(),
            reason: "No stored owner routing target for channel 'xmpp'.".to_string(),
        };

        assert!(!should_fallback_routine_notification(&error)); // safety: test-only assertion
    }

    #[test]
    fn targeted_routine_notifications_may_fallback_for_other_errors() {
        let error = ChannelError::SendFailed {
            name: "xmpp".to_string(),
            reason: "timeout talking to channel".to_string(),
        };

        assert!(should_fallback_routine_notification(&error)); // safety: test-only assertion
    }

    #[test]
    fn only_a_rejected_credential_is_reported_as_a_credential_failure() {
        // The live rejection path: the wrapper maps a guest-confirmed
        // credential rejection to AuthFailed carrying the send-health reason
        // (WI#1187 review note 1).
        let rejected = ChannelError::AuthFailed {
            name: "weechat".to_string(),
            reason: SEND_AUTH_HEALTH_REASON.to_string(),
        };
        assert!(is_credential_rejection(&rejected)); // safety: test-only assertion
        assert!(!is_credential_rejection(&ChannelError::AuthFailed {
            name: "xmpp".to_string(),
            reason: SEND_AUTH_HEALTH_REASON.to_string(),
        }));
        // A weechat AuthFailed without the credential marker (for example a
        // poll-authentication failure) is not a relay send rejection.
        assert!(!is_credential_rejection(&ChannelError::AuthFailed {
            name: "weechat".to_string(),
            reason: "/api/wait auth rejected".to_string(),
        }));

        // A transient relay outage must stay a plain send failure.
        let transient = ChannelError::SendFailed {
            name: "weechat".to_string(),
            reason: "HTTP 503".to_string(),
        };
        assert!(!is_credential_rejection(&transient)); // safety: test-only assertion
    }

    #[test]
    fn parked_skip_routine_failures_are_quiet_but_rejections_escalate() {
        // WI#1187 BBO-1: an actual rejection logs at error severity; a skip of
        // an already-parked channel (no request was made) must not raise
        // another error on every hourly tick. Both shapes carry the shared
        // send-health reason; the parked variant appends the park suffix.
        let rejection = ChannelError::AuthFailed {
            name: "weechat".to_string(),
            reason: SEND_AUTH_HEALTH_REASON.to_string(),
        };
        let parked_skip = ChannelError::AuthFailed {
            name: "weechat".to_string(),
            reason: format!(
                "{SEND_AUTH_HEALTH_REASON}; {SEND_AUTH_PARKED_MARKER} for 21600s or until the credential changes"
            ),
        };

        let mut escalation_logs = 0;
        let mut skip_logs = 0;
        log_routine_notification_failure(
            || unreachable!("a rejection is not a transient failure"),
            || escalation_logs += 1,
            &rejection,
        );
        log_routine_notification_failure(
            || unreachable!("a parked skip is not a transient failure"),
            || skip_logs += 1,
            &parked_skip,
        );

        assert_eq!(escalation_logs, 1);
        assert_eq!(skip_logs, 0, "a parked skip must not raise another error");
    }
}
