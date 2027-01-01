//! Engine v2 router — handles user messages via the engine when enabled.

pub(crate) mod auth;
#[cfg(test)]
mod estimation_tests;
#[cfg(all(test, feature = "libsql"))]
mod mission_notice_tests;
mod outcome;
#[cfg(all(test, feature = "libsql"))]
mod project_recovery_tests;
mod v1_history_import;
pub(crate) use outcome::LONGEST_LATE_WINDOW;
use outcome::{await_thread_outcome, turn_history_metadata_key};

use std::sync::{Arc, OnceLock};

use tokio::sync::RwLock;
use tracing::{debug, warn};

use lunarwing_engine::{
    Capability, CapabilityRegistry, ConversationManager, LeaseManager, MissionManager,
    PolicyEngine, Project, Store, ThreadConfig, ThreadManager, ThreadOutcome,
};

use lunarwing_common::AppEvent;
use lunarwing_engine::types::{is_shared_owner, shared_owner_id};

use crate::agent::Agent;
use crate::bridge::auth_manager::AuthManager;
use crate::bridge::effect_adapter::{
    EffectBridgeAdapter, MISSIONS_CAPABILITY, auth_failure_credential, mission_action_defs,
};
use crate::bridge::llm_adapter::{DEFAULT_MAX_OUTPUT_TOKENS, LlmBridgeAdapter};
use crate::bridge::store_adapter::{HybridStore, canonical_default_project};
use crate::channels::web::sse::SseManager;
use crate::channels::{IncomingMessage, OutgoingResponse, StatusUpdate, TurnOutcome};
use crate::db::Database;
use crate::error::Error;
use crate::extensions::naming::legacy_extension_alias;
use crate::gate::pending::{PendingGate, PendingGateKey};
use crate::gate::wait_analytics::GateWaitOutcome;
use crate::history::roles::{
    ASSISTANT_ROLE, EngineRole, INTERRUPTED_ROLE, MISSION_NOTICE_ROLE, USER_ROLE,
    classify_engine_role, is_bookkeeping_role,
};
use crate::tools::builtin::image_gen::{GeneratedImage, is_image_tool_name};

#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;

/// Check if the engine v2 is enabled via `ENGINE_V2=true` environment variable.
pub fn is_engine_v2_enabled() -> bool {
    std::env::var("ENGINE_V2")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false)
}

/// User-visible acknowledgement for a successful interrupt.
pub const INTERRUPTED_RESPONSE: &str = "Interrupted.";
/// User-visible acknowledgement when no running turn could be interrupted.
pub const NOTHING_TO_INTERRUPT_RESPONSE: &str = "Nothing to interrupt.";

/// Non-gateway channels that may opt in to Engine V2 via `ENGINE_V2_CHANNELS`.
const ENGINE_V2_OPT_IN_CHANNELS: [&str; 3] = ["xmpp", "darkirc", "weechat"];

/// Pure Engine V2 channel routing policy.
///
/// - `ENGINE_V2=false` disables every channel.
/// - With Engine V2 enabled, `gateway` is always routed.
/// - Only the eligible channels `xmpp`, `darkirc`, `weechat` may opt in, and
///   only when named as an exact (trimmed, case-insensitive) comma-separated
///   entry in `ENGINE_V2_CHANNELS`. Empty and unknown entries are ignored;
///   substring matches never qualify.
fn engine_v2_channel_allowed(
    engine_enabled: bool,
    configured_channels: Option<&str>,
    channel: &str,
) -> bool {
    if !engine_enabled {
        return false;
    }

    let channel = channel.trim().to_ascii_lowercase();
    if channel == "gateway" {
        return true;
    }
    if !ENGINE_V2_OPT_IN_CHANNELS.contains(&channel.as_str()) {
        return false;
    }

    configured_channels.is_some_and(|configured| {
        configured
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .any(|entry| entry.eq_ignore_ascii_case(&channel))
    })
}

/// Whether a message on `channel` should be routed through Engine V2, reading
/// the live `ENGINE_V2` and `ENGINE_V2_CHANNELS` environment. The parameterized
/// [`engine_v2_channel_allowed`] stays private for deterministic tests.
pub fn should_route_to_engine_v2(channel: &str) -> bool {
    let configured = std::env::var("ENGINE_V2_CHANNELS").ok();
    engine_v2_channel_allowed(is_engine_v2_enabled(), configured.as_deref(), channel)
}

/// Floor for `ENGINE_V2_MAX_OUTPUT_TOKENS`: anything smaller cannot hold a
/// `repl` block and is treated as a misconfiguration.
const MIN_ENGINE_OUTPUT_TOKENS: u32 = 256;

/// Per-call output budget (`max_tokens`) for Engine V2 model requests, from
/// `ENGINE_V2_MAX_OUTPUT_TOKENS` through the runtime env overlay (WI#310).
/// Unset, unparsable or sub-floor values fall back to the adapter default.
pub fn engine_max_output_tokens() -> u32 {
    parse_engine_max_output_tokens(
        crate::config::env_or_override("ENGINE_V2_MAX_OUTPUT_TOKENS").as_deref(),
    )
}

fn parse_engine_max_output_tokens(raw: Option<&str>) -> u32 {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return DEFAULT_MAX_OUTPUT_TOKENS;
    };
    match raw.parse::<u32>() {
        Ok(value) if value >= MIN_ENGINE_OUTPUT_TOKENS => value,
        _ => {
            tracing::warn!(
                value = raw,
                default = DEFAULT_MAX_OUTPUT_TOKENS,
                "ENGINE_V2_MAX_OUTPUT_TOKENS is not a whole number >= {MIN_ENGINE_OUTPUT_TOKENS}; using the default"
            );
            DEFAULT_MAX_OUTPUT_TOKENS
        }
    }
}

/// Build the scoped engine conversation key for a message.
///
/// When the message carries a conversation scope (e.g. the gateway thread id),
/// the key is `channel:scope` so each scope maps to a distinct engine
/// conversation. Ordinary input, interrupts, clears, and `/expected` must all
/// use this single key or they will address different conversations.
fn engine_conversation_key(message: &IncomingMessage) -> String {
    match message.conversation_scope() {
        Some(scope) => format!("{}:{scope}", message.channel),
        None => message.channel.clone(),
    }
}

/// Map a thread outcome to the terminal channel response.
///
/// `Stopped` and a completed turn without response text use the empty-string
/// sentinel, which the outbound handler suppresses and which is never written to
/// v1 compatibility history. `GatePaused` returns `None` because the caller drives
/// its channel status side effects separately.
pub(crate) fn thread_outcome_response(outcome: &ThreadOutcome) -> Option<String> {
    match outcome {
        ThreadOutcome::Completed { response } => Some(response.clone().unwrap_or_default()),
        ThreadOutcome::Stopped => Some(String::new()),
        ThreadOutcome::MaxIterations => Some(
            "Reached maximum iterations after a final recovery attempt. Retry with narrower scope or a higher iteration limit."
                .into(),
        ),
        ThreadOutcome::Failed {
            kind: lunarwing_engine::ThreadFailureKind::Unknown,
            ..
        } => Some("Error: The turn failed before it finished. Please try again.".into()),
        ThreadOutcome::Failed { error, .. } => Some(format!("Error: {error}")),
        ThreadOutcome::GatePaused { .. } => None,
    }
}

/// Shorthand for building an `Error` from an engine-related failure.
fn engine_err(context: &str, e: impl std::fmt::Display) -> Error {
    Error::Engine {
        context: context.to_string(),
        reason: e.to_string(),
    }
}

fn engine_thread_err(error: lunarwing_engine::EngineError) -> Error {
    if matches!(
        &error,
        lunarwing_engine::EngineError::Thread(lunarwing_engine::ThreadError::AlreadyRunning(_))
    ) {
        return engine_err("thread still stopping", error);
    }
    engine_err("thread error", error)
}

/// Convert a local v1 `LoadedSkill` to an `lunarwing_skills::LoadedSkill` for migration.
///
/// The local `SkillManifest` does not have a `credentials` field, so the
/// converted skill will have an empty credentials list. All other fields
/// are structurally identical.
fn local_skill_to_v2(s: &crate::skills::LoadedSkill) -> lunarwing_skills::LoadedSkill {
    use lunarwing_skills::types::{ActivationCriteria, SkillManifest, SkillSource, SkillTrust};

    let activation = ActivationCriteria {
        keywords: s.manifest.activation.keywords.clone(),
        exclude_keywords: s.manifest.activation.exclude_keywords.clone(),
        patterns: s.manifest.activation.patterns.clone(),
        tags: s.manifest.activation.tags.clone(),
        max_context_tokens: s.manifest.activation.max_context_tokens,
    };

    let manifest = SkillManifest {
        name: s.manifest.name.clone(),
        version: s.manifest.version.clone(),
        description: s.manifest.description.clone(),
        activation: activation.clone(),
        credentials: vec![],
        metadata: None,
    };

    let trust = match s.trust {
        crate::skills::SkillTrust::Trusted => SkillTrust::Trusted,
        crate::skills::SkillTrust::Installed => SkillTrust::Installed,
    };

    let source = match &s.source {
        crate::skills::SkillSource::Workspace(p) => SkillSource::Workspace(p.clone()),
        crate::skills::SkillSource::User(p) => SkillSource::User(p.clone()),
        crate::skills::SkillSource::Bundled(p) => SkillSource::Bundled(p.clone()),
    };

    let compiled_patterns = activation
        .patterns
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect();
    let lowercased_keywords = activation
        .keywords
        .iter()
        .map(|k| k.to_lowercase())
        .collect();
    let lowercased_exclude_keywords = activation
        .exclude_keywords
        .iter()
        .map(|k| k.to_lowercase())
        .collect();
    let lowercased_tags = activation.tags.iter().map(|t| t.to_lowercase()).collect();

    lunarwing_skills::LoadedSkill {
        manifest,
        prompt_content: s.prompt_content.clone(),
        trust,
        source,
        content_hash: s.content_hash.clone(),
        compiled_patterns,
        lowercased_keywords,
        lowercased_exclude_keywords,
        lowercased_tags,
    }
}

fn gate_display_parameters(pending: &PendingGate) -> serde_json::Value {
    pending.safe_display_parameters().clone()
}

fn resumed_action_result_message(
    call_id: &str,
    action_name: &str,
    output: &serde_json::Value,
    explicitly_approved: bool,
) -> lunarwing_engine::ThreadMessage {
    let rendered = serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string());
    let gate_context = if explicitly_approved {
        "The user explicitly approved this action. LunarWing executed it exactly once."
    } else {
        "LunarWing executed this pending action exactly once after its gate was resolved."
    };
    lunarwing_engine::ThreadMessage::action_result(
        call_id,
        action_name,
        format!("{gate_context}\nAction result:\n{rendered}"),
    )
}

fn denied_action_result_message(
    call_id: &str,
    action_name: &str,
    reason: Option<&str>,
) -> lunarwing_engine::ThreadMessage {
    let reason = reason
        .map(|value| format!(" Reason: {value}"))
        .unwrap_or_default();
    lunarwing_engine::ThreadMessage::action_result(
        call_id,
        action_name,
        format!(
            "User denied this action. It was not executed; choose an alternative approach.{reason}"
        ),
    )
}

async fn insert_and_notify_pending_gate(
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    state: &EngineState,
    message: &IncomingMessage,
    mut pending: PendingGate,
) -> Result<Option<String>, Error> {
    if matches!(
        &pending.resume_kind,
        lunarwing_engine::ResumeKind::Approval { .. }
    ) {
        pending.description = state
            .effect_adapter
            .tools()
            .approval_description(
                &pending.user_id,
                &pending.action_name,
                &pending.parameters,
                &pending.description,
            )
            .await;
    }
    let display_parameters = gate_display_parameters(&pending);

    if let Err(error) = state.pending_gates.insert(pending.clone()).await {
        let existing = state
            .pending_gates
            .list_for_user(&pending.user_id)
            .await
            .into_iter()
            .find(|gate| gate.thread_id == pending.thread_id);
        let existing_request_id = existing
            .as_ref()
            .map(|gate| gate.request_id.to_string())
            .unwrap_or_else(|| "none".into());
        let existing_gate = existing
            .as_ref()
            .map(|gate| gate.gate_name.as_str())
            .unwrap_or("none");
        let existing_action = existing
            .as_ref()
            .map(|gate| gate.action_name.as_str())
            .unwrap_or("none");
        let existing_created_at = existing
            .as_ref()
            .map(|gate| gate.created_at.to_rfc3339())
            .unwrap_or_else(|| "none".into());
        let existing_expires_at = existing
            .as_ref()
            .map(|gate| gate.expires_at.to_rfc3339())
            .unwrap_or_else(|| "none".into());
        tracing::warn!(
            user_id = %pending.user_id,
            thread_id = %pending.thread_id,
            incoming_request_id = %pending.request_id,
            incoming_gate = %pending.gate_name,
            incoming_action = %pending.action_name,
            %existing_request_id,
            existing_gate,
            existing_action,
            %existing_created_at,
            %existing_expires_at,
            %error,
            "engine v2: pending gate insert rejected"
        );
        return Err(engine_err("pending gate insert", error));
    }

    // GateRequired is a structural engine-gate event with no `StatusUpdate`
    // equivalent, so it stays on the direct SSE path, correlated to the message
    // whose turn paused (TUI design 8.3.1).
    if let Some(ref sse) = state.sse {
        sse.broadcast_correlated(
            Some(&message.user_id),
            &message.metadata,
            AppEvent::GateRequired {
                request_id: pending.request_id.to_string(),
                gate_name: pending.gate_name.clone(),
                tool_name: pending.action_name.clone(),
                description: pending.description.clone(),
                parameters: serde_json::to_string_pretty(&display_parameters)
                    .unwrap_or_else(|_| display_parameters.to_string()),
                resume_kind: serde_json::to_value(&pending.resume_kind).unwrap_or_default(),
                thread_id: Some(pending.thread_id.to_string()),
            },
        );
    }

    // The channel status carries the human-readable prompt (WASM channels build
    // it from ApprovalNeeded/AuthRequired). The bridge returns the empty
    // sentinel so the outer outbound handler does not also send a prompt as a
    // terminal message — that would double-prompt on WASM channels.
    let prompt = match &pending.resume_kind {
        lunarwing_engine::ResumeKind::Approval { allow_always } => StatusUpdate::ApprovalNeeded {
            request_id: pending.request_id.to_string(),
            tool_name: pending.action_name.clone(),
            description: pending.description.clone(),
            parameters: display_parameters,
            allow_always: *allow_always,
        },
        lunarwing_engine::ResumeKind::Authentication {
            credential_name,
            instructions,
            auth_url,
        } => StatusUpdate::AuthRequired {
            extension_name: credential_name.clone(),
            instructions: Some(instructions.clone()),
            auth_url: auth_url.clone(),
            setup_url: None,
        },
        lunarwing_engine::ResumeKind::External { callback_id } => {
            tracing::debug!(
                gate = %pending.gate_name,
                callback = %callback_id,
                "GatePaused(External)"
            );
            // External gates emit no Approval/Auth status; send one best-effort
            // waiting indication so non-gateway users are not left without any.
            StatusUpdate::ExternalWaiting {
                gate_name: pending.gate_name.clone(),
            }
        }
    };
    let _ = channels
        .send_status(&message.channel, prompt, &message.metadata)
        .await;
    // The turn stopped at the gate; a continuation follows the decision, so the
    // message finishes `paused` rather than `no_reply` (TUI design 8.2.3).
    channels.note_turn_outcome(message.id, TurnOutcome::Paused);
    Ok(Some(String::new()))
}

async fn persist_and_notify_thread_gate(
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    state: &EngineState,
    message: &IncomingMessage,
    conversation_id: lunarwing_engine::ConversationId,
    thread_id: lunarwing_engine::ThreadId,
    outcome: ThreadOutcome,
) -> Result<Option<String>, Error> {
    let ThreadOutcome::GatePaused {
        gate_name,
        action_name,
        call_id,
        parameters,
        resume_kind,
        resume_output,
    } = outcome
    else {
        return Err(engine_err(
            "gate outcome",
            "expected ThreadOutcome::GatePaused",
        ));
    };

    if shared_channel_blocks_gate(message, &resume_kind) {
        finalize_silently_stopped_thread(state, conversation_id, thread_id, &message.user_id)
            .await?;
        return Ok(Some(format!(
            "Tool '{}' requires approval and cannot run in shared channels. Ask the user to message me directly (DM) to use this tool.",
            action_name
        )));
    }

    let redacted_params = if crate::bridge::effect_adapter::is_mission_action_name(&action_name) {
        // Capability actions (WI#308 mission gates) have no registry tool to
        // supply sensitive_params; a mission approval prompt must not display
        // the webhook_secret it carries for execution. This branch is checked
        // first because dispatch routes these names to the mission handler
        // even when a dynamic MCP/WASM tool registers the same name (run-33
        // AQ-10): the display redaction must match the dispatch path.
        // WI#359 (CJ-10): one shared credential-key predicate, recursive so
        // a positional `_args[0]` payload is covered too.
        lunarwing_safety::redact_credential_params(&parameters)
    } else if let Some(tool) = state.effect_adapter.tools().get(&action_name).await {
        // WI#392 (FI-5): http/web_fetch declare no sensitive_params, so the
        // approval prompt also needs the shared http-surface redaction
        // (credential headers, URL query credentials, body credentials).
        crate::tools::redact_display_params(&action_name, &parameters, tool.sensitive_params())
    } else {
        // No registry tool (e.g. an extension unloaded mid-gate): the http
        // surface still applies, so raw http credentials never display.
        crate::tools::redact_display_params(&action_name, &parameters, &[])
    };

    // WI#308 (run-33 AQ-2): mission runs execute unsupervised by
    // construction, so the prompt approving a run-spawning verb must say
    // what the human is really authorizing. WI#356 (run-40 BF-1): the
    // prompt must also disclose the fan-out — the spawned thread may steer
    // any of the owner's missions, not just the one that spawned it.
    // Run-107 GM-1 + run-111 HB-2: the steering a Mission thread may do is
    // narrowed to fire, pause, and lookup-keyed goal/focus/criteria/retry
    // updates — cadence, webhook secret, budget, rename,
    // notification-channel, create, delete and resume changes stay
    // foreground-only — so the disclosure names the remaining reach.
    let description = if crate::bridge::effect_adapter::MISSION_RUN_SPAWNING_ACTION_NAMES
        .contains(&action_name.as_str())
    {
        format!(
            "Tool '{}' requires {} (gate: {gate_name}). Approved mission runs execute unsupervised: the spawned mission threads do not pause for approval and may steer any of your missions (fire, pause, and goal, focus, success-criteria or retry-policy updates) without asking.",
            action_name,
            resume_kind.kind_name()
        )
    } else {
        format!(
            "Tool '{}' requires {} (gate: {gate_name})",
            action_name,
            resume_kind.kind_name()
        )
    };

    let pending = PendingGate {
        request_id: uuid::Uuid::new_v4(),
        gate_name: gate_name.clone(),
        user_id: message.user_id.clone(),
        thread_id,
        conversation_id,
        source_channel: message.channel.clone(),
        action_name: action_name.clone(),
        call_id,
        parameters,
        display_parameters: Some(redacted_params),
        description,
        resume_kind,
        created_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now() + state.pending_gate_expiry,
        original_message: None,
        resume_output,
    };

    insert_and_notify_pending_gate(channels, state, message, pending).await
}

fn shared_channel_blocks_gate(
    message: &IncomingMessage,
    resume_kind: &lunarwing_engine::ResumeKind,
) -> bool {
    matches!(resume_kind, lunarwing_engine::ResumeKind::Approval { .. })
        && message.is_shared_conversation()
}

fn is_valid_tool_permission_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
}

async fn persist_always_allow(state: &EngineState, pending: &PendingGate) {
    if !is_valid_tool_permission_name(&pending.action_name) {
        debug!(
            tool = %pending.action_name,
            "Skipping persisted AlwaysAllow for invalid tool name"
        );
        return;
    }

    let allows_always = state
        .effect_adapter
        .tools()
        .get_resolved(&pending.action_name)
        .await
        .map(|(_, tool)| tool.allows_always_approval(&pending.parameters))
        .unwrap_or(false);
    if !allows_always {
        debug!(
            tool = %pending.action_name,
            "Skipping persisted AlwaysAllow for tool that disallows it"
        );
        return;
    }

    let Some(store) = state.effect_adapter.settings_store().await else {
        return;
    };

    let key = crate::tools::permissions::permission_setting_key(&pending.action_name);
    let value = serde_json::to_value(crate::tools::permissions::PermissionState::AlwaysAllow)
        .unwrap_or_else(|_| serde_json::json!("always_allow"));
    match store.set_setting(&pending.user_id, &key, &value).await {
        Ok(()) => {}
        Err(error) => {
            tracing::warn!(
                tool = %pending.action_name,
                user_id = %pending.user_id,
                %error,
                "resolve_gate: failed to persist AlwaysAllow"
            );
        }
    }
}

async fn enable_always_allow(state: &EngineState, pending: &PendingGate) {
    if matches!(pending.action_name.as_str(), "gitlab_tool" | "gitlab-tool")
        && crate::tools::permissions::gitlab_permission_alias_conflict(state.effect_adapter.tools())
            .await
    {
        return;
    }
    state
        .effect_adapter
        .auto_approve_tool(&pending.user_id, &pending.action_name)
        .await;
    if let Some(registry_name) = legacy_extension_alias(&pending.action_name) {
        state
            .effect_adapter
            .auto_approve_tool(&pending.user_id, &registry_name)
            .await;
    }
    persist_always_allow(state, pending).await;
}

fn resolved_action_event(
    pending: &PendingGate,
    step_id: lunarwing_engine::StepId,
    result: &lunarwing_engine::ActionResult,
) -> lunarwing_engine::EventKind {
    lunarwing_engine::EventKind::ActionExecuted {
        step_id,
        action_name: pending.action_name.clone(),
        call_id: pending.call_id.clone(),
        duration_ms: result.duration.as_millis() as u64,
        params_summary: lunarwing_engine::types::event::summarize_params(
            &pending.action_name,
            &pending.parameters,
        ),
        result_preview: lunarwing_engine::types::event::preview_from_output(&result.output),
    }
}

enum PendingActionOutcome {
    Response(Option<String>),
    GatePaused(Option<String>),
    ExecutionStopped,
}

impl PendingActionOutcome {
    fn into_response(self) -> Option<String> {
        match self {
            Self::Response(response) => response,
            Self::GatePaused(response) => response,
            Self::ExecutionStopped => Some(String::new()),
        }
    }
}

struct PendingActionApproval {
    already_granted: bool,
    event: Option<(String, bool)>,
    enable_always: bool,
}

async fn finalize_silently_stopped_thread(
    state: &EngineState,
    conversation_id: lunarwing_engine::ConversationId,
    thread_id: lunarwing_engine::ThreadId,
    user_id: &str,
) -> Result<(), Error> {
    state
        .thread_manager
        .finalize_waiting_thread_as_stopped(thread_id, user_id)
        .await
        .map_err(|error| engine_err("finalize stopped thread", error))?;
    state
        .conversation_manager
        .record_thread_outcome(conversation_id, thread_id, &ThreadOutcome::Stopped)
        .await
        .map_err(|error| engine_err("untrack stopped thread", error))
}

async fn finalize_silently_stopped_pending_thread(
    state: &EngineState,
    pending: &PendingGate,
) -> Result<(), Error> {
    finalize_silently_stopped_thread(
        state,
        pending.conversation_id,
        pending.thread_id,
        &pending.user_id,
    )
    .await
}

async fn resume_engine_thread(
    state: &EngineState,
    pending: &PendingGate,
    user_id: &str,
    injected_message: Option<lunarwing_engine::ThreadMessage>,
    approval_event: Option<(String, bool)>,
    resolved_call_id: Option<String>,
) -> Result<(), Error> {
    state
        .conversation_manager
        .drain_pending_steer_notes(pending.conversation_id, user_id, pending.thread_id)
        .await
        .map_err(|error| engine_err("drain steer notes", error))?;
    state
        .thread_manager
        .resume_thread(
            pending.thread_id,
            user_id.to_string(),
            injected_message,
            approval_event,
            resolved_call_id,
        )
        .await
        .map_err(|error| engine_err("resume error", error))
}

async fn execute_pending_gate_action(
    agent: &Agent,
    state: &EngineState,
    message: &IncomingMessage,
    pending: &PendingGate,
    approval: PendingActionApproval,
) -> Result<PendingActionOutcome, Error> {
    let thread = state
        .store
        .load_thread(pending.thread_id)
        .await
        .map_err(|e| engine_err("load thread", e))?
        .ok_or_else(|| engine_err("load thread", "thread not found"))?;

    let lease = state
        .thread_manager
        .leases
        .find_lease_for_action(pending.thread_id, &pending.action_name)
        .await
        .ok_or_else(|| {
            engine_err(
                "resume lease",
                format!("no active lease covers action '{}'", pending.action_name),
            )
        })?;

    let exec_ctx = lunarwing_engine::ThreadExecutionContext {
        thread_id: pending.thread_id,
        thread_type: thread.thread_type,
        project_id: thread.project_id,
        user_id: thread.user_id.clone(),
        step_id: lunarwing_engine::StepId::new(),
        current_call_id: Some(pending.call_id.clone()),
        source_channel: Some(pending.source_channel.clone()),
        supervised_mode: thread.config.supervised_mode,
        shared_conversation: thread.config.shared_conversation,
        supervised_timeout_secs: thread.config.supervised_timeout_secs,
        prompt_context: lunarwing_engine::prompt_context_from_thread_messages(&thread.messages),
    };

    let event_rx = state.thread_manager.subscribe_events();
    // Register the resolving window so /interrupt can see and cancel the
    // inline action — otherwise the interrupt either reports "nothing to
    // interrupt" while the side effect runs, or finalizes the waiting state
    // invisibly mid-execution.
    let resolve_token = state
        .thread_manager
        .begin_resolving(pending.thread_id)
        .await;
    let exec_result = state
        .effect_adapter
        .execute_resolved_pending_action(
            &pending.action_name,
            pending.parameters.clone(),
            &lease,
            &exec_ctx,
            approval.already_granted,
        )
        .await;
    state.thread_manager.end_resolving(pending.thread_id).await;
    match exec_result {
        Ok(result) => {
            if resolve_token.is_cancelled() {
                // Interrupted mid-action: the side effect already happened, so
                // persist its result directly for audit (the waiting thread
                // may already be finalized), then stop without resuming.
                let event = resolved_action_event(pending, exec_ctx.step_id, &result);
                if let Err(error) = state
                    .store
                    .append_events(&[lunarwing_engine::ThreadEvent::new(pending.thread_id, event)])
                    .await
                {
                    debug!(thread_id = %pending.thread_id, %error, "failed to persist interrupted action result");
                }
                let _ = finalize_silently_stopped_pending_thread(state, pending).await;
                return Ok(stopped_pending_action(&agent.channels, message));
            }
            // The user explicitly chose "always": persist the tool-level
            // grant even when the invocation itself failed (tool errors are
            // `Ok(ActionResult { is_error: true })`); `ssh` remains gated on
            // a successful command. See `action_allows_always_persistence`.
            if approval.enable_always
                && action_allows_always_persistence(&pending.action_name, &result)
            {
                enable_always_allow(state, pending).await;
            }
            state
                .thread_manager
                .record_waiting_event(
                    pending.thread_id,
                    &message.user_id,
                    resolved_action_event(pending, exec_ctx.step_id, &result),
                )
                .await
                .map_err(|error| engine_err("record approved action", error))?;
            resume_engine_thread(
                state,
                pending,
                &message.user_id,
                Some(resumed_action_result_message(
                    &pending.call_id,
                    &pending.action_name,
                    &result.output,
                    approval.already_granted,
                )),
                approval.event,
                Some(pending.call_id.clone()),
            )
            .await?;
            await_thread_outcome(
                agent,
                state,
                message,
                pending.conversation_id,
                pending.thread_id,
                event_rx,
            )
            .await
            .map(PendingActionOutcome::Response)
        }
        Err(lunarwing_engine::EngineError::GatePaused {
            gate_name,
            action_name,
            call_id,
            parameters,
            resume_kind,
            resume_output,
        }) => {
            let display_parameters = state
                .effect_adapter
                .tools()
                .get(&action_name)
                .await
                // WI#392 (FI-5): http/web_fetch declare no sensitive_params;
                // the re-gated prompt needs the shared http-surface redaction.
                .map(|tool| {
                    crate::tools::redact_display_params(
                        &action_name,
                        &parameters,
                        tool.sensitive_params(),
                    )
                });
            let pending_gate = PendingGate {
                request_id: uuid::Uuid::new_v4(),
                gate_name,
                user_id: message.user_id.clone(),
                thread_id: pending.thread_id,
                conversation_id: pending.conversation_id,
                source_channel: message.channel.clone(),
                action_name: action_name.clone(),
                call_id,
                parameters: *parameters,
                display_parameters,
                description: format!(
                    "Tool '{}' requires {}.",
                    action_name,
                    resume_kind.kind_name()
                ),
                resume_kind: *resume_kind,
                created_at: chrono::Utc::now(),
                expires_at: chrono::Utc::now() + state.pending_gate_expiry,
                original_message: None,
                resume_output: resume_output.map(|value| *value),
            };
            insert_and_notify_pending_gate(&agent.channels, state, message, pending_gate)
                .await
                .map(PendingActionOutcome::GatePaused)
        }
        Err(lunarwing_engine::EngineError::ExecutionStopped) => {
            finalize_silently_stopped_pending_thread(state, pending).await?;
            Ok(stopped_pending_action(&agent.channels, message))
        }
        Err(e) => Err(engine_err("execute pending gate action", e)),
    }
}

/// An approved action stopped while it ran inline: `/interrupt` cancelled the resolving
/// window, or the coordination gate stopped it silently. The empty sentinel reads as
/// `no_reply`, so the message finishes `interrupted` like an engine thread that ends
/// `ThreadOutcome::Stopped` (TUI design 8.2.3).
fn stopped_pending_action(
    channels: &crate::channels::ChannelManager,
    message: &IncomingMessage,
) -> PendingActionOutcome {
    channels.note_turn_outcome(message.id, TurnOutcome::Interrupted);
    PendingActionOutcome::ExecutionStopped
}

/// Fixed namespace for the deterministic user-default project id (WI#490).
///
/// Both default-project creation sites derive the id from the owner's user id
/// alone, so two concurrent first messages (or a boot racing a message) mint
/// the *same* record instead of two rows with different `ProjectId`s. The
/// value is arbitrary but frozen: changing it would give a user with no
/// existing default a different id, which is harmless but pointless.
const DEFAULT_PROJECT_ID_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x3f1f_7a52_9c4e_4f6b_8d21_5e0c_9b7a_1d64);

/// The id a user's `"default"` project always gets (WI#490).
///
/// Deterministic across processes and restarts, so the unlocked
/// check-then-create in [`resolve_user_project`] is idempotent: every racer
/// writes the same record (same id ⇒ same map key ⇒ same
/// `engine/projects/default--<id8>/` directory), and a later resolution sees
/// exactly one `"default"` project. It also keeps missions attached to that
/// directory when an unloadable project.json is re-created at boot or on a
/// user's next message. HybridStore preserves that record first (WI#535).
fn default_project_id(user_id: &str) -> lunarwing_engine::ProjectId {
    lunarwing_engine::ProjectId(uuid::Uuid::new_v5(
        &DEFAULT_PROJECT_ID_NAMESPACE,
        user_id.as_bytes(),
    ))
}

/// A fresh `"default"` project carrying the deterministic per-user id.
fn new_default_project(user_id: &str, description: &str) -> Project {
    let mut project = Project::new(user_id, "default", description);
    project.id = default_project_id(user_id);
    project
}

/// Resolve the default project for a user, creating one if needed.
///
/// In multi-user deployments each user gets their own project so threads,
/// missions, and memory docs are isolated. The owner's project (passed as
/// `fallback`) is used when the user IS the owner, avoiding an extra store
/// lookup in the common single-user case.
async fn resolve_user_project(
    store: &Arc<dyn Store>,
    user_id: &str,
    fallback: lunarwing_engine::ProjectId,
) -> Result<lunarwing_engine::ProjectId, Error> {
    // Fast path: check if fallback project belongs to this user
    if let Ok(Some(project)) = store.load_project(fallback).await
        && project.is_owned_by(user_id)
    {
        return Ok(fallback);
    }

    // Look for an existing default project owned by this user. The pick is
    // deterministic (WI#321) so a conversation cannot land in a different
    // "default" project on each resolution; the duplicate warning is emitted
    // once at boot by `warn_duplicate_default_projects`, never here, because
    // this path runs for every message.
    let projects = store
        .list_projects(user_id)
        .await
        .map_err(|e| engine_err("project lookup", e))?;

    let defaults: Vec<&lunarwing_engine::Project> = projects.iter().collect();
    if let Some(project) = canonical_default_project(&defaults) {
        return Ok(project.id);
    }

    // Create a new default project for this user. The id is derived from the
    // user id (WI#490) so a concurrent first message that reached the same
    // "no default" answer writes the same record instead of a second one.
    let project = new_default_project(user_id, "Default project");
    let pid = project.id;
    store
        .save_project(&project)
        .await
        .map_err(|e| engine_err("create project", e))?;
    debug!(user_id, project_id = %pid, "created default project for user");
    Ok(pid)
}

/// Resolve the owner's default project during engine initialization.
async fn resolve_owner_default_project(
    store: &Arc<dyn Store>,
    owner_id: &str,
) -> Result<lunarwing_engine::ProjectId, Error> {
    // Keep this pick deterministic (WI#321); duplicate defaults are reported
    // once by the store's boot scan, not on this path.
    let owner_projects = store
        .list_projects(owner_id)
        .await
        .map_err(|e| engine_err("store error", e))?;
    let owner_defaults: Vec<&Project> = owner_projects.iter().collect();
    if let Some(project) = canonical_default_project(&owner_defaults) {
        return Ok(project.id);
    }

    // Same deterministic id as the message path (WI#490), so boot and a
    // first message can never split the owner's default project.
    let project = new_default_project(owner_id, "Default project for engine v2");
    let project_id = project.id;
    store
        .save_project(&project)
        .await
        .map_err(|e| engine_err("store error", e))?;
    Ok(project_id)
}

/// Persistent engine state that lives across messages.
#[derive(Clone)]
struct EngineState {
    thread_manager: Arc<ThreadManager>,
    conversation_manager: Arc<ConversationManager>,
    effect_adapter: Arc<EffectBridgeAdapter>,
    store: Arc<dyn Store>,
    default_project_id: lunarwing_engine::ProjectId,
    owner_user_id: String,
    skill_catalog: Arc<lunarwing_skills::catalog::SkillCatalog>,
    /// Unified pending gate store — keyed by (user_id, thread_id).
    pending_gates: Arc<crate::gate::store::PendingGateStore>,
    /// SSE manager for broadcasting AppEvents to the web gateway.
    sse: Option<Arc<SseManager>>,
    /// V1 database for writing conversation messages (gateway reads from here).
    db: Option<Arc<dyn Database>>,
    /// Secrets store for storing credentials after auth flow.
    secrets_store: Option<Arc<dyn crate::secrets::SecretsStore + Send + Sync>>,
    /// Centralized auth manager for setup instruction lookup and credential checks.
    auth_manager: Option<Arc<AuthManager>>,
    /// Configured pending gate expiry, resolved from the environment, DB-backed
    /// settings, or default at init and bounded to the supported range.
    pending_gate_expiry: chrono::Duration,
}

/// Global engine state, initialized on first use.
static ENGINE_STATE: OnceLock<RwLock<Option<EngineState>>> = OnceLock::new();

enum PendingGateResolution {
    None,
    Resolved(Box<PendingGate>),
    Ambiguous,
}

fn parse_engine_thread_id(scope: Option<&str>) -> Option<lunarwing_engine::ThreadId> {
    scope
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .map(lunarwing_engine::ThreadId)
}

fn parse_scope_uuid(scope: Option<&str>) -> Option<uuid::Uuid> {
    scope.and_then(|s| uuid::Uuid::parse_str(s).ok())
}

/// Resolve the v1 conversation ID for a message, handling both UUID and
/// non-UUID scopes (XMPP room JIDs, WeeChat buffers, etc.).
async fn resolve_v1_conversation_for_message(
    db: &dyn Database,
    message: &IncomingMessage,
) -> Option<uuid::Uuid> {
    if let Some(scope) = message.conversation_scope() {
        match db
            .get_or_create_scoped_conversation(&message.channel, &message.user_id, scope)
            .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(
                    channel = %message.channel,
                    user_id = %message.user_id,
                    "failed to resolve scoped conversation: {e}"
                );
                None
            }
        }
    } else {
        db.get_or_create_assistant_conversation(&message.user_id, &message.channel)
            .await
            .ok()
    }
}

async fn reconcile_pending_gate_state(
    store: &Arc<dyn Store>,
    pending_gates: &crate::gate::store::PendingGateStore,
) -> Result<(), Error> {
    let restored_gates = pending_gates.list_all().await;
    let gate_keys: HashSet<_> = restored_gates.iter().map(PendingGate::key).collect();

    for gate in &restored_gates {
        // Authentication-fallback gates park no thread: they outlive it by
        // design and are reconciled by expiry, not thread state (WI#332).
        if gate_outlives_thread(gate) {
            continue;
        }
        let thread = match store.load_thread(gate.thread_id).await {
            Ok(thread) => thread,
            Err(error) => {
                tracing::warn!(thread_id = %gate.thread_id, %error, "failed to inspect pending-gate thread");
                continue;
            }
        };
        let Some(thread) = thread else {
            let _ = pending_gates.discard(&gate.key()).await;
            continue;
        };

        if thread.state != lunarwing_engine::ThreadState::Waiting
            || !thread.is_owned_by(&gate.user_id)
        {
            let _ = pending_gates.discard(&gate.key()).await;
        }
    }

    let projects = store
        .list_all_projects()
        .await
        .map_err(|e| engine_err("list all projects", e))?;
    for project in projects {
        let threads = match store.list_all_threads(project.id).await {
            Ok(threads) => threads,
            Err(error) => {
                tracing::warn!(project_id = %project.id, %error, "failed to list threads during pending-gate reconciliation");
                continue;
            }
        };
        for mut thread in threads {
            if thread.state != lunarwing_engine::ThreadState::Waiting {
                continue;
            }
            let key = PendingGateKey {
                user_id: thread.user_id.clone(),
                thread_id: thread.id,
            };
            if gate_keys.contains(&key) {
                continue;
            }

            if let Err(e) = thread.transition_to(
                lunarwing_engine::ThreadState::Failed,
                Some("pending gate missing during recovery".into()),
            ) {
                debug!(thread_id = %thread.id, error = %e, "failed to reconcile waiting thread");
                continue;
            }
            if let Err(error) = store.save_thread(&thread).await {
                tracing::warn!(thread_id = %thread.id, %error, "failed to save reconciled waiting thread");
            }
        }
    }

    Ok(())
}

/// True for gates that are not parked on a `Waiting` thread. The
/// authentication-fallback gate is inserted after its owning thread already
/// completed (`router/outcome.rs` `auth_fallback`) and is resolved by
/// re-dispatching the original message, never by resuming the thread — so the
/// waiting-thread liveness rule must not apply to it. Such gates stay
/// actionable until expiry (WI#332, MR !1528 DJ-1).
fn gate_outlives_thread(gate: &PendingGate) -> bool {
    gate.outlives_thread()
}

/// A pending gate stays actionable only while its owning thread is parked on
/// it: the thread must exist, still be `Waiting`, and belong to the gate's
/// user — the same validity rule boot-time [`reconcile_pending_gate_state`]
/// enforces (WI#332). Gates that outlive their thread by design
/// ([`gate_outlives_thread`]) are always live here. A store read error treats
/// the gate as live so a transient failure neither hides it from the UI nor
/// drops it prematurely.
async fn gate_thread_is_live(store: &Arc<dyn Store>, gate: &PendingGate) -> bool {
    if gate_outlives_thread(gate) {
        return true;
    }
    match store.load_thread(gate.thread_id).await {
        Ok(Some(thread)) => {
            thread.state == lunarwing_engine::ThreadState::Waiting
                && thread.is_owned_by(&gate.user_id)
        }
        Ok(None) => false,
        Err(error) => {
            debug!(
                thread_id = %gate.thread_id,
                %error,
                "pending-gate liveness check failed; treating gate as live"
            );
            true
        }
    }
}

/// Drop gates whose owning thread is gone or no longer `Waiting` (WI#332).
async fn filter_live_pending_gates(
    store: &Arc<dyn Store>,
    gates: Vec<PendingGate>,
) -> Vec<PendingGate> {
    let mut live = Vec::with_capacity(gates.len());
    for gate in gates {
        if gate_thread_is_live(store, &gate).await {
            live.push(gate);
        }
    }
    live
}

/// Discard pending gates whose owning thread vanished or left `Waiting`
/// without the gate being resolved (WI#332). Returns the discarded gates so
/// the caller can clear them from connected gateway clients. The discard is
/// request-id checked ([`crate::gate::store::PendingGateStore::discard_if_request`]):
/// a replacement gate parked under the same key while the liveness read was
/// in flight wins the race and is left untouched. A gate already consumed by
/// an in-flight resolution is gone from the store, so `NotFound` is the
/// common no-op and not an error. When persistence removal fails, the
/// in-memory entry is already gone — the gate is effectively discarded, so it
/// is still audited and returned for broadcast instead of leaving an orphaned
/// prompt until the next snapshot (MR !1528 DJ-4).
async fn discard_gates_with_dead_threads(state: &EngineState) -> Vec<PendingGate> {
    let mut discarded = Vec::new();
    for gate in state.pending_gates.list_all().await {
        if gate_thread_is_live(&state.store, &gate).await {
            continue;
        }
        match state
            .pending_gates
            .discard_if_request(&gate.key(), gate.request_id)
            .await
        {
            Ok(()) => discarded.push(gate),
            Err(crate::gate::store::GateStoreError::NotFound)
            | Err(crate::gate::store::GateStoreError::RequestIdMismatch) => {}
            Err(error) => {
                tracing::warn!(
                    thread_id = %gate.thread_id,
                    %error,
                    "engine v2: dead-thread gate discarded in memory; persisted row removal failed"
                );
                discarded.push(gate);
            }
        }
    }
    discarded
}

/// Tell connected gateway clients that a discarded gate is gone so any open
/// approval prompt clears (same shape as the expiry path's `GateResolved`).
fn broadcast_dead_gate_resolutions(state: &EngineState, discarded: &[PendingGate]) {
    let Some(ref sse) = state.sse else {
        return;
    };
    for gate in discarded {
        sse.broadcast_for_user(
            &gate.user_id,
            AppEvent::GateResolved {
                request_id: gate.request_id.to_string(),
                gate_name: gate.gate_name.clone(),
                tool_name: gate.action_name.clone(),
                resolution: "thread_terminated".into(),
                message: "The gated thread ended before this request was resolved.".into(),
                thread_id: Some(gate.thread_id.to_string()),
            },
        );
    }
}

/// How an expired gate was disposed of inside its key reservation.
enum ExpiredGateDisposition {
    /// The paused thread was resumed with an injected expiry result; a
    /// watcher must await its outcome and deliver the reply.
    Resumed,
    /// Resume was impossible; the thread was finalized as failed and the
    /// source channel was notified.
    Finalized,
    /// Nothing was done (thread vanished, changed state, or a replacement
    /// gate won the race).
    Skipped,
}

/// Result message injected when a pending gate expires unresolved, so the
/// resumed model turn can wrap up instead of retrying the action.
fn expired_gate_action_result_message(gate: &PendingGate) -> lunarwing_engine::ThreadMessage {
    let waited_minutes = (gate.expires_at - gate.created_at).num_minutes().max(1);
    lunarwing_engine::ThreadMessage::action_result(
        &gate.call_id,
        &gate.action_name,
        format!(
            "The {} request for this action expired after {waited_minutes} minute(s) without a user response. The action was NOT executed. Do not retry it and do not call other tools that need approval; briefly tell the user the request expired and wrap up with what you have.",
            gate.resume_kind.kind_name()
        ),
    )
}

/// Handle gates that expired without resolution.
///
/// Work item #108: expiry used to finalize the paused thread as failed with
/// no resume and no channel notification, leaving the conversation without a
/// reply. Now the thread is resumed with an injected expired-gate action
/// result — the same shape as a denial — so the model wraps the turn up and
/// the reply reaches the gate's source channel. Threads that cannot be
/// resumed still fail closed, but the channel is always told what happened.
async fn handle_expired_gates(
    state: &EngineState,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    expired_gates: &[PendingGate],
) {
    for gate in expired_gates {
        let key = gate.key();
        // Load + state checks happen BEFORE taking the per-key reservation: a
        // replacement gate inserted while the load was in flight must win,
        // so the presence check runs last. Unrelated gate keys remain unlocked
        // across finalization and its DB I/O.
        let Some(thread) = state.store.load_thread(gate.thread_id).await.ok().flatten() else {
            continue;
        };
        if thread.state != lunarwing_engine::ThreadState::Waiting
            || !thread.is_owned_by(&gate.user_id)
        {
            continue;
        }
        let mut resumed = false;
        state
            .pending_gates
            .run_if_absent(&key, || {
                let resumed = &mut resumed;
                async move {
                    match begin_expired_gate_resume(state, channels, hooks, gate).await {
                        ExpiredGateDisposition::Resumed => {
                            *resumed = true;
                            true
                        }
                        ExpiredGateDisposition::Finalized => true,
                        ExpiredGateDisposition::Skipped => false,
                    }
                }
            })
            .await;
        if resumed {
            spawn_expired_gate_outcome_watcher(
                gate.clone(),
                thread.created_at,
                std::sync::Arc::clone(channels),
                Arc::clone(hooks),
            );
        }
    }
}

/// Resume the thread paused on an expired gate, falling back to fail-closed
/// finalization (with a channel notice) when resume is impossible.
///
/// Runs inside the gate key reservation: only the resume *initiation* happens
/// here; awaiting the resumed thread's outcome is the watcher's job so the
/// reservation and the caller (ingress or sweep) are not held for the run.
async fn begin_expired_gate_resume(
    state: &EngineState,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    gate: &PendingGate,
) -> ExpiredGateDisposition {
    // Tell the gateway the request is gone so any open approval prompt clears.
    if let Some(ref sse) = state.sse {
        sse.broadcast_for_user(
            &gate.user_id,
            AppEvent::GateResolved {
                request_id: gate.request_id.to_string(),
                gate_name: gate.gate_name.clone(),
                tool_name: gate.action_name.clone(),
                resolution: "expired".into(),
                message: "Approval request expired. Resuming the paused turn.".into(),
                thread_id: Some(gate.thread_id.to_string()),
            },
        );
    }

    // Steer notes are a best-effort extra here: a conversation that is not in
    // the in-memory map (e.g. gates restored from persistence after a daemon
    // restart, before the user's conversations are bootstrapped) must not
    // block the resume itself.
    if let Err(error) = state
        .conversation_manager
        .drain_pending_steer_notes(gate.conversation_id, &gate.user_id, gate.thread_id)
        .await
    {
        debug!(
            thread_id = %gate.thread_id,
            %error,
            "skipping steer-note drain for expired-gate resume"
        );
    }

    match state
        .thread_manager
        .resume_thread(
            gate.thread_id,
            gate.user_id.clone(),
            Some(expired_gate_action_result_message(gate)),
            Some((gate.call_id.clone(), false)),
            Some(gate.call_id.clone()),
        )
        .await
    {
        Ok(()) => ExpiredGateDisposition::Resumed,
        Err(error) => {
            debug!(
                thread_id = %gate.thread_id,
                %error,
                "expired-gate resume failed; finalizing thread as failed"
            );
            // Route through the ThreadManager so expiry finalizes like any
            // other terminal path: terminal transition, lease revocation,
            // events — then untrack from conversation state.
            match state
                .thread_manager
                .finalize_waiting_thread_as_failed(
                    gate.thread_id,
                    &gate.user_id,
                    "pending gate expired",
                )
                .await
            {
                Ok(true) => {
                    state
                        .conversation_manager
                        .untrack_thread(gate.conversation_id, gate.thread_id)
                        .await;
                    deliver_expired_gate_text(
                        state,
                        channels,
                        hooks,
                        gate,
                        format!(
                            "The {} request for tool '{}' expired, and the paused turn could not be resumed. Send your request again to retry.",
                            gate.resume_kind.kind_name(),
                            gate.action_name
                        ),
                    )
                    .await;
                    ExpiredGateDisposition::Finalized
                }
                Ok(false) => ExpiredGateDisposition::Skipped,
                Err(error) => {
                    debug!(thread_id = %gate.thread_id, %error, "failed to expire waiting thread");
                    ExpiredGateDisposition::Skipped
                }
            }
        }
    }
}

/// Detached watcher for a thread resumed by gate expiry: waits for the
/// terminal outcome, records it, and delivers the reply to the source
/// channel. Runs against the global engine state because the caller's
/// borrow cannot enter a spawned task.
fn spawn_expired_gate_outcome_watcher(
    gate: PendingGate,
    run_started_at: chrono::DateTime<chrono::Utc>,
    channels: std::sync::Arc<crate::channels::ChannelManager>,
    hooks: Arc<crate::hooks::HookRegistry>,
) {
    tokio::spawn(async move {
        let Some(lock) = ENGINE_STATE.get() else {
            return;
        };
        let guard = lock.read().await;
        let Some(state) = guard.as_ref() else {
            return;
        };
        await_expired_gate_resume_outcome(state, &channels, &hooks, &gate, run_started_at).await;
    });
}

/// Wait for a thread resumed after gate expiry to finish, then record the
/// outcome and deliver the reply to the gate's source channel.
async fn await_expired_gate_resume_outcome(
    state: &EngineState,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    gate: &PendingGate,
    run_started_at: chrono::DateTime<chrono::Utc>,
) {
    const OUTCOME_TIMEOUT_SECS: u64 =
        lunarwing_engine::executor::orchestrator::ORCHESTRATOR_TIMEOUT_SECS + 10;
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(OUTCOME_TIMEOUT_SECS);

    // Poll-then-join like `await_thread_outcome`, scoped to this resume rather
    // than a later turn that may adopt the same thread id.
    while state
        .thread_manager
        .is_run_running(gate.thread_id, run_started_at)
        .await
    {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                thread_id = %gate.thread_id,
                timeout_secs = OUTCOME_TIMEOUT_SECS,
                "expired-gate resume watcher timed out — joining to avoid a leak"
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    let outcome = match state
        .thread_manager
        .join_thread_for_run(gate.thread_id, run_started_at)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            debug!(
                thread_id = %gate.thread_id,
                %error,
                "failed to join thread resumed after gate expiry"
            );
            return;
        }
    };
    if !state
        .thread_manager
        .claim_thread_completion(gate.thread_id, run_started_at)
        .await
    {
        debug!(
            thread_id = %gate.thread_id,
            "another waiter already completed the expired-gate resume"
        );
        return;
    }

    if let ThreadOutcome::GatePaused {
        ref action_name, ..
    } = outcome
    {
        // The wrap-up asked for another gate despite the injected do-not-retry
        // result. Re-arming with no user in the loop risks an expire/resume
        // loop, so end the turn instead and say so.
        finalize_regated_expired_turn(state, channels, hooks, gate, action_name).await;
        return;
    }

    if let Err(error) = state
        .conversation_manager
        .record_thread_outcome(gate.conversation_id, gate.thread_id, &outcome)
        .await
    {
        debug!(
            thread_id = %gate.thread_id,
            %error,
            "failed to record expired-gate resume outcome"
        );
    }

    let text = match &outcome {
        ThreadOutcome::Completed {
            response: Some(text),
        } if !text.is_empty() => text.clone(),
        // An operator stopped the wrap-up (e.g. /interrupt); that control
        // path already answered the user.
        ThreadOutcome::Stopped => return,
        ThreadOutcome::GatePaused { .. } => return,
        ThreadOutcome::Completed { .. }
        | ThreadOutcome::MaxIterations
        | ThreadOutcome::Failed { .. } => format!(
            "The {} request for tool '{}' expired, so that action was skipped and the paused turn was ended. Send your request again to retry.",
            gate.resume_kind.kind_name(),
            gate.action_name
        ),
    };
    deliver_expired_gate_text(state, channels, hooks, gate, text).await;
}

/// End a turn whose expiry-resume wrap-up re-paused on another gate.
///
/// The thread is finalized as stopped and the source channel is told. Any
/// pending gate armed for the thread while the watcher was in flight is
/// discarded first: the turn is over, so a leftover gate would sit as an
/// orphan (pointing at a stopped thread) until boot reconcile or the expiry
/// sweep cleaned it up (WI#300). `NotFound` is the common case — nothing was
/// armed — and is not an error.
async fn finalize_regated_expired_turn(
    state: &EngineState,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    gate: &PendingGate,
    new_action: &str,
) {
    let key = PendingGateKey {
        user_id: gate.user_id.clone(),
        thread_id: gate.thread_id,
    };
    if let Err(error) = state.pending_gates.discard(&key).await
        && !matches!(error, crate::gate::store::GateStoreError::NotFound)
    {
        debug!(
            thread_id = %gate.thread_id,
            %error,
            "failed to discard re-armed gate after expiry resume"
        );
    }
    if let Err(error) =
        finalize_silently_stopped_thread(state, gate.conversation_id, gate.thread_id, &gate.user_id)
            .await
    {
        debug!(
            thread_id = %gate.thread_id,
            %error,
            "failed to finalize re-gated thread after expiry resume"
        );
    }
    deliver_expired_gate_text(
        state,
        channels,
        hooks,
        gate,
        format!(
            "The {} request for tool '{}' expired, so that action was skipped. While wrapping up, the agent requested another approval ('{new_action}'), so the turn was ended. Send your request again to retry.",
            gate.resume_kind.kind_name(),
            gate.action_name
        ),
    )
    .await;
}

/// Recover the v1 conversation scope from the engine conversation key
/// (`channel:scope`), if the gate's conversation is known and scoped.
async fn expired_gate_v1_scope(state: &EngineState, gate: &PendingGate) -> Option<String> {
    let conversation = state
        .conversation_manager
        .get_conversation(gate.conversation_id)
        .await?;
    conversation
        .channel
        .strip_prefix(&format!("{}:", gate.source_channel))
        .map(str::to_string)
}

/// Deliver expiry-related text to the gate's source channel with the same
/// hook, SSE, and v1-history treatment as mission notifications.
async fn deliver_expired_gate_text(
    state: &EngineState,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    gate: &PendingGate,
    text: String,
) {
    let thread_id = gate.thread_id.to_string();
    let transform_event = crate::hooks::HookEvent::ResponseTransform {
        user_id: gate.user_id.clone(),
        thread_id: thread_id.clone(),
        response: text.clone(),
        channel: Some(gate.source_channel.clone()),
        policy_scope: Some(gate.user_id.clone()),
    };
    let transformed = match hooks.run(&transform_event).await {
        Err(error) => {
            tracing::warn!(
                channel = %gate.source_channel,
                %error,
                "TransformResponse hook blocked expired-gate reply"
            );
            return;
        }
        Ok(crate::hooks::HookOutcome::Continue {
            modified: Some(content),
        }) => content,
        _ => text,
    };
    let outbound_event = crate::hooks::HookEvent::Outbound {
        user_id: gate.user_id.clone(),
        channel: gate.source_channel.clone(),
        content: transformed.clone(),
        thread_id: Some(thread_id.clone()),
        policy_scope: Some(gate.user_id.clone()),
    };
    let outbound = match hooks.run(&outbound_event).await {
        Err(error) => {
            tracing::warn!(
                channel = %gate.source_channel,
                %error,
                "BeforeOutbound hook blocked expired-gate reply"
            );
            return;
        }
        Ok(crate::hooks::HookOutcome::Continue {
            modified: Some(content),
        }) => content,
        _ => transformed,
    };

    let delivery = channels
        .broadcast(
            &gate.source_channel,
            &gate.user_id,
            OutgoingResponse::text(outbound.clone()).in_thread(thread_id.clone()),
        )
        .await;
    if let Err(error) = &delivery {
        debug!(
            channel = %gate.source_channel,
            %error,
            "failed to deliver expired-gate reply"
        );
    }

    if (gate.source_channel != "gateway" || delivery.is_err())
        && let Some(ref sse) = state.sse
    {
        sse.broadcast_for_user(
            &gate.user_id,
            AppEvent::Response {
                content: outbound.clone(),
                thread_id,
            },
        );
    }

    if let Some(ref db) = state.db {
        let v1_conv_id = match expired_gate_v1_scope(state, gate).await {
            Some(scope) => db
                .get_or_create_scoped_conversation(&gate.source_channel, &gate.user_id, &scope)
                .await
                .ok(),
            None => db
                .get_or_create_assistant_conversation(&gate.user_id, &gate.source_channel)
                .await
                .ok(),
        };
        if let Some(cid) = v1_conv_id
            && let Err(error) = db
                .add_conversation_message(cid, ASSISTANT_ROLE, &outbound)
                .await
        {
            tracing::warn!(%error, "failed to persist expired-gate reply to v1 history");
        }
    }
}

async fn fail_orphaned_waiting_thread_if_needed(
    state: &EngineState,
    user_id: &str,
    thread_id: lunarwing_engine::ThreadId,
) -> Result<bool, Error> {
    if state
        .pending_gates
        .peek(&PendingGateKey {
            user_id: user_id.to_string(),
            thread_id,
        })
        .await
        .is_some()
    {
        return Ok(false);
    }

    let finalized = state
        .thread_manager
        .finalize_waiting_thread_as_failed(thread_id, user_id, "pending gate missing before resume")
        .await
        .map_err(|e| engine_err("reconcile waiting thread", e))?;
    if finalized {
        state
            .conversation_manager
            .untrack_thread_everywhere(thread_id)
            .await;
    }
    Ok(finalized)
}

async fn fail_scoped_orphaned_waiting_threads_if_needed(
    state: &EngineState,
    message: &IncomingMessage,
    thread_hint: Option<lunarwing_engine::ThreadId>,
) -> Result<bool, Error> {
    if let Some(thread_id) = thread_hint {
        return fail_orphaned_waiting_thread_if_needed(state, &message.user_id, thread_id).await;
    }

    let Some(conversation) = find_engine_conversation_for_message(state, message).await else {
        return Ok(false);
    };
    let mut failed_any = false;
    for thread_id in conversation.active_threads {
        failed_any |=
            fail_orphaned_waiting_thread_if_needed(state, &message.user_id, thread_id).await?;
    }
    Ok(failed_any)
}

/// Get or initialize the engine state using the agent's dependencies.
///
/// Called eagerly at startup (from `Agent::run()`) when `ENGINE_V2=true`,
/// and defensively from each handler as a lazy fallback.
pub async fn init_engine(agent: &Agent) -> Result<(), Error> {
    let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
    let guard = lock.read().await;
    if guard.is_some() {
        return Ok(());
    }
    drop(guard);

    // Initialize
    let mut guard = lock.write().await;
    if guard.is_some() {
        return Ok(()); // double-check after acquiring write lock
    }

    debug!("engine v2: initializing engine state");

    let llm_adapter = Arc::new(
        LlmBridgeAdapter::new(agent.llm().clone(), Some(agent.cheap_llm().clone()))
            .with_default_max_tokens(engine_max_output_tokens()),
    );

    let effect_adapter = Arc::new(
        EffectBridgeAdapter::new(
            agent.tools().clone(),
            agent.safety().clone(),
            agent.hooks().clone(),
        )
        .with_auto_approve_tools(agent.auto_approve_tools()),
    );
    if let Some(store) = agent.deps.store.clone() {
        effect_adapter.set_settings_store_from_db(store).await;
    }
    if let Some(gate) = agent.deps.coordination_gate.clone() {
        effect_adapter.set_coordination_gate(gate).await;
        debug!("engine v2: coordination gate set on effect adapter");
    }

    // Build centralized auth manager for pre-flight credential checks.
    let secrets_store = agent.tools().secrets_store().cloned();
    let has_secrets = secrets_store.is_some();
    let has_cred_reg = agent.tools().credential_registry().is_some();
    debug!(
        has_secrets_store = has_secrets,
        has_credential_registry = has_cred_reg,
        "engine v2: auth manager init check"
    );
    let auth_manager = if let Some(ss) = secrets_store.clone() {
        // The local SkillRegistry (crate::skills::SkillRegistry) does not carry
        // credential specs (manifest.credentials), so passing None here is
        // semantically correct — there's nothing to look up.
        let mgr = Arc::new(AuthManager::new(
            ss,
            None,
            agent.deps.extension_manager.clone(),
        ));
        effect_adapter.set_auth_manager(Arc::clone(&mgr)).await;
        debug!("engine v2: auth manager set on effect adapter");
        Some(mgr)
    } else {
        debug!("engine v2: no secrets store — auth manager NOT created");
        None
    };

    let store = Arc::new(HybridStore::new_with_secrets_store(
        agent.workspace().cloned(),
        secrets_store.clone(),
    ));
    store
        .load_state_from_workspace()
        .await
        .map_err(|error| engine_err("load engine state", error))?;

    // Clean up completed threads and dead leases from prior runs
    let cleaned = store
        .cleanup_terminal_state(chrono::Duration::minutes(5))
        .await;
    if cleaned > 0 {
        debug!("engine v2: cleaned {cleaned} terminal state entries on startup");
    }

    // Generate the engine workspace README
    store.generate_engine_readme().await;

    // Build capability registry from available tools
    let mut capabilities = CapabilityRegistry::new();
    let tool_defs = agent.tools().tool_definitions().await;
    if !tool_defs.is_empty() {
        capabilities.register(Capability {
            name: "tools".into(),
            description: "Available tools".into(),
            actions: tool_defs
                .into_iter()
                .map(|td| lunarwing_engine::ActionDef {
                    name: td.name.replace('-', "_"),
                    description: td.description,
                    parameters_schema: td.parameters,
                    effects: vec![],
                    requires_approval: false,
                })
                .collect(),
            knowledge: vec![],
            policies: vec![],
        });
    }

    // Register mission functions as a capability so threads receive leases.
    // Handled by EffectBridgeAdapter::handle_mission_call() before the
    // regular tool executor; the definitions live beside that handler so
    // tool_info can describe them too (WI#295).
    capabilities.register(Capability {
        name: MISSIONS_CAPABILITY.into(),
        description: "Mission and routine lifecycle management".into(),
        actions: mission_action_defs(),
        knowledge: vec![],
        policies: vec![],
    });

    let leases = Arc::new(LeaseManager::new());
    let policy = Arc::new(PolicyEngine::new());

    let store_dyn: Arc<dyn Store> = store.clone();

    let mut thread_manager_inner = ThreadManager::new(
        llm_adapter,
        effect_adapter.clone(),
        store_dyn.clone(),
        Arc::new(capabilities),
        leases,
        policy,
    );

    // Load the tenant's workspace identity/persona (+ MEMORY.md) so engine
    // threads speak in the agent's own voice and see its memory — mirroring the
    // legacy dispatcher's system_prompt loading. The engine crate is
    // workspace-agnostic, so the bridge (which holds the workspace) supplies it.
    //
    // Two variants are loaded because the prompt is per-thread, not per-tenant
    // (WI#940): shared (room) threads get the group prompt, which omits
    // MEMORY.md, the profile and assistant directives, while direct threads get
    // the full one. Without a group prompt, rooms use the generic persona and
    // never fall back to the direct variant (WI#951). The workspace stays the
    // single owner of prompt composition.
    if let Some(ws) = agent.workspace() {
        let mut direct_identity_preamble_loaded = false;
        match ws.system_prompt_for_context(false).await {
            Ok(prompt) if !prompt.trim().is_empty() => {
                direct_identity_preamble_loaded = true;
                thread_manager_inner.set_identity_preamble(Some(prompt));
                debug!("engine v2: loaded workspace identity/persona into thread manager");
            }
            Ok(_) => debug!("engine v2: workspace system prompt empty; using generic persona"),
            Err(e) => debug!("engine v2: could not load workspace system prompt: {e}"),
        }
        match ws.system_prompt_for_context(true).await {
            Ok(prompt) if !prompt.trim().is_empty() => {
                thread_manager_inner.set_identity_preamble_group(Some(prompt));
                debug!("engine v2: loaded group-aware workspace prompt into thread manager");
            }
            Ok(_) if direct_identity_preamble_loaded => {
                warn!(
                    "engine v2: group workspace prompt empty while direct prompt is loaded; shared threads use the generic persona"
                );
            }
            Ok(_) => {
                debug!(
                    "engine v2: group workspace prompt empty; shared threads use generic persona"
                );
            }
            Err(e) => {
                warn!(
                    "engine v2: could not load group workspace prompt: {e}; shared threads use the generic persona"
                );
            }
        }
    }

    let thread_manager = Arc::new(thread_manager_inner);

    // Migrate legacy records: pre-existing engine records deserialize without a
    // user_id field and get the serde default "legacy". Stamp the owner's identity
    // onto them so user-scoped queries find them after upgrade.
    let owner_id = &agent.deps.owner_id;
    migrate_legacy_user_ids(&store_dyn, owner_id).await;

    // Reuse the persisted default project when available.
    let project_id = resolve_owner_default_project(&store_dyn, owner_id).await?;

    let conversation_manager = Arc::new(ConversationManager::new(
        Arc::clone(&thread_manager),
        store.clone(),
    ));
    if let Err(e) = conversation_manager
        .bootstrap_user(&agent.deps.owner_id)
        .await
    {
        debug!("engine v2: bootstrap_user failed: {e}");
    }

    // Create mission manager and start cron ticker
    let mission_manager = Arc::new(MissionManager::new(
        store_dyn.clone(),
        Arc::clone(&thread_manager),
    ));
    // Install the retry-wake self-handle BEFORE any fire path can arm a retry
    // — interrupted threads on a mission that predates this boot's wake must
    // never silently drop their reschedule (WI#188).
    mission_manager.arm_retry_wake().await;

    // Wire every mission consumer before recovery or background work can run.
    // Recovered threads may immediately call mission_* or emit an outcome.
    // WI#309: resume lease refresh also needs this wiring to include mission_*.
    effect_adapter
        .set_mission_manager(Arc::clone(&mission_manager))
        .await;
    agent
        .set_mission_manager(Arc::clone(&mission_manager))
        .await;

    // Subscribe before resuming persisted work so fast outcomes are not lost.
    let mut notification_rx = mission_manager.subscribe_notifications();
    let notification_cancel = mission_manager.cancellation_token();
    let channels = Arc::clone(&agent.channels);
    let hooks = Arc::clone(agent.hooks());
    let sse_ref = agent.deps.sse_tx.clone();
    let db_ref = agent.deps.store.clone();
    let notification_missions = Arc::clone(&mission_manager);
    let notification_task = tokio::spawn(async move {
        loop {
            let received = tokio::select! {
                _ = notification_cancel.cancelled() => break,
                received = notification_rx.recv() => received,
            };
            match received {
                Ok(notif) => {
                    handle_mission_notification(
                        &notif,
                        &channels,
                        &hooks,
                        sse_ref.as_ref(),
                        db_ref.as_ref(),
                        Some(&notification_missions),
                    )
                    .await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        skipped = n,
                        "mission notification receiver lagged; notices missed"
                    );
                }
            }
        }
    });
    mission_manager
        .track_notification_task(notification_task)
        .await;

    // WI#301: the recovery sweep is global — a per-project sweep left
    // non-owner projects' in-flight threads as permanent `Running` zombies.
    // Sweep-failed threads are stamped Failed-by-restart so the mission-side
    // pass below can record/notify the lost fires. Waiting threads are
    // spared here; pending-gate reconciliation (further down) owns them.
    if let Err(e) = thread_manager.recover_all_threads_global().await {
        debug!("engine v2: recover_all_threads_global failed: {e}");
    }
    if let Err(e) = mission_manager.bootstrap_project(project_id).await {
        debug!("engine v2: bootstrap_project failed: {e}");
    }
    if let Err(e) = mission_manager.bootstrap_all_projects().await {
        debug!("engine v2: bootstrap_all_projects failed: {e}");
    }
    // Reconcile feature-gated missions before recovered threads or listeners
    // can emit events into persisted self-improvement missions.
    if let Err(e) = mission_manager
        .ensure_learning_missions(project_id, owner_id)
        .await
    {
        debug!("engine v2: failed to create learning missions: {e}");
    }
    if let Err(e) = mission_manager.resume_recoverable_threads().await {
        debug!("engine v2: resume_recoverable_threads failed: {e}");
    }
    // WI#188: retries armed before the restart ride thread metadata — the
    // daemon's memory-only sleep timers vanished with the process. Re-arm
    // them after checkpoint recovery has had first claim on the threads.
    match mission_manager.recover_pending_mission_retries().await {
        Ok(rearmed) if !rearmed.is_empty() => {
            debug!(
                "engine v2: re-armed {} mission retry wake(s)",
                rearmed.len()
            );
        }
        Err(e) => debug!("engine v2: recover_pending_mission_retries failed: {e}"),
        _ => {}
    }
    // WI#301: record + notify mission fires the restart lost (threads the
    // sweep above stamped Failed-by-restart). Mark-only — no auto-refire.
    match mission_manager.record_restart_interrupted_missions().await {
        Ok(marked) if !marked.is_empty() => {
            debug!(
                "engine v2: recorded {} restart-interrupted mission fire(s)",
                marked.len()
            );
        }
        Err(e) => debug!("engine v2: record_restart_interrupted_missions failed: {e}"),
        _ => {}
    }
    // WI#276: resolve fires whose shutdown stop settled after the watcher's
    // grace — the mission carries a pending-interruption stamp. Runs after
    // the WI#301 record pass so restart-stamped threads stay its case.
    match mission_manager
        .resolve_pending_shutdown_interruptions()
        .await
    {
        Ok(resolved) if !resolved.is_empty() => {
            debug!(
                "engine v2: resolved {} shutdown-interrupted mission fire(s)",
                resolved.len()
            );
        }
        // WI#339 (AE-4): a sweep failure suppresses recovery for every
        // stamped mission at every boot — it must be loud, not debug-only.
        Err(e) => tracing::warn!("engine v2: resolve_pending_shutdown_interruptions failed: {e}"),
        _ => {}
    }
    // WI#339 (AE-5): deliver outcome notices owed at the last shutdown — a
    // completion, MaxIterations, budget exhaustion, or an exhausted retry
    // chain settling inside the grace was recorded but never reached the
    // mission's channels (the broadcast consumer was already gone, and only
    // retry markers carry the owed flag). The consumer is wired above.
    match mission_manager
        .deliver_pending_outcome_notifications()
        .await
    {
        Ok(cleared) if !cleared.is_empty() => {
            debug!(
                missions = cleared.len(),
                "engine v2: cleared pending outcome notices after broadcast attempts"
            );
        }
        Err(e) => tracing::warn!("engine v2: deliver_pending_outcome_notifications failed: {e}"),
        _ => {}
    }
    if let Some(budget) = crate::channels::budget::budget_for_channel("darkirc") {
        mission_manager
            .set_channel_context(budget.channel, budget.prompt_guidance())
            .await;
    }
    if let Err(e) = thread_manager.resume_background_threads(project_id).await {
        debug!("engine v2: resume_background_threads failed: {e}");
    }
    mission_manager
        .start_cron_ticker(agent.deps.owner_id.clone())
        .await;
    mission_manager
        .start_event_listener(agent.deps.owner_id.clone())
        .await;

    // Migrate v1 skills to v2 MemoryDocs (skill selection happens in the
    // Python orchestrator at runtime via __list_skills__).
    if let Some(registry) = agent.deps.skill_registry.as_ref() {
        // Non-fatal by design (WI#311 review AH-7): this runs after the cron
        // ticker and event listener started, so a `?` here would abort init
        // and let the next message build a second manager and ticker. A
        // poisoned lock degrades to an empty snapshot, like every other
        // recoverable step in this region.
        let skills_snapshot = match registry.read() {
            Ok(guard) => guard
                .skills()
                .iter()
                .map(local_skill_to_v2)
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::warn!(error = %e, "engine v2: skill registry lock poisoned, skipping v1 skill migration");
                Vec::new()
            }
        };
        if !skills_snapshot.is_empty() {
            match crate::bridge::skill_migration::migrate_v1_skill_list(
                &skills_snapshot,
                &store_dyn,
                project_id,
            )
            .await
            {
                Ok(count) if count > 0 => {
                    debug!("engine v2: migrated {count} v1 skill(s)");
                }
                Err(e) => {
                    debug!("engine v2: skill migration failed: {e}");
                }
                _ => {}
            }
        }
    }

    let gate_persistence = crate::gate::persistence::FileGatePersistence::with_default_path();
    let pending_gates_path = gate_persistence.path().to_path_buf();
    let pending_gates = Arc::new(crate::gate::store::PendingGateStore::new(Some(Arc::new(
        gate_persistence,
    ))));
    if let Err(e) = pending_gates.restore_from_persistence().await {
        // Corrupt-on-restore hides pending approvals, so surface it (WI#299).
        tracing::warn!(
            error = %e,
            path = %pending_gates_path.display(),
            "engine v2: failed to restore pending gates"
        );
    }
    if let Err(e) = reconcile_pending_gate_state(&store_dyn, &pending_gates).await {
        debug!("engine v2: pending gate reconciliation failed: {e}");
    }

    let skill_catalog = agent
        .deps
        .skill_catalog
        .as_ref()
        .map(|catalog| {
            Arc::new(lunarwing_skills::catalog::SkillCatalog::with_url(
                catalog.registry_url(),
            ))
        })
        .unwrap_or_else(lunarwing_skills::catalog::shared_catalog);

    let sweep_gates = Arc::clone(&pending_gates);
    // WI#111: env (`AGENT_PENDING_GATE_EXPIRY_SECS`) > DB settings > default,
    // resolved once via AgentConfig at startup.
    let pending_gate_expiry = agent.pending_gate_expiry();
    *guard = Some(EngineState {
        thread_manager,
        conversation_manager,
        effect_adapter,
        store: store.clone(),
        default_project_id: project_id,
        owner_user_id: owner_id.clone(),
        skill_catalog,
        pending_gates,
        sse: agent.deps.sse_tx.clone(),
        db: agent.deps.store.clone(),
        secrets_store,
        auth_manager,
        pending_gate_expiry,
    });
    drop(guard);

    if lunarwing_engine::skill_self_improvement_enabled() {
        start_skill_update_sweep(owner_id.clone());
    }

    start_pending_gate_sweep(
        sweep_gates,
        std::sync::Arc::clone(&agent.channels),
        Arc::clone(agent.hooks()),
    );

    Ok(())
}

/// Pick the gate to surface from the candidates matching a scope hint:
/// exactly one, the newest when a hint disambiguates, or ambiguous.
fn select_pending_gate(
    candidates: Vec<PendingGate>,
    hinted_uuid: Option<uuid::Uuid>,
) -> PendingGateResolution {
    match candidates.len() {
        0 => PendingGateResolution::None,
        1 => PendingGateResolution::Resolved(Box::new(
            candidates.into_iter().next().unwrap(), // safety: len==1 guarantees Some
        )),
        _ if hinted_uuid.is_some() => PendingGateResolution::Resolved(Box::new(
            candidates
                .into_iter()
                .max_by_key(|gate| gate.created_at)
                .unwrap(), // safety: len>=2 guarantees Some
        )),
        _ => PendingGateResolution::Ambiguous,
    }
}

async fn resolve_pending_gate_for_user(
    pending_gates: &crate::gate::store::PendingGateStore,
    user_id: &str,
    thread_id_hint: Option<&str>,
) -> PendingGateResolution {
    let hinted_uuid = parse_scope_uuid(thread_id_hint);
    let candidates: Vec<_> = pending_gates
        .list_for_user(user_id)
        .await
        .into_iter()
        .filter(|gate| {
            hinted_uuid
                .is_none_or(|hint| gate.thread_id.0 == hint || gate.conversation_id.0 == hint)
        })
        .collect();

    select_pending_gate(candidates, hinted_uuid)
}

/// Find the live *approval* gate owned by `user_id` whose request id matches.
///
/// This is the server-side resolution the gateway approval endpoint needs when
/// the caller omits `thread_id` (WI#472): the owning thread is derived from the
/// gate itself rather than guessed. Gates are user-scoped here and re-checked by
/// [`resolve_gate`]'s `take_verified` on the actual resolution path, so this can
/// never clear another user's gate. Returns `Ok(None)` when engine v2 is off or
/// no live approval gate carries that request id.
pub async fn find_engine_approval_gate_for_request(
    user_id: &str,
    request_id: uuid::Uuid,
) -> Result<Option<crate::gate::pending::PendingGateView>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };
    let gates = filter_live_pending_gates(
        &state.store,
        state.pending_gates.list_for_user(user_id).await,
    )
    .await;
    let matches: Vec<&PendingGate> = gates
        .iter()
        .filter(|gate| {
            gate.request_id == request_id
                && matches!(
                    gate.resume_kind,
                    lunarwing_engine::ResumeKind::Approval { .. }
                )
        })
        .collect();
    match matches.as_slice() {
        [gate] => Ok(Some(crate::gate::pending::PendingGateView::from(*gate))),
        _ => Ok(None),
    }
}

pub async fn get_engine_pending_gate(
    user_id: &str,
    thread_id: Option<&str>,
) -> Result<Option<crate::gate::pending::PendingGateView>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };

    // WI#332: filter by live thread state BEFORE selection so a dead newest
    // gate never hides an older live one, and never surface a gate whose
    // owning thread is already gone or terminal — the reconnect path would
    // re-arm a dead prompt.
    let hinted_uuid = parse_scope_uuid(thread_id);
    let candidates: Vec<_> = filter_live_pending_gates(
        &state.store,
        state.pending_gates.list_for_user(user_id).await,
    )
    .await
    .into_iter()
    .filter(|gate| {
        hinted_uuid.is_none_or(|hint| gate.thread_id.0 == hint || gate.conversation_id.0 == hint)
    })
    .collect();

    match select_pending_gate(candidates, hinted_uuid) {
        PendingGateResolution::Resolved(gate) => Ok(Some(
            crate::gate::pending::PendingGateView::from(gate.as_ref()),
        )),
        PendingGateResolution::None | PendingGateResolution::Ambiguous => Ok(None),
    }
}

/// History-facing lookup (WI#520): the live Engine V2 *approval* gate parked
/// on exactly `thread_id` for `user_id`.
///
/// `GET /api/chat/history` uses this to populate its `pending_approval`
/// envelope, because Engine V2 parks approvals in this store instead of the
/// legacy in-memory session and durable history carries no gate state. The
/// match is strict on the gate's own thread: a hint that matches only a
/// sibling thread's conversation must never surface here, since the envelope
/// is rendered for one thread and the returned `request_id` is approvable.
/// Only `ResumeKind::Approval` gates surface: authentication and external
/// gates are not resolvable through the approval endpoint and keep their
/// dedicated pending-gates/SSE flows. User scoping, expiry pruning and the
/// live-thread filter match [`get_engine_pending_gate`].
pub async fn get_engine_pending_approval(
    user_id: &str,
    thread_id: uuid::Uuid,
) -> Result<Option<crate::gate::pending::PendingGateView>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };
    let gates = filter_live_pending_gates(
        &state.store,
        state.pending_gates.list_for_user(user_id).await,
    )
    .await;
    Ok(gates
        .iter()
        .find(|gate| {
            gate.thread_id.0 == thread_id
                && matches!(
                    gate.resume_kind,
                    lunarwing_engine::ResumeKind::Approval { .. }
                )
        })
        .map(crate::gate::pending::PendingGateView::from))
}

/// Recover live approval/auth prompts lost during a gateway disconnect.
///
/// Gates whose owning thread is gone or no longer `Waiting` are filtered out
/// (WI#332) so the endpoint never re-arms a prompt for a terminated thread.
/// Gates that outlive their thread by design (authentication fallback) stay
/// listed until expiry.
pub async fn list_engine_pending_gates(
    user_id: &str,
) -> Result<Vec<crate::gate::pending::PendingGateView>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        if is_engine_v2_enabled() {
            return Err(engine_err("pending gates", "engine is still initializing"));
        }
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        if is_engine_v2_enabled() {
            return Err(engine_err("pending gates", "engine is still initializing"));
        }
        return Ok(Vec::new());
    };
    let mut gates = filter_live_pending_gates(
        &state.store,
        state.pending_gates.list_for_user(user_id).await,
    )
    .await;
    gates.sort_by_key(|gate| std::cmp::Reverse((gate.created_at, gate.request_id)));
    Ok(gates
        .iter()
        .map(crate::gate::pending::PendingGateView::from)
        .collect())
}

/// Owner-only gate-wait aggregate. Returns `None` when engine v2 has not been
/// initialised, because the store that observes waits does not exist yet.
pub async fn gate_wait_diagnostics()
-> Result<Option<crate::gate::wait_analytics::GateWaitDiagnostics>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    Ok(guard
        .as_ref()
        .map(|state| state.pending_gates.wait_analytics().diagnostics()))
}

pub async fn resolve_engine_auth_callback(
    user_id: &str,
    credential_name: &str,
) -> Result<bool, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(false);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(false);
    };

    let mut matching: Vec<_> = state
        .pending_gates
        .list_for_user(user_id)
        .await
        .into_iter()
        .filter(|gate| {
            matches!(
                &gate.resume_kind,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: gate_credential,
                    ..
                } if gate_credential == credential_name
            )
        })
        .collect();

    if matching.is_empty() {
        return Ok(false);
    }

    matching.sort_by_key(|gate| gate.created_at);
    let pending = matching.pop().unwrap(); // safety: is_empty() checked above
    if pending.resume_output.is_none() {
        tracing::warn!(
            user_id = %user_id,
            credential_name = %credential_name,
            thread_id = %pending.thread_id,
            "OAuth callback matched a pending auth gate without resume_output; leaving thread waiting"
        );
        return Ok(false);
    }

    let key = pending.key();
    if let Err(e) = state.pending_gates.discard(&key).await {
        tracing::debug!(
            user_id = %user_id,
            credential_name = %credential_name,
            error = %e,
            "Pending auth gate disappeared before OAuth callback resume"
        );
        return Ok(false);
    }

    if let Some(ref sse) = state.sse {
        sse.broadcast_for_user(
            user_id,
            AppEvent::GateResolved {
                request_id: pending.request_id.to_string(),
                gate_name: pending.gate_name.clone(),
                tool_name: pending.action_name.clone(),
                resolution: "external_callback".into(),
                message: "OAuth callback received. Resuming execution.".into(),
                thread_id: Some(pending.thread_id.to_string()),
            },
        );
    }

    resume_engine_thread(
        state,
        &pending,
        user_id,
        pending.resume_output.as_ref().map(|resume_output| {
            resumed_action_result_message(
                &pending.call_id,
                &pending.action_name,
                resume_output,
                false,
            )
        }),
        None,
        Some(pending.call_id.clone()),
    )
    .await?;

    Ok(true)
}

/// True when `responding_channel` may resolve `pending` — the same channel that
/// created it, or a trusted gateway channel. Mirrors the authorization that
/// `PendingGateStore::take_verified` enforces atomically at resolution time.
fn gate_channel_matches(pending: &PendingGate, responding_channel: &str) -> bool {
    pending.source_channel == responding_channel
        || crate::gate::store::TRUSTED_GATE_CHANNELS.contains(&responding_channel)
}

/// Read-only lookup of the engine conversation for a message's scoped key.
///
/// Uses [`engine_conversation_key`] and a store-backed lookup, so it never
/// creates state (unlike `get_or_create_conversation`). Required for DarkIRC and
/// WeeChat whose scopes (`darkirc:dm:...`, `weechat:group:...`) are not UUIDs
/// and therefore cannot be matched by `parse_scope_uuid`.
async fn find_engine_conversation_for_message(
    state: &EngineState,
    message: &IncomingMessage,
) -> Option<lunarwing_engine::ConversationSurface> {
    let key = engine_conversation_key(message);
    match state
        .conversation_manager
        .find_conversation(&key, &message.user_id)
        .await
    {
        Ok(conversation) => conversation,
        Err(error) => {
            tracing::warn!(%error, "engine conversation lookup failed");
            None
        }
    }
}

async fn scoped_pending_gates(
    state: &EngineState,
    message: &IncomingMessage,
    conversation_id: lunarwing_engine::ConversationId,
) -> Vec<PendingGate> {
    state
        .pending_gates
        .list_for_user(&message.user_id)
        .await
        .into_iter()
        .filter(|gate| {
            gate.conversation_id == conversation_id && gate_channel_matches(gate, &message.channel)
        })
        .collect()
}

async fn has_scoped_pending_gate(state: &EngineState, message: &IncomingMessage) -> bool {
    if let Some(thread_id) = parse_engine_thread_id(message.conversation_scope()) {
        let exact_match = state
            .pending_gates
            .list_for_user(&message.user_id)
            .await
            .into_iter()
            .any(|gate| {
                gate.thread_id == thread_id && gate_channel_matches(&gate, &message.channel)
            });
        if exact_match {
            return true;
        }
    }

    let Some(conversation) = find_engine_conversation_for_message(state, message).await else {
        return false;
    };
    !scoped_pending_gates(state, message, conversation.id)
        .await
        .is_empty()
}

async fn discard_scoped_pending_gates(
    state: &EngineState,
    message: &IncomingMessage,
    conversation_id: lunarwing_engine::ConversationId,
) -> usize {
    let gates = scoped_pending_gates(state, message, conversation_id).await;
    let count = gates.len();
    for gate in gates {
        if let Err(error) = state.pending_gates.discard(&gate.key()).await {
            debug!(
                thread_id = %gate.thread_id,
                %error,
                "engine v2: failed to discard scoped pending gate"
            );
        }
    }
    count
}

/// Find the single pending approval gate for the message's scoped conversation.
///
/// Returns `None` for zero or ambiguous (2+) matches so callers fall back to the
/// legacy path rather than resolving a gate from another conversation. A trusted
/// gateway channel supplying an explicit `request_id` plus an engine `ThreadId`
/// scope may resolve that exact gate cross-channel; otherwise matching is scoped
/// to the message's own conversation. Resolution still goes through
/// `take_verified`, which re-checks request id, channel, and expiry atomically.
async fn matching_engine_approval_gate(
    state: &EngineState,
    message: &IncomingMessage,
    request_id: Option<uuid::Uuid>,
) -> Option<PendingGate> {
    // Trusted-gateway explicit-scope path: the gateway approval UI resolves a
    // gate that originated on another channel by exact (thread_id, request_id).
    if let Some(request_id) = request_id
        && crate::gate::store::TRUSTED_GATE_CHANNELS.contains(&message.channel.as_str())
        && let Some(thread_id) = parse_engine_thread_id(message.conversation_scope())
    {
        let scoped = state
            .pending_gates
            .list_for_user(&message.user_id)
            .await
            .into_iter()
            .find(|gate| {
                gate.thread_id == thread_id
                    && gate.request_id == request_id
                    && matches!(
                        gate.resume_kind,
                        lunarwing_engine::ResumeKind::Approval { .. }
                    )
            });
        if scoped.is_some() {
            return scoped;
        }
    }

    let conversation = find_engine_conversation_for_message(state, message).await?;
    let mut matches: Vec<PendingGate> = state
        .pending_gates
        .list_for_user(&message.user_id)
        .await
        .into_iter()
        .filter(|gate| {
            gate.conversation_id == conversation.id
                && matches!(
                    gate.resume_kind,
                    lunarwing_engine::ResumeKind::Approval { .. }
                )
                && request_id.is_none_or(|rid| gate.request_id == rid)
                && gate_channel_matches(gate, &message.channel)
        })
        .collect();

    // Exactly one match, or None for zero/ambiguous.
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

/// Find a pending authentication gate for the message's scoped conversation.
///
/// Non-UUID channel scopes must resolve through the engine conversation key;
/// treating them as an absent thread hint can consume a credential from another
/// conversation owned by the same user.
async fn matching_engine_auth_gate(
    state: &EngineState,
    message: &IncomingMessage,
) -> PendingGateResolution {
    let conversation = find_engine_conversation_for_message(state, message).await;
    let thread_hint = parse_engine_thread_id(message.conversation_scope());
    let mut matches: Vec<PendingGate> = state
        .pending_gates
        .list_for_user(&message.user_id)
        .await
        .into_iter()
        .filter(|gate| {
            (conversation
                .as_ref()
                .is_some_and(|conv| gate.conversation_id == conv.id)
                || thread_hint == Some(gate.thread_id))
                && matches!(
                    gate.resume_kind,
                    lunarwing_engine::ResumeKind::Authentication { .. }
                )
                && gate_channel_matches(gate, &message.channel)
        })
        .collect();

    match matches.len() {
        0 => PendingGateResolution::None,
        1 => matches.pop().map_or(PendingGateResolution::None, |gate| {
            PendingGateResolution::Resolved(Box::new(gate))
        }),
        _ => PendingGateResolution::Ambiguous,
    }
}

/// Read-only predicate: does the user's scoped engine conversation have a
/// pending approval gate (optionally matching `request_id`)? Never initializes
/// or mutates engine state, so the legacy approval path stays reachable when no
/// engine match exists.
pub async fn has_matching_engine_approval(
    message: &IncomingMessage,
    request_id: Option<uuid::Uuid>,
) -> bool {
    let Some(lock) = ENGINE_STATE.get() else {
        return false;
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return false;
    };
    matching_engine_approval_gate(state, message, request_id)
        .await
        .is_some()
}

/// Read-only predicate: is at least one thread in the message's scoped engine
/// conversation currently running? Never creates a conversation.
pub async fn has_active_engine_thread(message: &IncomingMessage) -> bool {
    let Some(lock) = ENGINE_STATE.get() else {
        return false;
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return false;
    };
    let Some(conversation) = find_engine_conversation_for_message(state, message).await else {
        return false;
    };
    for tid in &conversation.active_threads {
        if state.thread_manager.is_running(*tid).await {
            return true;
        }
    }
    false
}

/// Read-only predicate: can `/interrupt` stop a running thread or cancel a
/// pending gate in the message's scoped engine conversation?
pub async fn has_interruptible_engine_state(message: &IncomingMessage) -> bool {
    let Some(lock) = ENGINE_STATE.get() else {
        return false;
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return false;
    };
    let Some(conversation) = find_engine_conversation_for_message(state, message).await else {
        return false;
    };
    for tid in &conversation.active_threads {
        if state.thread_manager.is_running(*tid).await
            || state.thread_manager.is_resolving(*tid).await
        {
            return true;
        }
    }
    !scoped_pending_gates(state, message, conversation.id)
        .await
        .is_empty()
}

/// Handle an approval response (yes/no/always) for engine v2.
///
/// Called from `handle_message` when the user responds to an approval request.
pub async fn handle_approval(
    agent: &Agent,
    message: &IncomingMessage,
    approved: bool,
    always: bool,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    // Conversation-scoped matcher: only an approval gate in this exact
    // user/channel/scope conversation is eligible. `None` (zero or ambiguous)
    // returns a generic message rather than resolving another conversation's
    // gate. The matcher only returns Approval-kind gates.
    let pending = match matching_engine_approval_gate(state, message, None).await {
        Some(pending) => pending,
        None => {
            debug!(user_id = %message.user_id, "engine v2: no matching pending approval for user, ignoring");
            return Ok(Some("No pending approval for this thread.".into()));
        }
    };

    let request_id = pending.request_id;
    let thread_id = pending.thread_id;
    drop(guard);
    resolve_gate(
        agent,
        message,
        thread_id,
        request_id,
        if approved {
            lunarwing_engine::GateResolution::Approved { always }
        } else {
            lunarwing_engine::GateResolution::Denied { reason: None }
        },
    )
    .await
}

/// Handle an `ExecApproval` submission (web gateway JSON approval with explicit request_id).
pub async fn handle_exec_approval(
    agent: &Agent,
    message: &IncomingMessage,
    request_id: uuid::Uuid,
    approved: bool,
    always: bool,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    // Conversation-scoped matcher with the explicit request id (also honors the
    // trusted-gateway cross-channel approval path). Resolution stays atomic via
    // `resolve_gate` -> `take_verified`.
    let pending = matching_engine_approval_gate(state, message, Some(request_id)).await;
    drop(guard);

    if let Some(pending) = pending {
        return resolve_gate(
            agent,
            message,
            pending.thread_id,
            request_id,
            if approved {
                lunarwing_engine::GateResolution::Approved { always }
            } else {
                lunarwing_engine::GateResolution::Denied { reason: None }
            },
        )
        .await;
    }

    debug!(
        user_id = %message.user_id,
        request_id = %request_id,
        "engine v2: no matching pending approval for request_id"
    );
    Ok(Some("No matching pending approval found.".into()))
}

/// Clamp the `always` flag from a user's gate resolution so that
/// "approve always" is only allowed when the gate's resume kind
/// explicitly supports it.  This prevents a user from accidentally
/// auto-approving future invocations of a tool that was designed to
/// always require explicit confirmation (e.g. `shell` on an
/// approval-only gate).
///
/// The inline clamping at `resolve_gate` was moved here to give the
/// logic a name and make it testable without exercising the full
/// engine/gate/SSE stack.
pub fn clamp_always_to_resume_kind(
    raw_always: bool,
    resume_kind: &lunarwing_engine::ResumeKind,
) -> bool {
    raw_always
        && matches!(
            resume_kind,
            lunarwing_engine::ResumeKind::Approval { allow_always: true }
        )
}

/// Whether an approved action permits persisting the user's explicit
/// "always" grant for the tool.
///
/// The grant is tool-level: it must not depend on whether this particular
/// invocation succeeded. Tool-level failures (HTTP 404, timeout, provider
/// outage) arrive as `Ok(ActionResult { is_error: true, .. })`; withholding
/// the grant on failure makes "always" behave exactly like one-time "yes"
/// until a call happens to succeed (work item #70 — gitlab WASM tool, whose
/// calls routinely surface REST/Work-Items 404s). This mirrors the v1 chat
/// path (`Agent::tool_execution_allows_always_persistence`). Tools that do
/// not permit persistent grants are still filtered out downstream by
/// `allows_always_approval` in `persist_always_allow`.
///
/// `ssh` is the deliberate exception: a remote-command bypass is only
/// persisted after the command itself exits successfully.
fn action_allows_always_persistence(
    action_name: &str,
    result: &lunarwing_engine::ActionResult,
) -> bool {
    if action_name != "ssh" {
        return true;
    }
    !result.is_error
        && result
            .output
            .get("success")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

/// Resolve a unified pending gate.
///
/// This is the single entry point for resolving gates stored in the
/// [`PendingGateStore`]. It atomically verifies request_id, channel
/// authorization, and expiry before resuming or stopping the thread.
///
/// Replaces the separate approval and auth resolution paths for new
/// code paths using the unified gate abstraction.
pub async fn resolve_gate(
    agent: &Agent,
    message: &IncomingMessage,
    thread_id: lunarwing_engine::ThreadId,
    request_id: uuid::Uuid,
    resolution: lunarwing_engine::GateResolution,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    let key = crate::gate::pending::PendingGateKey {
        user_id: message.user_id.clone(),
        thread_id,
    };

    let pending = state
        .pending_gates
        .take_verified(&key, request_id, &message.channel)
        .await
        .map_err(|e| {
            use crate::gate::store::GateStoreError;
            match e {
                GateStoreError::ChannelMismatch { expected, actual } => engine_err(
                    "authorization",
                    format!("Channel '{actual}' cannot resolve gates from channel '{expected}'"),
                ),
                GateStoreError::RequestIdMismatch => {
                    engine_err("stale", "Approval request is stale or already resolved")
                }
                GateStoreError::Expired => engine_err("expired", "Approval request has expired"),
                other => engine_err("gate", other),
            }
        })?;

    // WI#332: an approval that raced a thread termination must not execute
    // the gated action. The gate is already taken out of the store; answer
    // with a terminal notice instead of running side effects for a finished
    // thread. Authentication-fallback gates outlive their thread by design
    // and pass this check.
    if !gate_thread_is_live(&state.store, &pending).await {
        tracing::warn!(
            user_id = %pending.user_id,
            thread_id = %pending.thread_id,
            request_id = %pending.request_id,
            gate = %pending.gate_name,
            action = %pending.action_name,
            "engine v2: gate resolution dropped; owning thread is no longer waiting"
        );
        broadcast_dead_gate_resolutions(state, std::slice::from_ref(&pending));
        return Ok(Some(format!(
            "The thread waiting on this {} request has already ended, so the action was not executed.",
            pending.resume_kind.kind_name()
        )));
    }

    if shared_channel_blocks_gate(message, &pending.resume_kind) {
        finalize_silently_stopped_pending_thread(state, &pending).await?;
        return Ok(Some(format!(
            "Tool '{}' requires approval and cannot run in shared channels. Ask the user to message me directly (DM) to use this tool.",
            pending.action_name
        )));
    }

    // WI#318 B4: observe the wait only for decisions that take effect here.
    // Cancellations and credential hand-offs are not approval waits, and no
    // gate decision below reads this aggregate.
    let wait_outcome = match &resolution {
        lunarwing_engine::GateResolution::Approved { .. } => Some(GateWaitOutcome::Approved),
        lunarwing_engine::GateResolution::Denied { .. } => Some(GateWaitOutcome::Denied),
        _ => None,
    };
    if let Some(outcome) = wait_outcome {
        state.pending_gates.record_wait(&pending, outcome);
    }

    let event_rx = match resolution {
        lunarwing_engine::GateResolution::Approved { always: raw_always } => {
            let always = clamp_always_to_resume_kind(raw_always, &pending.resume_kind);
            if let Some(ref sse) = state.sse {
                sse.broadcast_for_user(
                    &message.user_id,
                    AppEvent::GateResolved {
                        request_id: pending.request_id.to_string(),
                        gate_name: pending.gate_name.clone(),
                        tool_name: pending.action_name.clone(),
                        resolution: if always {
                            "approved_always"
                        } else {
                            "approved"
                        }
                        .into(),
                        message: "Gate approved. Resuming execution.".into(),
                        thread_id: Some(pending.thread_id.to_string()),
                    },
                );
            }
            let result = execute_pending_gate_action(
                agent,
                state,
                message,
                &pending,
                PendingActionApproval {
                    already_granted: true,
                    event: Some((pending.call_id.clone(), true)),
                    enable_always: always,
                },
            )
            .await;

            return result.map(PendingActionOutcome::into_response);
        }

        lunarwing_engine::GateResolution::Denied { reason } => {
            if let Some(ref sse) = state.sse {
                sse.broadcast_for_user(
                    &message.user_id,
                    AppEvent::GateResolved {
                        request_id: pending.request_id.to_string(),
                        gate_name: pending.gate_name.clone(),
                        tool_name: pending.action_name.clone(),
                        resolution: "denied".into(),
                        message: "Gate denied.".into(),
                        thread_id: Some(pending.thread_id.to_string()),
                    },
                );
            }
            let _ = agent
                .channels
                .send_status(
                    &message.channel,
                    StatusUpdate::Status("Tool call denied.".into()),
                    &message.metadata,
                )
                .await;

            let deny_result = denied_action_result_message(
                &pending.call_id,
                &pending.action_name,
                reason.as_deref(),
            );

            let event_rx = state.thread_manager.subscribe_events();
            resume_engine_thread(
                state,
                &pending,
                &message.user_id,
                Some(deny_result),
                Some((pending.call_id.clone(), false)),
                Some(pending.call_id.clone()),
            )
            .await?;
            event_rx
        }

        lunarwing_engine::GateResolution::Cancelled => {
            auth::cancel_pending_gate(state, &pending).await?;
            return Ok(Some("Cancelled.".into()));
        }

        lunarwing_engine::GateResolution::CredentialProvided { token } => {
            // Store credential then RESUME (not retry) — preserves thread work
            if let lunarwing_engine::ResumeKind::Authentication {
                ref credential_name,
                ..
            } = pending.resume_kind
            {
                if let Some(ref sse) = state.sse {
                    sse.broadcast_for_user(
                        &message.user_id,
                        AppEvent::GateResolved {
                            request_id: pending.request_id.to_string(),
                            gate_name: pending.gate_name.clone(),
                            tool_name: pending.action_name.clone(),
                            resolution: "credential_provided".into(),
                            message: "Credential received. Resuming execution.".into(),
                            thread_id: Some(pending.thread_id.to_string()),
                        },
                    );
                }
                if let Some(ref ss) = state.secrets_store {
                    let params = crate::secrets::CreateSecretParams::new(credential_name, &token);
                    ss.create(&message.user_id, params)
                        .await
                        .map_err(|e| engine_err("secrets", e))?;
                }

                // Route completion through the originating channel exactly once.
                // HTTP auth may already have stored the token before entering this
                // control path, so completion must not depend on this registry's
                // optional secrets-store handle.
                let _ = agent
                    .channels
                    .send_status(
                        &message.channel,
                        StatusUpdate::AuthCompleted {
                            extension_name: credential_name.clone(),
                            success: true,
                            message: format!(
                                "Credential '{}' stored. Resuming...",
                                credential_name
                            ),
                        },
                        &message.metadata,
                    )
                    .await;

                if pending.action_name == "authentication_fallback"
                    && let Some(retry_content) = pending.original_message.clone()
                {
                    let retry_msg = IncomingMessage {
                        content: retry_content.clone(),
                        channel: pending.source_channel.clone(),
                        user_id: pending.user_id.clone(),
                        metadata: message.metadata.clone(),
                        // The current message is a credential response. Its
                        // attachments are control-path input and must not be
                        // grafted onto the original user request during retry.
                        attachments: Vec::new(),
                        auth_gate_submission: None,
                        ..message.clone()
                    };
                    drop(guard);
                    return Box::pin(handle_with_engine_inner(
                        agent,
                        &retry_msg,
                        &retry_content,
                        1,
                    ))
                    .await;
                }

                if let Some(resume_output) = pending.resume_output.clone() {
                    let event_rx = state.thread_manager.subscribe_events();
                    resume_engine_thread(
                        state,
                        &pending,
                        &message.user_id,
                        Some(resumed_action_result_message(
                            &pending.call_id,
                            &pending.action_name,
                            &resume_output,
                            false,
                        )),
                        None,
                        Some(pending.call_id.clone()),
                    )
                    .await?;
                    event_rx
                } else {
                    return execute_pending_gate_action(
                        agent,
                        state,
                        message,
                        &pending,
                        PendingActionApproval {
                            already_granted: false,
                            event: None,
                            enable_always: false,
                        },
                    )
                    .await
                    .map(PendingActionOutcome::into_response);
                }
            } else {
                return Err(engine_err(
                    "resolution mismatch",
                    "CredentialProvided sent for non-authentication gate",
                ));
            }
        }

        lunarwing_engine::GateResolution::ExternalCallback { .. } => {
            if let Some(ref sse) = state.sse {
                sse.broadcast_for_user(
                    &message.user_id,
                    AppEvent::GateResolved {
                        request_id: pending.request_id.to_string(),
                        gate_name: pending.gate_name.clone(),
                        tool_name: pending.action_name.clone(),
                        resolution: "external_callback".into(),
                        message: "External callback received. Resuming execution.".into(),
                        thread_id: Some(pending.thread_id.to_string()),
                    },
                );
            }
            if let Some(resume_output) = pending.resume_output.clone() {
                let event_rx = state.thread_manager.subscribe_events();
                resume_engine_thread(
                    state,
                    &pending,
                    &message.user_id,
                    Some(resumed_action_result_message(
                        &pending.call_id,
                        &pending.action_name,
                        &resume_output,
                        false,
                    )),
                    None,
                    Some(pending.call_id.clone()),
                )
                .await?;
                event_rx
            } else {
                return execute_pending_gate_action(
                    agent,
                    state,
                    message,
                    &pending,
                    PendingActionApproval {
                        already_granted: false,
                        event: None,
                        enable_always: false,
                    },
                )
                .await
                .map(PendingActionOutcome::into_response);
            }
        }
    };

    await_thread_outcome(
        agent,
        state,
        message,
        pending.conversation_id,
        pending.thread_id,
        event_rx,
    )
    .await
}

/// Handle an interrupt submission — stop active engine threads.
pub async fn handle_interrupt(
    agent: &Agent,
    message: &IncomingMessage,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    interrupt_engine_conversation(state, message).await
}

/// Stop every running thread in the message's scoped engine conversation.
///
/// Uses [`engine_conversation_key`] so an interrupt only targets threads in the
/// same `channel:scope` conversation the user is interacting with; threads in
/// other scopes (or other users) are untouched.
async fn interrupt_engine_conversation(
    state: &EngineState,
    message: &IncomingMessage,
) -> Result<Option<String>, Error> {
    let conv_id = state
        .conversation_manager
        .get_or_create_conversation(&engine_conversation_key(message), &message.user_id)
        .await
        .map_err(|e| engine_err("conversation error", e))?;

    let conv = state.conversation_manager.get_conversation(conv_id).await;
    let active_threads = conv
        .as_ref()
        .map(|c| c.active_threads.clone())
        .unwrap_or_default();

    let mut stopped = 0u32;
    for tid in &active_threads {
        if state.thread_manager.is_resolving(*tid).await {
            // A gate action is executing inline: cancel the resolving window
            // (the approval task finalizes the thread once the action returns)
            // and stop the visible waiting state now.
            state.thread_manager.cancel_resolving(*tid).await;
            match finalize_silently_stopped_thread(state, conv_id, *tid, &message.user_id).await {
                Ok(()) => stopped += 1,
                Err(error) => {
                    debug!(thread_id = %tid, %error, "engine v2: failed to finalize resolving thread");
                }
            }
        } else if state.thread_manager.is_running(*tid).await {
            if let Err(e) = state
                .thread_manager
                .stop_thread(*tid, &message.user_id)
                .await
            {
                debug!(thread_id = %tid, error = %e, "engine v2: failed to stop thread");
            } else {
                stopped += 1;
            }
        } else if let Ok(Some(thread)) = state.store.load_thread(*tid).await
            && matches!(
                thread.state,
                lunarwing_engine::ThreadState::Waiting | lunarwing_engine::ThreadState::Suspended
            )
        {
            match finalize_silently_stopped_thread(state, conv_id, *tid, &message.user_id).await {
                Ok(()) => stopped += 1,
                Err(error) => {
                    debug!(thread_id = %tid, %error, "engine v2: failed to finalize waiting thread");
                }
            }
        }
    }

    let discarded = discard_scoped_pending_gates(state, message, conv_id).await;

    if stopped > 0 || discarded > 0 {
        // Persist the interrupted-turn marker (role "interrupted") so the
        // gateway turns-history renders this turn as `Interrupted` instead of
        // the misleading `Failed` (user row durable, no assistant row lands
        // for a stopped engine thread). Unknown roles are skipped by the
        // classic rebuild path, so markers never reach restored LLM context.
        if let Some(ref db) = state.db
            && let Some(cid) = resolve_v1_conversation_for_message(db.as_ref(), message).await
            && let Err(error) = db.add_conversation_message(cid, INTERRUPTED_ROLE, "").await
        {
            debug!(%error, "engine v2: failed to persist interrupted-turn marker");
        }
        debug!(stopped, discarded, "engine v2: interrupted scoped state");
        Ok(Some(INTERRUPTED_RESPONSE.into()))
    } else {
        Ok(Some(NOTHING_TO_INTERRUPT_RESPONSE.into()))
    }
}

/// Handle a steer submission for the message's scoped engine conversation.
///
/// A running thread receives the note at its next iteration boundary. If the
/// conversation is idle (including the short race after an interrupt), the
/// note is persisted and injected when the next foreground turn starts.
pub async fn handle_steer(
    agent: &Agent,
    message: &IncomingMessage,
    note: &str,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    steer_engine_conversation(state, message, note).await
}

/// Deliver or persist a steer note in the message's scoped conversation.
///
/// Uses [`engine_conversation_key`] so a steer only targets the same
/// `channel:scope` conversation the user is interacting with. Failed runtime
/// injection falls back to durable next-turn delivery rather than dropping the
/// note during a thread-completion or interrupt race.
async fn steer_engine_conversation(
    state: &EngineState,
    message: &IncomingMessage,
    note: &str,
) -> Result<Option<String>, Error> {
    let conv_id = state
        .conversation_manager
        .get_or_create_conversation(&engine_conversation_key(message), &message.user_id)
        .await
        .map_err(|e| engine_err("conversation error", e))?;

    let conv = state.conversation_manager.get_conversation(conv_id).await;
    let active_threads = conv
        .as_ref()
        .map(|c| c.active_threads.clone())
        .unwrap_or_default();

    // Same wrapping the legacy loop applies (`ChatDelegate::check_signals`)
    // so the model does not treat the injected note as a brand-new turn.
    let wrapped = crate::agent::wrap_steer_note(note);

    for tid in &active_threads {
        if !state.thread_manager.is_running(*tid).await {
            continue;
        }
        match state
            .thread_manager
            .inject_message(
                *tid,
                &message.user_id,
                lunarwing_engine::ThreadMessage::user(&wrapped),
            )
            .await
        {
            Ok(()) => {
                debug!(thread_id = %tid, "engine v2: steer note injected into running thread");
                return Ok(Some(
                    "Steer note queued — the agent will see it after the current step.".into(),
                ));
            }
            Err(error) => {
                debug!(thread_id = %tid, %error, "engine v2: failed to inject steer note; persisting for next turn");
            }
        }
    }

    let queued = state
        .conversation_manager
        .queue_steer_note(conv_id, &message.user_id, wrapped)
        .await
        .map_err(|error| engine_err("queue steer note", error))?;
    if queued {
        debug!(conversation_id = %conv_id, "engine v2: steer note persisted for next turn");
        Ok(Some(
            "Steer note queued — the agent will see it when the next turn starts.".into(),
        ))
    } else {
        Ok(Some(format!(
            "Steer note queue full ({} notes pending). Wait for the agent to pick them up.",
            lunarwing_engine::types::conversation::MAX_PENDING_STEER_NOTES
        )))
    }
}

/// Handle a new-thread submission — clear conversation for a fresh start.
pub async fn handle_new_thread(
    agent: &Agent,
    message: &IncomingMessage,
) -> Result<Option<String>, Error> {
    clear_engine_conversation(agent, message).await?;
    Ok(Some("Started new conversation.".into()))
}

/// Handle a clear submission — stop threads and reset conversation.
pub async fn handle_clear(
    agent: &Agent,
    message: &IncomingMessage,
) -> Result<Option<String>, Error> {
    clear_engine_conversation(agent, message).await?;
    Ok(Some("Conversation cleared.".into()))
}

/// Handle `/expected <description>` — collect context from the engine thread
/// and fire the expected-behavior learning mission.
///
/// In v2, conversation history lives in engine threads (not v1 sessions).
/// This handler finds the most recent thread for the user's conversation,
/// extracts the last N messages, and fires the system event.
pub async fn handle_expected(
    agent: &Agent,
    message: &IncomingMessage,
    description: &str,
) -> Result<Option<String>, Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    // Find the conversation for this channel+user
    let channel_key = engine_conversation_key(message);

    let conv_id = state
        .conversation_manager
        .get_or_create_conversation(&channel_key, &message.user_id)
        .await
        .map_err(|e| engine_err("conversation error", e))?;

    let conv = state.conversation_manager.get_conversation(conv_id).await;

    // Find the most recent thread in this conversation (active or completed)
    let recent_thread = find_most_recent_thread(state, &conv, &message.user_id).await;

    let Some(thread) = recent_thread else {
        return Ok(Some(
            "No conversation history to attach feedback to.".into(),
        ));
    };

    // Extract recent messages (last 10) as context for the learning mission
    let start = thread.messages.len().saturating_sub(10);
    let recent_messages: Vec<serde_json::Value> = thread.messages[start..]
        .iter()
        .map(|m| {
            serde_json::json!({
                "role": m.role,
                "content_preview": m.content.chars().take(500).collect::<String>(),
                "action_name": m.action_name,
            })
        })
        .collect();

    // Extract tool call events for richer context
    let tool_events: Vec<serde_json::Value> = thread
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            lunarwing_engine::EventKind::ActionExecuted {
                action_name,
                params_summary,
                ..
            } => Some(serde_json::json!({
                "tool": action_name,
                "params": params_summary,
                "success": true,
            })),
            lunarwing_engine::EventKind::ActionFailed {
                action_name, error, ..
            } => Some(serde_json::json!({
                "tool": action_name,
                "error": error,
                "success": false,
            })),
            _ => None,
        })
        .collect();

    let payload = serde_json::json!({
        "expected_behavior": description,
        "thread_id": thread.id.to_string(),
        "goal": thread.goal,
        "recent_messages": recent_messages,
        "tool_events": tool_events,
        "step_count": thread.step_count,
        "thread_state": thread.state,
    });

    // Fire the expected-behavior learning mission
    let mgr = state.effect_adapter.mission_manager().await;
    let fired = if let Some(mgr) = mgr {
        match mgr
            .fire_on_system_event(
                thread.project_id,
                "user_feedback",
                "expected_behavior",
                &message.user_id,
                Some(payload),
            )
            .await
        {
            Ok(ids) => ids.len(),
            Err(e) => {
                debug!("failed to fire expected-behavior mission: {e}");
                0
            }
        }
    } else {
        0
    };

    if fired > 0 {
        Ok(Some(format!(
            "Feedback captured. Fired {fired} self-improvement thread(s) to investigate."
        )))
    } else {
        Ok(Some(
            "Feedback noted but no self-improvement missions are configured to handle it. \
             The engine will use this context in future learning cycles."
                .into(),
        ))
    }
}

/// Find the most recent thread in a conversation (checks active threads first,
/// then falls back to the last completed thread visible in conversation entries).
async fn find_most_recent_thread(
    state: &EngineState,
    conv: &Option<lunarwing_engine::ConversationSurface>,
    user_id: &str,
) -> Option<lunarwing_engine::Thread> {
    let conv = conv.as_ref()?;

    // Try active threads first (most recent interaction)
    for tid in conv.active_threads.iter().rev() {
        if let Ok(Some(thread)) = state.store.load_thread(*tid).await
            && thread.is_owned_by(user_id)
        {
            return Some(thread);
        }
    }

    // Fall back to the most recent thread referenced in entries
    for entry in conv.entries.iter().rev() {
        let Some(tid) = entry.origin_thread_id else {
            continue;
        };
        if let Ok(Some(thread)) = state.store.load_thread(tid).await
            && thread.is_owned_by(user_id)
        {
            return Some(thread);
        }
    }

    None
}

/// Stop all active threads and clear conversation entries.
async fn clear_engine_conversation(agent: &Agent, message: &IncomingMessage) -> Result<(), Error> {
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    let conv_id = state
        .conversation_manager
        .get_or_create_conversation(&engine_conversation_key(message), &message.user_id)
        .await
        .map_err(|e| engine_err("conversation error", e))?;

    // Stop all active threads first.
    if let Some(conv) = state.conversation_manager.get_conversation(conv_id).await {
        for tid in &conv.active_threads {
            if state.thread_manager.is_running(*tid).await {
                let _ = state
                    .thread_manager
                    .stop_thread(*tid, &message.user_id)
                    .await;
            }
        }
    }

    // Fallback authentication can finish its thread before leaving a gate.
    // Clear by conversation identity so those completed-thread gates cannot
    // consume the next ordinary message as a credential.
    discard_scoped_pending_gates(state, message, conv_id).await;

    // Clear the conversation entries and active thread list
    state
        .conversation_manager
        .clear_conversation(conv_id, &message.user_id)
        .await
        .map_err(|e| engine_err("clear conversation error", e))?;

    debug!(
        user_id = %message.user_id,
        conversation_id = %conv_id,
        "engine v2: conversation cleared"
    );

    Ok(())
}

pub async fn has_pending_auth(user_id: &str) -> bool {
    let Some(lock) = ENGINE_STATE.get() else {
        return false;
    };
    let Ok(guard) = lock.try_read() else {
        return false;
    };
    let Some(state) = guard.as_ref() else {
        return false;
    };
    state
        .pending_gates
        .list_for_user(user_id)
        .await
        .into_iter()
        .any(|gate| {
            matches!(
                gate.resume_kind,
                lunarwing_engine::ResumeKind::Authentication { .. }
            )
        })
}

/// Get pending auth info for a user (credential name + instructions).
///
/// Used by the history endpoint to include auth state in the response,
/// so SSE reconnects can re-show the auth card.
pub async fn get_engine_pending_auth(
    user_id: &str,
    thread_id: Option<&str>,
) -> Option<(Option<String>, String, Option<String>)> {
    let lock = ENGINE_STATE.get()?;
    let guard = lock.read().await;
    let state = guard.as_ref()?;
    match resolve_pending_gate_for_user(&state.pending_gates, user_id, thread_id).await {
        PendingGateResolution::Resolved(gate) => {
            if let lunarwing_engine::ResumeKind::Authentication {
                credential_name,
                instructions,
                ..
            } = gate.resume_kind
            {
                let instructions = if instructions.is_empty() {
                    state
                        .auth_manager
                        .as_ref()
                        .and_then(|mgr| mgr.get_setup_instructions(&credential_name))
                } else {
                    Some(instructions)
                };
                Some((
                    Some(gate.request_id.to_string()),
                    credential_name,
                    instructions,
                ))
            } else {
                None
            }
        }
        PendingGateResolution::None | PendingGateResolution::Ambiguous => None,
    }
}

/// Clear pending auth state for a user in the v2 engine.
///
/// Called from the gateway's `/api/chat/auth-token` and `/api/chat/auth-cancel`
/// endpoints to ensure pending authentication gates are cleared when the
/// frontend handles auth directly (not through the chat message path).
pub async fn clear_engine_pending_auth(user_id: &str, thread_id: Option<&str>) {
    let Some(lock) = ENGINE_STATE.get() else {
        return;
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return;
    };

    if let Some(thread_id) = thread_id {
        match resolve_pending_gate_for_user(&state.pending_gates, user_id, Some(thread_id)).await {
            PendingGateResolution::Resolved(gate)
                if matches!(
                    gate.resume_kind,
                    lunarwing_engine::ResumeKind::Authentication { .. }
                ) =>
            {
                let _ = state.pending_gates.discard(&gate.key()).await;
            }
            PendingGateResolution::Resolved(_)
            | PendingGateResolution::None
            | PendingGateResolution::Ambiguous => {}
        }
        return;
    }

    for gate in state.pending_gates.list_for_user(user_id).await {
        if matches!(
            gate.resume_kind,
            lunarwing_engine::ResumeKind::Authentication { .. }
        ) {
            let _ = state.pending_gates.discard(&gate.key()).await;
        }
    }
}

/// Handle a user message through the engine v2 pipeline.
pub async fn handle_with_engine(
    agent: &Agent,
    message: &IncomingMessage,
    content: &str,
) -> Result<Option<String>, Error> {
    handle_with_engine_inner(agent, message, content, 0).await
}

/// Maximum depth for auth-retry recursion (credential stored → retry original message).
const MAX_AUTH_RETRY_DEPTH: u8 = 2;

fn append_channel_constraint(context: &mut Option<String>, constraint: &str) {
    if constraint.trim().is_empty() {
        return;
    }
    *context = Some(match context.take() {
        Some(existing) if !existing.trim().is_empty() => format!("{existing}\n\n{constraint}"),
        _ => constraint.to_string(),
    });
}

fn foreground_thread_config(
    agent_config: &crate::config::AgentConfig,
    shared_conversation: bool,
) -> ThreadConfig {
    ThreadConfig {
        max_iterations: agent_config.max_tool_iterations,
        shared_conversation,
        supervised_mode: agent_config.supervised_mode.enabled,
        ..Default::default()
    }
}

/// The safety layer's verdict on the model-visible input: the reply when it refuses the
/// input (validation, a blocking policy rule, a leaked secret), else `None`.
///
/// V1 answers the same refusals with `SubmissionResult::error`, an `Error: ...` reply that
/// finishes `failed`. The reply text stays as it was on V2; the message finishes
/// `failed` on both engines (TUI design 8.2.3).
fn reject_engine_input(
    channels: &crate::channels::ChannelManager,
    safety: &crate::safety::SafetyLayer,
    message: &IncomingMessage,
    effective_content: &str,
) -> Option<String> {
    let rejection = engine_input_rejection(safety, message, effective_content)?;
    channels.note_turn_outcome(message.id, TurnOutcome::Failed);
    Some(rejection)
}

fn engine_input_rejection(
    safety: &crate::safety::SafetyLayer,
    message: &IncomingMessage,
    effective_content: &str,
) -> Option<String> {
    let validation = safety.validate_input(effective_content);
    if !validation.is_valid {
        let details = validation
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.field, e.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Some(format!("Input rejected by safety validation: {details}"));
    }

    let violations = safety.check_policy(effective_content);
    if violations
        .iter()
        .any(|rule| rule.action == crate::safety::PolicyAction::Block)
    {
        return Some("Input rejected by safety policy.".into());
    }

    let warning = safety.scan_inbound_for_secrets(effective_content)?;
    tracing::warn!(
        user_id = %message.user_id,
        channel = %message.channel,
        "engine v2: inbound message blocked — contains leaked secret"
    );
    Some(warning)
}

async fn handle_with_engine_inner(
    agent: &Agent,
    message: &IncomingMessage,
    content: &str,
    depth: u8,
) -> Result<Option<String>, Error> {
    if depth > MAX_AUTH_RETRY_DEPTH {
        return Ok(Some(
            "Credential stored, but too many auth retries. Please resend your message.".into(),
        ));
    }

    // Ensure engine is initialized
    init_engine(agent).await?;

    let lock = ENGINE_STATE
        .get()
        .ok_or_else(|| engine_err("init", "engine state not initialized"))?;
    let guard = lock.read().await;
    let state = guard
        .as_ref()
        .ok_or_else(|| engine_err("init", "engine state is empty"))?;

    let expired_gates = state.pending_gates.drain_expired().await;
    if !expired_gates.is_empty() {
        debug!(
            expired_gates = expired_gates.len(),
            "engine v2: removed expired pending gates"
        );
        handle_expired_gates(state, &agent.channels, agent.hooks(), &expired_gates).await;
    }

    debug!(
        user_id = %message.user_id,
        channel = %message.channel,
        "engine v2: handling message"
    );

    let thread_scope = message.conversation_scope();
    let scoped_thread_id = parse_engine_thread_id(thread_scope);

    match matching_engine_auth_gate(state, message).await {
        PendingGateResolution::Resolved(gate) => {
            let request_id = gate.request_id;
            let resolution =
                if content.trim().is_empty() || content.trim().eq_ignore_ascii_case("cancel") {
                    lunarwing_engine::GateResolution::Cancelled
                } else {
                    lunarwing_engine::GateResolution::CredentialProvided {
                        token: content.trim().to_string(),
                    }
                };
            drop(guard);
            return resolve_gate(agent, message, gate.thread_id, request_id, resolution).await;
        }
        PendingGateResolution::Ambiguous => {
            return Ok(Some(
                "Multiple authentication prompts are waiting. Reply from the original thread."
                    .into(),
            ));
        }
        PendingGateResolution::None => {}
    }

    if has_scoped_pending_gate(state, message).await {
        return Ok(Some(
            "This thread is waiting on a pending gate. Resolve it or use /interrupt before sending another message."
                .into(),
        ));
    }

    if fail_scoped_orphaned_waiting_threads_if_needed(state, message, scoped_thread_id).await? {
        return Ok(Some(
            "This thread was waiting on approval or authentication, but that pending state was lost. The thread has been marked failed; resend your request.".into(),
        ));
    }

    // Submission parsing and pending-auth handling use the original text above.
    // Only ordinary user input reaches this point, where attachment context can
    // safely become part of the model-visible text.
    let augmented_content =
        crate::agent::attachments::augment_text_with_attachments(content, &message.attachments);
    let effective_content = augmented_content.as_deref().unwrap_or(content);

    if let Some(rejection) =
        reject_engine_input(&agent.channels, agent.safety(), message, effective_content)
    {
        return Ok(Some(rejection));
    }

    // Fire OnEvent-cadence missions matching this channel message.
    // Runs in the background so the user's message is still processed normally;
    // matched missions spawn their own threads and notify channels on completion.
    spawn_on_event_mission_fire(state, message, effective_content);

    // Send "Thinking..." status to the channel
    let _ = agent
        .channels
        .send_status(
            &message.channel,
            StatusUpdate::Thinking("Processing...".into()),
            &message.metadata,
        )
        .await;

    // Scope the engine conversation by (channel, user, thread). When the
    // frontend sends a thread_id (user created a new conversation), the scoped
    // key maps each v1 thread to a distinct engine conversation. Interrupt and
    // clear use the same key so they address this exact conversation.
    let channel_key = engine_conversation_key(message);

    // Get or create conversation for this scoped channel+user. The created
    // flag tells the WI#442 F7 import whether this message opened a brand-new
    // surface (import pre-switch v1 history) or reused one the user has
    // already been chatting on (marker only — see router/v1_history_import.rs).
    let (conv_id, surface_created) = state
        .conversation_manager
        .get_or_create_conversation_with_created(&channel_key, &message.user_id)
        .await
        .map_err(|e| engine_err("conversation error", e))?;

    // WI#442 F7: seed pre-switch v1 history into a freshly created surface
    // once per v1 conversation, so the first engine thread after an ENGINE_V2
    // switch inherits the tenant's earlier context. Ownership of the v1
    // conversation is verified inside, so a forged `thread_id` cannot pull
    // another user's history in. Best-effort — a failure only costs context,
    // never the turn.
    if let Some(ref db) = state.db
        && let Some(v1_id) = resolve_v1_conversation_for_message(db.as_ref(), message).await
    {
        v1_history_import::import_v1_history_if_needed(
            state,
            conv_id,
            v1_id,
            &message.user_id,
            surface_created,
        )
        .await;
    }

    // Resolve per-user project (creates if needed).
    let project_id =
        resolve_user_project(&state.store, &message.user_id, state.default_project_id).await?;

    let thread_config = {
        let mut config = foreground_thread_config(agent.config(), message.is_shared_conversation());
        if crate::llm::user_signals_execution_intent(content) {
            config.require_action_attempt = true;
        }
        // Rate-metered channels (DarkIRC): inject delivery-constraint guidance
        // into the engine system prompt so replies fit the transport. The
        // engine crate is channel-neutral; the budget lives host-side.
        if let Some(budget) = crate::channels::budget::budget_for_channel(&message.channel) {
            append_channel_constraint(&mut config.channel_context, &budget.prompt_guidance());
        }
        // Match legacy dispatch: configured coordination destinations must
        // receive the host-authored schema contract before generation. Without
        // this Engine V2 model output is commonly untagged and the fail-closed
        // transform suppresses it while assigning a strike to the local agent.
        let policy_scope = crate::channels::routing_target_from_metadata(&message.metadata)
            .unwrap_or_else(|| message.channel.clone());
        if let Some(instruction) = agent
            .deps
            .coordination_prompt_policy
            .as_ref()
            .and_then(|policy| policy.instruction_for_scope(&policy_scope))
        {
            append_channel_constraint(&mut config.channel_context, instruction);
        }
        config
    };

    // Adopt the client's thread_id (from the message scope) as the engine
    // thread identity for NEW threads, so the engine's SSE broadcasts land on
    // the thread the gateway UI is already subscribed to. Only affects fresh
    // threads — repeat messages on an existing thread inject into it and never
    // hit the spawn path.
    let preferred_thread_id = parse_engine_thread_id(message.conversation_scope());

    // Subscribe before execution starts: broadcast receivers do not replay
    // deltas that were sent before they were created.
    let transient_content_parts =
        crate::agent::attachments::engine_transient_content_parts(&message.attachments);
    let (thread_id, event_rx) = handle_user_message_with_event_receiver(
        state,
        EngineMessageRequest {
            conversation_id: conv_id,
            content: effective_content,
            transient_content_parts,
            project_id,
            user_id: &message.user_id,
            thread_config,
            preferred_thread_id,
        },
    )
    .await?;

    // Dual-write to v1 database so the gateway history API shows messages.
    if let Some(ref db) = state.db
        && let Some(cid) = resolve_v1_conversation_for_message(db.as_ref(), message).await
    {
        match db
            .add_conversation_message(cid, USER_ROLE, effective_content)
            .await
        {
            Ok(id) => {
                let reference = serde_json::json!({
                    "thread_id": thread_id.to_string(), "user_message_id": id,
                    "started_at": message.received_at,
                });
                if let Err(error) = db
                    .update_conversation_metadata_field(
                        cid,
                        &turn_history_metadata_key(thread_id),
                        &reference,
                    )
                    .await
                {
                    tracing::warn!(%error, "failed to persist Engine V2 turn history reference");
                }
            }
            Err(error) => tracing::warn!(%error, "failed to persist Engine V2 user history"),
        }
    }

    debug!(thread_id = %thread_id, "engine v2: thread spawned");
    await_thread_outcome(agent, state, message, conv_id, thread_id, event_rx).await
}

struct EngineMessageRequest<'a> {
    conversation_id: lunarwing_engine::ConversationId,
    content: &'a str,
    transient_content_parts: Vec<lunarwing_engine::TransientContentPart>,
    project_id: lunarwing_engine::ProjectId,
    user_id: &'a str,
    thread_config: ThreadConfig,
    preferred_thread_id: Option<lunarwing_engine::ThreadId>,
}

struct AwaitThreadCancellationGuard {
    thread_manager: Arc<ThreadManager>,
    thread_id: lunarwing_engine::ThreadId,
    run_started_at: chrono::DateTime<chrono::Utc>,
    user_id: String,
    armed: bool,
}

impl AwaitThreadCancellationGuard {
    fn new(
        thread_manager: Arc<ThreadManager>,
        thread_id: lunarwing_engine::ThreadId,
        run_started_at: chrono::DateTime<chrono::Utc>,
        user_id: String,
    ) -> Self {
        Self {
            thread_manager,
            thread_id,
            run_started_at,
            user_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AwaitThreadCancellationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!(
                thread_id = %self.thread_id,
                "cannot cancel abandoned Engine V2 thread without a Tokio runtime"
            );
            return;
        };
        let thread_manager = Arc::clone(&self.thread_manager);
        let thread_id = self.thread_id;
        let run_started_at = self.run_started_at;
        let user_id = self.user_id.clone();
        runtime.spawn(async move {
            if let Err(error) = thread_manager
                .stop_thread_for_run(thread_id, run_started_at, &user_id)
                .await
                && !matches!(error, lunarwing_engine::EngineError::ThreadNotFound(_))
            {
                tracing::warn!(
                    %thread_id,
                    %error,
                    "failed to cancel abandoned Engine V2 thread"
                );
            }
        });
    }
}

async fn handle_user_message_with_event_receiver(
    state: &EngineState,
    request: EngineMessageRequest<'_>,
) -> Result<
    (
        lunarwing_engine::ThreadId,
        tokio::sync::broadcast::Receiver<lunarwing_engine::ThreadEvent>,
    ),
    Error,
> {
    let event_rx = state.thread_manager.subscribe_events();
    let thread_id = state
        .conversation_manager
        .handle_user_message_with_parts(
            request.conversation_id,
            request.content,
            request.transient_content_parts,
            request.project_id,
            request.user_id,
            request.thread_config,
            request.preferred_thread_id,
        )
        .await
        .map_err(engine_thread_err)?;
    Ok((thread_id, event_rx))
}

/// Build the per-event status metadata for channel delivery.
///
/// For the gateway, this extends the original incoming metadata with the engine
/// `thread_id` so `GatewayChannel::send_status` routes each SSE event to the
/// correct thread (and keeps the original `user_id` for per-user scoping).
/// Non-gateway channels pass their original metadata through unchanged.
fn engine_status_metadata(message: &IncomingMessage, thread_id: &str) -> serde_json::Value {
    let mut metadata = message.metadata.clone();
    if message.channel != "gateway" {
        return metadata;
    }

    if !metadata.is_object() {
        metadata = serde_json::json!({});
    }
    if let Some(object) = metadata.as_object_mut() {
        object.insert("thread_id".into(), serde_json::json!(thread_id));
    }
    metadata
}

async fn deliver_thread_event(
    channels: &Arc<crate::channels::ChannelManager>,
    state: &EngineState,
    message: &IncomingMessage,
    thread_id: &str,
    event: &lunarwing_engine::ThreadEvent,
) {
    // Progress is delivered channel-neutrally via `send_status` for every
    // channel (gateway included). The gateway status metadata carries the
    // engine thread id so SSE events route to the correct thread. Only
    // structural events with no status equivalent still go through the direct
    // SSE `AppEvent` path below, correlated to the message like its statuses
    // (TUI design 8.3.1).
    let status_metadata = engine_status_metadata(message, thread_id);
    let generated = generated_image_for_event(state, event);
    forward_event_to_channel(
        event,
        channels,
        &message.channel,
        &status_metadata,
        generated,
    )
    .await;
    if let Some(sse) = state.sse.as_ref() {
        for app_event in thread_event_to_app_events(event, thread_id) {
            sse.broadcast_correlated(Some(&message.user_id), &message.metadata, app_event);
        }
    }
}

/// The image an image tool's `ActionExecuted` event stands for, parked by the effect
/// adapter (TUI design 8.3.6). Only image-tool calls with an id take one, so an image
/// left behind under a reused call id can never replace another tool's result.
fn generated_image_for_event(
    state: &EngineState,
    event: &lunarwing_engine::ThreadEvent,
) -> Option<GeneratedImage> {
    let lunarwing_engine::EventKind::ActionExecuted {
        action_name,
        call_id,
        ..
    } = &event.kind
    else {
        return None;
    };
    if call_id.is_empty() || !is_image_tool_name(action_name) {
        return None;
    }
    state
        .effect_adapter
        .take_generated_image(event.thread_id, call_id)
}

fn drain_pending_thread_events(
    event_rx: &mut tokio::sync::broadcast::Receiver<lunarwing_engine::ThreadEvent>,
    thread_id: lunarwing_engine::ThreadId,
) -> Vec<lunarwing_engine::ThreadEvent> {
    let mut events = Vec::new();
    loop {
        match event_rx.try_recv() {
            Ok(event) if event.thread_id == thread_id => events.push(event),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(
                    thread_id = %thread_id,
                    skipped,
                    "engine event receiver lagged while draining"
                );
            }
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => break,
        }
    }
    events
}

/// Build bounded v1-compatible tool summaries for one Engine V2 thread.
fn tool_call_summaries(events: &[lunarwing_engine::ThreadEvent]) -> Vec<serde_json::Value> {
    use crate::channels::web::util::truncate_preview;
    use lunarwing_engine::EventKind;

    let mut summaries = Vec::new();
    for event in events {
        match &event.kind {
            EventKind::ActionExecuted {
                action_name,
                call_id,
                result_preview,
                ..
            } => {
                let mut summary = serde_json::json!({ "name": action_name });
                if !call_id.is_empty() {
                    summary["call_id"] = serde_json::Value::String(call_id.clone());
                }
                if let Some(preview) = result_preview.as_deref().filter(|value| !value.is_empty()) {
                    summary["result_preview"] =
                        serde_json::Value::String(truncate_preview(preview, 500));
                }
                summaries.push(summary);
            }
            EventKind::ActionFailed {
                action_name,
                call_id,
                error,
                ..
            } => {
                let mut summary = serde_json::json!({
                    "name": action_name,
                    "error": truncate_preview(error, 200),
                });
                if !call_id.is_empty() {
                    summary["call_id"] = serde_json::Value::String(call_id.clone());
                }
                summaries.push(summary);
            }
            _ => {}
        }
    }
    summaries
}

/// Load and serialize bounded tool summaries from the durable thread snapshot.
async fn load_tool_calls_json(
    store: &Arc<dyn lunarwing_engine::Store>,
    thread_id: lunarwing_engine::ThreadId,
) -> Option<String> {
    let thread = match store.load_thread(thread_id).await {
        Ok(Some(thread)) => thread,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%thread_id, %error, "failed to load tool history");
            return None;
        }
    };
    let summaries = tool_call_summaries(&thread.events);
    if summaries.is_empty() {
        return None;
    }
    match serde_json::to_string(&summaries) {
        Ok(json) => Some(json),
        Err(error) => {
            tracing::warn!(%thread_id, %error, "failed to serialize tool history");
            None
        }
    }
}

// ── Shared event display helpers ────────────────────────────

/// Format an action name with optional parameter summary for display.
/// e.g., `"http(https://api.github.com/...)"` or just `"web_search"`.
fn format_action_display_name(action_name: &str, params_summary: &Option<String>) -> String {
    match params_summary {
        Some(summary) => format!("{}({})", action_name, summary),
        None => action_name.to_string(),
    }
}

/// Interpret a MessageAdded event into a human-readable status message.
/// Returns `None` for events that don't need UI surfacing.
///
/// Interpreter step output arrives under either the legacy `User` role
/// (pre-WI#227 transcripts) or the sealed `StepRecord` wire spelling — the
/// status hints are derived from the preview shape in both cases.
///
/// Every bookkeeping role in the durable-role census is rejected before the
/// wire-role ladder runs. The wire namespace cannot carry those roles today,
/// but a caller that forwards a persisted row must never have its JSON
/// surface as a status hint (WI#518), and the positive classification of the
/// ladder means an unregistered wire role is never surfaced either.
fn interpret_message_event(role: &str, content_preview: &str) -> Option<&'static str> {
    if is_bookkeeping_role(role) {
        return None;
    }
    match classify_engine_role(role) {
        EngineRole::User | EngineRole::StepRecord => interpret_step_preview(content_preview),
        EngineRole::Assistant => Some("Executing code..."),
        EngineRole::Other => None,
    }
}

/// Status hints for interpreter step output, keyed on the preview shape.
fn interpret_step_preview(content_preview: &str) -> Option<&'static str> {
    if content_preview.contains("Error") || content_preview.starts_with("Traceback") {
        Some("Code error — retrying...")
    } else if content_preview.starts_with("[stdout]") {
        Some("Code executed")
    } else if content_preview.starts_with("[code ") {
        Some("Code executed (no output)")
    } else {
        None
    }
}

/// Coordination tags whose records tolerate display decoration. Derived from
/// the presentation-safe subset of the wire schema, never the full schema:
/// machine-readable records such as `KNOW:` must survive verbatim because
/// sibling tenants parse them positionally.
const MISSION_DECORATION_TAGS: [&str; 5] = ["STATUS", "ALERT", "COORD", "ANNOUNCE", "QUERY"];

fn format_mission_notification(mission_name: &str, text: &str) -> String {
    let trimmed = text.trim_start();
    let know_tag = crate::hooks::coordination_knowledge::KNOWLEDGE_SHARE_TAG;
    if trimmed
        .get(..know_tag.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(know_tag))
        && trimmed.as_bytes().get(know_tag.len()) == Some(&b':')
    {
        // Machine-readable knowledge-share record: any prefix or markdown
        // would corrupt the `KNOW: <topic-slug> | <finding>` wire grammar.
        return text.trim().to_string();
    }
    if let Some((tag, body)) = trimmed.split_once(':')
        && MISSION_DECORATION_TAGS
            .iter()
            .any(|allowed| tag.eq_ignore_ascii_case(allowed))
    {
        let body = body.trim_start();
        if body.is_empty() {
            format!("{tag}: **[{mission_name}]**")
        } else {
            format!("{tag}: **[{mission_name}]** {body}")
        }
    } else {
        format!("**[{mission_name}]** {text}")
    }
}

async fn transform_mission_notification(
    notif: &lunarwing_engine::MissionNotification,
    hooks: &crate::hooks::HookRegistry,
    channel_name: &str,
    full_text: &str,
) -> Option<String> {
    let transform_event = crate::hooks::HookEvent::ResponseTransform {
        user_id: notif.user_id.clone(),
        thread_id: notif.thread_id.to_string(),
        response: full_text.to_string(),
        channel: Some(channel_name.to_string()),
        policy_scope: Some(notif.user_id.clone()),
    };
    let transformed_text = match hooks.run(&transform_event).await {
        Err(error) => {
            tracing::warn!(channel = %channel_name, %error, "TransformResponse hook blocked mission notification");
            return None;
        }
        Ok(crate::hooks::HookOutcome::Continue {
            modified: Some(content),
        }) => content,
        _ => full_text.to_string(),
    };
    let event = crate::hooks::HookEvent::Outbound {
        user_id: notif.user_id.clone(),
        channel: channel_name.to_string(),
        content: transformed_text.clone(),
        thread_id: Some(notif.thread_id.to_string()),
        policy_scope: Some(notif.user_id.clone()),
    };
    match hooks.run(&event).await {
        Err(error) => {
            tracing::warn!(channel = %channel_name, %error, "BeforeOutbound hook blocked mission notification");
            None
        }
        Ok(crate::hooks::HookOutcome::Continue {
            modified: Some(content),
        }) => Some(content),
        _ => Some(transformed_text),
    }
}

async fn mission_notice_conversation(
    db: Option<&Arc<dyn Database>>,
    user_id: &str,
    channel: &str,
) -> Option<uuid::Uuid> {
    match db?
        .get_or_create_assistant_conversation(user_id, channel)
        .await
    {
        Ok(id) => Some(id),
        Err(error) => {
            warn!(%channel, %error, "failed to resolve mission notice history destination");
            None
        }
    }
}

struct AcceptedMissionNotice {
    content: String,
    conversation_id: Option<uuid::Uuid>,
}

/// Deliver a mission thread outcome to the mission's notify_channels.
async fn handle_mission_notification(
    notif: &lunarwing_engine::MissionNotification,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    hooks: &Arc<crate::hooks::HookRegistry>,
    sse: Option<&Arc<SseManager>>,
    db: Option<&Arc<dyn Database>>,
    missions: Option<&Arc<MissionManager>>,
) {
    let Some(ref text) = notif.response else {
        return;
    };

    let full_text = format_mission_notification(&notif.mission_name, text);
    // Allocate before broadcast, persist only after acceptance. SSE and history
    // can then distinguish identical notices regardless of arrival order.
    let notice_id = uuid::Uuid::new_v4();
    let mut seen_channels = HashSet::new();
    let mut first_accepted: Option<AcceptedMissionNotice> = None;
    let mut gateway_accepted = false;

    for channel_name in &notif.notify_channels {
        if !seen_channels.insert(channel_name.as_str()) {
            continue;
        }
        let Some(outbound_text) =
            transform_mission_notification(notif, hooks, channel_name, &full_text).await
        else {
            continue;
        };
        let is_gateway = channel_name.eq_ignore_ascii_case("gateway");
        // The first accepting channel owns history. Resolve a gateway's
        // candidate inbox before it pushes SSE, but write no notice yet.
        let conversation_id = match &first_accepted {
            Some(accepted) => accepted.conversation_id,
            None if is_gateway => {
                mission_notice_conversation(db, &notif.user_id, channel_name).await
            }
            None => None,
        };
        let mut response = OutgoingResponse::text(outbound_text.clone());
        response.metadata = serde_json::json!({
            "notice_id": notice_id, "conversation_id": conversation_id,
        });
        if is_gateway {
            response = response.in_thread(notif.thread_id.to_string());
        }
        match channels
            .broadcast(channel_name, &notif.user_id, response)
            .await
        {
            Ok(()) => {
                gateway_accepted |= is_gateway;
                if first_accepted.is_none() {
                    let conversation_id = if is_gateway {
                        conversation_id
                    } else {
                        mission_notice_conversation(db, &notif.user_id, channel_name).await
                    };
                    first_accepted = Some(AcceptedMissionNotice {
                        content: outbound_text,
                        conversation_id,
                    });
                }
            }
            Err(e) => {
                warn!(
                    channel = %channel_name,
                    mission = %notif.mission_name,
                    thread = %notif.thread_id,
                    "failed to broadcast mission result: {e}"
                );
            }
        }
    }

    let Some(accepted) = first_accepted else {
        // WI#1060: the bus delivered the notice but no channel accepted it.
        // Never record history/SSE as if delivered — hand the text back to the
        // engine's owed-notice stamp so the next boot sweep retries delivery.
        if let Some(missions) = missions {
            let _ = missions
                .record_undelivered_outcome_notification(notif)
                .await;
        }
        return;
    };

    finish_mission_notice(
        notif,
        notice_id,
        accepted,
        sse.filter(|_| !gateway_accepted),
        db,
    )
    .await;
}

async fn finish_mission_notice(
    notif: &lunarwing_engine::MissionNotification,
    notice_id: uuid::Uuid,
    accepted: AcceptedMissionNotice,
    sse: Option<&Arc<SseManager>>,
    db: Option<&Arc<dyn Database>>,
) {
    // A gateway anywhere in the accepted list already pushed SSE. Otherwise
    // mirror the accepted delivery to the same inbox that owns its history.
    if let Some(sse) = sse {
        sse.broadcast_for_user(
            &notif.user_id,
            crate::channels::web::types::SseEvent::Response {
                content: accepted.content.clone(),
                thread_id: notif.thread_id.to_string(),
                notice_id: Some(notice_id),
                conversation_id: accepted.conversation_id,
                emotes: crate::channels::web::emote::emote_names(&accepted.content),
            },
        );
    }

    // Write to v1 DB so the history API shows the mission result.
    // Use the "assistant" conversation for the user on the first channel that
    // accepted the broadcast (WI#1060: history mirrors actual acceptance).
    //
    // WI#1210: the notice is an independent event, never the answer to a
    // pending question on this conversation, so it gets its own durable role.
    // An `assistant` row here would be adopted by adjacency as the response
    // of whatever turn is still running, orphaning that turn's real answer and
    // tool transcript.
    if let Some(db) = db
        && let Some(conv_id) = accepted.conversation_id
        && let Err(error) = db
            .add_conversation_message_with_id(
                conv_id,
                notice_id,
                MISSION_NOTICE_ROLE,
                &accepted.content,
            )
            .await
    {
        warn!(%conv_id, %notice_id, %error, "failed to persist accepted mission notice");
    }
}

fn engine_reasoning_stream_enabled() -> bool {
    crate::config::env_or_override("ENGINE_V2_STREAM_REASONING")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

async fn forward_reasoning_delta_to_channel(
    content: &str,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    channel_name: &str,
    metadata: &serde_json::Value,
    enabled: bool,
) {
    if !enabled || !channel_name.eq_ignore_ascii_case("gateway") {
        return;
    }
    let _ = channels
        .send_status(
            channel_name,
            StatusUpdate::ReasoningStream(content.to_string()),
            metadata,
        )
        .await;
}

/// Forward an engine ThreadEvent to the channel as a StatusUpdate.
///
/// `generated` is the image an image-tool `ActionExecuted` event produced; it is sent
/// as `ImageGenerated` instead of the event's preview.
async fn forward_event_to_channel(
    event: &lunarwing_engine::ThreadEvent,
    channels: &std::sync::Arc<crate::channels::ChannelManager>,
    channel_name: &str,
    metadata: &serde_json::Value,
    generated: Option<GeneratedImage>,
) {
    use lunarwing_engine::EventKind;

    match &event.kind {
        EventKind::StepStarted { .. } => {
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::Thinking("Calling LLM...".into()),
                    metadata,
                )
                .await;
        }
        EventKind::ActionExecuted {
            action_name,
            duration_ms,
            params_summary,
            result_preview,
            ..
        } => {
            if let Some(reasoning) =
                StatusUpdate::reasoning_for_tools(std::slice::from_ref(action_name))
            {
                let _ = channels
                    .send_status(channel_name, reasoning, metadata)
                    .await;
            }
            let display_name = format_action_display_name(action_name, params_summary);
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::ToolStarted {
                        name: display_name.clone(),
                    },
                    metadata,
                )
                .await;
            if let Some(result) =
                action_result_status(&display_name, generated, result_preview.as_deref())
            {
                let _ = channels.send_status(channel_name, result, metadata).await;
            }
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::ToolCompleted {
                        name: display_name,
                        success: true,
                        error: None,
                        parameters: Some(format!("{duration_ms}ms")),
                    },
                    metadata,
                )
                .await;
        }
        EventKind::ActionFailed {
            action_name,
            error,
            params_summary,
            ..
        } => {
            // A failure event has no pending request to receive a token.
            // Keep legacy auth diagnostics useful without echoing their body
            // or opening a setup dialog for a secret name. The typed gate
            // owns the one interactive prompt and its setup instructions.
            let failure = auth_failure_credential(error, action_name)
                .map(|name| format!("Authentication required for {name}. Retry the action and complete its authentication prompt."))
                .unwrap_or_else(|| error.clone());
            if let Some(reasoning) =
                StatusUpdate::reasoning_for_tools(std::slice::from_ref(action_name))
            {
                let _ = channels
                    .send_status(channel_name, reasoning, metadata)
                    .await;
            }
            let display_name = format_action_display_name(action_name, params_summary);
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::ToolStarted {
                        name: display_name.clone(),
                    },
                    metadata,
                )
                .await;
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::ToolCompleted {
                        name: display_name,
                        success: false,
                        error: Some(failure),
                        parameters: None,
                    },
                    metadata,
                )
                .await;
        }
        EventKind::StepCompleted { tokens, .. } => {
            let tok_msg = format!(
                "Step complete — {} in / {} out tokens",
                tokens.input_tokens, tokens.output_tokens
            );
            let _ = channels
                .send_status(channel_name, StatusUpdate::Thinking(tok_msg), metadata)
                .await;
        }
        EventKind::MessageAdded {
            role,
            content_preview,
        } => {
            if let Some(text) = interpret_message_event(role, content_preview) {
                let _ = channels
                    .send_status(channel_name, StatusUpdate::Thinking(text.into()), metadata)
                    .await;
            }
        }
        EventKind::SkillActivated { skill_names } => {
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::SkillActivated {
                        skill_names: skill_names.clone(),
                    },
                    metadata,
                )
                .await;
        }
        EventKind::ReasoningDelta { content } => {
            forward_reasoning_delta_to_channel(
                content,
                channels,
                channel_name,
                metadata,
                engine_reasoning_stream_enabled(),
            )
            .await;
        }
        // Deltas are delivered channel-neutrally to every channel, including the
        // gateway (whose `send_status` maps `StreamChunk` to the SSE
        // `stream_chunk` event using the thread id in the status metadata). WASM
        // channels still ignore `StreamChunk`.
        EventKind::ResponseDelta { content } => {
            let _ = channels
                .send_status(
                    channel_name,
                    StatusUpdate::StreamChunk(content.clone()),
                    metadata,
                )
                .await;
        }
        _ => {}
    }
}

/// What an executed action shows between `ToolStarted` and `ToolCompleted`: the image
/// it generated, which replaces its preview as on Engine V1 (TUI design 8.3.6), else its
/// non-empty result preview.
fn action_result_status(
    display_name: &str,
    generated: Option<GeneratedImage>,
    preview: Option<&str>,
) -> Option<StatusUpdate> {
    if let Some(image) = generated {
        return Some(StatusUpdate::ImageGenerated {
            data_url: image.data_url,
            path: image.path,
        });
    }
    preview
        .filter(|preview| !preview.is_empty())
        .map(|preview| StatusUpdate::ToolResult {
            name: display_name.to_string(),
            preview: preview.to_string(),
        })
}

fn model_recovery_info(
    event: &lunarwing_engine::ThreadEvent,
) -> Option<crate::channels::web::types::TurnRecoveryInfo> {
    use lunarwing_engine::types::event::ModelRecoveryState;
    let lunarwing_engine::EventKind::ModelRecovery {
        failure_kind,
        recovery_state,
        attempt,
    } = event.kind
    else {
        return None;
    };
    let error = match recovery_state {
        ModelRecoveryState::Retrying => {
            let reason = if failure_kind == lunarwing_engine::ModelFailureKind::ReplArgumentCorruption {
                "The model draft was rejected before execution; no tools from that draft ran."
            } else {
                "The model request failed."
            };
            format!("{reason} Recovery attempt {attempt} is still running. Wait for the job id or terminal result; do not re-dispatch.")
        }
        ModelRecoveryState::Recovered => "The model recovered; the turn is still running. Wait for the job id or terminal result; do not re-dispatch.".into(),
        ModelRecoveryState::Failed => failure_kind.terminal_message().into(),
    };
    Some(crate::channels::web::types::TurnRecoveryInfo {
        failure_kind: failure_kind.as_str().into(),
        recovery_state: recovery_state.as_str().into(),
        recovery_attempt: attempt,
        error,
    })
}

/// Convert structural and recovery events to gateway SSE events.
fn thread_event_to_app_events(
    event: &lunarwing_engine::ThreadEvent,
    thread_id: &str,
) -> Vec<AppEvent> {
    use lunarwing_engine::EventKind;

    if let Some(recovery) = model_recovery_info(event) {
        return vec![AppEvent::TurnRecovery {
            thread_id: thread_id.into(),
            failure_kind: recovery.failure_kind,
            recovery_state: recovery.recovery_state,
            recovery_attempt: recovery.recovery_attempt,
            message: recovery.error,
        }];
    }
    // Progress events are delivered through `forward_event_to_channel`.
    match &event.kind {
        EventKind::StateChanged { from, to, reason } => {
            vec![AppEvent::ThreadStateChanged {
                thread_id: thread_id.into(),
                from_state: format!("{from:?}"),
                to_state: format!("{to:?}"),
                reason: reason.clone(),
            }]
        }
        EventKind::ChildSpawned { child_id, goal } => vec![AppEvent::ChildThreadSpawned {
            parent_thread_id: thread_id.into(),
            child_thread_id: child_id.to_string(),
            goal: goal.clone(),
        }],
        _ => vec![],
    }
}

// ── Engine query DTOs ────────────────────────────────────────

/// Lightweight thread summary for list views.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineThreadInfo {
    pub id: String,
    pub goal: String,
    pub thread_type: String,
    pub state: String,
    pub project_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub step_count: usize,
    pub total_tokens: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// Thread detail with messages and config.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineThreadDetail {
    #[serde(flatten)]
    pub info: EngineThreadInfo,
    pub messages: Vec<serde_json::Value>,
    pub max_iterations: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    pub total_cost_usd: f64,
}

/// Step summary for thread detail views.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStepInfo {
    pub id: String,
    pub sequence: usize,
    pub status: String,
    pub tier: String,
    pub action_results_count: usize,
    pub tokens_input: u64,
    pub tokens_output: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

/// Project summary.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineProjectInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub created_at: String,
}

/// Mission summary for list views.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineMissionInfo {
    pub id: String,
    pub name: String,
    pub goal: String,
    pub status: String,
    pub cadence_type: String,
    pub thread_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_focus: Option<String>,
    pub threads_today: u32,
    /// UTC date the `threads_today` counter belongs to (WI#311 review AH-5):
    /// the counter is frozen on non-Active missions, so it must travel with
    /// its date to avoid being read as "fired today".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads_today_date: Option<String>,
    pub max_threads_per_day: u32,
    /// True when today's daily thread budget is spent; the mission stays
    /// Active and resumes spawning at the next UTC day. Computed only when
    /// the counter's date is today — a frozen counter from an earlier day is
    /// not an exhausted budget.
    pub budget_exhausted: bool,
    /// Last thread spawn time (RFC 3339). Registry honesty (work item #143):
    /// an "Active" mission that has never fired surfaces as `never_fired`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fired_at: Option<String>,
    pub never_fired: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Mission detail with full strategy and budget info.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineMissionDetail {
    #[serde(flatten)]
    pub info: EngineMissionInfo,
    pub cadence: serde_json::Value,
    pub approach_history: Vec<String>,
    pub notify_channels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success_criteria: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_fire_at: Option<String>,
    pub threads: Vec<EngineThreadInfo>,
    /// WI#318 C3: advisory timing for a *single* mission run, derived from
    /// this mission's own completed runs. A recurring mission's lifetime is
    /// never estimated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_timing: Option<MissionRunTiming>,
}

/// Read-only, in-memory run timing for one mission (WI#318 C3).
///
/// Deliberately derived from the mission's own persisted threads on read:
/// no engine changes, no second EMA writer, no DB write on the fire path,
/// and no key that outlives the mission. `remaining_status` is `unknown`
/// because a mission run is open-ended; no remaining time is invented.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MissionRunTiming {
    /// Valid completed runs: finished successfully, with a positive active
    /// duration read from the run's own state-change events.
    pub completed_runs: u64,
    /// Median active duration; withheld until `completed_runs` reaches the
    /// warm-up of [`crate::estimation::MIN_WARM_SAMPLES`] (A6.2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_elapsed_secs: Option<u64>,
    /// Active duration of the newest valid run; withheld like the median.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_elapsed_secs: Option<u64>,
    /// Elapsed time of the newest still-running run, when one exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_elapsed_secs: Option<u64>,
    /// Always `unknown`: a run has no finite known step list here.
    pub remaining_status: &'static str,
    /// Which records the numbers use, so a caller cannot mistake them for a
    /// deadline or for another mission's history.
    pub scope: &'static str,
}

/// One mission fire rendered for the legacy `routine_history` tool (WI#265).
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineMissionRun {
    pub thread_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement: Option<lunarwing_engine::MissionFireSettlement>,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub tokens_used: u64,
    pub step_count: usize,
}

/// Mission history resolved by name, for the legacy `routine_history` tool
/// fallback (WI#265).
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineMissionHistory {
    #[serde(flatten)]
    pub info: EngineMissionInfo,
    pub cadence: serde_json::Value,
    pub runs: Vec<EngineMissionRun>,
}

// ── Engine query functions ───────────────────────────────────

fn cadence_type_label(cadence: &lunarwing_engine::types::mission::MissionCadence) -> &'static str {
    use lunarwing_engine::types::mission::MissionCadence;
    match cadence {
        MissionCadence::Cron { .. } => "cron",
        MissionCadence::OnEvent { .. } => "event",
        MissionCadence::OnSystemEvent { .. } => "system_event",
        MissionCadence::Webhook { .. } => "webhook",
        MissionCadence::Manual => "manual",
    }
}

fn public_cadence_json(
    cadence: &lunarwing_engine::types::mission::MissionCadence,
) -> serde_json::Value {
    use lunarwing_engine::types::mission::MissionCadence;

    match cadence {
        MissionCadence::Webhook { path, secret } => serde_json::json!({
            "Webhook": {
                "path": path,
                "secret_configured": secret.as_deref().is_some_and(|value| !value.is_empty()),
            }
        }),
        _ => serde_json::to_value(cadence).unwrap_or(serde_json::Value::Null),
    }
}

fn thread_to_info(t: &lunarwing_engine::Thread) -> EngineThreadInfo {
    EngineThreadInfo {
        id: t.id.to_string(),
        goal: t.goal.clone(),
        thread_type: format!("{:?}", t.thread_type),
        state: format!("{:?}", t.state),
        project_id: t.project_id.to_string(),
        parent_id: t.parent_id.map(|id| id.to_string()),
        step_count: t.step_count,
        total_tokens: t.total_tokens_used,
        created_at: t.created_at.to_rfc3339(),
        updated_at: t.updated_at.to_rfc3339(),
    }
}

fn mission_to_info(m: &lunarwing_engine::types::mission::Mission) -> EngineMissionInfo {
    let today = chrono::Utc::now().date_naive();
    EngineMissionInfo {
        id: m.id.to_string(),
        name: m.name.clone(),
        goal: m.goal.clone(),
        status: format!("{:?}", m.status),
        cadence_type: cadence_type_label(&m.cadence).to_string(),
        thread_count: m.thread_history.len(),
        current_focus: m.current_focus.clone(),
        threads_today: m.threads_today,
        threads_today_date: m.threads_today_date.map(|d| d.to_string()),
        max_threads_per_day: m.max_threads_per_day,
        budget_exhausted: m.max_threads_per_day > 0
            && m.threads_today_date == Some(today)
            && m.threads_today >= m.max_threads_per_day,
        last_fired_at: m.last_fired_at.map(|dt| dt.to_rfc3339()),
        never_fired: !m.has_fired(),
        created_at: m.created_at.to_rfc3339(),
        updated_at: m.updated_at.to_rfc3339(),
    }
}

#[cfg(test)]
#[test]
fn legacy_mission_listing_uses_history_when_timestamp_is_missing() {
    let mut mission = lunarwing_engine::Mission::new(
        lunarwing_engine::ProjectId::new(),
        "owner",
        "legacy",
        "goal",
        lunarwing_engine::MissionCadence::Manual,
    );
    assert!(mission_to_info(&mission).never_fired);
    mission
        .thread_history
        .push(lunarwing_engine::ThreadId::new());
    assert!(!mission_to_info(&mission).never_fired);
    assert!(mission_to_info(&mission).last_fired_at.is_none());
}

#[cfg(test)]
#[test]
fn mission_info_gates_budget_exhausted_on_the_counter_date() {
    // WI#311 review AH-5: threads_today is frozen on non-Active missions, so
    // a stale counter from an earlier day must not read as an exhausted
    // budget, and the date must travel with the counter.
    let mut mission = lunarwing_engine::Mission::new(
        lunarwing_engine::ProjectId::new(),
        "owner",
        "frozen",
        "goal",
        lunarwing_engine::MissionCadence::Manual,
    );
    mission.max_threads_per_day = 1;
    mission.threads_today = 1;

    mission.threads_today_date = Some(chrono::Utc::now().date_naive());
    let info = mission_to_info(&mission);
    assert!(info.budget_exhausted);
    assert_eq!(
        info.threads_today_date.as_deref(),
        Some(chrono::Utc::now().date_naive().to_string().as_str())
    );

    // Same numbers one day stale: frozen counter, not an exhausted budget.
    mission.threads_today_date = Some(chrono::Utc::now().date_naive() - chrono::Duration::days(1));
    assert!(!mission_to_info(&mission).budget_exhausted);

    // Legacy record with no counter date at all: never "exhausted".
    mission.threads_today_date = None;
    assert!(!mission_to_info(&mission).budget_exhausted);
}

/// List engine threads, optionally filtered by project.
pub async fn list_engine_threads(
    project_id: Option<&str>,
    user_id: &str,
) -> Result<Vec<EngineThreadInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let pid = match project_id {
        Some(id) => {
            let uuid = uuid::Uuid::parse_str(id).map_err(|e| engine_err("parse project_id", e))?;
            lunarwing_engine::ProjectId(uuid)
        }
        None => state.default_project_id,
    };

    let threads = state
        .store
        .list_threads(pid, user_id)
        .await
        .map_err(|e| engine_err("list threads", e))?;

    Ok(threads.iter().map(thread_to_info).collect())
}

/// Get a single engine thread by ID.
pub async fn get_engine_thread(
    thread_id: &str,
    user_id: &str,
) -> Result<Option<EngineThreadDetail>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };

    let tid = uuid::Uuid::parse_str(thread_id).map_err(|e| engine_err("parse thread_id", e))?;
    let tid = lunarwing_engine::ThreadId(tid);

    let Some(thread) = state
        .store
        .load_thread(tid)
        .await
        .map_err(|e| engine_err("load thread", e))?
    else {
        return Ok(None);
    };

    // Ownership check: only return thread if it belongs to the requesting user
    if !thread.is_owned_by(user_id) {
        return Ok(None);
    }

    let messages: Vec<serde_json::Value> = thread
        .messages
        .iter()
        .map(|m| {
            serde_json::json!({
                "role": m.role.wire_name(),
                "content": m.content,
                "timestamp": m.timestamp.to_rfc3339(),
            })
        })
        .collect();

    Ok(Some(EngineThreadDetail {
        info: thread_to_info(&thread),
        messages,
        max_iterations: thread.config.max_iterations,
        completed_at: thread.completed_at.map(|dt| dt.to_rfc3339()),
        total_cost_usd: thread.total_cost_usd,
    }))
}

/// List steps for a thread.
pub async fn list_engine_thread_steps(
    thread_id: &str,
    user_id: &str,
) -> Result<Vec<EngineStepInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let tid = uuid::Uuid::parse_str(thread_id).map_err(|e| engine_err("parse thread_id", e))?;

    // Validate thread ownership before returning steps.
    if let Some(thread) = state
        .store
        .load_thread(lunarwing_engine::ThreadId(tid))
        .await
        .map_err(|e| engine_err("load thread", e))?
    {
        if !thread.is_owned_by(user_id) {
            return Ok(Vec::new());
        }
    } else {
        return Ok(Vec::new());
    }

    let steps = state
        .store
        .load_steps(lunarwing_engine::ThreadId(tid))
        .await
        .map_err(|e| engine_err("load steps", e))?;

    Ok(steps
        .iter()
        .map(|s| EngineStepInfo {
            id: s.id.0.to_string(),
            sequence: s.sequence,
            status: format!("{:?}", s.status),
            tier: format!("{:?}", s.tier),
            action_results_count: s.action_results.len(),
            tokens_input: s.tokens_used.input_tokens,
            tokens_output: s.tokens_used.output_tokens,
            started_at: Some(s.started_at.to_rfc3339()),
            completed_at: s.completed_at.map(|dt| dt.to_rfc3339()),
        })
        .collect())
}

/// List events for a thread as raw JSON values.
pub async fn list_engine_thread_events(
    thread_id: &str,
    user_id: &str,
) -> Result<Vec<serde_json::Value>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let tid = uuid::Uuid::parse_str(thread_id).map_err(|e| engine_err("parse thread_id", e))?;

    // Validate thread ownership before returning events.
    if let Some(thread) = state
        .store
        .load_thread(lunarwing_engine::ThreadId(tid))
        .await
        .map_err(|e| engine_err("load thread", e))?
    {
        if !thread.is_owned_by(user_id) {
            return Ok(Vec::new());
        }
    } else {
        return Ok(Vec::new());
    }

    let events = state
        .store
        .load_events(lunarwing_engine::ThreadId(tid))
        .await
        .map_err(|e| engine_err("load events", e))?;

    Ok(events
        .iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect())
}

/// List all projects.
pub async fn list_engine_projects(user_id: &str) -> Result<Vec<EngineProjectInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let projects = state
        .store
        .list_projects(user_id)
        .await
        .map_err(|e| engine_err("list projects", e))?;

    Ok(projects
        .iter()
        .map(|p| EngineProjectInfo {
            id: p.id.to_string(),
            name: p.name.clone(),
            description: p.description.clone(),
            created_at: p.created_at.to_rfc3339(),
        })
        .collect())
}

/// Get a single project by ID.
pub async fn get_engine_project(
    project_id: &str,
    user_id: &str,
) -> Result<Option<EngineProjectInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };

    let pid = uuid::Uuid::parse_str(project_id).map_err(|e| engine_err("parse project_id", e))?;
    let project = state
        .store
        .load_project(lunarwing_engine::ProjectId(pid))
        .await
        .map_err(|e| engine_err("load project", e))?;

    Ok(project
        .filter(|p| p.is_owned_by(user_id))
        .map(|p| EngineProjectInfo {
            id: p.id.to_string(),
            name: p.name,
            description: p.description,
            created_at: p.created_at.to_rfc3339(),
        }))
}

/// List missions, optionally filtered by project.
pub async fn list_engine_missions(
    project_id: Option<&str>,
    user_id: &str,
) -> Result<Vec<EngineMissionInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let pid = match project_id {
        Some(id) => {
            let uuid = uuid::Uuid::parse_str(id).map_err(|e| engine_err("parse project_id", e))?;
            lunarwing_engine::ProjectId(uuid)
        }
        None => state.default_project_id,
    };
    let missions = state
        .store
        .list_missions_with_shared(pid, user_id)
        .await
        .map_err(|e| engine_err("list missions", e))?;

    Ok(missions.iter().map(mission_to_info).collect())
}

/// List the missions a read-only surface should show `user_id` (WI#278): the
/// union of the engine default project's own+shared missions and the caller's
/// own project's own+shared missions. Both queries go through
/// `list_missions_with_shared`'s owner/shared filter, so the union widens
/// visibility without disclosing anyone's private missions: a non-owner's own
/// missions live in the project `resolve_user_project` would give them (never
/// the engine default), while the shared learning missions live in the
/// default — listing only one side reports the other as missing (review K-1).
///
/// Unlike the chat path this never creates a project — a user with none
/// falls back to the engine default alone, whose shared missions are visible
/// to them anyway.
pub async fn list_engine_missions_for_user(user_id: &str) -> Result<Vec<EngineMissionInfo>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let default_pid = state.default_project_id;
    let own_pid = resolve_user_project_readonly(&state.store, user_id, default_pid).await;
    let mut missions = state
        .store
        .list_missions_with_shared(default_pid, user_id)
        .await
        .map_err(|e| engine_err("list missions", e))?;
    if own_pid != default_pid {
        let mut own = state
            .store
            .list_missions_with_shared(own_pid, user_id)
            .await
            .map_err(|e| engine_err("list missions", e))?;
        // A mission lives in exactly one project, but dedup by id so a store
        // quirk can never double-list.
        let seen: std::collections::HashSet<_> =
            missions.iter().map(|mission| mission.id).collect();
        own.retain(|mission| !seen.contains(&mission.id));
        missions.extend(own);
    }

    Ok(missions.iter().map(mission_to_info).collect())
}

/// Read-only variant of `resolve_user_project` for listing surfaces
/// (WI#278): the same pick — the fallback when the caller owns it,
/// otherwise the caller's own "default" project — but never creates one.
/// Shared-owner callers keep the engine default, where the shared missions
/// they own live.
async fn resolve_user_project_readonly(
    store: &Arc<dyn Store>,
    user_id: &str,
    fallback: lunarwing_engine::ProjectId,
) -> lunarwing_engine::ProjectId {
    if is_shared_owner(user_id) {
        return fallback;
    }
    if let Ok(Some(project)) = store.load_project(fallback).await
        && project.is_owned_by(user_id)
    {
        return fallback;
    }
    match store.list_projects(user_id).await {
        Ok(projects) => {
            let defaults: Vec<&Project> = projects.iter().collect();
            canonical_default_project(&defaults)
                .map(|project| project.id)
                .unwrap_or(fallback)
        }
        Err(_) => fallback,
    }
}

/// Get a single mission by ID.
pub async fn get_engine_mission(
    mission_id: &str,
    user_id: &str,
) -> Result<Option<EngineMissionDetail>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };

    let mid = uuid::Uuid::parse_str(mission_id).map_err(|e| engine_err("parse mission_id", e))?;
    let mission = state
        .store
        .load_mission(lunarwing_engine::MissionId(mid))
        .await
        .map_err(|e| engine_err("load mission", e))?;

    let Some(m) = mission else {
        return Ok(None);
    };

    // Ownership check: allow access to user's own missions and shared missions.
    if m.user_id != user_id && !is_shared_owner(&m.user_id) {
        return Ok(None);
    }

    let cadence_json = public_cadence_json(&m.cadence);

    // Load thread summaries for the spawned threads table. The loaded
    // threads also feed the per-run timing below; no extra store reads.
    let mut threads = Vec::new();
    let mut loaded_threads = Vec::new();
    for tid in &m.thread_history {
        if let Ok(Some(thread)) = state.store.load_thread(*tid).await {
            threads.push(thread_to_info(&thread));
            loaded_threads.push(thread);
        }
    }
    let run_timing = mission_run_timing(&loaded_threads, chrono::Utc::now());

    Ok(Some(EngineMissionDetail {
        info: mission_to_info(&m),
        cadence: cadence_json,
        approach_history: m.approach_history.clone(),
        notify_channels: m.notify_channels.clone(),
        success_criteria: m.success_criteria.clone(),
        next_fire_at: m.next_fire_at.map(|dt| dt.to_rfc3339()),
        threads,
        run_timing: Some(run_timing),
    }))
}

/// Resolve a mission by name and render its run history for the legacy
/// `routine_history` tool (WI#265).
///
/// Engine V2 missions live in a different registry from v1 routines, so a name
/// that misses the v1 `routines` table can still name a live mission. The
/// default project is searched first (the common case); a global scan over all
/// projects, filtered to missions the user owns or that are shared, covers
/// per-user default projects. Recent fires are the newest `thread_history`
/// entries whose threads still load.
pub async fn get_engine_mission_history_by_name(
    name: &str,
    user_id: &str,
    limit: usize,
) -> Result<Option<EngineMissionHistory>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(None);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };

    let mission = resolve_mission_by_name(state, name, user_id).await?;
    let Some(mission) = mission else {
        return Ok(None);
    };

    let mut threads = Vec::new();
    for tid in mission.thread_history.iter().rev() {
        if threads.len() >= limit {
            break;
        }
        if let Ok(Some(thread)) = state.store.load_thread(*tid).await {
            threads.push(thread);
        }
    }

    Ok(Some(EngineMissionHistory {
        info: mission_to_info(&mission),
        cadence: public_cadence_json(&mission.cadence),
        runs: threads
            .iter()
            .map(|thread| mission_thread_run(&mission, thread))
            .collect(),
    }))
}

/// Find a mission by name visible to `user_id`, or `None` when no mission
/// carries that name.
async fn resolve_mission_by_name(
    state: &EngineState,
    name: &str,
    user_id: &str,
) -> Result<Option<lunarwing_engine::Mission>, Error> {
    let missions = state
        .store
        .list_missions_with_shared(state.default_project_id, user_id)
        .await
        .map_err(|e| engine_err("list missions", e))?;
    if let Some(mission) = missions.into_iter().find(|mission| mission.name == name) {
        return Ok(Some(mission));
    }

    // The default project may belong to another user in multi-tenant hosts;
    // fall back to a global scan filtered to visible missions.
    let candidates = state
        .store
        .list_all_missions_global()
        .await
        .map_err(|e| engine_err("list missions", e))?;
    Ok(candidates
        .into_iter()
        .find(|mission| mission.name == name && mission_visible_to(mission, user_id)))
}

/// Ownership check shared with `get_engine_mission`: a mission is visible to
/// its owner and to everyone when shared-owned.
fn mission_visible_to(mission: &lunarwing_engine::Mission, user_id: &str) -> bool {
    mission.user_id == user_id || is_shared_owner(&mission.user_id)
}

/// Render one mission fire as a `routine_history`-shaped run entry.
fn mission_thread_run(
    mission: &lunarwing_engine::Mission,
    thread: &lunarwing_engine::Thread,
) -> EngineMissionRun {
    let duration_secs = thread.completed_at.map(|completed| {
        completed
            .signed_duration_since(thread.created_at)
            .num_seconds()
    });
    EngineMissionRun {
        thread_id: thread.id.to_string(),
        status: format!("{:?}", thread.state),
        settlement: mission.fire_settlement(thread.id),
        started_at: thread.created_at.to_rfc3339(),
        completed_at: thread.completed_at.map(|dt| dt.to_rfc3339()),
        duration_secs,
        result_summary: thread
            .messages
            .iter()
            .rev()
            .find(|message| message.role == lunarwing_engine::MessageRole::Assistant)
            .map(|message| truncate_summary_chars(&message.content, SUMMARY_CHAR_LIMIT)),
        tokens_used: thread.total_tokens_used,
        step_count: thread.step_count,
    }
}

/// Character budget for mission run summaries in `routine_history` output.
const SUMMARY_CHAR_LIMIT: usize = 200;

/// Summarise this mission's own completed runs for the detail view
/// (WI#318 C3). Each valid run contributes its active duration; the newest
/// Running thread contributes elapsed only. The median and the last run stay
/// withheld until five valid runs exist (A6.2: no unvalidated provisional
/// baseline). Median resists one slow or retried run.
fn mission_run_timing(
    threads: &[lunarwing_engine::Thread],
    now: chrono::DateTime<chrono::Utc>,
) -> MissionRunTiming {
    // `threads` follows `mission.thread_history`, which is oldest first.
    let runs: Vec<u64> = threads.iter().filter_map(mission_run_active_secs).collect();
    let warm = runs.len() as u64 >= crate::estimation::MIN_WARM_SAMPLES;
    let last_run_elapsed_secs = runs.last().copied().filter(|_| warm);
    let median_elapsed_secs = if warm {
        let mut sorted = runs.clone();
        sorted.sort_unstable();
        sorted.get(sorted.len() / 2).copied()
    } else {
        None
    };
    let running_elapsed_secs = threads
        .iter()
        .rev()
        .find(|thread| thread.state == lunarwing_engine::ThreadState::Running)
        .map(|thread| (now - thread.created_at).num_seconds().max(0) as u64);
    MissionRunTiming {
        completed_runs: runs.len() as u64,
        median_elapsed_secs,
        last_run_elapsed_secs,
        running_elapsed_secs,
        remaining_status: "unknown",
        scope: "completed_runs_for_this_mission",
    }
}

/// Active duration of one finished mission run, read from the thread's own
/// state-change events: from its first entry into `Running` to its first
/// entry into `Completed` (or `Done`), minus every stretch spent `Waiting`
/// (an approval, a child) or `Suspended`. `completed_at` is not used: a later
/// `Done` overwrites it. `None` for a run that did not end successfully,
/// including one that went `Completed` then `Failed`, and for a run whose
/// events do not show when it started and finished.
fn mission_run_active_secs(thread: &lunarwing_engine::Thread) -> Option<u64> {
    use lunarwing_engine::{EventKind, ThreadState};
    if !matches!(thread.state, ThreadState::Completed | ThreadState::Done) {
        return None;
    }
    let mut started = None;
    let mut paused_since = None;
    let mut paused = chrono::Duration::zero();
    for event in &thread.events {
        let EventKind::StateChanged { from, to, .. } = &event.kind else {
            continue;
        };
        if matches!(from, ThreadState::Waiting | ThreadState::Suspended)
            && let Some(since) = paused_since.take()
        {
            paused += event.timestamp - since;
        }
        match to {
            ThreadState::Running if started.is_none() => started = Some(event.timestamp),
            ThreadState::Waiting | ThreadState::Suspended => paused_since = Some(event.timestamp),
            ThreadState::Completed | ThreadState::Done => {
                let active = event.timestamp - started? - paused;
                return u64::try_from(active.num_seconds())
                    .ok()
                    .filter(|secs| *secs > 0);
            }
            _ => {}
        }
    }
    None
}

/// Truncate to at most `limit` characters without ever splitting a UTF-8
/// code point. A byte-index `String::truncate` would panic on multilingual
/// assistant text whose limit-th byte lands mid-code-point (WI#265 review).
fn truncate_summary_chars(summary: &str, limit: usize) -> String {
    summary.chars().take(limit).collect()
}

#[cfg(test)]
mod mission_run_timing_tests {
    use super::*;
    use lunarwing_engine::{EventKind, ThreadEvent, ThreadState};

    fn mission_thread() -> lunarwing_engine::Thread {
        lunarwing_engine::Thread::new(
            "run",
            lunarwing_engine::ThreadType::Mission,
            lunarwing_engine::ProjectId::new(),
            "alice",
            lunarwing_engine::ThreadConfig::default(),
        )
    }

    fn push_transition(
        thread: &mut lunarwing_engine::Thread,
        at: chrono::DateTime<chrono::Utc>,
        from: ThreadState,
        to: ThreadState,
    ) {
        let mut event = ThreadEvent::new(
            thread.id,
            EventKind::StateChanged {
                from,
                to,
                reason: None,
            },
        );
        event.timestamp = at;
        thread.events.push(event);
        thread.state = to;
        if matches!(to, ThreadState::Completed | ThreadState::Done) {
            thread.completed_at = Some(at);
        }
    }

    /// A run that started `ago` seconds back, worked `active` seconds and,
    /// halfway through, waited `waited` seconds for an approval.
    fn finished_run(ago: i64, active: i64, waited: i64) -> lunarwing_engine::Thread {
        let mut thread = mission_thread();
        let start = chrono::Utc::now() - chrono::Duration::seconds(ago);
        thread.created_at = start - chrono::Duration::seconds(1);
        push_transition(
            &mut thread,
            start,
            ThreadState::Created,
            ThreadState::Running,
        );
        let mut at = start + chrono::Duration::seconds(active / 2);
        if waited > 0 {
            push_transition(&mut thread, at, ThreadState::Running, ThreadState::Waiting);
            at += chrono::Duration::seconds(waited);
            push_transition(&mut thread, at, ThreadState::Waiting, ThreadState::Running);
        }
        at += chrono::Duration::seconds(active - active / 2);
        push_transition(
            &mut thread,
            at,
            ThreadState::Running,
            ThreadState::Completed,
        );
        thread
    }

    #[test]
    fn warm_mission_uses_median_of_active_time_and_running_run_only_reports_elapsed() {
        let mut running = mission_thread();
        running.created_at = chrono::Utc::now() - chrono::Duration::seconds(30);
        running.state = ThreadState::Running;
        let threads = vec![
            finished_run(9000, 100, 0),
            finished_run(8000, 110, 0),
            // Two hours waiting for an approval are not run time.
            finished_run(7000, 120, 7200),
            finished_run(6000, 130, 0),
            finished_run(5000, 140, 0),
            running,
        ];
        let timing = mission_run_timing(&threads, chrono::Utc::now());
        assert_eq!(timing.completed_runs, 5);
        assert_eq!(timing.median_elapsed_secs, Some(120));
        assert_eq!(timing.last_run_elapsed_secs, Some(140));
        assert!(timing.running_elapsed_secs.unwrap() >= 30); // safety: test
        assert_eq!(timing.remaining_status, "unknown");
        assert_eq!(timing.scope, "completed_runs_for_this_mission");
    }

    #[test]
    fn timing_stays_withheld_below_five_valid_runs() {
        let threads: Vec<_> = (0..4)
            .map(|i| finished_run(5000 - i * 100, 60, 0))
            .collect();
        let timing = mission_run_timing(&threads, chrono::Utc::now());
        assert_eq!(timing.completed_runs, 4);
        assert_eq!(timing.median_elapsed_secs, None);
        assert_eq!(timing.last_run_elapsed_secs, None);
    }

    #[test]
    fn failed_and_unprovable_runs_are_not_valid_samples() {
        let mut threads: Vec<_> = (0..4)
            .map(|i| finished_run(5000 - i * 100, 60, 0))
            .collect();
        // Completed, then Failed: `completed_at` stays set, the run is not valid.
        let mut failed = finished_run(4000, 600, 0);
        let at = failed.completed_at.unwrap() + chrono::Duration::seconds(1); // safety: test
        push_transition(&mut failed, at, ThreadState::Completed, ThreadState::Failed);
        threads.push(failed);
        // A completed thread with no state-change history cannot show when it ran.
        let mut legacy = mission_thread();
        legacy.created_at = chrono::Utc::now() - chrono::Duration::seconds(900);
        legacy.state = ThreadState::Done;
        legacy.completed_at = Some(legacy.created_at + chrono::Duration::seconds(300));
        threads.push(legacy);

        let timing = mission_run_timing(&threads, chrono::Utc::now());
        assert_eq!(timing.completed_runs, 4);
        assert_eq!(timing.median_elapsed_secs, None);
    }

    #[test]
    fn done_after_completed_keeps_the_completion_time() {
        let mut run = finished_run(5000, 100, 0);
        let done_at = run.completed_at.unwrap() + chrono::Duration::seconds(3600); // safety: test
        push_transition(&mut run, done_at, ThreadState::Completed, ThreadState::Done);
        assert_eq!(mission_run_active_secs(&run), Some(100));
    }

    #[test]
    fn cold_mission_reports_no_estimate() {
        let timing = mission_run_timing(&[], chrono::Utc::now());
        assert_eq!(timing.completed_runs, 0);
        assert_eq!(timing.median_elapsed_secs, None);
        assert_eq!(timing.last_run_elapsed_secs, None);
        assert_eq!(timing.running_elapsed_secs, None);
    }
}

/// Manually fire a mission (spawn a new thread).
pub async fn fire_engine_mission(mission_id: &str, user_id: &str) -> Result<Option<String>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };

    let mid = uuid::Uuid::parse_str(mission_id).map_err(|e| engine_err("parse mission_id", e))?;
    let mid = lunarwing_engine::MissionId(mid);

    let result = state
        .effect_adapter
        .mission_manager()
        .await
        .ok_or_else(|| engine_err("mission", "mission manager not available"))?
        .fire_mission(mid, user_id, None)
        .await
        .map_err(|e| engine_err("fire mission", e))?;

    Ok(result.map(|tid| tid.to_string()))
}

/// Fire Engine V2 `Webhook`-cadence missions matching the given path.
///
/// Called by the web gateway's mission webhook endpoint. Returns the number
/// of missions that fired.
pub async fn fire_engine_webhook_mission(
    path: &str,
    secret: Option<&str>,
    payload: serde_json::Value,
) -> Result<usize, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };

    let spawned = state
        .effect_adapter
        .mission_manager()
        .await
        .ok_or_else(|| engine_err("mission", "mission manager not available"))?
        .fire_webhook_mission(path, secret, payload)
        .await
        .map_err(|e| engine_err("fire webhook mission", e))?;

    Ok(spawned.len())
}

/// Fire `OnEvent`-cadence missions matching an inbound channel message.
///
/// Called from `handle_with_engine_inner` after safety/policy validation.
/// Spawns a background task so the user's message continues processing
/// normally; matched missions spawn their own threads and notify channels
/// on completion. Failures are logged and never block the caller.
fn spawn_on_event_mission_fire(state: &EngineState, message: &IncomingMessage, content: &str) {
    let adapter = Arc::clone(&state.effect_adapter);
    let event_text = content.to_string();
    let user_id = message.user_id.clone();
    let payload = serde_json::json!({
        "channel": message.channel,
        "content": content,
        "user_id": message.user_id,
    });
    tokio::spawn(async move {
        let Some(mgr) = adapter.mission_manager().await else {
            return;
        };
        match mgr
            .fire_on_channel_event(&event_text, &user_id, Some(payload))
            .await
        {
            Ok(ids) if !ids.is_empty() => {
                debug!(fired = ids.len(), user_id = %user_id, "fired OnEvent mission(s)");
            }
            Ok(_) => {}
            Err(e) => debug!(error = %e, "failed to fire OnEvent missions"),
        }
    });
}

// ── B-1/B-2/B-3: unified skill proposals approval surface ──────────────
//
// Generalizes the B-1 patch-only surface into a `kind`-discriminated proposals
// surface (patch | prune | update) so one API/GUI panel can render and act on
// all three propose-then-approve flows.

/// A staged, awaiting-approval skill proposal (B-1 patch, B-2 prune, B-3 update).
///
/// Kind-specific fields are `Option` and `skip_serializing_if = "Option::is_none"`
/// so a prune/update proposal doesn't carry patch-only fields (and vice versa).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SkillProposal {
    pub doc_id: String,
    pub skill_name: String,
    pub current_version: u32,
    /// Discriminator: patch | prune | update.
    pub kind: lunarwing_skills::v2::ProposalKind,
    /// Why the proposal was staged (all kinds carry this).
    pub reason: String,
    /// When the proposal was staged (RFC3339).
    pub staged_at: String,

    // ── patch-specific ────────────────────────────────────────────────────
    /// Current live skill body (patch only — for side-by-side review).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_content: Option<String>,
    /// Proposed replacement body (patch only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_content: Option<String>,
    /// Unified diff, current → proposed (patch only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,

    // ── shared context (patch/prune carry confidence; update may not) ─────
    /// Skill confidence at staging time (patch: what tripped the threshold;
    /// prune: the deadness evidence).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence_at_staging: Option<f64>,
    /// Skill usage count at staging time (prune evidence).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_count_at_staging: Option<u64>,
    /// The thread whose outcome motivated the proposal, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_thread_id: Option<String>,

    // ── update-specific ───────────────────────────────────────────────────
    /// Newer registry version available (update only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_version_available: Option<String>,
    /// Registry URL the update would be pulled from (update only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_url: Option<String>,
}

/// List all skills that currently have a pending proposal (patch, prune, or
/// update), visible to `user_id` (own + shared). Empty when the engine isn't
/// running or no proposals are staged.
pub async fn list_pending_skill_proposals(user_id: &str) -> Result<Vec<SkillProposal>, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(Vec::new());
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(Vec::new());
    };

    let docs = state
        .store
        .list_memory_docs_with_shared(state.default_project_id, user_id)
        .await
        .map_err(|e| engine_err("list skill docs", e))?;

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for doc in docs {
        if doc.doc_type != lunarwing_engine::DocType::Skill {
            continue;
        }
        if !seen.insert(doc.id.0) {
            continue;
        }
        let Ok(meta) =
            serde_json::from_value::<lunarwing_skills::v2::V2SkillMetadata>(doc.metadata.clone())
        else {
            continue;
        };
        // Emit one proposal per pending kind present on the skill.
        if let Some(p) = meta.pending_patch {
            out.push(SkillProposal {
                doc_id: doc.id.0.to_string(),
                skill_name: meta.name.clone(),
                current_version: meta.version,
                kind: lunarwing_skills::v2::ProposalKind::Patch,
                reason: p.reason,
                staged_at: p.proposed_at.to_rfc3339(),
                current_content: Some(doc.content.clone()),
                proposed_content: Some(p.proposed_content),
                diff: Some(p.diff),
                confidence_at_staging: Some(p.confidence_at_proposal),
                usage_count_at_staging: None,
                source_thread_id: p.source_thread_id,
                registry_version_available: None,
                registry_url: None,
            });
        }
        if let Some(p) = meta.pending_prune {
            out.push(SkillProposal {
                doc_id: doc.id.0.to_string(),
                skill_name: meta.name.clone(),
                current_version: meta.version,
                kind: lunarwing_skills::v2::ProposalKind::Prune,
                reason: p.reason,
                staged_at: p.staged_at.to_rfc3339(),
                current_content: None,
                proposed_content: None,
                diff: None,
                confidence_at_staging: Some(p.confidence_at_staging),
                usage_count_at_staging: Some(p.usage_count_at_staging),
                source_thread_id: p.source_thread_id,
                registry_version_available: None,
                registry_url: None,
            });
        }
        if let Some(u) = meta.pending_update {
            out.push(SkillProposal {
                doc_id: doc.id.0.to_string(),
                skill_name: meta.name.clone(),
                current_version: meta.version,
                kind: lunarwing_skills::v2::ProposalKind::Update,
                reason: format!("registry update {} available", u.registry_version_available),
                staged_at: u.staged_at.to_rfc3339(),
                current_content: None,
                proposed_content: None,
                diff: None,
                confidence_at_staging: None,
                usage_count_at_staging: None,
                source_thread_id: None,
                registry_version_available: Some(u.registry_version_available),
                registry_url: Some(u.registry_url),
            });
        }
    }
    Ok(out)
}

/// Resolve + ownership-check a skill doc for a proposal action. Returns the
/// verified DocId, or an error the caller maps to a 4xx.
async fn resolve_owned_skill(
    state: &EngineState,
    doc_id: &str,
    user_id: &str,
) -> Result<lunarwing_engine::DocId, Error> {
    let uuid = uuid::Uuid::parse_str(doc_id).map_err(|e| engine_err("parse doc_id", e))?;
    let did = lunarwing_engine::DocId(uuid);
    let doc = state
        .store
        .load_memory_doc(did)
        .await
        .map_err(|e| engine_err("load skill", e))?
        .ok_or_else(|| engine_err("skill", "skill not found"))?;
    if doc.doc_type != lunarwing_engine::DocType::Skill {
        return Err(engine_err("skill", "doc is not a skill"));
    }
    // User-owned skills are mutable only by their owner. Shared skills are
    // instance-wide state and require the configured instance owner.
    let authorized = if is_shared_owner(&doc.user_id) {
        user_id == state.owner_user_id
    } else {
        doc.user_id == user_id
    };
    if !authorized {
        return Err(engine_err("skill", "not authorized for this skill"));
    }
    Ok(did)
}

/// Approve (apply) a skill's pending proposal of the given kind.
/// Dispatches to the matching `SkillTracker` apply method. Returns `true`.
pub async fn approve_skill_proposal(
    doc_id: &str,
    kind: lunarwing_skills::v2::ProposalKind,
    user_id: &str,
) -> Result<bool, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let did = resolve_owned_skill(state, doc_id, user_id).await?;
    let tracker = lunarwing_engine::memory::SkillTracker::new(Arc::clone(&state.store));
    match kind {
        lunarwing_skills::v2::ProposalKind::Patch => {
            tracker
                .apply_pending_patch(did)
                .await
                .map_err(|e| engine_err("apply skill patch", e))?;
        }
        lunarwing_skills::v2::ProposalKind::Prune => {
            // The staged reason carries the diagnosis; the user's approval
            // confirms archival. Re-use the staged reason as the archive reason.
            let reason = load_pending_prune_reason(state, did).await?;
            tracker
                .apply_prune(did, reason)
                .await
                .map_err(|e| engine_err("apply skill prune", e))?;
        }
        lunarwing_skills::v2::ProposalKind::Update => {
            let pending = load_pending_update_info(state, did).await?;
            if pending.registry_url.trim_end_matches('/')
                != state.skill_catalog.registry_url().trim_end_matches('/')
            {
                return Err(engine_err(
                    "apply skill update",
                    "pending update registry does not match the configured registry",
                ));
            }
            let replacement = download_registry_replacement(
                state.skill_catalog.as_ref(),
                &pending.registry_slug,
                &pending.skill_name,
                &pending.registry_version,
                &pending.existing_snippets,
            )
            .await?;
            tracker
                .apply_update(
                    did,
                    replacement.content,
                    replacement.description,
                    replacement.activation,
                    replacement.code_snippets,
                )
                .await
                .map_err(|e| engine_err("apply skill update", e))?;
        }
    }
    Ok(true)
}

/// Reject (discard) a skill's pending proposal of the given kind. Leaves the
/// skill untouched (patch/prune) or clears the staged update.
pub async fn reject_skill_proposal(
    doc_id: &str,
    kind: lunarwing_skills::v2::ProposalKind,
    user_id: &str,
) -> Result<bool, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let did = resolve_owned_skill(state, doc_id, user_id).await?;
    let tracker = lunarwing_engine::memory::SkillTracker::new(Arc::clone(&state.store));
    match kind {
        lunarwing_skills::v2::ProposalKind::Patch => {
            tracker
                .discard_pending_patch(did)
                .await
                .map_err(|e| engine_err("discard skill patch", e))?;
        }
        lunarwing_skills::v2::ProposalKind::Prune => {
            tracker
                .discard_prune(did)
                .await
                .map_err(|e| engine_err("discard skill prune", e))?;
        }
        lunarwing_skills::v2::ProposalKind::Update => {
            tracker
                .discard_update(did)
                .await
                .map_err(|e| engine_err("discard skill update", e))?;
        }
    }
    Ok(true)
}

/// Load the staged prune reason for a skill (used to carry it into archival on
/// approval). Errors if no prune is pending.
async fn load_pending_prune_reason(
    state: &EngineState,
    did: lunarwing_engine::DocId,
) -> Result<String, Error> {
    let doc = state
        .store
        .load_memory_doc(did)
        .await
        .map_err(|e| engine_err("load skill", e))?
        .ok_or_else(|| engine_err("skill", "skill not found"))?;
    let meta: lunarwing_skills::v2::V2SkillMetadata =
        serde_json::from_value(doc.metadata).map_err(|e| engine_err("parse skill meta", e))?;
    meta.pending_prune
        .map(|p| p.reason)
        .ok_or_else(|| engine_err("skill", "no pending prune to apply"))
}

struct PendingRegistryUpdate {
    skill_name: String,
    registry_version: String,
    registry_slug: String,
    registry_url: String,
    existing_snippets: Vec<lunarwing_skills::v2::CodeSnippet>,
}

struct RegistrySkillReplacement {
    content: String,
    description: String,
    activation: lunarwing_skills::ActivationCriteria,
    code_snippets: Vec<lunarwing_skills::v2::CodeSnippet>,
    content_hash: String,
}

/// Load the staged update and current skill identity (B-3). Errors if no update
/// is pending.
async fn load_pending_update_info(
    state: &EngineState,
    did: lunarwing_engine::DocId,
) -> Result<PendingRegistryUpdate, Error> {
    let doc = state
        .store
        .load_memory_doc(did)
        .await
        .map_err(|e| engine_err("load skill", e))?
        .ok_or_else(|| engine_err("skill", "skill not found"))?;
    let meta: lunarwing_skills::v2::V2SkillMetadata =
        serde_json::from_value(doc.metadata).map_err(|e| engine_err("parse skill meta", e))?;
    let pending = meta
        .pending_update
        .ok_or_else(|| engine_err("skill", "no pending update to apply"))?;
    Ok(PendingRegistryUpdate {
        skill_name: meta.name,
        registry_version: pending.registry_version_available,
        registry_slug: pending.registry_slug,
        registry_url: pending.registry_url,
        existing_snippets: meta.code_snippets,
    })
}

async fn download_registry_replacement(
    catalog: &lunarwing_skills::catalog::SkillCatalog,
    slug: &str,
    expected_name: &str,
    expected_version: &str,
    existing_snippets: &[lunarwing_skills::v2::CodeSnippet],
) -> Result<RegistrySkillReplacement, Error> {
    let downloaded = catalog
        .download(slug)
        .await
        .map_err(|e| engine_err("download skill update", e))?;
    lunarwing_skills::catalog::SkillCatalog::leak_scan(&downloaded.skill_md_content)
        .map_err(|e| engine_err("validate skill update", e))?;
    let parsed = lunarwing_skills::parse_skill_md(&downloaded.skill_md_content)
        .map_err(|e| engine_err("parse skill update", e))?;
    if parsed.manifest.name != expected_name {
        return Err(engine_err(
            "validate skill update",
            format!(
                "registry skill name changed from {expected_name} to {}",
                parsed.manifest.name
            ),
        ));
    }
    if parsed.manifest.version != "0.0.0" && parsed.manifest.version != expected_version {
        return Err(engine_err(
            "validate skill update",
            format!(
                "registry manifest version {} does not match staged version {expected_version}",
                parsed.manifest.version
            ),
        ));
    }

    let mut descriptions = std::collections::HashMap::new();
    for snippet in existing_snippets {
        descriptions.insert(snippet.name.as_str(), snippet.description.as_str());
    }
    let mut code_snippets = Vec::new();
    let mut snippet_names = std::collections::HashSet::new();
    for (file_name, code) in downloaded.code_snippet_files {
        lunarwing_skills::catalog::SkillCatalog::leak_scan(&code)
            .map_err(|e| engine_err("validate skill update snippet", e))?;
        let name = file_name
            .strip_suffix(".py")
            .ok_or_else(|| engine_err("validate skill update", "snippet file must end in .py"))?;
        if !is_python_identifier(name) {
            return Err(engine_err(
                "validate skill update",
                format!("snippet file name is not a Python identifier: {file_name}"),
            ));
        }
        if !snippet_names.insert(name.to_string()) {
            return Err(engine_err(
                "validate skill update",
                format!("duplicate snippet identifier in registry archive: {name}"),
            ));
        }
        code_snippets.push(lunarwing_skills::v2::CodeSnippet {
            name: name.to_string(),
            code,
            description: descriptions
                .get(name)
                .copied()
                .unwrap_or_default()
                .to_string(),
        });
    }

    let content_hash = lunarwing_skills::v2::compute_content_hash(&parsed.prompt_content);
    Ok(RegistrySkillReplacement {
        content: parsed.prompt_content,
        description: parsed.manifest.description,
        activation: parsed.manifest.activation,
        code_snippets,
        content_hash,
    })
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

// ── B-1 back-compat wrappers (keep the old patch-only names working) ──────

/// Back-compat: list only patch proposals (B-1 callers). Prefer
/// [`list_pending_skill_proposals`].
pub async fn list_pending_skill_patches(user_id: &str) -> Result<Vec<SkillProposal>, Error> {
    Ok(list_pending_skill_proposals(user_id)
        .await?
        .into_iter()
        .filter(|p| p.kind == lunarwing_skills::v2::ProposalKind::Patch)
        .collect())
}

/// Back-compat: approve a patch proposal (B-1 callers).
pub async fn approve_skill_patch(doc_id: &str, user_id: &str) -> Result<bool, Error> {
    approve_skill_proposal(doc_id, lunarwing_skills::v2::ProposalKind::Patch, user_id).await
}

/// Back-compat: reject a patch proposal (B-1 callers).
pub async fn reject_skill_patch(doc_id: &str, user_id: &str) -> Result<bool, Error> {
    reject_skill_proposal(doc_id, lunarwing_skills::v2::ProposalKind::Patch, user_id).await
}

// ── B-3: cross-agent skill sharing — publish surface ─────────────────────

/// A publish result returned to the API/UI (B-3).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SkillPublishResult {
    pub ok: bool,
    pub slug: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Publish a skill to the registry (B-3). Loads the skill from the engine
/// store, enforces publish eligibility (Trusted + proven confidence/usage),
/// leak-scans the body + snippets, builds the publish request, and POSTs to
/// the registry using `CLAWHUB_TOKEN`. Auth-gated and user-scoped (ownership
/// checked via [`resolve_owned_skill`]). Never automatic; always explicit.
///
/// `slug` is the target registry slug (e.g. "owner/skill-name").
pub async fn publish_skill(
    doc_id: &str,
    user_id: &str,
    slug: &str,
    version: &str,
    changelog: &str,
    tags: Vec<String>,
) -> Result<SkillPublishResult, Error> {
    use lunarwing_skills::v2::{DEFAULT_PUBLISH_CONFIDENCE, DEFAULT_PUBLISH_MIN_USAGE};

    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let did = resolve_owned_skill(state, doc_id, user_id).await?;
    let doc = state
        .store
        .load_memory_doc(did)
        .await
        .map_err(|e| engine_err("load skill", e))?
        .ok_or_else(|| engine_err("skill", "skill not found"))?;
    let meta: lunarwing_skills::v2::V2SkillMetadata = serde_json::from_value(doc.metadata.clone())
        .map_err(|e| engine_err("parse skill meta", e))?;

    // Eligibility: Trusted, proven, not archived, no pending patch.
    if !meta.is_publish_eligible(DEFAULT_PUBLISH_CONFIDENCE, DEFAULT_PUBLISH_MIN_USAGE) {
        return Ok(SkillPublishResult {
            ok: false,
            slug: slug.to_string(),
            version: version.to_string(),
            skill_id: None,
            version_id: None,
            error: Some(format!(
                "skill not publish-eligible (requires Trusted + ≥{DEFAULT_PUBLISH_MIN_USAGE} uses at ≥{DEFAULT_PUBLISH_CONFIDENCE:.0} confidence)"
            )),
        });
    }

    // Leak-scan body + every code snippet (defense-in-depth pre-flight).
    if let Err(e) = lunarwing_skills::catalog::SkillCatalog::leak_scan(&doc.content) {
        return Ok(SkillPublishResult {
            ok: false,
            slug: slug.to_string(),
            version: version.to_string(),
            skill_id: None,
            version_id: None,
            error: Some(e.to_string()),
        });
    }
    for sn in &meta.code_snippets {
        if let Err(e) = lunarwing_skills::catalog::SkillCatalog::leak_scan(&sn.code) {
            return Ok(SkillPublishResult {
                ok: false,
                slug: slug.to_string(),
                version: version.to_string(),
                skill_id: None,
                version_id: None,
                error: Some(format!("code snippet '{}': {}", sn.name, e)),
            });
        }
    }

    // Token from env (secret-bearing; never logged).
    let token = std::env::var("CLAWHUB_TOKEN").map_err(|_| {
        engine_err(
            "publish skill",
            "CLAWHUB_TOKEN is not set; cannot publish (run `clawhub login` and export the token)",
        )
    })?;

    let req = lunarwing_skills::catalog::PublishRequest {
        slug: slug.to_string(),
        display_name: meta.name.clone(),
        version: version.to_string(),
        changelog: changelog.to_string(),
        tags,
        skill_md_content: render_registry_skill_md(&meta, version, &doc.content)?,
        code_snippet_files: meta
            .code_snippets
            .iter()
            .map(|s| (format!("{}.py", s.name), s.code.clone()))
            .collect(),
    };

    match state.skill_catalog.publish(&req, &token).await {
        Ok(resp) => {
            let tracker = lunarwing_engine::memory::SkillTracker::new(Arc::clone(&state.store));
            tracker
                .stamp_published_provenance(
                    did,
                    state.skill_catalog.registry_url().to_string(),
                    slug.to_string(),
                    version.to_string(),
                )
                .await
                .map_err(|e| engine_err("record published skill provenance", e))?;
            Ok(SkillPublishResult {
                ok: true,
                slug: slug.to_string(),
                version: version.to_string(),
                skill_id: Some(resp.skill_id),
                version_id: Some(resp.version_id),
                error: None,
            })
        }
        Err(e) => Ok(SkillPublishResult {
            ok: false,
            slug: slug.to_string(),
            version: version.to_string(),
            skill_id: None,
            version_id: None,
            error: Some(e.to_string()),
        }),
    }
}

fn render_registry_skill_md(
    meta: &lunarwing_skills::v2::V2SkillMetadata,
    version: &str,
    prompt_content: &str,
) -> Result<String, Error> {
    let manifest = lunarwing_skills::SkillManifest {
        name: meta.name.clone(),
        version: version.to_string(),
        description: meta.description.clone(),
        activation: meta.activation.clone(),
        credentials: Vec::new(),
        metadata: None,
    };
    let yaml = serde_norway::to_string(&manifest)
        .map_err(|e| engine_err("render registry skill manifest", e))?;
    Ok(format!("---\n{yaml}---\n\n{prompt_content}"))
}

const SKILL_UPDATE_SWEEP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);
const MAX_SKILL_UPDATE_CHECKS_PER_SWEEP: usize = 64;
const PENDING_GATE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

fn start_skill_update_sweep(user_id: String) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SKILL_UPDATE_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if !lunarwing_engine::skill_self_improvement_enabled() {
                continue;
            }
            match stage_registry_updates_for_user(&user_id).await {
                Ok(count) if count > 0 => {
                    tracing::info!(count, "staged registry skill update proposals");
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "registry skill update sweep failed");
                }
            }
        }
    });
}

/// Background task that periodically sweeps expired pending gates.
///
/// Without this, a thread waiting on an expired gate blocks until
/// the next ingress triggers cleanup via `drain_expired()`.
/// The same tick also discards gates whose owning thread terminated outside
/// the gate path (WI#332) — those otherwise lingered until expiry or restart.
fn start_pending_gate_sweep(
    pending_gates: Arc<crate::gate::store::PendingGateStore>,
    channels: std::sync::Arc<crate::channels::ChannelManager>,
    hooks: Arc<crate::hooks::HookRegistry>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PENDING_GATE_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let expired = pending_gates.drain_expired().await;
            let Some(lock) = ENGINE_STATE.get() else {
                continue;
            };
            let guard = lock.read().await;
            let Some(state) = guard.as_ref() else {
                continue;
            };
            if !expired.is_empty() {
                debug!(
                    removed = expired.len(),
                    "background sweep removed expired pending gates"
                );
                handle_expired_gates(state, &channels, &hooks, &expired).await;
            }
            let discarded = discard_gates_with_dead_threads(state).await;
            for gate in &discarded {
                tracing::warn!(
                    user_id = %gate.user_id,
                    thread_id = %gate.thread_id,
                    request_id = %gate.request_id,
                    gate = %gate.gate_name,
                    action = %gate.action_name,
                    "engine v2: discarded pending gate; owning thread is no longer waiting"
                );
            }
            broadcast_dead_gate_resolutions(state, &discarded);
        }
    });
}

async fn stage_registry_updates_for_user(user_id: &str) -> Result<usize, Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Ok(0);
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Ok(0);
    };
    let store = Arc::clone(&state.store);
    let catalog = Arc::clone(&state.skill_catalog);
    let project_id = state.default_project_id;
    drop(guard);

    stage_registry_updates(store, catalog.as_ref(), project_id, user_id).await
}

async fn stage_registry_updates(
    store: Arc<dyn Store>,
    catalog: &lunarwing_skills::catalog::SkillCatalog,
    project_id: lunarwing_engine::ProjectId,
    user_id: &str,
) -> Result<usize, Error> {
    let docs = store
        .list_memory_docs_with_shared(project_id, user_id)
        .await
        .map_err(|e| engine_err("list registry skills", e))?;
    let tracker = lunarwing_engine::memory::SkillTracker::new(Arc::clone(&store));
    let mut seen = std::collections::HashSet::new();
    let mut checked = 0;
    let mut staged = 0;

    for doc in docs {
        if checked >= MAX_SKILL_UPDATE_CHECKS_PER_SWEEP {
            break;
        }
        if doc.doc_type != lunarwing_engine::DocType::Skill || !seen.insert(doc.id.0) {
            continue;
        }
        let Ok(meta) =
            serde_json::from_value::<lunarwing_skills::v2::V2SkillMetadata>(doc.metadata.clone())
        else {
            continue;
        };
        if meta.trust != lunarwing_skills::SkillTrust::Installed
            || meta.archived_at.is_some()
            || meta.pending_update.is_some()
        {
            continue;
        }
        let (Some(slug), Some(current_version)) = (
            meta.registry_slug.as_deref(),
            meta.registry_version.as_deref(),
        ) else {
            continue;
        };
        checked += 1;

        let update = match catalog
            .check_for_update(slug, current_version, meta.registry_content_hash.as_deref())
            .await
        {
            Ok(Some(update)) if !update.version.trim().is_empty() => update,
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(skill = %meta.name, %error, "skill update check failed");
                continue;
            }
        };
        let replacement = match download_registry_replacement(
            catalog,
            slug,
            &meta.name,
            &update.version,
            &meta.code_snippets,
        )
        .await
        {
            Ok(replacement) => replacement,
            Err(error) => {
                tracing::debug!(skill = %meta.name, %error, "skill update validation failed");
                continue;
            }
        };
        if let Err(error) = tracker
            .propose_update(
                doc.id,
                update.version,
                slug.to_string(),
                update.registry_url,
                replacement.content_hash,
            )
            .await
        {
            tracing::debug!(skill = %meta.name, %error, "failed to stage skill update");
            continue;
        }
        staged += 1;
    }
    Ok(staged)
}

/// Pause a mission.
///
/// For shared missions, the caller must be an admin (pass `is_admin=true`).
/// For user missions, ownership is enforced by the engine.
pub async fn pause_engine_mission(
    mission_id: &str,
    user_id: &str,
    is_admin: bool,
) -> Result<(), Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };

    let mid = uuid::Uuid::parse_str(mission_id).map_err(|e| engine_err("parse mission_id", e))?;
    let mgr = state
        .effect_adapter
        .mission_manager()
        .await
        .ok_or_else(|| engine_err("mission", "mission manager not available"))?;

    // Shared missions require admin role; pass the shared owner id to satisfy engine check.
    let effective_user_id = resolve_mission_user_id(&state.store, mid, user_id, is_admin).await?;
    mgr.pause_mission(lunarwing_engine::MissionId(mid), &effective_user_id)
        .await
        .map_err(|e| engine_err("pause mission", e))
}

/// Resume a paused mission.
///
/// For shared missions, the caller must be an admin (pass `is_admin=true`).
/// For user missions, ownership is enforced by the engine.
pub async fn resume_engine_mission(
    mission_id: &str,
    user_id: &str,
    is_admin: bool,
) -> Result<(), Error> {
    let Some(lock) = ENGINE_STATE.get() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };
    let guard = lock.read().await;
    let Some(state) = guard.as_ref() else {
        return Err(engine_err("not initialized", "engine v2 is not running"));
    };

    let mid = uuid::Uuid::parse_str(mission_id).map_err(|e| engine_err("parse mission_id", e))?;
    let mgr = state
        .effect_adapter
        .mission_manager()
        .await
        .ok_or_else(|| engine_err("mission", "mission manager not available"))?;

    let effective_user_id = resolve_mission_user_id(&state.store, mid, user_id, is_admin).await?;
    mgr.resume_mission(lunarwing_engine::MissionId(mid), &effective_user_id)
        .await
        .map_err(|e| engine_err("resume mission", e))
}

/// Stop mission ticker, listener, notification routing, and outcome watchers.
/// Must run before MCP processes are torn down because mission threads can use
/// MCP-backed tools while their outcomes are being finalized.
pub async fn shutdown_engine() {
    let Some(lock) = ENGINE_STATE.get() else {
        return;
    };
    let adapter = {
        let guard = lock.read().await;
        let Some(state) = guard.as_ref() else {
            return;
        };
        Arc::clone(&state.effect_adapter)
    };
    let manager = adapter.mission_manager().await;
    if let Some(manager) = manager {
        manager.shutdown().await;
    }
}

/// Reset the global engine state so a fresh engine can be initialized.
///
/// Used by the test rig to isolate engine v2 tests — each test gets a clean
/// engine state instead of inheriting the prior test's `OnceLock` singleton.
#[cfg(feature = "libsql")]
pub async fn reset_engine_state() {
    shutdown_engine().await;
    if let Some(lock) = ENGINE_STATE.get() {
        *lock.write().await = None;
    }
}

/// Resolve the effective user_id for mission management operations.
///
/// If the mission is shared-owned, requires admin role and returns the shared owner id
/// so the engine ownership check passes. Otherwise returns the caller's user_id.
async fn resolve_mission_user_id(
    store: &Arc<dyn lunarwing_engine::Store>,
    mid: uuid::Uuid,
    user_id: &str,
    is_admin: bool,
) -> Result<String, Error> {
    if let Ok(Some(mission)) = store.load_mission(lunarwing_engine::MissionId(mid)).await
        && is_shared_owner(&mission.user_id)
    {
        if !is_admin {
            return Err(engine_err(
                "forbidden",
                "shared missions can only be managed by admins",
            ));
        }
        return Ok(shared_owner_id().to_string());
    }
    Ok(user_id.to_string())
}

// ── Legacy migration ────────────────────────────────────────────

/// One-time migration: stamp the owner's user_id onto any engine records that
/// deserialized with the serde default `"legacy"` (pre-multi-tenancy data).
///
/// Runs at engine init before user-scoped queries. After migration, records
/// are findable by the owner's identity and the "legacy" sentinel disappears.
async fn migrate_legacy_user_ids(store: &Arc<dyn lunarwing_engine::Store>, owner_id: &str) {
    // Projects
    if let Ok(legacy) = store.list_projects("legacy").await {
        for mut project in legacy {
            project.user_id = owner_id.to_string();
            project.updated_at = chrono::Utc::now();
            let _ = store.save_project(&project).await;
        }
    }

    // We need a project_id to query threads/missions/docs. Use list_projects
    // with the now-migrated owner_id, or fall back to "legacy" in case save failed.
    let all_projects: Vec<lunarwing_engine::Project> =
        store.list_projects(owner_id).await.unwrap_or_default();

    for project in &all_projects {
        let pid = project.id;

        // Threads
        if let Ok(legacy) = store.list_all_threads(pid).await {
            for mut thread in legacy.into_iter().filter(|t| t.user_id == "legacy") {
                thread.user_id = owner_id.to_string();
                thread.updated_at = chrono::Utc::now();
                let _ = store.save_thread(&thread).await;
            }
        }

        // Missions
        if let Ok(legacy) = store.list_all_missions(pid).await {
            for mut mission in legacy.into_iter().filter(|m| m.user_id == "legacy") {
                // System learning missions keep "system"; only stamp truly orphaned ones.
                mission.user_id = owner_id.to_string();
                mission.updated_at = chrono::Utc::now();
                let _ = store.save_mission(&mission).await;
            }
        }

        // Memory docs (use list_memory_docs directly since "legacy" is the user_id)
        if let Ok(legacy) = store.list_memory_docs(pid, "legacy").await {
            for mut doc in legacy {
                doc.user_id = owner_id.to_string();
                doc.updated_at = chrono::Utc::now();
                let _ = store.save_memory_doc(&doc).await;
            }
        }
    }

    debug!("engine v2: legacy user_id migration complete for owner {owner_id}");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Test twin of the removed production fallback (30-minute default).
    const DEFAULT_PENDING_GATE_EXPIRY: chrono::Duration = chrono::Duration::minutes(30);
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{
        Mutex as TokioMutex, MutexGuard as TokioMutexGuard, Notify, RwLock as TokioRwLock,
    };

    pub(super) static ENGINE_STATE_TEST_LOCK: LazyLock<TokioMutex<()>> =
        LazyLock::new(|| TokioMutex::new(()));

    /// Acquire the shared global engine-state test lock.
    ///
    /// Cross-module tests (e.g. the `routine_history` fallback in
    /// `tools::builtin::routine`) mutate the process-global `ENGINE_STATE`;
    /// they must serialize against the router's engine-state tests through
    /// this same lock (WI#265 review).
    pub(crate) async fn engine_state_test_lock() -> TokioMutexGuard<'static, ()> {
        ENGINE_STATE_TEST_LOCK.lock().await
    }

    /// Clear the process-global engine state; caller must hold the lock from
    /// [`engine_state_test_lock`].
    pub(crate) async fn reset_engine_state_for_tests() {
        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = None;
    }

    /// Install one live approval gate; caller must hold the engine-state lock.
    pub(crate) async fn install_engine_approval_for_tests(
        user_id: &str,
    ) -> (uuid::Uuid, lunarwing_engine::ThreadId) {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());
        let thread = save_waiting_thread(&store, state.default_project_id, user_id).await;
        let gate = sample_pending_gate(
            user_id,
            thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let request_id = gate.request_id;
        state.pending_gates.insert(gate).await.unwrap(); // safety: test-only fixture
        *ENGINE_STATE.get_or_init(|| RwLock::new(None)).write().await = Some(state);
        (request_id, thread.id)
    }

    #[test]
    fn engine_max_output_tokens_falls_back_to_the_default_for_bad_values() {
        let cases = [
            (None, DEFAULT_MAX_OUTPUT_TOKENS),
            (Some(""), DEFAULT_MAX_OUTPUT_TOKENS),
            (Some("abc"), DEFAULT_MAX_OUTPUT_TOKENS),
            (Some("0"), DEFAULT_MAX_OUTPUT_TOKENS),
            (Some("255"), DEFAULT_MAX_OUTPUT_TOKENS),
            (Some(" 16384 "), 16384),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_engine_max_output_tokens(raw),
                expected,
                "{raw:?} should resolve to {expected}"
            );
        }
    }

    #[test]
    fn channel_constraints_compose_without_empty_sections() {
        let mut context = None;
        append_channel_constraint(&mut context, "  ");
        assert!(context.is_none());

        append_channel_constraint(&mut context, "transport limit");
        append_channel_constraint(&mut context, "coordination schema");
        assert_eq!(
            context.as_deref(),
            Some("transport limit\n\ncoordination schema")
        );
    }

    #[test]
    fn interpret_message_event_covers_legacy_user_and_sealed_step_record_roles() {
        // WI#227: sealed records emit MessageAdded with the "StepRecord" wire
        // spelling; pre-seal transcripts use "User". Both must surface the
        // same code-execution status hints.
        for role in ["User", "StepRecord"] {
            assert_eq!(
                interpret_message_event(role, "[stdout]\nok"),
                Some("Code executed"),
                "role {role}"
            );
            assert_eq!(
                interpret_message_event(role, "[code executed, no output]"),
                Some("Code executed (no output)"),
                "role {role}"
            );
            assert_eq!(
                interpret_message_event(role, "[stdout]\nOSError: boom"),
                Some("Code error — retrying..."),
                "role {role}"
            );
        }
        assert_eq!(
            interpret_message_event("Assistant", "anything"),
            Some("Executing code...")
        );
        assert_eq!(interpret_message_event("System", "anything"), None);
        assert_eq!(interpret_message_event("ActionResult", "anything"), None);
        assert_eq!(interpret_message_event("User", "a human question"), None);
    }

    #[test]
    fn interpret_message_event_never_surfaces_a_census_bookkeeping_role() {
        // WI#518: every durable bookkeeping role must stay off the status
        // surface even if a caller forwards a persisted row instead of a wire
        // event — the marker JSON must never be mistaken for step output.
        for role in crate::history::roles::BOOKKEEPING_ROLES {
            for preview in [
                "[stdout] leaked",
                "{\"state\":\"Retrying\"}",
                "[code 42]",
                "Traceback (most recent call last)",
            ] {
                assert_eq!(
                    interpret_message_event(role, preview),
                    None,
                    "bookkeeping role {role:?} surfaced {preview:?}"
                );
            }
        }
    }

    #[test]
    fn sealed_step_records_stay_out_of_the_operator_thread_dto() {
        // WI#227 boundary regression at the operator-visible rendering edge:
        // `get_engine_thread` (router.rs) serves `thread.messages` verbatim to
        // channel UIs. `Thread::add_message` is the single choke point that
        // builds that transcript, so feeding a sealed record through it must
        // leave the served set free of sealed content — the DTO can then never
        // render an internal `[stdout]`/diagnostic blob as a conversation
        // message, regardless of which caller produced it.
        use lunarwing_engine::MessageRole;

        let mut thread = lunarwing_engine::Thread::new(
            "run the report",
            lunarwing_engine::ThreadType::Foreground,
            lunarwing_engine::ProjectId::new(),
            "alice",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.add_message(lunarwing_engine::ThreadMessage::user("run it"));
        thread.add_message(lunarwing_engine::ThreadMessage::sealed_step_record(
            "[stdout]\nOSError: OS operations are not permitted in CodeAct scripts",
        ));
        thread.add_message(lunarwing_engine::ThreadMessage::assistant("done"));

        // The visible transcript is exactly what the DTO serializer iterates.
        assert!(
            thread
                .messages
                .iter()
                .all(|m| m.role != MessageRole::SealedStepRecord),
            "sealed record must never enter the served message set"
        );
        assert!(
            thread
                .messages
                .iter()
                .all(|m| !m.content.contains("OSError")),
            "sealed diagnostic text must not appear in served content"
        );
        // It remains available to inference via the internal transcript.
        assert!(
            thread
                .internal_messages
                .iter()
                .any(|m| m.role == MessageRole::SealedStepRecord)
        );

        // Mirror the get_engine_thread DTO mapping: role spelling + content.
        let served: Vec<serde_json::Value> = thread
            .messages
            .iter()
            .map(|m| serde_json::json!({"role": m.role.wire_name(), "content": m.content}))
            .collect();
        assert!(
            served.iter().all(|m| m["role"] != "StepRecord"),
            "operator DTO must not carry the sealed wire spelling"
        );
        assert!(
            served.iter().all(|m| !m["content"]
                .as_str()
                .unwrap_or_default()
                .contains("[stdout]")),
            "operator DTO must not carry sealed step output"
        );
    }

    struct AgentConfigReset {
        cli_supervised: bool,
        runtime_values: [(&'static str, Option<String>); 3],
    }

    impl AgentConfigReset {
        const KEYS: [&'static str; 3] = [
            "AGENT_SUPERVISED_MODE",
            "AGENT_AUTO_APPROVE_TOOLS",
            "AGENT_MAX_TOOL_ITERATIONS",
        ];

        fn new() -> Self {
            let cli_supervised = crate::config::set_supervised_cli_override(false);
            let runtime_values =
                Self::KEYS.map(|key| (key, crate::config::helpers::runtime_env_override(key)));
            Self {
                cli_supervised,
                runtime_values,
            }
        }

        fn clear_process_and_runtime() {
            for key in Self::KEYS {
                crate::config::set_runtime_env(key, "");
                // SAFETY: callers hold the crate-wide environment mutex.
                unsafe { std::env::remove_var(key) };
            }
        }
    }

    impl Drop for AgentConfigReset {
        fn drop(&mut self) {
            crate::config::set_supervised_cli_override(self.cli_supervised);
            for (key, value) in &self.runtime_values {
                crate::config::set_runtime_env(key, value.as_deref().unwrap_or(""));
            }
        }
    }

    #[test]
    fn foreground_thread_config_uses_resolved_agent_config() {
        let _environment = crate::config::helpers::lock_env();
        let _reset = AgentConfigReset::new();
        AgentConfigReset::clear_process_and_runtime();
        let mut settings = crate::settings::Settings::default();
        settings.agent.max_tool_iterations = 979;
        let agent_config =
            crate::config::AgentConfig::resolve(&settings).expect("resolve agent config");

        let config = foreground_thread_config(&agent_config, true);

        assert_eq!(config.max_iterations, 979);
        assert!(config.shared_conversation);
        assert!(!config.supervised_mode);
    }

    #[test]
    fn supervised_cli_flag_flows_into_foreground_thread_config() {
        use clap::Parser;

        let _environment = crate::config::helpers::lock_env();
        let _reset = AgentConfigReset::new();
        AgentConfigReset::clear_process_and_runtime();

        let cli = crate::cli::Cli::try_parse_from(["lunarwing", "--supervised"])
            .expect("parse supervised CLI");
        cli.apply_agent_overrides();
        let agent_config =
            crate::config::AgentConfig::resolve(&crate::settings::Settings::default())
                .expect("resolve CLI-only agent config");
        let config = foreground_thread_config(&agent_config, false);
        assert!(config.supervised_mode);
        assert_eq!(
            agent_config.supervised_mode.source,
            crate::config::SupervisedModeSource::Cli
        );

        // SAFETY: the crate-wide environment mutex is still held.
        unsafe { std::env::set_var("AGENT_SUPERVISED_MODE", "false") };
        let cli = crate::cli::Cli::try_parse_from(["lunarwing", "--supervised", "--auto-approve"])
            .expect("parse supervised auto-approve CLI");
        cli.apply_agent_overrides();
        let agent_config =
            crate::config::AgentConfig::resolve(&crate::settings::Settings::default())
                .expect("resolve conflicting agent config");
        let config = foreground_thread_config(&agent_config, false);
        assert!(agent_config.auto_approve_tools);
        assert!(
            config.supervised_mode,
            "CLI supervision must beat env false"
        );

        AgentConfigReset::clear_process_and_runtime();
        let cli = crate::cli::Cli::try_parse_from(["lunarwing"]).expect("parse default CLI");
        cli.apply_agent_overrides();
        let agent_config =
            crate::config::AgentConfig::resolve(&crate::settings::Settings::default())
                .expect("resolve default agent config");
        assert!(!foreground_thread_config(&agent_config, false).supervised_mode);
    }

    pub(super) struct TestStore {
        conversations: TokioRwLock<Vec<lunarwing_engine::ConversationSurface>>,
        threads: TokioRwLock<HashMap<lunarwing_engine::ThreadId, lunarwing_engine::Thread>>,
        docs: TokioRwLock<HashMap<lunarwing_engine::DocId, lunarwing_engine::MemoryDoc>>,
        missions: TokioRwLock<HashMap<lunarwing_engine::MissionId, lunarwing_engine::Mission>>,
        projects: TokioRwLock<HashMap<lunarwing_engine::ProjectId, lunarwing_engine::Project>>,
        block_next_thread_load: AtomicBool,
        thread_load_started: Notify,
        continue_thread_load: Notify,
        fail_next_thread_save: AtomicBool,
        /// Widen the default-project check-then-create window (WI#490): every
        /// `save_project` yields before inserting, so concurrent racers all see
        /// "no default" before any of them persists one.
        yield_on_project_save: AtomicBool,
    }

    impl TestStore {
        pub(super) fn new() -> Self {
            Self {
                conversations: TokioRwLock::new(Vec::new()),
                threads: TokioRwLock::new(HashMap::new()),
                docs: TokioRwLock::new(HashMap::new()),
                missions: TokioRwLock::new(HashMap::new()),
                projects: TokioRwLock::new(HashMap::new()),
                block_next_thread_load: AtomicBool::new(false),
                thread_load_started: Notify::new(),
                continue_thread_load: Notify::new(),
                fail_next_thread_save: AtomicBool::new(false),
                yield_on_project_save: AtomicBool::new(false),
            }
        }
    }

    #[async_trait::async_trait]
    impl Store for TestStore {
        async fn save_thread(
            &self,
            thread: &lunarwing_engine::Thread,
        ) -> Result<(), lunarwing_engine::EngineError> {
            if self.fail_next_thread_save.swap(false, Ordering::SeqCst) {
                return Err(lunarwing_engine::EngineError::Store {
                    reason: "injected thread save failure".into(),
                });
            }
            self.threads.write().await.insert(thread.id, thread.clone());
            Ok(())
        }
        async fn load_thread(
            &self,
            id: lunarwing_engine::ThreadId,
        ) -> Result<Option<lunarwing_engine::Thread>, lunarwing_engine::EngineError> {
            if self.block_next_thread_load.swap(false, Ordering::SeqCst) {
                self.thread_load_started.notify_one();
                self.continue_thread_load.notified().await;
            }
            Ok(self.threads.read().await.get(&id).cloned())
        }
        async fn list_threads(
            &self,
            _project_id: lunarwing_engine::ProjectId,
            _user_id: &str,
        ) -> Result<Vec<lunarwing_engine::Thread>, lunarwing_engine::EngineError> {
            Ok(self.threads.read().await.values().cloned().collect())
        }
        async fn update_thread_state(
            &self,
            _id: lunarwing_engine::ThreadId,
            _state: lunarwing_engine::ThreadState,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn save_step(
            &self,
            _: &lunarwing_engine::Step,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn load_steps(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::Step>, lunarwing_engine::EngineError> {
            Ok(vec![])
        }
        async fn append_events(
            &self,
            _: &[lunarwing_engine::ThreadEvent],
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn load_events(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::ThreadEvent>, lunarwing_engine::EngineError> {
            Ok(vec![])
        }
        async fn save_project(
            &self,
            project: &lunarwing_engine::Project,
        ) -> Result<(), lunarwing_engine::EngineError> {
            if self.yield_on_project_save.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            self.projects
                .write()
                .await
                .insert(project.id, project.clone());
            Ok(())
        }
        async fn load_project(
            &self,
            id: lunarwing_engine::ProjectId,
        ) -> Result<Option<lunarwing_engine::Project>, lunarwing_engine::EngineError> {
            Ok(self.projects.read().await.get(&id).cloned())
        }
        async fn list_projects(
            &self,
            user_id: &str,
        ) -> Result<Vec<lunarwing_engine::Project>, lunarwing_engine::EngineError> {
            Ok(self
                .projects
                .read()
                .await
                .values()
                .filter(|project| project.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn list_all_projects(
            &self,
        ) -> Result<Vec<lunarwing_engine::Project>, lunarwing_engine::EngineError> {
            let project_ids: HashSet<_> = self
                .threads
                .read()
                .await
                .values()
                .map(|thread| thread.project_id)
                .collect();
            Ok(project_ids
                .into_iter()
                .map(|id| {
                    let mut project = lunarwing_engine::Project::new("test-user", "test", "test");
                    project.id = id;
                    project
                })
                .collect())
        }
        async fn list_all_threads(
            &self,
            project_id: lunarwing_engine::ProjectId,
        ) -> Result<Vec<lunarwing_engine::Thread>, lunarwing_engine::EngineError> {
            Ok(self
                .threads
                .read()
                .await
                .values()
                .filter(|thread| thread.project_id == project_id)
                .cloned()
                .collect())
        }
        async fn save_conversation(
            &self,
            conversation: &lunarwing_engine::ConversationSurface,
        ) -> Result<(), lunarwing_engine::EngineError> {
            let mut conversations = self.conversations.write().await;
            conversations.retain(|existing| existing.id != conversation.id);
            conversations.push(conversation.clone());
            Ok(())
        }
        async fn load_conversation(
            &self,
            id: lunarwing_engine::ConversationId,
        ) -> Result<Option<lunarwing_engine::ConversationSurface>, lunarwing_engine::EngineError>
        {
            Ok(self
                .conversations
                .read()
                .await
                .iter()
                .find(|conversation| conversation.id == id)
                .cloned())
        }
        async fn list_conversations(
            &self,
            user_id: &str,
        ) -> Result<Vec<lunarwing_engine::ConversationSurface>, lunarwing_engine::EngineError>
        {
            Ok(self
                .conversations
                .read()
                .await
                .iter()
                .filter(|conversation| conversation.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn save_memory_doc(
            &self,
            doc: &lunarwing_engine::MemoryDoc,
        ) -> Result<(), lunarwing_engine::EngineError> {
            self.docs.write().await.insert(doc.id, doc.clone());
            Ok(())
        }
        async fn load_memory_doc(
            &self,
            id: lunarwing_engine::DocId,
        ) -> Result<Option<lunarwing_engine::MemoryDoc>, lunarwing_engine::EngineError> {
            Ok(self.docs.read().await.get(&id).cloned())
        }
        async fn list_memory_docs(
            &self,
            project_id: lunarwing_engine::ProjectId,
            user_id: &str,
        ) -> Result<Vec<lunarwing_engine::MemoryDoc>, lunarwing_engine::EngineError> {
            Ok(self
                .docs
                .read()
                .await
                .values()
                .filter(|doc| doc.project_id == project_id && doc.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn save_lease(
            &self,
            _: &lunarwing_engine::CapabilityLease,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn load_active_leases(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::CapabilityLease>, lunarwing_engine::EngineError> {
            Ok(vec![])
        }
        async fn revoke_lease(
            &self,
            _: lunarwing_engine::LeaseId,
            _: &str,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn save_mission(
            &self,
            mission: &lunarwing_engine::Mission,
        ) -> Result<(), lunarwing_engine::EngineError> {
            self.missions
                .write()
                .await
                .insert(mission.id, mission.clone());
            Ok(())
        }
        async fn load_mission(
            &self,
            id: lunarwing_engine::MissionId,
        ) -> Result<Option<lunarwing_engine::Mission>, lunarwing_engine::EngineError> {
            Ok(self.missions.read().await.get(&id).cloned())
        }
        async fn list_missions(
            &self,
            project_id: lunarwing_engine::ProjectId,
            user_id: &str,
        ) -> Result<Vec<lunarwing_engine::Mission>, lunarwing_engine::EngineError> {
            Ok(self
                .missions
                .read()
                .await
                .values()
                .filter(|mission| mission.project_id == project_id && mission.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn list_all_missions(
            &self,
            project_id: lunarwing_engine::ProjectId,
        ) -> Result<Vec<lunarwing_engine::Mission>, lunarwing_engine::EngineError> {
            Ok(self
                .missions
                .read()
                .await
                .values()
                .filter(|mission| mission.project_id == project_id)
                .cloned()
                .collect())
        }
        async fn update_mission_status(
            &self,
            _: lunarwing_engine::MissionId,
            _: lunarwing_engine::MissionStatus,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
        async fn delete_mission(
            &self,
            _: lunarwing_engine::MissionId,
        ) -> Result<(), lunarwing_engine::EngineError> {
            Ok(())
        }
    }

    pub(super) fn sample_pending_gate(
        user_id: &str,
        thread_id: lunarwing_engine::ThreadId,
        resume_kind: lunarwing_engine::ResumeKind,
    ) -> PendingGate {
        PendingGate {
            request_id: uuid::Uuid::new_v4(),
            gate_name: resume_kind.kind_name().to_string(),
            user_id: user_id.into(),
            thread_id,
            conversation_id: lunarwing_engine::ConversationId::new(),
            source_channel: "web".into(),
            action_name: "shell".into(),
            call_id: format!("call-{thread_id}"),
            parameters: serde_json::json!({"cmd": "ls"}),
            display_parameters: None,
            description: "pending gate".into(),
            resume_kind,
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + DEFAULT_PENDING_GATE_EXPIRY,
            original_message: None,
            resume_output: None,
        }
    }

    #[tokio::test]
    async fn resolve_pending_gate_is_thread_scoped() {
        let store = crate::gate::store::PendingGateStore::in_memory();
        let thread_a = lunarwing_engine::ThreadId::new();
        let thread_b = lunarwing_engine::ThreadId::new();
        store
            .insert(sample_pending_gate(
                "alice",
                thread_a,
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();
        store
            .insert(sample_pending_gate(
                "alice",
                thread_b,
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();

        let resolved =
            resolve_pending_gate_for_user(&store, "alice", Some(&thread_b.to_string())).await;

        let PendingGateResolution::Resolved(gate) = resolved else {
            panic!("expected a thread-scoped gate");
        };
        assert_eq!(gate.thread_id, thread_b);
    }

    /// Build a Waiting thread parked as if paused on a gate.
    pub(super) async fn save_waiting_thread(
        store: &TestStore,
        project_id: lunarwing_engine::ProjectId,
        user_id: &str,
    ) -> lunarwing_engine::Thread {
        let mut thread = lunarwing_engine::Thread::new(
            "waiting",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            user_id,
            ThreadConfig::default(),
        );
        thread.add_message(lunarwing_engine::ThreadMessage::user("please run the tool"));
        thread
            .transition_to(lunarwing_engine::ThreadState::Running, None)
            .unwrap();
        thread
            .transition_to(lunarwing_engine::ThreadState::Waiting, None)
            .unwrap();
        store.save_thread(&thread).await.unwrap();
        thread
    }

    /// WI#332: the pending-gates endpoint must not list a gate whose owning
    /// thread terminated, vanished, or belongs to someone else.
    #[tokio::test]
    async fn pending_gate_list_filter_drops_gates_without_a_waiting_thread() {
        let store = Arc::new(TestStore::new());
        let project_id = lunarwing_engine::ProjectId::new();

        let waiting = save_waiting_thread(&store, project_id, "alice").await;
        let live_gate = sample_pending_gate(
            "alice",
            waiting.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        // Thread terminated while the gate was still pending.
        let mut terminal = save_waiting_thread(&store, project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();
        let terminal_gate = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        // Thread vanished entirely.
        let orphan_gate = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        // Waiting thread owned by a different user than the gate claims.
        let bobs = save_waiting_thread(&store, project_id, "bob").await;
        let wrong_owner_gate = sample_pending_gate(
            "alice",
            bobs.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        let store_dyn: Arc<dyn Store> = store;
        let live = filter_live_pending_gates(
            &store_dyn,
            vec![
                live_gate.clone(),
                terminal_gate,
                orphan_gate,
                wrong_owner_gate,
            ],
        )
        .await;

        assert_eq!(live.len(), 1);
        assert_eq!(live[0].request_id, live_gate.request_id);
    }

    /// WI#332: the runtime sweep discards gates whose thread left `Waiting`
    /// and keeps gates whose thread is still parked.
    #[tokio::test]
    async fn dead_thread_sweep_discards_terminal_gates_and_keeps_live_ones() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let waiting = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let live_gate = sample_pending_gate(
            "alice",
            waiting.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        let mut terminal = save_waiting_thread(&store, state.default_project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();
        let dead_gate = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        state.pending_gates.insert(live_gate.clone()).await.unwrap();
        state.pending_gates.insert(dead_gate.clone()).await.unwrap();

        let discarded = discard_gates_with_dead_threads(&state).await;
        assert_eq!(discarded.len(), 1);
        assert_eq!(discarded[0].request_id, dead_gate.request_id);
        assert!(
            state.pending_gates.peek(&live_gate.key()).await.is_some(),
            "the live gate must survive the sweep"
        );
        assert!(
            state.pending_gates.peek(&dead_gate.key()).await.is_none(),
            "the dead-thread gate must be discarded"
        );

        // Idempotent: a second sweep finds nothing left to discard.
        assert!(discard_gates_with_dead_threads(&state).await.is_empty());
    }

    /// WI#332 / MR !1528 DJ-1: an authentication-fallback gate is inserted
    /// after its thread completed and is resolved by re-dispatching the
    /// original message, so it must survive the dead-thread sweep, stay
    /// listed, and survive boot-time reconciliation — all until expiry.
    #[tokio::test]
    async fn auth_fallback_gate_outlives_its_terminated_thread() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let mut terminal = save_waiting_thread(&store, state.default_project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();

        let mut fallback = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        fallback.gate_name = "authentication".into();
        fallback.action_name = "authentication_fallback".into();
        fallback.original_message = Some("deploy the branch".into());
        state.pending_gates.insert(fallback.clone()).await.unwrap();

        // The sweep leaves it alone…
        assert!(discard_gates_with_dead_threads(&state).await.is_empty());
        assert!(
            state.pending_gates.peek(&fallback.key()).await.is_some(),
            "the fallback gate must survive the dead-thread sweep"
        );

        // …the listing filter keeps it…
        let store_dyn: Arc<dyn Store> = store.clone();
        let live = filter_live_pending_gates(&store_dyn, vec![fallback.clone()]).await;
        assert_eq!(live.len(), 1);

        // …and boot-time reconciliation does not discard it either.
        reconcile_pending_gate_state(&store_dyn, &state.pending_gates)
            .await
            .unwrap();
        assert!(
            state.pending_gates.peek(&fallback.key()).await.is_some(),
            "boot reconcile must keep fallback gates"
        );
    }

    /// WI#332 / MR !1528 DJ-2: the sweep decides from a snapshot; a
    /// replacement gate parked under the same key while the liveness read was
    /// in flight must not be removed by the stale decision.
    #[tokio::test]
    async fn dead_thread_sweep_never_discards_a_replacement_gate() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let mut terminal = save_waiting_thread(&store, state.default_project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();

        let stale_gate = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        state
            .pending_gates
            .insert(stale_gate.clone())
            .await
            .unwrap();

        // Block the sweep's thread load; while it is in flight, the stale
        // gate is consumed by a resolution and a replacement is parked.
        store.block_next_thread_load.store(true, Ordering::SeqCst);
        let sweep_state = state.clone();
        let sweep =
            tokio::spawn(async move { discard_gates_with_dead_threads(&sweep_state).await });
        store.thread_load_started.notified().await;

        state
            .pending_gates
            .discard(&stale_gate.key())
            .await
            .unwrap();
        let replacement = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let replacement_id = replacement.request_id;
        state.pending_gates.insert(replacement).await.unwrap();

        store.continue_thread_load.notify_one();
        let discarded = sweep.await.unwrap();

        assert!(
            discarded.is_empty(),
            "the stale snapshot decision must not discard the replacement"
        );
        assert_eq!(
            state
                .pending_gates
                .peek(&stale_gate.key())
                .await
                .map(|view| view.request_id),
            Some(replacement_id.to_string()),
            "the replacement gate must survive the sweep"
        );
    }

    /// WI#472: the gateway approval endpoint resolves the owning thread from
    /// `request_id` alone. The lookup is user-scoped, ignores non-approval
    /// gates, and returns nothing for unknown or dead gates.
    #[tokio::test]
    async fn approval_gate_lookup_by_request_resolves_only_the_owner() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let approval = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let request_id = approval.request_id;
        let auth = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        let auth_request = auth.request_id;
        state.pending_gates.insert(approval).await.unwrap();
        state.pending_gates.insert(auth).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let found = find_engine_approval_gate_for_request("alice", request_id)
            .await
            .unwrap()
            .expect("the owner resolves the approval by request id");
        assert_eq!(found.thread_id, thread.id.to_string());

        assert!(
            find_engine_approval_gate_for_request("bob", request_id)
                .await
                .unwrap()
                .is_none(),
            "another user must never resolve this approval"
        );
        assert!(
            find_engine_approval_gate_for_request("alice", auth_request)
                .await
                .unwrap()
                .is_none(),
            "authentication gates are not approvals"
        );
        assert!(
            find_engine_approval_gate_for_request("alice", uuid::Uuid::new_v4())
                .await
                .unwrap()
                .is_none(),
            "an unknown request id resolves nothing"
        );

        *lock.write().await = None;
    }

    /// WI#332 / MR !1528 DJ-1: the HTTP-facing lookups still return an
    /// authentication-fallback gate whose thread already terminated — the
    /// user must be able to fetch the token prompt and answer it.
    #[tokio::test]
    async fn engine_pending_gate_lookups_return_fallback_gates_for_dead_threads() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let mut terminal = save_waiting_thread(&store, state.default_project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();

        let mut fallback = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        fallback.gate_name = "authentication".into();
        fallback.action_name = "authentication_fallback".into();
        fallback.original_message = Some("deploy the branch".into());
        let request_id = fallback.request_id;
        state.pending_gates.insert(fallback).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let listed = list_engine_pending_gates("alice").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].request_id, request_id.to_string());

        let fetched = get_engine_pending_gate("alice", Some(&terminal.id.to_string()))
            .await
            .unwrap();
        assert_eq!(
            fetched.map(|view| view.request_id),
            Some(request_id.to_string())
        );

        *lock.write().await = None;
    }

    /// WI#332 / MR !1528 DJ-6b: liveness filtering happens before selection,
    /// so a dead newest gate cannot hide an older live one under the same
    /// conversation hint.
    #[tokio::test]
    async fn engine_pending_gate_lookup_skips_a_dead_newest_gate() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let conversation_id = lunarwing_engine::ConversationId::new();

        let live_thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let mut older_live = sample_pending_gate(
            "alice",
            live_thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        older_live.conversation_id = conversation_id;
        older_live.created_at = chrono::Utc::now() - chrono::Duration::seconds(60);
        let older_live_id = older_live.request_id;

        let mut dead_thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        dead_thread
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&dead_thread).await.unwrap();
        let mut newer_dead = sample_pending_gate(
            "alice",
            dead_thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        newer_dead.conversation_id = conversation_id;
        newer_dead.created_at = chrono::Utc::now();

        state.pending_gates.insert(older_live).await.unwrap();
        state.pending_gates.insert(newer_dead).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let fetched = get_engine_pending_gate("alice", Some(&conversation_id.to_string()))
            .await
            .unwrap();
        assert_eq!(
            fetched.map(|view| view.request_id),
            Some(older_live_id.to_string()),
            "the older live gate must win over the dead newest one"
        );

        *lock.write().await = None;
    }

    /// WI#520: the history envelope surfaces the live Engine V2 approval gate
    /// parked on exactly this thread, with the request id the approval
    /// endpoint accepts and only redacted display parameters.
    #[tokio::test]
    async fn history_approval_lookup_returns_the_gate_parked_on_the_thread() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let mut gate = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        gate.parameters = serde_json::json!({"token": "must-not-leak"});
        gate.display_parameters = Some(serde_json::json!({"cmd": "ls"}));
        let request_id = gate.request_id;
        state.pending_gates.insert(gate).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let found = get_engine_pending_approval("alice", thread.id.0)
            .await
            .unwrap()
            .expect("a live approval gate must be discoverable from history");
        assert_eq!(found.request_id, request_id.to_string());
        assert_eq!(found.thread_id, thread.id.to_string());
        assert_eq!(found.tool_name, "shell");
        assert!(
            !found.parameters.contains("must-not-leak"),
            "history must only carry the redacted display snapshot"
        );

        *lock.write().await = None;
    }

    /// WI#520 acceptance: user/thread isolation, cleared or expired gates, and
    /// non-approval gates never reach the history envelope.
    #[tokio::test]
    async fn history_approval_lookup_is_isolated_cleared_and_approval_only() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let alice_thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let sibling = save_waiting_thread(&store, state.default_project_id, "alice").await;

        // Both gates share one conversation: a per-thread history envelope must
        // still never surface the sibling thread's gate.
        let conversation_id = lunarwing_engine::ConversationId::new();
        let mut approval = sample_pending_gate(
            "alice",
            alice_thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        approval.conversation_id = conversation_id;
        let request_id = approval.request_id;
        state.pending_gates.insert(approval).await.unwrap();

        let mut auth = sample_pending_gate(
            "alice",
            sibling.id,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        auth.conversation_id = conversation_id;
        state.pending_gates.insert(auth).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        assert_eq!(
            get_engine_pending_approval("alice", alice_thread.id.0)
                .await
                .unwrap()
                .map(|view| view.request_id),
            Some(request_id.to_string())
        );
        assert!(
            get_engine_pending_approval("bob", alice_thread.id.0)
                .await
                .unwrap()
                .is_none(),
            "another user must never see this approval in their history"
        );
        assert!(
            get_engine_pending_approval("alice", sibling.id.0)
                .await
                .unwrap()
                .is_none(),
            "an authentication gate is not an approvable tool approval"
        );
        assert!(
            get_engine_pending_approval("alice", uuid::Uuid::new_v4())
                .await
                .unwrap()
                .is_none(),
            "an unrelated thread surfaces nothing"
        );

        // A gate cleared by approval or cancellation disappears from history.
        state_discard(lock, "alice", alice_thread.id).await;
        assert!(
            get_engine_pending_approval("alice", alice_thread.id.0)
                .await
                .unwrap()
                .is_none(),
            "a resolved gate must not reappear in history"
        );

        *lock.write().await = None;
    }

    /// WI#520: an expired gate and a gate whose thread already terminated are
    /// not offered to history as approvable.
    #[tokio::test]
    async fn history_approval_lookup_skips_expired_and_dead_thread_gates() {
        use chrono::Duration;

        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let live_thread = save_waiting_thread(&store, state.default_project_id, "alice").await;

        let mut expired = sample_pending_gate(
            "alice",
            live_thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        expired.expires_at = chrono::Utc::now() - Duration::seconds(1);
        state.pending_gates.insert(expired).await.unwrap();

        let mut terminal = save_waiting_thread(&store, state.default_project_id, "alice").await;
        terminal
            .transition_to(lunarwing_engine::ThreadState::Failed, None)
            .unwrap();
        store.save_thread(&terminal).await.unwrap();
        let dead_gate = sample_pending_gate(
            "alice",
            terminal.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        state.pending_gates.insert(dead_gate).await.unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        assert!(
            get_engine_pending_approval("alice", live_thread.id.0)
                .await
                .unwrap()
                .is_none(),
            "an expired gate cannot be approved and must not be advertised"
        );
        assert!(
            get_engine_pending_approval("alice", terminal.id.0)
                .await
                .unwrap()
                .is_none(),
            "a gate parked on a terminal thread must not be advertised"
        );

        *lock.write().await = None;
    }

    /// Discard a thread's gate the way a resolution does, so the history
    /// lookup sees the same store the approval endpoint would.
    async fn state_discard(
        lock: &RwLock<Option<EngineState>>,
        user_id: &str,
        thread_id: lunarwing_engine::ThreadId,
    ) {
        let guard = lock.read().await;
        let state = guard.as_ref().expect("engine state installed");
        let key = crate::gate::pending::PendingGateKey {
            user_id: user_id.to_string(),
            thread_id,
        };
        state.pending_gates.discard(&key).await.unwrap();
    }

    /// Work item #108 regression: an expired gate must resume the paused
    /// thread with an injected expiry result and deliver the wrap-up reply to
    /// the gate's source channel — not silently fail the thread.
    #[tokio::test]
    async fn expired_gate_resumes_waiting_thread_and_delivers_reply() {
        use crate::testing::RecordingBroadcastChannel;
        use futures::StreamExt;

        let store = Arc::new(TestStore::new());
        let gates = Arc::new(crate::gate::store::PendingGateStore::in_memory());
        let mut state = make_expected_test_state(store.clone());
        state.pending_gates = Arc::clone(&gates);
        let sse = Arc::new(SseManager::new());
        let mut sse_events = sse
            .subscribe_raw(Some("alice".to_string()))
            .expect("SSE subscription should be available");
        state.sse = Some(sse);

        let channels = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (recorder, broadcasts) = RecordingBroadcastChannel::new("web");
        channels.add(Box::new(recorder)).await;
        let hooks = Arc::new(crate::hooks::HookRegistry::default());

        let conv_id = state
            .conversation_manager
            .get_or_create_conversation("web:scope-108", "alice")
            .await
            .unwrap();
        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;

        let mut gate = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        gate.conversation_id = conv_id;
        gate.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        gates.insert(gate).await.unwrap();
        let expired = gates.drain_expired().await;
        assert_eq!(expired.len(), 1);

        handle_expired_gates(&state, &channels, &hooks, &expired).await;
        // Drive the watcher body directly: the spawned watcher reads the
        // global engine state, which unit tests do not install.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            await_expired_gate_resume_outcome(
                &state,
                &channels,
                &hooks,
                &expired[0],
                thread.created_at,
            ),
        )
        .await
        .expect("resumed thread should reach a terminal outcome promptly");

        // The thread resumed and finished instead of being failed.
        let saved = store.load_thread(thread.id).await.unwrap().unwrap();
        assert_eq!(saved.state, lunarwing_engine::ThreadState::Done);
        assert!(
            saved
                .messages
                .iter()
                .any(|message| message.content.contains("request for this action expired")),
            "expiry action result should be injected into the transcript"
        );

        // The wrap-up reply (NoopLlm says "done") reached the source channel.
        let delivered = broadcasts.lock().await;
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, "alice");
        assert_eq!(delivered[0].1.content, "done");
        drop(delivered);

        // The reply is recorded on the engine conversation.
        let conversation = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .unwrap();
        assert!(
            conversation
                .entries
                .iter()
                .any(|entry| entry.content == "done")
        );

        // The gateway saw the gate clear, then the reply.
        let first = tokio::time::timeout(std::time::Duration::from_secs(1), sse_events.next())
            .await
            .expect("GateResolved should be broadcast")
            .expect("SSE stream should remain open");
        assert!(matches!(
            first,
            crate::channels::web::types::SseEvent::GateResolved {
                ref resolution,
                ..
            } if resolution == "expired"
        ));
        let second = tokio::time::timeout(std::time::Duration::from_secs(1), sse_events.next())
            .await
            .expect("Response should be broadcast")
            .expect("SSE stream should remain open");
        assert!(matches!(
            second,
            crate::channels::web::types::SseEvent::Response { ref content, .. } if content == "done"
        ));
    }

    /// When the paused thread cannot be resumed, expiry still fails closed —
    /// and the real gateway channel must route the reply to the gate's thread.
    #[tokio::test]
    async fn expired_gateway_gate_resume_failure_notifies_owning_thread() {
        use crate::channels::web::{GatewayChannel, types::SseEvent};
        use futures::StreamExt;

        let store = Arc::new(TestStore::new());
        let gates = Arc::new(crate::gate::store::PendingGateStore::in_memory());
        let mut state = make_expected_test_state(store.clone());
        state.pending_gates = Arc::clone(&gates);

        let gateway = GatewayChannel::new(
            crate::config::GatewayConfig {
                host: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("test-token".into()),
                mascot_enabled: false,
                ws_ping_interval_secs: 30,
                ws_idle_timeout_secs: 120,
            },
            "alice".into(),
        );
        let mut gateway_events = gateway
            .state()
            .sse
            .subscribe_raw(Some("alice".into()))
            .expect("gateway SSE subscription should be available");
        let channels = std::sync::Arc::new(crate::channels::ChannelManager::new());
        channels.add(Box::new(gateway)).await;
        let hooks = Arc::new(crate::hooks::HookRegistry::default());

        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let mut gate = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        gate.source_channel = "gateway".into();
        gate.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        gates.insert(gate).await.unwrap();
        let expired = gates.drain_expired().await;
        assert_eq!(expired.len(), 1);

        // The resume's thread save fails; the fallback finalization's save
        // succeeds (the flag is one-shot). No separate SSE fallback is installed,
        // so only a correctly routed gateway broadcast can satisfy this test.
        store.fail_next_thread_save.store(true, Ordering::SeqCst);
        handle_expired_gates(&state, &channels, &hooks, &expired).await;

        let saved = store.load_thread(thread.id).await.unwrap().unwrap();
        assert_eq!(saved.state, lunarwing_engine::ThreadState::Failed);
        let delivered =
            tokio::time::timeout(std::time::Duration::from_secs(1), gateway_events.next())
                .await
                .expect("expiry reply should reach the gateway")
                .expect("gateway SSE stream should remain open");
        assert!(matches!(
            delivered,
            SseEvent::Response {
                content,
                thread_id,
                ..
            } if content.contains("could not be resumed") && thread_id == thread.id.to_string()
        ));
    }

    /// Work item #300 regression: when the wrap-up after an expiry resume
    /// re-pauses on another gate, the watcher ends the turn — and a pending
    /// gate armed for that thread must be discarded with it, not left as an
    /// orphan for boot reconcile or the expiry sweep.
    #[tokio::test]
    async fn expired_gate_regated_wrap_up_discards_rearmed_gate() {
        use crate::testing::RecordingBroadcastChannel;

        // LLM whose wrap-up requests another gated tool instead of finishing.
        struct RegateLlm;
        #[async_trait::async_trait]
        impl lunarwing_engine::LlmBackend for RegateLlm {
            async fn complete(
                &self,
                _: &[lunarwing_engine::ThreadMessage],
                _: &[lunarwing_engine::ActionDef],
                _: &lunarwing_engine::LlmCallConfig,
            ) -> Result<lunarwing_engine::LlmOutput, lunarwing_engine::EngineError> {
                Ok(lunarwing_engine::LlmOutput {
                    response: lunarwing_engine::LlmResponse::ActionCalls {
                        calls: vec![lunarwing_engine::ActionCall {
                            id: "call-regate".into(),
                            action_name: "regated_tool".into(),
                            parameters: serde_json::json!({}),
                        }],
                        content: None,
                    },
                    usage: lunarwing_engine::TokenUsage::default(),
                    finish_reason: "tool_calls".into(),
                })
            }
            fn model_name(&self) -> &str {
                "regate"
            }
        }

        // Tool that always prompts for approval, so the wrap-up call pauses.
        struct RegatedTool;
        #[async_trait::async_trait]
        impl crate::tools::Tool for RegatedTool {
            fn name(&self) -> &str {
                "regated_tool"
            }
            fn description(&self) -> &str {
                "test tool that always requires approval"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                _: serde_json::Value,
                _: &crate::context::JobContext,
            ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
                unreachable!("a gated tool must never execute in this test")
            }
            fn requires_approval(
                &self,
                _: &serde_json::Value,
            ) -> crate::tools::ApprovalRequirement {
                crate::tools::ApprovalRequirement::UnlessAutoApproved
            }
        }

        let store = Arc::new(TestStore::new());
        let gates = Arc::new(crate::gate::store::PendingGateStore::in_memory());
        let mut state = make_expected_test_state(store.clone());
        state.pending_gates = Arc::clone(&gates);

        // Rebuild the thread manager around the regate LLM and a real effect
        // adapter whose registry holds the approval-gated tool.
        let tools = Arc::new(crate::tools::ToolRegistry::new());
        tools.register_sync(Arc::new(RegatedTool));
        let effects = Arc::new(EffectBridgeAdapter::new(
            tools,
            Arc::new(lunarwing_safety::SafetyLayer::new(
                &lunarwing_safety::SafetyConfig {
                    max_output_length: 10_000,
                    injection_check_enabled: false,
                },
            )),
            Arc::new(crate::hooks::HookRegistry::default()),
        ));
        let thread_manager = Arc::new(ThreadManager::new(
            Arc::new(RegateLlm),
            effects,
            store.clone(),
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        ));
        state.conversation_manager = Arc::new(ConversationManager::new(
            Arc::clone(&thread_manager),
            store.clone(),
        ));
        state.thread_manager = thread_manager;

        let channels = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (recorder, broadcasts) = RecordingBroadcastChannel::new("web");
        channels.add(Box::new(recorder)).await;
        let hooks = Arc::new(crate::hooks::HookRegistry::default());

        let conv_id = state
            .conversation_manager
            .get_or_create_conversation("web:scope-300", "alice")
            .await
            .unwrap();
        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;

        let mut gate = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        gate.conversation_id = conv_id;
        gate.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        gates.insert(gate).await.unwrap();
        let expired = gates.drain_expired().await;
        assert_eq!(expired.len(), 1);

        handle_expired_gates(&state, &channels, &hooks, &expired).await;

        // The resumed wrap-up must really re-pause on the gated tool.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let saved = store.load_thread(thread.id).await.unwrap().unwrap();
            if saved.state == lunarwing_engine::ThreadState::Waiting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "resumed wrap-up never re-paused on the gated tool"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        // Arm a fresh gate for the re-paused thread — the WI#300 orphan.
        gates
            .insert(sample_pending_gate(
                "alice",
                thread.id,
                lunarwing_engine::ResumeKind::Approval {
                    allow_always: false,
                },
            ))
            .await
            .unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            await_expired_gate_resume_outcome(
                &state,
                &channels,
                &hooks,
                &expired[0],
                thread.created_at,
            ),
        )
        .await
        .expect("re-gated wrap-up should reach the watcher finalize promptly");

        // The re-armed gate is gone — not left for boot reconcile or the sweep.
        assert!(gates.list_for_user("alice").await.is_empty());

        // The stopped wrap-up is not a successful completion (WI#302), and
        // the channel was told why.
        let saved = store.load_thread(thread.id).await.unwrap().unwrap();
        assert_eq!(saved.state, lunarwing_engine::ThreadState::Failed);
        let delivered = broadcasts.lock().await;
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, "alice");
        assert!(
            delivered[0]
                .1
                .content
                .contains("requested another approval")
        );
        assert!(delivered[0].1.content.contains("regated_tool"));
    }

    #[tokio::test]
    async fn expired_gate_sweep_does_not_fail_unrelated_waiting_thread() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());
        let gates = crate::gate::store::PendingGateStore::in_memory();
        let project_id = lunarwing_engine::ProjectId::new();
        let mut expired_thread = lunarwing_engine::Thread::new(
            "expired",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            ThreadConfig::default(),
        );
        let mut unrelated_thread = lunarwing_engine::Thread::new(
            "unrelated",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            ThreadConfig::default(),
        );
        for thread in [&mut expired_thread, &mut unrelated_thread] {
            thread
                .transition_to(lunarwing_engine::ThreadState::Running, None)
                .unwrap();
            thread
                .transition_to(lunarwing_engine::ThreadState::Waiting, None)
                .unwrap();
            store.save_thread(thread).await.unwrap();
        }
        let mut expired_gate = sample_pending_gate(
            "alice",
            expired_thread.id,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        expired_gate.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        gates.insert(expired_gate).await.unwrap();
        gates
            .insert(sample_pending_gate(
                "alice",
                unrelated_thread.id,
                lunarwing_engine::ResumeKind::Approval {
                    allow_always: false,
                },
            ))
            .await
            .unwrap();

        let expired = gates.drain_expired().await;
        let channels = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let hooks = Arc::new(crate::hooks::HookRegistry::default());
        handle_expired_gates(&state, &channels, &hooks, &expired).await;

        assert_eq!(
            store
                .load_thread(unrelated_thread.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            lunarwing_engine::ThreadState::Waiting
        );
        assert!(
            gates
                .peek(&PendingGateKey {
                    user_id: unrelated_thread.user_id.clone(),
                    thread_id: unrelated_thread.id,
                })
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn expired_gate_sweep_does_not_fail_thread_with_replacement_gate() {
        let store = Arc::new(TestStore::new());
        let gates = Arc::new(crate::gate::store::PendingGateStore::in_memory());
        let mut thread = lunarwing_engine::Thread::new(
            "replaced",
            lunarwing_engine::ThreadType::Foreground,
            lunarwing_engine::ProjectId::new(),
            "alice",
            ThreadConfig::default(),
        );
        thread
            .transition_to(lunarwing_engine::ThreadState::Running, None)
            .unwrap();
        thread
            .transition_to(lunarwing_engine::ThreadState::Waiting, None)
            .unwrap();
        store.save_thread(&thread).await.unwrap();

        let mut expired_gate = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        expired_gate.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        gates.insert(expired_gate).await.unwrap();
        let expired = gates.drain_expired().await;

        store.block_next_thread_load.store(true, Ordering::SeqCst);
        let mut state = make_expected_test_state(store.clone());
        state.pending_gates = Arc::clone(&gates);
        let sweep = tokio::spawn(async move {
            let channels = std::sync::Arc::new(crate::channels::ChannelManager::new());
            let hooks = Arc::new(crate::hooks::HookRegistry::default());
            handle_expired_gates(&state, &channels, &hooks, &expired).await;
        });
        store.thread_load_started.notified().await;
        let replacement = sample_pending_gate(
            "alice",
            thread.id,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let replacement_id = replacement.request_id;
        gates.insert(replacement).await.unwrap();
        store.continue_thread_load.notify_one();
        sweep.await.unwrap();

        assert_eq!(
            store.load_thread(thread.id).await.unwrap().unwrap().state,
            lunarwing_engine::ThreadState::Waiting
        );
        assert_eq!(
            gates
                .peek(&PendingGateKey {
                    user_id: "alice".into(),
                    thread_id: thread.id,
                })
                .await
                .unwrap()
                .request_id,
            replacement_id.to_string()
        );
    }

    #[tokio::test]
    async fn resolve_pending_gate_detects_ambiguity_without_thread_hint() {
        let store = crate::gate::store::PendingGateStore::in_memory();
        store
            .insert(sample_pending_gate(
                "alice",
                lunarwing_engine::ThreadId::new(),
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();
        store
            .insert(sample_pending_gate(
                "alice",
                lunarwing_engine::ThreadId::new(),
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();

        let resolved = resolve_pending_gate_for_user(&store, "alice", None).await;
        assert!(matches!(resolved, PendingGateResolution::Ambiguous));
    }

    #[tokio::test]
    async fn resolve_pending_gate_filters_by_kind() {
        let store = crate::gate::store::PendingGateStore::in_memory();
        let thread_id = lunarwing_engine::ThreadId::new();
        store
            .insert(sample_pending_gate(
                "alice",
                thread_id,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "github".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        let resolved =
            resolve_pending_gate_for_user(&store, "alice", Some(&thread_id.to_string())).await;

        let PendingGateResolution::Resolved(gate) = resolved else {
            panic!("expected an auth gate");
        };
        assert!(matches!(
            gate.resume_kind,
            lunarwing_engine::ResumeKind::Authentication { .. }
        ));
    }

    // ── mission history by name (WI#265) ────────────────────────

    /// Seed a mission with recorded fires and persist its threads.
    ///
    /// `assistant_text` becomes the final assistant message of every run, so
    /// tests can exercise summary rendering (including multilingual text that
    /// would panic a byte-index truncate).
    async fn seed_mission_with_runs(
        store: &TestStore,
        project_id: lunarwing_engine::ProjectId,
        user_id: &str,
        name: &str,
        assistant_text: &str,
    ) -> lunarwing_engine::MissionId {
        let mut mission = lunarwing_engine::Mission::new(
            project_id,
            user_id,
            name,
            "test goal",
            lunarwing_engine::MissionCadence::Manual,
        );
        for index in 0..2 {
            let mut thread = lunarwing_engine::Thread::new(
                format!("{name} run {index}"),
                lunarwing_engine::ThreadType::Mission,
                project_id,
                user_id,
                lunarwing_engine::ThreadConfig::default(),
            );
            thread.add_message(lunarwing_engine::ThreadMessage::assistant(format!(
                "{assistant_text} {index}"
            )));
            store.save_thread(&thread).await.unwrap();
            mission.record_thread(thread.id);
        }
        let id = mission.id;
        store.save_mission(&mission).await.unwrap();
        id
    }

    /// Install a fresh engine state (or clear it) under the global test lock.
    async fn install_test_engine_state(state: Option<EngineState>) {
        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = None;
        *lock.write().await = state;
    }

    async fn assert_oldest_default_at_every_call_site(
        store: &Arc<dyn Store>,
        fallback: lunarwing_engine::ProjectId,
        expected: lunarwing_engine::ProjectId,
    ) {
        let routed = resolve_user_project(store, "bob", fallback)
            .await
            .expect("resolve routing project");
        assert_eq!(
            routed, expected,
            "routing must use the oldest default, not map order"
        );

        let listed = resolve_user_project_readonly(store, "bob", fallback).await;
        assert_eq!(
            listed, expected,
            "mission listing must use the same oldest default"
        );

        let boot = resolve_owner_default_project(store, "bob")
            .await
            .expect("resolve owner project");
        assert_eq!(
            boot, expected,
            "engine initialization must use the same oldest default"
        );
    }

    /// Every default-project call site must make the same deterministic pick
    /// (WI#321 NY-20/OA-7), whatever order the store returns its listing in.
    #[tokio::test]
    async fn default_project_resolution_picks_the_oldest_at_every_call_site() {
        let store = Arc::new(TestStore::new());
        let mut oldest = Project::new("bob", "default", "oldest");
        oldest.created_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut newest = Project::new("bob", "default", "newest");
        newest.created_at = chrono::Utc::now();
        // An older non-default project must never be mistaken for the default.
        let mut other = Project::new("bob", "research", "not a default");
        other.created_at = chrono::Utc::now() - chrono::Duration::hours(3);
        store.save_project(&other).await.expect("save other");
        store.save_project(&oldest).await.expect("save oldest");
        store.save_project(&newest).await.expect("save newest");

        let store_dyn: Arc<dyn Store> = store;
        let fallback = Project::new("alice", "default", "engine default").id;
        for _ in 0..3 {
            assert_oldest_default_at_every_call_site(&store_dyn, fallback, oldest.id).await;
        }

        // `TestStore` lists from a `HashMap`, so a first-match `.find()` mutant
        // picks the oldest only by luck. Rebuild the store — and with it the
        // map's iteration order — enough times that surviving is not credible.
        for _ in 0..20 {
            let shuffled = Arc::new(TestStore::new());
            shuffled.save_project(&other).await.expect("save other");
            shuffled.save_project(&oldest).await.expect("save oldest");
            shuffled.save_project(&newest).await.expect("save newest");
            let shuffled_dyn: Arc<dyn Store> = shuffled;
            assert_oldest_default_at_every_call_site(&shuffled_dyn, fallback, oldest.id).await;
        }
    }

    /// WI#490: the id a user's `"default"` project is created with depends only
    /// on the owner, so the unlocked check-then-create is idempotent instead of
    /// minting a second `"default"` project per racer.
    #[test]
    fn default_project_ids_are_deterministic_per_user() {
        assert_eq!(default_project_id("bob"), default_project_id("bob"));
        assert_ne!(default_project_id("bob"), default_project_id("carol"));

        let created = new_default_project("bob", "Default project");
        assert_eq!(created.id, default_project_id("bob"));
        assert_eq!(created.name, "default");
        assert_eq!(created.user_id, "bob");
    }

    /// WI#490: concurrent first messages, and a boot racing them, must leave
    /// exactly one `"default"` project for the user — the split the issue
    /// describes attached missions and conversations to whichever duplicate a
    /// resolution happened to pick.
    ///
    /// `yield_on_project_save` widens the window so a pre-fix build reliably
    /// fails here: every racer lists (empty) before any racer persists.
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_default_project_creation_leaves_one_project() {
        let store = Arc::new(TestStore::new());
        store.yield_on_project_save.store(true, Ordering::SeqCst);
        let store_dyn: Arc<dyn Store> = store.clone();
        let fallback = Project::new("alice", "default", "engine default").id;

        let mut handles = Vec::new();
        for _ in 0..16 {
            let store = store_dyn.clone();
            handles.push(tokio::spawn(async move {
                let routed = resolve_user_project(&store, "bob", fallback)
                    .await
                    .expect("resolve routing project");
                let boot = resolve_owner_default_project(&store, "bob")
                    .await
                    .expect("resolve owner project");
                (routed, boot)
            }));
        }

        let mut resolved = HashSet::new();
        for handle in handles {
            let (routed, boot) = handle.await.expect("join project resolution");
            assert_eq!(routed, boot, "boot and message paths must agree");
            resolved.insert(routed);
        }
        assert_eq!(resolved.len(), 1, "every racer must resolve one project");

        let defaults: Vec<Project> = store
            .projects
            .read()
            .await
            .values()
            .filter(|project| project.user_id == "bob" && project.name == "default")
            .cloned()
            .collect();
        assert_eq!(
            defaults.len(),
            1,
            "exactly one default project may persist per user"
        );
        assert_eq!(defaults[0].id, default_project_id("bob"));
    }

    #[tokio::test]
    async fn mission_history_by_name_renders_recent_fires() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let project = lunarwing_engine::ProjectId::new();
        let id = seed_mission_with_runs(
            &store,
            project,
            "alice",
            "conversation-insights",
            "run done",
        )
        .await;
        let mut mission = store.load_mission(id).await.unwrap().unwrap();
        mission.metadata = serde_json::json!({
            "fire_settlements": {
                (mission.thread_history[0].0.to_string()): {
                    "terminal": "failed_model", "retry_scheduled": false,
                    "attempts_spent": 3, "max_retries": 3,
                    "channels_configured": false, "notice_enqueued": false,
                    "settled_at": "2027-01-01T15:19:00Z"
                }
            }
        });
        store.save_mission(&mission).await.unwrap();

        let mut state = make_expected_test_state(store.clone());
        state.default_project_id = project;
        install_test_engine_state(Some(state)).await;

        let history = get_engine_mission_history_by_name("conversation-insights", "alice", 10)
            .await
            .expect("query must not error")
            .expect("mission must resolve by name");

        assert_eq!(history.info.name, "conversation-insights");
        assert_eq!(history.info.thread_count, 2);
        assert_eq!(history.runs.len(), 2);
        assert!(history.runs[0].settlement.is_none());
        let settlement = history.runs[1].settlement.as_ref().unwrap();
        assert_eq!(settlement.attempts_spent, Some(3));
        assert!(!settlement.notice_enqueued);
        assert!(history.runs.iter().all(|run| {
            run.result_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("run"))
        }));

        install_test_engine_state(None).await;
    }

    #[tokio::test]
    async fn mission_history_by_name_finds_foreign_project_mission_for_owner() {
        // Multi-tenant fallback: the mission lives outside the default
        // project, so only the global scan finds it.
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let tenant_project = lunarwing_engine::ProjectId::new();
        seed_mission_with_runs(
            &store,
            tenant_project,
            "bob",
            "self-improvement",
            "improved",
        )
        .await;

        let state = make_expected_test_state(store.clone());
        install_test_engine_state(Some(state)).await;

        let found = get_engine_mission_history_by_name("self-improvement", "bob", 10)
            .await
            .expect("query must not error")
            .expect("owner must see their own mission via the global scan");
        assert_eq!(found.info.thread_count, 2);

        let other_user = get_engine_mission_history_by_name("self-improvement", "mallory", 10)
            .await
            .expect("query must not error");
        assert!(
            other_user.is_none(),
            "a non-owner must not see another user's mission"
        );

        install_test_engine_state(None).await;
    }

    /// WI#278: a v1 thread's `routine_list` reports live Engine V2 missions
    /// read-only (the registry split used to hide them entirely), scoped like
    /// `mission_list` — the caller's own project, not only the engine
    /// default, so a non-owner's missions are not reported missing.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_routine_list_reports_engine_missions() {
        use crate::tools::Tool;
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let project = lunarwing_engine::ProjectId::new();
        seed_mission_with_runs(&store, project, "alice", "self-improvement", "improved").await;
        // A non-owner's missions live in their own "default" project
        // (resolve_user_project), never in the engine default project.
        let bob_project = lunarwing_engine::Project::new("bob", "default", "Default project");
        let bob_project_id = bob_project.id;
        store
            .save_project(&bob_project)
            .await
            .expect("save project");
        seed_mission_with_runs(&store, bob_project_id, "bob", "digest", "sent").await;
        assert_ne!(project, bob_project_id, "distinct projects");
        let mut state = make_expected_test_state(store.clone());
        state.default_project_id = project;
        install_test_engine_state(Some(state)).await;

        let (db, _temp) = crate::testing::test_db().await;
        let tool = crate::tools::builtin::routine::RoutineListTool::new(db);

        let alice = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("alice", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        assert_eq!(alice.result["count"], 0, "no v1 routines exist");
        let mission = &alice.result["engine_missions"]["missions"][0];
        assert_eq!(mission["name"], "self-improvement");
        assert_eq!(mission["kind"], "engine_mission");
        assert_eq!(mission["runs"], 2);

        // The caller's own project is scanned: bob sees his own mission even
        // though it lives outside the engine default project.
        let bob = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("bob", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        let bob_missions = &bob.result["engine_missions"]["missions"];
        assert_eq!(
            bob_missions.as_array().map(Vec::len),
            Some(1),
            "bob sees exactly his own mission: {}",
            bob.result
        );
        assert_eq!(bob_missions[0]["name"], "digest");
        assert_eq!(bob_missions[0]["runs"], 2);

        let mallory = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("mallory", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        assert!(
            mallory.result.get("engine_missions").is_none(),
            "another user's missions stay hidden: {}",
            mallory.result
        );

        install_test_engine_state(None).await;
    }

    /// WI#278 review K-1: the listing must not hide the shared learning
    /// missions from non-owner users. It unions the default project's
    /// own+shared missions with the caller's own project's own+shared
    /// missions, so bob sees the shared self-improvement mission AND his own;
    /// mallory (no project of her own) sees only the shared one; nobody sees
    /// alice's private mission.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_routine_list_unions_shared_default_and_own_engine_missions() {
        use crate::tools::Tool;
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let project = lunarwing_engine::ProjectId::new();
        // Shared learning mission in the engine default project, seeded the
        // way ensure_learning_missions seeds it.
        seed_mission_with_runs(
            &store,
            project,
            shared_owner_id(),
            "self-improvement",
            "improved",
        )
        .await;
        // A private mission in the default project belongs to its owner only.
        seed_mission_with_runs(&store, project, "alice", "alice-private", "ran").await;
        // Bob's own missions live in his own "default" project, never the
        // engine default.
        let bob_project = lunarwing_engine::Project::new("bob", "default", "Default project");
        let bob_project_id = bob_project.id;
        store
            .save_project(&bob_project)
            .await
            .expect("save project");
        seed_mission_with_runs(&store, bob_project_id, "bob", "digest", "sent").await;
        // Carol owns the engine default project itself (the fast path in
        // resolve_user_project_readonly): her own mission lives there too.
        let mut carol_project = lunarwing_engine::Project::new("carol", "default", "Default");
        carol_project.id = project;
        store
            .save_project(&carol_project)
            .await
            .expect("save project");
        seed_mission_with_runs(&store, project, "carol", "carol-daily", "done").await;
        let mut state = make_expected_test_state(store.clone());
        state.default_project_id = project;
        install_test_engine_state(Some(state)).await;

        let (db, _temp) = crate::testing::test_db().await;
        let tool = crate::tools::builtin::routine::RoutineListTool::new(db);
        let mission_names = |result: &serde_json::Value| -> Vec<String> {
            result["engine_missions"]["missions"]
                .as_array()
                .map(|missions| {
                    missions
                        .iter()
                        .filter_map(|mission| mission["name"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };

        let bob = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("bob", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        let bob_names = mission_names(&bob.result);
        assert_eq!(
            bob_names.len(),
            2,
            "bob sees the shared mission and his own, deduped: {bob_names:?}"
        );
        assert!(bob_names.iter().any(|name| name == "self-improvement"));
        assert!(bob_names.iter().any(|name| name == "digest"));
        assert!(
            !bob_names.iter().any(|name| name == "alice-private"),
            "alice's private mission stays hidden: {bob_names:?}"
        );

        let mallory = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("mallory", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        let mallory_names = mission_names(&mallory.result);
        assert_eq!(
            mallory_names,
            vec!["self-improvement".to_string()],
            "mallory sees only the shared mission: {mallory_names:?}"
        );

        // Carol's own project IS the engine default (owner fast path): one
        // listing, her own mission plus the shared one, no union pass.
        let carol = tool
            .execute(
                serde_json::json!({}),
                &crate::context::JobContext::with_user("carol", "list", "list routines"),
            )
            .await
            .expect("routine_list");
        let carol_names = mission_names(&carol.result);
        assert_eq!(
            carol_names.len(),
            2,
            "carol sees her own plus the shared mission, deduped: {carol_names:?}"
        );
        assert!(carol_names.iter().any(|name| name == "carol-daily"));
        assert!(carol_names.iter().any(|name| name == "self-improvement"));
        assert!(
            !carol_names.iter().any(|name| name == "alice-private"),
            "the default project's other private missions stay hidden: {carol_names:?}"
        );

        install_test_engine_state(None).await;
    }

    #[tokio::test]
    async fn mission_history_by_name_returns_none_when_engine_uninitialized() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        install_test_engine_state(None).await;

        let history = get_engine_mission_history_by_name("anything", "alice", 10)
            .await
            .expect("query must not error");
        assert!(history.is_none());
    }

    #[test]
    fn mission_run_summary_truncation_is_char_safe_for_multilingual_text() {
        // WI#265 review: byte-index `String::truncate(200)` panics when the
        // 200th byte lands inside a multi-byte code point. Both shapes below
        // crossed that boundary; summaries must instead cut on chars.
        let wide = "界".repeat(300);
        let summary = truncate_summary_chars(&wide, SUMMARY_CHAR_LIMIT);
        assert_eq!(summary.chars().count(), SUMMARY_CHAR_LIMIT);
        assert!(summary.chars().all(|c| c == '界'));

        // 199 ASCII characters followed by a two-byte 'é': byte 200 is the
        // first half of the code point in the naive scheme.
        let boundary = format!("{}é", "a".repeat(199));
        let summary = truncate_summary_chars(&boundary, SUMMARY_CHAR_LIMIT);
        assert_eq!(summary.chars().count(), SUMMARY_CHAR_LIMIT);
        assert_eq!(summary.chars().last(), Some('é'));

        // Emoji (4-byte code points) and short strings pass through intact.
        let emoji = "💡".repeat(300);
        let summary = truncate_summary_chars(&emoji, SUMMARY_CHAR_LIMIT);
        assert_eq!(summary.chars().count(), SUMMARY_CHAR_LIMIT);
        assert!(summary.chars().all(|c| c == '💡'));
        assert_eq!(truncate_summary_chars("short", SUMMARY_CHAR_LIMIT), "short");
    }

    #[tokio::test]
    async fn clear_engine_pending_auth_scopes_to_thread_when_hint_provided() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let thread_a = lunarwing_engine::ThreadId::new();
        let thread_b = lunarwing_engine::ThreadId::new();

        state
            .pending_gates
            .insert(sample_pending_gate(
                "alice",
                thread_a,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "github_token".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();
        state
            .pending_gates
            .insert(sample_pending_gate(
                "alice",
                thread_b,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "linear_token".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = None;
        *lock.write().await = Some(state);

        clear_engine_pending_auth("alice", Some(&thread_a.to_string())).await;

        let guard = lock.read().await;
        let state = guard.as_ref().unwrap();
        let remaining = state.pending_gates.list_for_user("alice").await;
        assert_eq!(remaining.len(), 1);
        assert!(remaining.iter().any(|gate| gate.thread_id == thread_b));
        drop(guard);
        *lock.write().await = None;
    }

    #[tokio::test]
    async fn pending_gates_http_recovery_is_authenticated_scoped_and_redacted() {
        use crate::channels::web::auth::{CombinedAuthState, MultiAuthState, auth_middleware};
        use axum::{
            Router,
            body::{Body, to_bytes},
            http::{Request, StatusCode},
            middleware,
            routing::get,
        };
        use tower::ServiceExt;

        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());
        let kind = lunarwing_engine::ResumeKind::Approval {
            allow_always: false,
        };
        // WI#332: only gates whose owning thread is still Waiting are listed,
        // so the listed gates need real waiting threads behind them.
        let alice_thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let mut alice = sample_pending_gate("alice", alice_thread.id, kind.clone());
        alice.parameters = serde_json::json!({"token":"must-not-leak"});
        alice.display_parameters = Some(serde_json::json!({"token":"[REDACTED]"}));
        let request_id = alice.request_id;
        state.pending_gates.insert(alice).await.unwrap();
        let bob_thread = save_waiting_thread(&store, state.default_project_id, "bob").await;
        state
            .pending_gates
            .insert(sample_pending_gate("bob", bob_thread.id, kind.clone()))
            .await
            .unwrap();
        let mut expired = sample_pending_gate("alice", lunarwing_engine::ThreadId::new(), kind);
        expired.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        state.pending_gates.insert(expired).await.unwrap();
        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);
        let auth: CombinedAuthState =
            MultiAuthState::single("test-token".into(), "alice".into()).into();
        let app = Router::new()
            .route(
                "/api/chat/pending-gates",
                get(crate::channels::web::server::chat_pending_gates_handler),
            )
            .route_layer(middleware::from_fn_with_state(auth, auth_middleware));
        for uri in [
            "/api/chat/pending-gates",
            "/api/chat/pending-gates?token=test-token",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/chat/pending-gates?user_id=bob")
                    .header("Authorization", "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["gates"].as_array().unwrap().len(), 1);
        assert_eq!(json["gates"][0]["request_id"], request_id.to_string());
        assert!(!String::from_utf8_lossy(&body).contains("must-not-leak"));
        assert!(String::from_utf8_lossy(&body).contains("[REDACTED]"));
        *lock.write().await = None;
    }

    #[tokio::test]
    async fn auth_thread_fallback_preserves_user_channel_and_ambiguity_checks() {
        let state = make_expected_test_state(Arc::new(TestStore::new()));
        let gate = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        let tid = gate.thread_id;
        let source = gate.source_channel.clone();
        state.pending_gates.insert(gate).await.unwrap();
        let message = IncomingMessage::new(&source, "alice", "credential")
            .with_conversation_scope(tid.to_string());
        assert!(matches!(
            matching_engine_auth_gate(&state, &message).await,
            PendingGateResolution::Resolved(_)
        ));
        let mut wrong = message.clone();
        wrong.user_id = "bob".into();
        assert!(matches!(
            matching_engine_auth_gate(&state, &wrong).await,
            PendingGateResolution::None
        ));
        wrong = message.clone();
        wrong.channel = "untrusted-channel".into();
        assert!(matches!(
            matching_engine_auth_gate(&state, &wrong).await,
            PendingGateResolution::None
        ));
        let conv = state
            .conversation_manager
            .get_or_create_conversation(&engine_conversation_key(&message), "alice")
            .await
            .unwrap();
        let mut other = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "other".into(),
                instructions: "token".into(),
                auth_url: None,
            },
        );
        other.conversation_id = conv;
        state.pending_gates.insert(other).await.unwrap();
        assert!(matches!(
            matching_engine_auth_gate(&state, &message).await,
            PendingGateResolution::Ambiguous
        ));
    }

    #[tokio::test]
    async fn clear_engine_pending_auth_without_hint_clears_all_auth_gates() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let thread_a = lunarwing_engine::ThreadId::new();
        let thread_b = lunarwing_engine::ThreadId::new();

        state
            .pending_gates
            .insert(sample_pending_gate(
                "alice",
                thread_a,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "github_token".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();
        state
            .pending_gates
            .insert(sample_pending_gate(
                "alice",
                thread_b,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "linear_token".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = None;
        *lock.write().await = Some(state);

        clear_engine_pending_auth("alice", None).await;

        let guard = lock.read().await;
        let state = guard.as_ref().unwrap();
        assert!(state.pending_gates.list_for_user("alice").await.is_empty());
        drop(guard);
        *lock.write().await = None;
    }

    // ── /expected command tests ─────────────────────────────────

    /// Build a minimal EngineState backed by a TestStore for /expected tests.
    pub(super) fn make_expected_test_state(store: Arc<TestStore>) -> EngineState {
        use lunarwing_engine::{
            CapabilityRegistry, ConversationManager, LeaseManager, PolicyEngine, ThreadManager,
        };

        // Minimal mocks — /expected doesn't execute threads, just reads state
        struct NoopLlm;
        #[async_trait::async_trait]
        impl lunarwing_engine::LlmBackend for NoopLlm {
            async fn complete(
                &self,
                _: &[lunarwing_engine::ThreadMessage],
                _: &[lunarwing_engine::ActionDef],
                _: &lunarwing_engine::LlmCallConfig,
            ) -> Result<lunarwing_engine::LlmOutput, lunarwing_engine::EngineError> {
                Ok(lunarwing_engine::LlmOutput {
                    response: lunarwing_engine::LlmResponse::Text("done".into()),
                    usage: lunarwing_engine::TokenUsage::default(),
                    finish_reason: "stop".to_string(),
                })
            }
            fn model_name(&self) -> &str {
                "noop"
            }
        }

        struct NoopEffects;
        #[async_trait::async_trait]
        impl lunarwing_engine::EffectExecutor for NoopEffects {
            async fn execute_action(
                &self,
                _: &str,
                _: serde_json::Value,
                _: &lunarwing_engine::CapabilityLease,
                _: &lunarwing_engine::ThreadExecutionContext,
            ) -> Result<lunarwing_engine::ActionResult, lunarwing_engine::EngineError> {
                unreachable!()
            }
            async fn available_actions(
                &self,
                _: &[lunarwing_engine::CapabilityLease],
            ) -> Result<Vec<lunarwing_engine::ActionDef>, lunarwing_engine::EngineError>
            {
                Ok(vec![])
            }
        }

        let store_dyn: Arc<dyn Store> = store;
        let effect_adapter = Arc::new(EffectBridgeAdapter::new(
            Arc::new(crate::tools::ToolRegistry::new()),
            Arc::new(lunarwing_safety::SafetyLayer::new(
                &lunarwing_safety::SafetyConfig {
                    max_output_length: 10_000,
                    injection_check_enabled: false,
                },
            )),
            Arc::new(crate::hooks::HookRegistry::default()),
        ));

        let tm = Arc::new(ThreadManager::new(
            Arc::new(NoopLlm),
            Arc::new(NoopEffects),
            store_dyn.clone(),
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        ));

        let cm = Arc::new(ConversationManager::new(Arc::clone(&tm), store_dyn.clone()));

        EngineState {
            thread_manager: tm,
            conversation_manager: cm,
            effect_adapter,
            store: store_dyn,
            default_project_id: lunarwing_engine::ProjectId::new(),
            owner_user_id: "alice".to_string(),
            skill_catalog: lunarwing_skills::catalog::shared_catalog(),
            pending_gates: Arc::new(crate::gate::store::PendingGateStore::in_memory()),
            sse: None,
            db: None,
            secrets_store: None,
            auth_manager: None,
            pending_gate_expiry: DEFAULT_PENDING_GATE_EXPIRY,
        }
    }

    #[tokio::test]
    async fn live_thread_collision_has_an_actionable_channel_error() {
        struct BlockingLlm {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl lunarwing_engine::LlmBackend for BlockingLlm {
            async fn complete(
                &self,
                _: &[lunarwing_engine::ThreadMessage],
                _: &[lunarwing_engine::ActionDef],
                _: &lunarwing_engine::LlmCallConfig,
            ) -> Result<lunarwing_engine::LlmOutput, lunarwing_engine::EngineError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(lunarwing_engine::LlmOutput {
                    response: lunarwing_engine::LlmResponse::Text("FINAL(\"done\")".into()),
                    usage: lunarwing_engine::TokenUsage::default(),
                    finish_reason: "stop".to_string(),
                })
            }

            fn model_name(&self) -> &str {
                "blocking"
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let store = Arc::new(TestStore::new());
        let fixture = make_expected_test_state(store.clone());
        let manager = ThreadManager::new(
            Arc::new(BlockingLlm {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            fixture.effect_adapter.clone(),
            store,
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        );
        let project = lunarwing_engine::ProjectId::new();
        let id = lunarwing_engine::ThreadId::new();
        manager
            .spawn_thread_with_history(
                "first",
                lunarwing_engine::ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "alice",
                Vec::new(),
                Some(id),
                None,
            )
            .await
            .unwrap();
        let first_run = manager.thread_run_started_at(id).await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();

        let collision = manager
            .spawn_thread_with_history(
                "second",
                lunarwing_engine::ThreadType::Foreground,
                project,
                ThreadConfig::default(),
                None,
                "alice",
                Vec::new(),
                Some(id),
                None,
            )
            .await
            .unwrap_err();
        let error = engine_thread_err(collision);
        assert!(error.to_string().contains(&id.to_string()));
        assert_eq!(
            error.user_facing_message(),
            "The previous turn is still stopping. Please send your message again in a moment."
        );

        release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            manager.join_thread_for_run(id, first_run),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn serve_registry_responses(responses: Vec<(&'static str, Vec<u8>)>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind registry test server");
        let address = listener.local_addr().expect("registry test address");
        tokio::spawn(async move {
            for (content_type, body) in responses {
                let (mut socket, _) = listener.accept().await.expect("accept registry request");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket
                        .read(&mut buffer)
                        .await
                        .expect("read registry request");
                    assert!(read > 0, "registry request ended before headers");
                    request.extend_from_slice(&buffer[..read]);
                }
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("write registry response headers");
                socket
                    .write_all(&body)
                    .await
                    .expect("write registry response body");
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn b3_published_skill_manifest_round_trips_through_parser() {
        let meta = lunarwing_skills::v2::V2SkillMetadata {
            name: "publishable-skill".to_string(),
            description: "A publishable skill".to_string(),
            activation: lunarwing_skills::ActivationCriteria {
                keywords: vec!["publish".to_string()],
                ..Default::default()
            },
            ..serde_json::from_str("{}").unwrap()
        };

        let rendered = render_registry_skill_md(&meta, "1.2.3", "Follow these instructions.\n")
            .expect("render skill");
        let parsed = lunarwing_skills::parse_skill_md(&rendered).expect("parse rendered skill");

        assert_eq!(parsed.manifest.name, "publishable-skill");
        assert_eq!(parsed.manifest.version, "1.2.3");
        assert_eq!(parsed.manifest.description, "A publishable skill");
        assert_eq!(parsed.manifest.activation.keywords, vec!["publish"]);
        assert_eq!(parsed.prompt_content, "Follow these instructions.\n");
    }

    #[tokio::test]
    async fn b3_shared_skill_mutation_requires_instance_owner() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(Arc::clone(&store));
        let doc = lunarwing_engine::MemoryDoc::new(
            state.default_project_id,
            shared_owner_id(),
            lunarwing_engine::DocType::Skill,
            "skill:shared",
            "shared prompt",
        );
        let doc_id = doc.id;
        store.save_memory_doc(&doc).await.unwrap();

        assert!(
            resolve_owned_skill(&state, &doc_id.0.to_string(), "bob")
                .await
                .is_err()
        );
        assert_eq!(
            resolve_owned_skill(&state, &doc_id.0.to_string(), "alice")
                .await
                .unwrap(),
            doc_id
        );
    }

    #[tokio::test]
    async fn b3_registry_update_sweep_stages_valid_downloaded_content() {
        let resolve = br#"{"latestVersion":{"version":"2.0.0"}}"#.to_vec();
        let skill_md = b"---\nname: registry-skill\nversion: 2.0.0\ndescription: Updated\n---\n\nUpdated prompt.\n".to_vec();
        let registry_url = serve_registry_responses(vec![
            ("application/json", resolve),
            ("text/markdown", skill_md),
        ])
        .await;
        let catalog = lunarwing_skills::catalog::SkillCatalog::with_url(&registry_url);
        let project_id = lunarwing_engine::ProjectId::new();
        let store = Arc::new(TestStore::new());
        let meta = lunarwing_skills::v2::V2SkillMetadata {
            name: "registry-skill".to_string(),
            source: lunarwing_skills::v2::V2SkillSource::Migrated,
            trust: lunarwing_skills::SkillTrust::Installed,
            registry_url: Some(registry_url),
            registry_slug: Some("owner/registry-skill".to_string()),
            registry_version: Some("1.0.0".to_string()),
            registry_content_hash: Some(lunarwing_skills::v2::compute_content_hash("Old prompt.")),
            ..serde_json::from_str("{}").unwrap()
        };
        let mut doc = lunarwing_engine::MemoryDoc::new(
            project_id,
            "alice",
            lunarwing_engine::DocType::Skill,
            "skill:registry-skill",
            "Old prompt.",
        );
        let doc_id = doc.id;
        doc.metadata = serde_json::to_value(meta).unwrap();
        store.save_memory_doc(&doc).await.unwrap();
        let store_dyn: Arc<dyn Store> = store.clone();

        let staged = stage_registry_updates(store_dyn, &catalog, project_id, "alice")
            .await
            .unwrap();

        assert_eq!(staged, 1);
        let updated = store.load_memory_doc(doc_id).await.unwrap().unwrap();
        let meta: lunarwing_skills::v2::V2SkillMetadata =
            serde_json::from_value(updated.metadata).unwrap();
        let pending = meta.pending_update.expect("update proposal staged");
        assert_eq!(pending.registry_version_available, "2.0.0");
        assert_eq!(pending.registry_slug, "owner/registry-skill");
        assert_eq!(
            pending.new_content_hash,
            lunarwing_skills::v2::compute_content_hash("Updated prompt.\n")
        );
    }

    /// find_most_recent_thread returns the active thread when one exists.
    #[tokio::test]
    async fn find_recent_thread_returns_active() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let project_id = state.default_project_id;
        let mut thread = lunarwing_engine::Thread::new(
            "test goal",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.add_message(lunarwing_engine::ThreadMessage::user("hello"));
        thread.add_message(lunarwing_engine::ThreadMessage::assistant("hi there"));
        let tid = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mut conv = lunarwing_engine::ConversationSurface::new("web", "alice");
        conv.track_thread(tid);
        let conv_opt = Some(conv);

        let result = find_most_recent_thread(&state, &conv_opt, "alice").await;
        assert!(result.is_some(), "should find thread");
        assert_eq!(result.unwrap().id, tid);
    }

    /// find_most_recent_thread returns None for empty conversation.
    #[tokio::test]
    async fn find_recent_thread_empty_conv_returns_none() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);

        let conv = Some(lunarwing_engine::ConversationSurface::new("web", "alice"));
        let result = find_most_recent_thread(&state, &conv, "alice").await;
        assert!(result.is_none());
    }

    /// find_most_recent_thread filters by user_id (tenant isolation).
    #[tokio::test]
    async fn find_recent_thread_filters_by_user() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let project_id = state.default_project_id;
        let thread = lunarwing_engine::Thread::new(
            "bob's thread",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "bob", // owned by bob
            lunarwing_engine::ThreadConfig::default(),
        );
        let tid = thread.id;
        store.save_thread(&thread).await.unwrap();

        let mut conv = lunarwing_engine::ConversationSurface::new("web", "alice");
        conv.track_thread(tid);

        // Alice should NOT see Bob's thread
        let result = find_most_recent_thread(&state, &Some(conv), "alice").await;
        assert!(result.is_none(), "alice should not see bob's thread"); // safety: test-only
    }

    /// find_most_recent_thread falls back to entry-referenced threads
    /// when no active threads exist.
    #[tokio::test]
    async fn find_recent_thread_falls_back_to_entries() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store.clone());

        let project_id = state.default_project_id;
        let mut thread = lunarwing_engine::Thread::new(
            "completed goal",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.add_message(lunarwing_engine::ThreadMessage::user("do something"));
        thread.add_message(lunarwing_engine::ThreadMessage::assistant("done"));
        let tid = thread.id;
        store.save_thread(&thread).await.unwrap();

        // Conversation with no active threads, but an entry referencing the thread
        let mut conv = lunarwing_engine::ConversationSurface::new("web", "alice");
        conv.add_entry(lunarwing_engine::ConversationEntry::agent(tid, "done"));
        // Thread is NOT in active_threads (it completed and was untracked)

        let result = find_most_recent_thread(&state, &Some(conv), "alice").await;
        assert!(result.is_some(), "should find thread via entry fallback");
        assert_eq!(result.unwrap().id, tid);
    }

    // --- gate result message tests ---

    #[test]
    fn denied_action_result_resolves_the_original_call() {
        let message = denied_action_result_message("call-1", "shell", Some("too risky"));

        assert_eq!(
            message.role,
            lunarwing_engine::types::message::MessageRole::ActionResult
        );
        assert_eq!(message.action_call_id.as_deref(), Some("call-1"));
        assert_eq!(message.action_name.as_deref(), Some("shell"));
        assert!(message.content.contains("was not executed"));
        assert!(message.content.contains("too risky"));
    }

    // --- clamp_always_to_resume_kind tests ---

    #[test]
    fn clamp_always_true_when_resume_kind_allows_it() {
        use lunarwing_engine::ResumeKind;
        assert!(clamp_always_to_resume_kind(
            true,
            &ResumeKind::Approval { allow_always: true }
        ));
    }

    #[test]
    fn clamp_always_false_when_resume_kind_disallows() {
        use lunarwing_engine::ResumeKind;
        assert!(!clamp_always_to_resume_kind(
            true,
            &ResumeKind::Approval {
                allow_always: false
            }
        ));
    }

    #[test]
    fn clamp_always_false_when_raw_always_is_false() {
        use lunarwing_engine::ResumeKind;
        assert!(!clamp_always_to_resume_kind(
            false,
            &ResumeKind::Approval { allow_always: true }
        ));
    }

    #[test]
    fn clamp_rejects_non_approval_resume_kinds() {
        use lunarwing_engine::ResumeKind;
        assert!(!clamp_always_to_resume_kind(
            true,
            &ResumeKind::Authentication {
                credential_name: "test".to_string(),
                instructions: "test".to_string(),
                auth_url: None,
            }
        ));
        assert!(!clamp_always_to_resume_kind(
            true,
            &ResumeKind::External {
                callback_id: "abc".to_string()
            }
        ));
    }

    #[test]
    fn ssh_nonzero_exit_does_not_earn_always() {
        let result = lunarwing_engine::ActionResult {
            call_id: "call-1".to_string(),
            action_name: "ssh".to_string(),
            output: serde_json::json!({"success": false, "exit_code": 1}),
            is_error: false,
            duration: std::time::Duration::ZERO,
        };
        assert!(!action_allows_always_persistence("ssh", &result));

        let success = lunarwing_engine::ActionResult {
            output: serde_json::json!({"success": true, "exit_code": 0}),
            ..result
        };
        assert!(action_allows_always_persistence("ssh", &success));
    }

    #[test]
    fn ssh_infra_error_does_not_earn_always() {
        let result = lunarwing_engine::ActionResult {
            call_id: "call-1".to_string(),
            action_name: "ssh".to_string(),
            output: serde_json::json!({"error": "connection refused"}),
            is_error: true,
            duration: std::time::Duration::ZERO,
        };
        assert!(!action_allows_always_persistence("ssh", &result));
    }

    /// Work item #70: an explicit "always" grant is tool-level and must
    /// survive tool-level failures — otherwise "always" degrades to one-time
    /// "yes" for flaky external tools such as the gitlab WASM tool.
    #[test]
    fn tool_level_error_still_allows_always_persistence() {
        let result = lunarwing_engine::ActionResult {
            call_id: "call-1".to_string(),
            action_name: "gitlab".to_string(),
            output: serde_json::json!({"error": "404 Issue Not Found"}),
            is_error: true,
            duration: std::time::Duration::ZERO,
        };
        assert!(action_allows_always_persistence("gitlab", &result));

        let success = lunarwing_engine::ActionResult {
            output: serde_json::json!({"items": []}),
            is_error: false,
            ..result
        };
        assert!(action_allows_always_persistence("gitlab", &success));
    }

    #[test]
    fn shared_rooms_block_approval_gates_only() {
        let message = IncomingMessage::new("xmpp", "room@example", "run ssh")
            .with_metadata(serde_json::json!({"xmpp_type": "groupchat"}));
        assert!(shared_channel_blocks_gate(
            &message,
            &lunarwing_engine::ResumeKind::Approval { allow_always: true }
        ));
        assert!(!shared_channel_blocks_gate(
            &message,
            &lunarwing_engine::ResumeKind::Authentication {
                credential_name: "token".to_string(),
                instructions: "configure token".to_string(),
                auth_url: None,
            }
        ));

        // WI#933: the WeeChat guest's `chat_type` stamp must reach the Engine V2
        // gate path, which is seeded from the same predicate.
        let weechat_room = IncomingMessage::new("weechat", "nick:libera:alice", "run ssh")
            .with_metadata(serde_json::json!({"is_dm": false, "chat_type": "group"}));
        assert!(shared_channel_blocks_gate(
            &weechat_room,
            &lunarwing_engine::ResumeKind::Approval { allow_always: true }
        ));
        let weechat_dm = IncomingMessage::new("weechat", "nick:libera:alice", "run ssh")
            .with_metadata(serde_json::json!({"is_dm": true, "chat_type": "private"}));
        assert!(!shared_channel_blocks_gate(
            &weechat_dm,
            &lunarwing_engine::ResumeKind::Approval { allow_always: true }
        ));
    }

    #[tokio::test]
    async fn message_execution_subscribes_before_immediate_deltas() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let conversation_id = state
            .conversation_manager
            .get_or_create_conversation("gateway", "alice")
            .await
            .expect("conversation should be created");

        let (thread_id, mut event_rx) = handle_user_message_with_event_receiver(
            &state,
            EngineMessageRequest {
                conversation_id,
                content: "reply immediately",
                transient_content_parts: Vec::new(),
                project_id: state.default_project_id,
                user_id: "alice",
                thread_config: lunarwing_engine::ThreadConfig::default(),
                preferred_thread_id: None,
            },
        )
        .await
        .expect("thread should start");

        let first_delta = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let event = event_rx
                    .recv()
                    .await
                    .expect("event sender should remain open");
                if event.thread_id == thread_id
                    && let lunarwing_engine::EventKind::ResponseDelta { content } = event.kind
                {
                    break content;
                }
            }
        })
        .await
        .expect("first delta should not be missed");

        assert_eq!(first_delta, "done");
        let _ = state.thread_manager.join_thread(thread_id).await;
    }

    #[test]
    fn pending_thread_events_are_drained_in_order() {
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(8);
        let thread_id = lunarwing_engine::ThreadId::new();
        let other_thread_id = lunarwing_engine::ThreadId::new();

        for (id, content) in [
            (thread_id, "one"),
            (other_thread_id, "ignore"),
            (thread_id, "two"),
        ] {
            event_tx
                .send(lunarwing_engine::ThreadEvent::new(
                    id,
                    lunarwing_engine::EventKind::ResponseDelta {
                        content: content.to_string(),
                    },
                ))
                .expect("receiver should be active");
        }

        let drained = drain_pending_thread_events(&mut event_rx, thread_id);
        let contents: Vec<_> = drained
            .into_iter()
            .filter_map(|event| match event.kind {
                lunarwing_engine::EventKind::ResponseDelta { content } => Some(content),
                _ => None,
            })
            .collect();

        assert_eq!(contents, ["one", "two"]);
    }

    #[test]
    fn response_delta_has_no_direct_gateway_app_event() {
        // Deltas now flow to the gateway through channel status, not a direct
        // SSE AppEvent, so the structural-only mapper returns nothing for them.
        let event = lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::ResponseDelta {
                content: "hi".into(),
            },
        );
        assert!(thread_event_to_app_events(&event, "thread-1").is_empty());
    }

    #[test]
    fn thread_start_transition_maps_to_gateway_state_change_event() {
        // The broadcast Created -> Running transition (the engine/thread_start
        // producer) must surface on the gateway SSE stream as a
        // thread_state_changed event so clients observe thread starts live.
        let thread_id = lunarwing_engine::ThreadId::new();
        let event = lunarwing_engine::ThreadEvent::new(
            thread_id,
            lunarwing_engine::EventKind::StateChanged {
                from: lunarwing_engine::ThreadState::Created,
                to: lunarwing_engine::ThreadState::Running,
                reason: None,
            },
        );
        let app_events = thread_event_to_app_events(&event, "thread-1");
        assert_eq!(app_events.len(), 1);
        assert!(matches!(
            &app_events[0],
            AppEvent::ThreadStateChanged {
                thread_id,
                from_state,
                to_state,
                ..
            } if thread_id == "thread-1"
                && from_state == "Created"
                && to_state == "Running"
        ));
    }

    #[test]
    fn thread_resume_transition_maps_to_gateway_state_change_event() {
        // Resume transitions (Waiting -> Running) ride the same broadcast and
        // map to the same SSE event shape, distinguished from a fresh start by
        // from_state so clients can tell starts from resumes.
        let event = lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::StateChanged {
                from: lunarwing_engine::ThreadState::Waiting,
                to: lunarwing_engine::ThreadState::Running,
                reason: Some("resumed".into()),
            },
        );
        let app_events = thread_event_to_app_events(&event, "thread-1");
        assert_eq!(app_events.len(), 1);
        assert!(matches!(
            &app_events[0],
            AppEvent::ThreadStateChanged {
                from_state,
                to_state,
                reason,
                ..
            } if from_state == "Waiting"
                && to_state == "Running"
                && reason.as_deref() == Some("resumed")
        ));
    }

    #[test]
    fn public_webhook_cadence_never_exposes_secret() {
        let cadence = lunarwing_engine::MissionCadence::Webhook {
            path: "build-ready".into(),
            secret: Some("do-not-return-this".into()),
        };
        let public = public_cadence_json(&cadence);

        assert_eq!(public["Webhook"]["path"], "build-ready");
        assert_eq!(public["Webhook"]["secret_configured"], true);
        assert!(!public.to_string().contains("do-not-return-this"));
        assert!(public["Webhook"].get("secret").is_none());
    }

    #[test]
    fn mission_formatting_preserves_machine_readable_know_records() {
        let record = "KNOW: mt-admin-cgroups | Bounded builds use per-tenant subtrees";
        assert_eq!(
            format_mission_notification("daily-review", record),
            record,
            "KNOW wire records must pass through undecorated"
        );
        assert_eq!(
            format_mission_notification("daily-review", "  know: topic | a finding text"),
            "know: topic | a finding text"
        );
        // Presentation-safe tags keep the decorated form.
        assert_eq!(
            format_mission_notification("daily-review", "STATUS: mission complete"),
            "STATUS: **[daily-review]** mission complete"
        );
        // Plain prose keeps the historical prefix form.
        assert_eq!(
            format_mission_notification("daily-review", "mission complete"),
            "**[daily-review]** mission complete"
        );
        // A tag lookalike that is not a wire tag is still prose.
        assert_eq!(
            format_mission_notification("daily-review", "KNOWLEDGE: summary of findings"),
            "**[daily-review]** KNOWLEDGE: summary of findings"
        );
    }

    #[tokio::test]
    async fn mission_notification_broadcasts_once_to_the_owner_scope() {
        use crate::testing::RecordingBroadcastChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (channel, captures) = RecordingBroadcastChannel::new("weechat");
        manager.add(Box::new(channel)).await;
        let notification = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["weechat".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };

        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        handle_mission_notification(&notification, &manager, &hooks, None, None, None).await;

        let captured = captures.lock().await;
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "owner-scope");
        assert_eq!(captured[0].1.content, "**[daily-review]** mission complete");
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn mission_notification_successful_broadcast_writes_history_without_stamp() {
        use crate::testing::RecordingBroadcastChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (channel, _captures) = RecordingBroadcastChannel::new("weechat");
        manager.add(Box::new(channel)).await;
        let (db, _temp) = crate::testing::test_db().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(Arc::clone(&store));
        let mission = lunarwing_engine::Mission::new(
            lunarwing_engine::ProjectId::new(),
            "owner-scope",
            "daily-review",
            "goal",
            lunarwing_engine::MissionCadence::Manual,
        );
        let mission_id = mission.id;
        store.save_mission(&mission).await.expect("save mission");
        let missions = Arc::new(lunarwing_engine::MissionManager::new(
            state.store.clone(),
            Arc::clone(&state.thread_manager),
        ));
        let notification = lunarwing_engine::MissionNotification {
            mission_id,
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["weechat".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };

        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        handle_mission_notification(
            &notification,
            &manager,
            &hooks,
            None,
            Some(&db),
            Some(&missions),
        )
        .await;

        let conv_id = db
            .get_or_create_assistant_conversation("owner-scope", "weechat")
            .await
            .expect("assistant conversation");
        let messages = db
            .list_conversation_messages(conv_id)
            .await
            .expect("history");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.content == "**[daily-review]** mission complete")
                .count(),
            1
        );
        let saved = store
            .load_mission(mission_id)
            .await
            .expect("load mission")
            .expect("mission exists");
        assert!(
            saved.metadata.get("pending_outcome_notification").is_none(),
            "a delivered notice must not be owed at the next boot"
        );
    }

    /// WI#1210: an accepted notice persisted next to a pending foreground turn
    /// must not become that turn's answer, and the turn's own tool transcript
    /// and reply must stay with the question across a history reload.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn accepted_notice_does_not_answer_a_pending_foreground_turn() {
        use crate::testing::RecordingBroadcastChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (channel, captures) = RecordingBroadcastChannel::new("gateway");
        manager.add(Box::new(channel)).await;
        let (db, _temp) = crate::testing::test_db().await;
        let conv_id = db
            .get_or_create_assistant_conversation("owner-scope", "gateway")
            .await
            .expect("assistant conversation");

        // 1. The user's foreground question is already durable.
        db.add_conversation_message(conv_id, USER_ROLE, "What is the queue length?")
            .await
            .expect("user row");

        // 2. A mission reports on the same conversation before the answer.
        let notification = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["gateway".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };
        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        handle_mission_notification(&notification, &manager, &hooks, None, Some(&db), None).await;

        let turns = crate::channels::web::util::build_turns_from_db_messages(
            &db.list_conversation_messages(conv_id)
                .await
                .expect("history"),
        );
        assert_eq!(turns.len(), 2, "notice must stay an independent event");
        assert!(turns[0].response.is_none(), "notice answered a question");
        let broadcasts = captures.lock().await;
        assert_eq!(broadcasts.len(), 1);
        assert_eq!(
            broadcasts[0].1.thread_id.as_deref(),
            Some(notification.thread_id.to_string().as_str())
        );
        assert_eq!(
            broadcasts[0].1.metadata["conversation_id"],
            conv_id.to_string()
        );
        let notice_id = uuid::Uuid::parse_str(
            broadcasts[0].1.metadata["notice_id"]
                .as_str()
                .expect("broadcast notice identity"),
        )
        .expect("notice UUID");
        assert_eq!(turns[1].notice_id, Some(notice_id));
        drop(broadcasts);
        assert_eq!(
            turns[1].response.as_deref(),
            Some("**[daily-review]** mission complete")
        );

        // 3. The foreground turn lands its own tools and reply.
        db.add_conversation_message(
            conv_id,
            crate::history::roles::TOOL_CALLS_ROLE,
            r#"[{"name":"list_jobs","result_preview":"3 jobs"}]"#,
        )
        .await
        .expect("tool row");
        db.add_conversation_message(conv_id, ASSISTANT_ROLE, "There are three.")
            .await
            .expect("assistant row");

        // 4. Reload: the question owns the answer and the tools.
        let turns = crate::channels::web::util::build_turns_from_db_messages(
            &db.list_conversation_messages(conv_id)
                .await
                .expect("history"),
        );
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].user_input, "What is the queue length?");
        assert_eq!(turns[0].response.as_deref(), Some("There are three."));
        assert_eq!(turns[0].tool_calls.len(), 1);
        assert_eq!(turns[0].tool_calls[0].name, "list_jobs");
        assert_eq!(turns[0].state, "Completed");
        assert_eq!(
            turns[1].response.as_deref(),
            Some("**[daily-review]** mission complete")
        );
        assert!(turns[1].tool_calls.is_empty());
        assert_eq!(
            turns
                .iter()
                .filter(
                    |turn| turn.response.as_deref() == Some("**[daily-review]** mission complete")
                )
                .count(),
            1,
            "the notice must be visible exactly once"
        );
    }

    /// WI#1210: a rejected delivery still creates no delivered history.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn rejected_notice_writes_no_history_and_keeps_the_turn_pairing() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        // `StubChannel` has no broadcast override, so the trait default errors.
        let (channel, _sender) = StubChannel::new("xmpp");
        manager.add(Box::new(channel)).await;
        let (db, _temp) = crate::testing::test_db().await;
        let conv_id = db
            .get_or_create_assistant_conversation("owner-scope", "xmpp")
            .await
            .expect("assistant conversation");
        db.add_conversation_message(conv_id, USER_ROLE, "question")
            .await
            .expect("user row");

        let notification = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["xmpp".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };
        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        handle_mission_notification(&notification, &manager, &hooks, None, Some(&db), None).await;

        let messages = db
            .list_conversation_messages(conv_id)
            .await
            .expect("history");
        assert_eq!(messages.len(), 1, "a rejected notice wrote history");
        db.add_conversation_message(conv_id, ASSISTANT_ROLE, "answer")
            .await
            .expect("assistant row");
        let turns = crate::channels::web::util::build_turns_from_db_messages(
            &db.list_conversation_messages(conv_id)
                .await
                .expect("history"),
        );
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].response.as_deref(), Some("answer"));
    }

    /// WI#1060: a failed broadcast must not look delivered. No channel accepts
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn mission_notification_failed_broadcast_stamps_owed_notice() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        // `StubChannel` has no broadcast override, so the trait default errors.
        let (channel, _sender) = StubChannel::new("xmpp");
        manager.add(Box::new(channel)).await;
        let (db, _temp) = crate::testing::test_db().await;
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(Arc::clone(&store));
        let mission = lunarwing_engine::Mission::new(
            lunarwing_engine::ProjectId::new(),
            "owner-scope",
            "daily-review",
            "goal",
            lunarwing_engine::MissionCadence::Manual,
        );
        let mission_id = mission.id;
        store.save_mission(&mission).await.expect("save mission");
        let missions = Arc::new(lunarwing_engine::MissionManager::new(
            state.store.clone(),
            Arc::clone(&state.thread_manager),
        ));
        let notification = lunarwing_engine::MissionNotification {
            mission_id,
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["xmpp".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };

        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        handle_mission_notification(
            &notification,
            &manager,
            &hooks,
            None,
            Some(&db),
            Some(&missions),
        )
        .await;

        let conv_id = db
            .get_or_create_assistant_conversation("owner-scope", "xmpp")
            .await
            .expect("assistant conversation");
        assert!(
            db.list_conversation_messages(conv_id)
                .await
                .expect("history")
                .is_empty(),
            "a failed broadcast must not write mission history"
        );
        let saved = store
            .load_mission(mission_id)
            .await
            .expect("load mission")
            .expect("mission exists");
        let notices = saved
            .metadata
            .get("pending_outcome_notification")
            .expect("owed notice stamped");
        assert_eq!(
            notices
                .get(notification.thread_id.to_string())
                .and_then(|entry| entry.get("response"))
                .and_then(|v| v.as_str()),
            Some("mission complete")
        );
    }

    #[tokio::test]
    async fn mission_notification_obeys_coordination_transform_schema() {
        use crate::hooks::coordination::{
            CoordinationState, DEFAULT_ALLOWED_TAGS, DEFAULT_MAX_MESSAGE_LENGTH, TagSchemaHook,
        };
        use crate::testing::RecordingBroadcastChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (channel, captures) = RecordingBroadcastChannel::new("weechat");
        manager.add(Box::new(channel)).await;
        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        let state =
            CoordinationState::new(vec!["coord@conference.example".into()], Vec::new(), None);
        hooks
            .register(Arc::new(TagSchemaHook::new(
                state,
                "agent-1".into(),
                DEFAULT_ALLOWED_TAGS
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                DEFAULT_MAX_MESSAGE_LENGTH,
            )))
            .await;

        let mut notification = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "daily-review".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "coord@conference.example".to_string(),
            notify_channels: vec!["weechat".to_string(), "weechat".to_string()],
            response: Some("mission complete".to_string()),
            is_error: false,
        };
        handle_mission_notification(&notification, &manager, &hooks, None, None, None).await;
        assert!(captures.lock().await.is_empty());

        notification.response = Some("STATUS: mission complete".to_string());
        handle_mission_notification(&notification, &manager, &hooks, None, None, None).await;
        let captured = captures.lock().await;
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "coord@conference.example");
        assert_eq!(
            captured[0].1.content,
            "STATUS: **[daily-review]** mission complete"
        );
    }

    #[tokio::test]
    async fn mission_notification_runs_darkirc_outbound_budget_hook() {
        use crate::testing::RecordingBroadcastChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (channel, captures) = RecordingBroadcastChannel::new("darkirc");
        manager.add(Box::new(channel)).await;
        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        crate::hooks::register_bundled_hooks(&hooks).await;
        let notification = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "long-report".to_string(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "owner-scope".to_string(),
            notify_channels: vec!["darkirc".to_string()],
            response: Some("x".repeat(10_000)),
            is_error: false,
        };

        handle_mission_notification(&notification, &manager, &hooks, None, None, None).await;

        let captured = captures.lock().await;
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].1.content.len() <= crate::channels::budget::DARKIRC_BUDGET.hard_max_bytes()
        );
    }

    #[tokio::test]
    async fn response_delta_reaches_gateway_and_other_channels_via_status() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());

        let (gateway_stub, _gw_tx) = StubChannel::new("gateway");
        let gateway_statuses = gateway_stub.captured_statuses_handle();
        manager.add(Box::new(gateway_stub)).await;

        let (xmpp_stub, _xmpp_tx) = StubChannel::new("xmpp");
        let xmpp_statuses = xmpp_stub.captured_statuses_handle();
        manager.add(Box::new(xmpp_stub)).await;

        let evt = lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::ResponseDelta {
                content: "hi".to_string(),
            },
        );
        let metadata = serde_json::json!({});

        // Both gateway and non-gateway channels get exactly one StreamChunk
        // status; the gateway is no longer special-cased.
        forward_event_to_channel(&evt, &manager, "gateway", &metadata, None).await;
        forward_event_to_channel(&evt, &manager, "xmpp", &metadata, None).await;

        for (name, statuses) in [("gateway", &gateway_statuses), ("xmpp", &xmpp_statuses)] {
            let captured = statuses.lock().expect("poisoned");
            assert_eq!(captured.len(), 1, "{name} should receive one status");
            assert!(
                matches!(&captured[0], StatusUpdate::StreamChunk(c) if c == "hi"),
                "{name}: expected StreamChunk(\"hi\"), got {:?}",
                captured[0]
            );
        }
    }

    #[tokio::test]
    async fn reasoning_delta_reaches_gateway_as_reasoning_stream_when_enabled() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (gateway_stub, _gateway_tx) = StubChannel::new("gateway");
        let gateway_statuses = gateway_stub.captured_statuses_handle();
        manager.add(Box::new(gateway_stub)).await;

        forward_reasoning_delta_to_channel(
            "bounded reasoning",
            &manager,
            "gateway",
            &serde_json::json!({}),
            true,
        )
        .await;

        let captured = gateway_statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        assert!(matches!(
            &captured[0],
            StatusUpdate::ReasoningStream(narrative) if narrative == "bounded reasoning"
        ));
    }

    #[tokio::test]
    async fn reasoning_delta_is_suppressed_when_disabled_or_on_xmpp() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (gateway_stub, _gateway_tx) = StubChannel::new("gateway");
        let gateway_statuses = gateway_stub.captured_statuses_handle();
        manager.add(Box::new(gateway_stub)).await;
        let (xmpp_stub, _xmpp_tx) = StubChannel::new("xmpp");
        let xmpp_statuses = xmpp_stub.captured_statuses_handle();
        manager.add(Box::new(xmpp_stub)).await;

        let metadata = serde_json::json!({});
        forward_reasoning_delta_to_channel("secret", &manager, "gateway", &metadata, false).await;
        forward_reasoning_delta_to_channel("secret", &manager, "xmpp", &metadata, true).await;

        assert!(gateway_statuses.lock().expect("poisoned").is_empty());
        assert!(xmpp_statuses.lock().expect("poisoned").is_empty());
    }

    #[tokio::test]
    async fn action_result_reaches_gateway_and_other_channels_via_status() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());

        let (gateway_stub, _gateway_tx) = StubChannel::new("gateway");
        let gateway_statuses = gateway_stub.captured_statuses_handle();
        manager.add(Box::new(gateway_stub)).await;

        let (xmpp_stub, _xmpp_tx) = StubChannel::new("xmpp");
        let xmpp_statuses = xmpp_stub.captured_statuses_handle();
        manager.add(Box::new(xmpp_stub)).await;

        let event = lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: lunarwing_engine::StepId::new(),
                action_name: "shell".into(),
                call_id: "call-1".into(),
                duration_ms: 12,
                params_summary: Some("ls".into()),
                result_preview: Some("file.txt".into()),
            },
        );
        let metadata = serde_json::json!({});

        forward_event_to_channel(&event, &manager, "gateway", &metadata, None).await;
        forward_event_to_channel(&event, &manager, "xmpp", &metadata, None).await;

        for (name, statuses) in [("gateway", &gateway_statuses), ("xmpp", &xmpp_statuses)] {
            let captured = statuses.lock().expect("poisoned");
            assert_eq!(captured.len(), 4, "{name} should receive four statuses");
            assert!(matches!(captured[0], StatusUpdate::ReasoningUpdate { .. }));
            assert!(matches!(captured[1], StatusUpdate::ToolStarted { .. }));
            assert!(matches!(
                &captured[2],
                StatusUpdate::ToolResult { preview, .. } if preview == "file.txt"
            ));
            assert!(matches!(
                captured[3],
                StatusUpdate::ToolCompleted { success: true, .. }
            ));
        }

        assert!(thread_event_to_app_events(&event, "thread-1").is_empty());
    }

    // ── WI#1201: ordinary denials never raise a phantom auth prompt ──────

    fn action_failed_event(action_name: &str, error: &str) -> lunarwing_engine::ThreadEvent {
        lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::ActionFailed {
                step_id: lunarwing_engine::StepId::new(),
                action_name: action_name.into(),
                call_id: "call-1201".into(),
                error: error.into(),
                params_summary: None,
            },
        )
    }

    fn captured_auth_requests(statuses: &[StatusUpdate]) -> Vec<(&str, &Option<String>)> {
        statuses
            .iter()
            .filter_map(|s| match s {
                StatusUpdate::AuthRequired {
                    extension_name,
                    instructions,
                    ..
                } => Some((extension_name.as_str(), instructions)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn missing_lease_denial_keeps_failure_without_auth_prompt() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("gateway");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let event = action_failed_event("policy_status", "no lease for action 'policy_status'");
        forward_event_to_channel(&event, &manager, "gateway", &serde_json::json!({}), None).await;

        let captured = statuses.lock().expect("poisoned");
        assert!(
            captured.iter().any(|s| matches!(
                s,
                StatusUpdate::ToolCompleted { name, success: false, .. } if name == "policy_status"
            )),
            "missing-lease denial should still report the failed tool status"
        );
        assert!(
            captured_auth_requests(&captured).is_empty(),
            "missing-lease denial must not prompt for a credential, got {:?}",
            captured_auth_requests(&captured)
        );
    }

    #[tokio::test]
    async fn marker_in_action_name_does_not_prompt_for_unknown() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("gateway");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let event = action_failed_event(
            "authentication_required_status",
            "Tool 'authentication_required_status' failed: no lease for action \
             'authentication_required_status'",
        );
        forward_event_to_channel(&event, &manager, "gateway", &serde_json::json!({}), None).await;

        let captured = statuses.lock().expect("poisoned");
        assert!(
            captured
                .iter()
                .any(|s| matches!(s, StatusUpdate::ToolCompleted { success: false, .. })),
            "the ordinary failure status is preserved"
        );
        assert!(
            captured_auth_requests(&captured).is_empty(),
            "action name containing the marker must not raise AuthRequired for 'unknown'"
        );
    }

    #[tokio::test]
    async fn genuine_auth_gate_prompts_once_on_the_owning_gateway_route() {
        use crate::channels::web::{GatewayChannel, types::SseEvent};
        use futures::{FutureExt, StreamExt};

        let gateway = GatewayChannel::new(
            crate::config::GatewayConfig {
                host: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("test-token".into()),
                mascot_enabled: false,
                ws_ping_interval_secs: 30,
                ws_idle_timeout_secs: 120,
            },
            "alice".into(),
        );
        let mut alice = gateway
            .state()
            .sse
            .subscribe_raw_correlated(Some("alice".into()))
            .unwrap();
        let mut bob = gateway
            .state()
            .sse
            .subscribe_raw(Some("bob".into()))
            .unwrap();
        let manager = Arc::new(crate::channels::ChannelManager::new());
        let mut state = make_expected_test_state(Arc::new(TestStore::new()));
        state.sse = Some(Arc::clone(&gateway.state().sse));
        manager.add(Box::new(gateway)).await;
        let message = correlated_gateway_message("turn-1201");
        let thread = lunarwing_engine::ThreadId::new();
        let id = thread.to_string();
        let legacy = r#"Tool 'http' failed: execution failed: {"error":"authentication_required","credential_name":"github_token","message":"private-marker"}"#;
        deliver_thread_event(
            &manager,
            &state,
            &message,
            &id,
            &action_failed_event("http", legacy),
        )
        .await;
        assert!(matches!(
            next_correlated(&mut alice).await.event,
            SseEvent::ReasoningUpdate { .. }
        ));
        assert!(matches!(next_correlated(&mut alice).await.event,
            SseEvent::ToolStarted { name, thread_id: Some(t) } if name == "http" && t == id));
        assert!(matches!(next_correlated(&mut alice).await.event,
            SseEvent::ToolCompleted { name, success: false, error: Some(error), thread_id: Some(t), .. }
            if name == "http" && t == id && error == "Authentication required for github_token. Retry the action and complete its authentication prompt."));
        assert!(alice.next().now_or_never().is_none());
        assert!(state.pending_gates.list_for_user("alice").await.is_empty());

        let instructions = "Enter the token for github_token in this authentication prompt.";
        let outcome = ThreadOutcome::GatePaused {
            gate_name: "authentication".into(),
            action_name: "http".into(),
            call_id: "call-1201".into(),
            parameters: serde_json::json!({}),
            resume_output: None,
            resume_kind: lunarwing_engine::ResumeKind::Authentication {
                credential_name: "github_token".into(),
                instructions: instructions.into(),
                auth_url: None,
            },
        };
        let result = persist_and_notify_thread_gate(
            &manager,
            &state,
            &message,
            lunarwing_engine::ConversationId::new(),
            thread,
            outcome,
        )
        .await
        .unwrap();
        assert_eq!(result.as_deref(), Some(""));
        let gate = next_correlated(&mut alice).await;
        assert!(matches!(gate.event, SseEvent::GateRequired {
            gate_name, tool_name, thread_id: Some(t), resume_kind, ..
        } if gate_name == "authentication" && tool_name == "http" && t == id
            && resume_kind["Authentication"]["credential_name"] == "github_token"));
        let prompt = next_correlated(&mut alice).await;
        assert_eq!(
            prompt.correlation.unwrap().message_id,
            message.id.to_string()
        );
        assert!(matches!(prompt.event, SseEvent::AuthRequired {
            extension_name, instructions: Some(text), auth_url: None, setup_url: None
        } if extension_name == "github_token" && text == instructions));
        assert!(alice.next().now_or_never().is_none());
        assert!(bob.next().now_or_never().is_none());
        let pending = state.pending_gates.list_for_user("alice").await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].thread_id, thread);
        assert_eq!(pending[0].call_id, "call-1201");
        assert!(state.pending_gates.list_for_user("bob").await.is_empty());
    }

    #[test]
    fn auth_failure_credential_rejects_incidental_marker_mentions() {
        for error in [
            "no lease for action 'policy_status'",
            r#"{"error":"timeout","message":"authentication_required","credential_name":"gitlab"}"#,
            r#"{"error":"authentication_required","metadata":{"credential_name":"gitlab"}}"#,
            r#"{"error":"authentication_required","not_credential_name":"gitlab"}"#,
            r#"{"error":"authentication_required","credential_name":"gitlab"#,
            r#"{"error":"authentication_required","credential_name":"gitlab"} trailing"#,
            r#"{"error":"authentication_required","credential_name":"bad name"}"#,
            r#"{"error":"authentication_required","error":"timeout","credential_name":"gitlab"}"#,
            r#"["authentication_required","gitlab"]"#,
            r#"no lease for action '{"error":"authentication_required","credential_name":"gitlab"}'"#,
            r#"Tool 'other' failed: {"error":"authentication_required","credential_name":"gitlab"}"#,
        ] {
            assert_eq!(auth_failure_credential(error, "http"), None, "{error}");
        }
        assert_eq!(
            auth_failure_credential(
                r#"{"credential_name" : "gitlab", "error":"authentication_required"}"#,
                "http"
            ),
            Some("gitlab".to_string())
        );
    }

    #[tokio::test]
    async fn action_without_preview_skips_only_tool_result_status() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("gateway");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let event = lunarwing_engine::ThreadEvent::new(
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: lunarwing_engine::StepId::new(),
                action_name: "time".into(),
                call_id: "call-2".into(),
                duration_ms: 1,
                params_summary: None,
                result_preview: None,
            },
        );

        forward_event_to_channel(&event, &manager, "gateway", &serde_json::json!({}), None).await;

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 3);
        assert!(matches!(captured[0], StatusUpdate::ReasoningUpdate { .. }));
        assert!(matches!(captured[1], StatusUpdate::ToolStarted { .. }));
        assert!(matches!(
            captured[2],
            StatusUpdate::ToolCompleted { success: true, .. }
        ));
    }

    // ── TUI design 8.2.3, 8.3.1, 8.3.6: outcome hints, correlation, images ──

    /// `(message id, event)` pairs a [`LifecycleProbe`] recorded.
    pub(super) type LifecycleLog =
        Arc<std::sync::Mutex<Vec<(uuid::Uuid, crate::channels::MessageLifecycle)>>>;

    /// A channel that records the lifecycle events reported for its messages.
    pub(super) struct LifecycleProbe {
        name: String,
        log: LifecycleLog,
    }

    impl LifecycleProbe {
        pub(super) fn new(name: &str) -> (Self, LifecycleLog) {
            let log = LifecycleLog::default();
            let probe = Self {
                name: name.to_string(),
                log: Arc::clone(&log),
            };
            (probe, log)
        }
    }

    #[async_trait::async_trait]
    impl crate::channels::Channel for LifecycleProbe {
        fn name(&self) -> &str {
            &self.name
        }

        async fn start(
            &self,
        ) -> Result<crate::channels::MessageStream, crate::error::ChannelError> {
            Ok(Box::pin(futures::stream::empty::<IncomingMessage>()))
        }

        async fn respond(
            &self,
            _msg: &IncomingMessage,
            _response: OutgoingResponse,
        ) -> Result<(), crate::error::ChannelError> {
            Ok(())
        }

        async fn health_check(&self) -> Result<(), crate::error::ChannelError> {
            Ok(())
        }

        async fn message_lifecycle(
            &self,
            msg: &IncomingMessage,
            event: crate::channels::MessageLifecycle,
        ) {
            self.log.lock().expect("poisoned").push((msg.id, event));
        }
    }

    /// The outcome `channels` reports for `message` when the agent loop finishes it
    /// with `computed`, after the hints the code under test recorded.
    pub(super) async fn reported_finish(
        channels: &crate::channels::ChannelManager,
        log: &LifecycleLog,
        message: &IncomingMessage,
        computed: TurnOutcome,
    ) -> Option<TurnOutcome> {
        channels
            .message_lifecycle(
                message,
                crate::channels::MessageLifecycle::Finished(computed),
            )
            .await;
        let log = log.lock().expect("poisoned");
        log.iter().rev().find_map(|(id, event)| match event {
            crate::channels::MessageLifecycle::Finished(outcome) if *id == message.id => {
                Some(*outcome)
            }
            _ => None,
        })
    }

    /// A gateway message carrying the ids the chat handlers stamp (TUI design 8.3.1).
    fn correlated_gateway_message(client_turn_id: &str) -> IncomingMessage {
        let mut message =
            IncomingMessage::new("gateway", "alice", "hello").with_thread("client-thread");
        message.metadata = serde_json::json!({
            "user_id": "alice",
            "thread_id": "client-thread",
            "message_id": message.id.to_string(),
            "client_turn_id": client_turn_id,
        });
        message
    }

    async fn next_correlated<S>(events: &mut S) -> crate::channels::web::sse::CorrelatedEvent
    where
        S: futures::Stream<Item = crate::channels::web::sse::CorrelatedEvent> + Unpin,
    {
        use futures::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .expect("an SSE event should be broadcast")
            .expect("the SSE stream should stay open")
    }

    #[tokio::test]
    async fn gate_pause_reports_paused_hint() {
        let resume_kinds = [
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "gitlab".into(),
                instructions: "Paste a GitLab token".into(),
                auth_url: None,
            },
            lunarwing_engine::ResumeKind::External {
                callback_id: "callback-1".into(),
            },
        ];
        for resume_kind in resume_kinds {
            let kind = resume_kind.kind_name();
            let manager = Arc::new(crate::channels::ChannelManager::new());
            let (probe, log) = LifecycleProbe::new("xmpp");
            manager.add(Box::new(probe)).await;
            let state = make_expected_test_state(Arc::new(TestStore::new()));
            let message = IncomingMessage::new("xmpp", "alice", "run a tool");
            let gate = sample_pending_gate("alice", lunarwing_engine::ThreadId::new(), resume_kind);

            let result = insert_and_notify_pending_gate(&manager, &state, &message, gate)
                .await
                .expect("the gate should be announced");

            assert_eq!(result, Some(String::new()), "{kind}");
            // The loop reads the empty sentinel as `no_reply`; the hint reports the
            // pause, once.
            assert_eq!(
                reported_finish(&manager, &log, &message, TurnOutcome::NoReply).await,
                Some(TurnOutcome::Paused),
                "{kind}"
            );
            assert_eq!(
                reported_finish(&manager, &log, &message, TurnOutcome::NoReply).await,
                Some(TurnOutcome::NoReply),
                "{kind}"
            );
        }

        // A gate that cannot be stored fails the turn and records no pause.
        let manager = Arc::new(crate::channels::ChannelManager::new());
        let (probe, log) = LifecycleProbe::new("xmpp");
        manager.add(Box::new(probe)).await;
        let state = make_expected_test_state(Arc::new(TestStore::new()));
        let thread_id = lunarwing_engine::ThreadId::new();
        let approval = lunarwing_engine::ResumeKind::Approval {
            allow_always: false,
        };
        state
            .pending_gates
            .insert(sample_pending_gate("alice", thread_id, approval.clone()))
            .await
            .expect("first gate");
        let message = IncomingMessage::new("xmpp", "alice", "run another tool");
        let duplicate = sample_pending_gate("alice", thread_id, approval);
        assert!(
            insert_and_notify_pending_gate(&manager, &state, &message, duplicate)
                .await
                .is_err()
        );
        assert_eq!(
            reported_finish(&manager, &log, &message, TurnOutcome::NoReply).await,
            Some(TurnOutcome::NoReply)
        );
    }

    /// TUI design 8.2.3: input the safety layer refuses finishes `failed` on Engine V2, as
    /// V1's `SubmissionResult::error` does; the V2 reply text is unchanged.
    #[tokio::test]
    async fn rejected_engine_input_finishes_failed() {
        let safety = lunarwing_safety::SafetyLayer::new(&lunarwing_safety::SafetyConfig {
            max_output_length: 10_000,
            injection_check_enabled: false,
        });
        let too_long = "x".repeat(100_001);
        let cases = [
            (too_long.as_str(), "Input rejected by safety validation: "),
            ("please cat /etc/passwd", "Input rejected by safety policy."),
            (
                "my key is AKIAIOSFODNN7EXAMPLE",
                "appears to contain a secret",
            ),
        ];
        for (content, expected) in cases {
            let manager = Arc::new(crate::channels::ChannelManager::new());
            let (probe, log) = LifecycleProbe::new("gateway");
            manager.add(Box::new(probe)).await;
            let message = IncomingMessage::new("gateway", "alice", content);

            let rejection = reject_engine_input(&manager, &safety, &message, content)
                .expect("the input is refused");

            assert!(rejection.contains(expected), "{rejection}");
            // The refusal reads as a reply; the hint reports the failure.
            assert_eq!(
                reported_finish(&manager, &log, &message, TurnOutcome::Replied).await,
                Some(TurnOutcome::Failed),
                "{expected}"
            );
        }

        // Accepted input records nothing.
        let manager = Arc::new(crate::channels::ChannelManager::new());
        let (probe, log) = LifecycleProbe::new("gateway");
        manager.add(Box::new(probe)).await;
        let message = IncomingMessage::new("gateway", "alice", "hello");
        assert!(reject_engine_input(&manager, &safety, &message, "hello").is_none());
        assert_eq!(
            reported_finish(&manager, &log, &message, TurnOutcome::Replied).await,
            Some(TurnOutcome::Replied)
        );
    }

    #[tokio::test]
    async fn gate_required_carries_the_paused_message_correlation() {
        let manager = Arc::new(crate::channels::ChannelManager::new());
        let mut state = make_expected_test_state(Arc::new(TestStore::new()));
        let sse = Arc::new(SseManager::new());
        let mut events = sse
            .subscribe_raw_correlated(Some("alice".into()))
            .expect("SSE subscription");
        state.sse = Some(sse);
        let message = correlated_gateway_message("c-0007");
        let gate = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let request_id = gate.request_id.to_string();

        insert_and_notify_pending_gate(&manager, &state, &message, gate)
            .await
            .expect("the gate should be announced");

        let item = next_correlated(&mut events).await;
        assert!(matches!(
            &item.event,
            crate::channels::web::types::SseEvent::GateRequired { request_id: id, .. }
                if *id == request_id
        ));
        let correlation = item.correlation.expect("GateRequired is correlated");
        assert_eq!(correlation.message_id, message.id.to_string());
        assert_eq!(correlation.client_turn_id.as_deref(), Some("c-0007"));
    }

    #[tokio::test]
    async fn deliver_thread_event_correlates_state_changes() {
        use lunarwing_engine::EventKind;

        let manager = Arc::new(crate::channels::ChannelManager::new());
        let mut state = make_expected_test_state(Arc::new(TestStore::new()));
        let sse = Arc::new(SseManager::new());
        let mut events = sse
            .subscribe_raw_correlated(Some("alice".into()))
            .expect("SSE subscription");
        state.sse = Some(sse);
        let message = correlated_gateway_message("c-0001");
        let expected = crate::channels::web::sse::Correlation::from_metadata(&message.metadata);
        assert!(expected.is_some());
        let thread_id = lunarwing_engine::ThreadId::new();
        let state_change = || EventKind::StateChanged {
            from: lunarwing_engine::ThreadState::Created,
            to: lunarwing_engine::ThreadState::Running,
            reason: None,
        };
        let structural = [
            state_change(),
            EventKind::ChildSpawned {
                child_id: lunarwing_engine::ThreadId::new(),
                goal: "summarize the log".into(),
            },
            EventKind::ModelRecovery {
                failure_kind: lunarwing_engine::ModelFailureKind::ReplArgumentCorruption,
                recovery_state: lunarwing_engine::types::event::ModelRecoveryState::Retrying,
                attempt: 1,
            },
        ];
        for kind in structural {
            let event = lunarwing_engine::ThreadEvent::new(thread_id, kind);
            deliver_thread_event(&manager, &state, &message, &thread_id.to_string(), &event).await;
        }

        for name in [
            "thread_state_changed",
            "child_thread_spawned",
            "turn_recovery",
        ] {
            let item = next_correlated(&mut events).await;
            assert_eq!(item.event.event_name(), name);
            assert_eq!(item.correlation, expected, "{name}");
        }

        // A turn without the gateway ids (an XMPP message) stays uncorrelated.
        let xmpp = IncomingMessage::new("xmpp", "alice", "hello")
            .with_metadata(serde_json::json!({"xmpp_room": "room@example.org"}));
        let event = lunarwing_engine::ThreadEvent::new(thread_id, state_change());
        deliver_thread_event(&manager, &state, &xmpp, &thread_id.to_string(), &event).await;
        let item = next_correlated(&mut events).await;
        assert_eq!(item.event.event_name(), "thread_state_changed");
        assert_eq!(item.correlation, None);
    }

    /// A 1x1 PNG, as the image tools return it.
    const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    /// Returns the image tools' sentinel without calling an image API.
    struct SentinelImageTool;

    #[async_trait::async_trait]
    impl crate::tools::Tool for SentinelImageTool {
        fn name(&self) -> &str {
            "image_generate"
        }

        fn description(&self) -> &str {
            "Return the image sentinel"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {"prompt": {"type": "string"}}})
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok(crate::tools::builtin::image_gen::image_sentinel_output(
                TINY_PNG_B64,
                "a cat",
                "1024x1024",
                std::time::Duration::from_millis(1),
            ))
        }
    }

    /// Runs the image tool through the effect adapter in a `channel` thread and
    /// returns the `ActionExecuted` event the engine emits for it.
    async fn run_image_action(
        state: &EngineState,
        thread_id: lunarwing_engine::ThreadId,
        call_id: &str,
        channel: &str,
    ) -> lunarwing_engine::ThreadEvent {
        use lunarwing_engine::EffectExecutor;

        let context = lunarwing_engine::ThreadExecutionContext {
            thread_id,
            thread_type: lunarwing_engine::ThreadType::Foreground,
            project_id: lunarwing_engine::ProjectId::new(),
            user_id: "alice".into(),
            step_id: lunarwing_engine::StepId::new(),
            current_call_id: Some(call_id.to_string()),
            source_channel: Some(channel.to_string()),
            supervised_mode: false,
            shared_conversation: false,
            supervised_timeout_secs: 300,
            prompt_context: Arc::from([]),
        };
        let lease = lunarwing_engine::CapabilityLease {
            id: lunarwing_engine::types::capability::LeaseId::new(),
            thread_id,
            capability_name: "tools".into(),
            granted_actions: lunarwing_engine::GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };
        let result = state
            .effect_adapter
            .execute_action(
                "image_generate",
                serde_json::json!({"prompt": "a cat"}),
                &lease,
                &context,
            )
            .await
            .expect("the image action should run");
        lunarwing_engine::ThreadEvent::new(
            thread_id,
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: context.step_id,
                action_name: "image_generate".into(),
                call_id: call_id.into(),
                duration_ms: 7,
                params_summary: Some("a cat".into()),
                result_preview: lunarwing_engine::types::event::preview_from_output(&result.output),
            },
        )
    }

    #[tokio::test]
    async fn image_action_reaches_channels_as_image_generated_without_preview() {
        use crate::testing::StubChannel;

        let manager = Arc::new(crate::channels::ChannelManager::new());
        let mut captures = Vec::new();
        for name in ["gateway", "xmpp"] {
            let (stub, _tx) = StubChannel::new(name);
            captures.push((name, stub.captured_statuses_handle()));
            manager.add(Box::new(stub)).await;
        }
        let state = make_expected_test_state(Arc::new(TestStore::new()));
        state
            .effect_adapter
            .tools()
            .register(Arc::new(SentinelImageTool))
            .await;
        let data_url = format!("data:image/png;base64,{TINY_PNG_B64}");

        for (channel, statuses) in &captures {
            let thread_id = lunarwing_engine::ThreadId::new();
            let event = run_image_action(&state, thread_id, "image-call", channel).await;
            // The engine's own event still carries the (truncated) preview.
            assert!(matches!(
                &event.kind,
                lunarwing_engine::EventKind::ActionExecuted { result_preview: Some(preview), .. }
                    if !preview.is_empty()
            ));
            let message = IncomingMessage::new(*channel, "alice", "draw a cat");

            deliver_thread_event(&manager, &state, &message, &thread_id.to_string(), &event).await;

            let captured = std::mem::take(&mut *statuses.lock().expect("poisoned"));
            let started = captured
                .iter()
                .position(|status| matches!(status, StatusUpdate::ToolStarted { .. }));
            let image = captured.iter().position(|status| {
                matches!(status, StatusUpdate::ImageGenerated { data_url: url, path: None }
                    if *url == data_url)
            });
            let completed = captured.iter().position(|status| {
                matches!(status, StatusUpdate::ToolCompleted { success: true, .. })
            });
            let (Some(started), Some(image), Some(completed)) = (started, image, completed) else {
                panic!("{channel}: tool start, image and completion expected, got {captured:?}");
            };
            assert!(
                started < image && image < completed,
                "{channel}: {captured:?}"
            );
            assert!(
                !captured
                    .iter()
                    .any(|status| matches!(status, StatusUpdate::ToolResult { .. })),
                "{channel}: the preview must not be sent with the image"
            );

            // The image is delivered once; the same event again shows the preview.
            deliver_thread_event(&manager, &state, &message, &thread_id.to_string(), &event).await;
            let repeated = std::mem::take(&mut *statuses.lock().expect("poisoned"));
            assert!(
                repeated
                    .iter()
                    .any(|status| matches!(status, StatusUpdate::ToolResult { .. })),
                "{channel}: {repeated:?}"
            );
            assert!(
                !repeated
                    .iter()
                    .any(|status| matches!(status, StatusUpdate::ImageGenerated { .. })),
                "{channel}: {repeated:?}"
            );
        }
    }

    #[tokio::test]
    async fn parked_image_never_replaces_another_tools_result() {
        use crate::testing::StubChannel;

        let manager = Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("gateway");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;
        let state = make_expected_test_state(Arc::new(TestStore::new()));
        state
            .effect_adapter
            .tools()
            .register(Arc::new(SentinelImageTool))
            .await;
        let thread_id = lunarwing_engine::ThreadId::new();
        run_image_action(&state, thread_id, "reused-id", "gateway").await;

        // A model that reuses call ids: a later shell call with the same id keeps its
        // own result, and the parked image stays for its own event.
        let shell = lunarwing_engine::ThreadEvent::new(
            thread_id,
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: lunarwing_engine::StepId::new(),
                action_name: "shell".into(),
                call_id: "reused-id".into(),
                duration_ms: 3,
                params_summary: Some("ls".into()),
                result_preview: Some("file.txt".into()),
            },
        );
        let message = IncomingMessage::new("gateway", "alice", "list files");
        deliver_thread_event(&manager, &state, &message, &thread_id.to_string(), &shell).await;

        let captured = statuses.lock().expect("poisoned").clone();
        assert!(captured.iter().any(|status| matches!(
            status,
            StatusUpdate::ToolResult { preview, .. } if preview == "file.txt"
        )));
        assert!(
            !captured
                .iter()
                .any(|status| matches!(status, StatusUpdate::ImageGenerated { .. }))
        );
        assert!(
            state
                .effect_adapter
                .take_generated_image(thread_id, "reused-id")
                .is_some()
        );
    }

    #[test]
    fn saved_thread_events_reconstruct_tool_history_in_order() {
        let thread_id = lunarwing_engine::ThreadId::new();
        let events = vec![
            lunarwing_engine::ThreadEvent::new(
                thread_id,
                lunarwing_engine::EventKind::ActionExecuted {
                    step_id: lunarwing_engine::StepId::new(),
                    action_name: "shell".into(),
                    call_id: "call-before".into(),
                    duration_ms: 5,
                    params_summary: None,
                    result_preview: Some("output text".into()),
                },
            ),
            lunarwing_engine::ThreadEvent::new(
                thread_id,
                lunarwing_engine::EventKind::ApprovalReceived {
                    call_id: "call-approved".into(),
                    approved: true,
                },
            ),
            lunarwing_engine::ThreadEvent::new(
                thread_id,
                lunarwing_engine::EventKind::ActionFailed {
                    step_id: lunarwing_engine::StepId::new(),
                    action_name: "http".into(),
                    call_id: "call-after".into(),
                    error: "timeout".into(),
                    params_summary: None,
                },
            ),
        ];

        let summaries = tool_call_summaries(&events);
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0]["call_id"], "call-before");
        assert_eq!(summaries[0]["result_preview"], "output text");
        assert_eq!(summaries[1]["call_id"], "call-after");
        assert_eq!(summaries[1]["error"], "timeout");

        let now = chrono::Utc::now();
        let message =
            |role: &str, content: &str, offset_ms: i64| crate::history::ConversationMessage {
                id: uuid::Uuid::new_v4(),
                role: role.into(),
                content: content.into(),
                created_at: now + chrono::TimeDelta::milliseconds(offset_ms),
            };
        let json = serde_json::to_string(&summaries).unwrap();
        let messages = vec![
            message("user", "run tools", 0),
            message("tool_calls", &json, 100),
            message("assistant", "done", 200),
        ];

        let turns = crate::channels::web::util::build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].tool_calls.len(), 2);
        assert_eq!(turns[0].tool_calls[0].name, "shell");
        assert_eq!(
            turns[0].tool_calls[0].result_preview.as_deref(),
            Some("output text")
        );
        assert_eq!(turns[0].tool_calls[1].name, "http");
        assert_eq!(turns[0].tool_calls[1].error.as_deref(), Some("timeout"));
        assert_eq!(
            turns[0]
                .reasoning
                .as_ref()
                .expect("reasoning summary")
                .decisions
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn saved_thread_tool_history_serializes_from_store() {
        let store = Arc::new(TestStore::new());
        let mut thread = lunarwing_engine::Thread::new(
            "run a tool",
            lunarwing_engine::ThreadType::Foreground,
            lunarwing_engine::ProjectId::new(),
            "alice",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.add_event(lunarwing_engine::EventKind::ActionExecuted {
            step_id: lunarwing_engine::StepId::new(),
            action_name: "shell".into(),
            call_id: "call-1".into(),
            duration_ms: 5,
            params_summary: None,
            result_preview: Some("saved output".into()),
        });
        let thread_id = thread.id;
        store.save_thread(&thread).await.unwrap();
        let store: Arc<dyn lunarwing_engine::Store> = store;

        let json = load_tool_calls_json(&store, thread_id)
            .await
            .expect("saved tool history should serialize");
        let summaries: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0]["name"], "shell");
        assert_eq!(summaries[0]["call_id"], "call-1");
        assert_eq!(summaries[0]["result_preview"], "saved output");
    }

    #[test]
    fn resolved_action_event_preserves_pending_identity_and_output() {
        let pending = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let step_id = lunarwing_engine::StepId::new();
        let result = lunarwing_engine::ActionResult {
            call_id: String::new(),
            action_name: pending.action_name.clone(),
            output: serde_json::json!("approved output"),
            is_error: false,
            duration: std::time::Duration::from_millis(8),
        };

        let event = resolved_action_event(&pending, step_id, &result);

        assert!(matches!(
            event,
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: actual_step_id,
                ref action_name,
                ref call_id,
                duration_ms: 8,
                result_preview: Some(ref preview),
                ..
            } if actual_step_id == step_id
                && action_name == &pending.action_name
                && call_id == &pending.call_id
                && preview == "approved output"
        ));
    }

    #[test]
    fn gateway_status_metadata_extends_instead_of_replacing_original() {
        let message =
            IncomingMessage::new("gateway", "alice", "hello").with_metadata(serde_json::json!({
                "user_id": "alice",
                "client_marker": "keep-me"
            }));

        let metadata = engine_status_metadata(&message, "engine-thread");
        assert_eq!(metadata["user_id"], "alice");
        assert_eq!(metadata["client_marker"], "keep-me");
        assert_eq!(metadata["thread_id"], "engine-thread");
    }

    #[test]
    fn non_gateway_status_metadata_is_passed_through_unchanged() {
        let message = IncomingMessage::new("xmpp", "alice", "hi")
            .with_metadata(serde_json::json!({"xmpp_room": "room@example.org"}));
        let metadata = engine_status_metadata(&message, "engine-thread");
        assert_eq!(
            metadata,
            serde_json::json!({"xmpp_room": "room@example.org"})
        );
    }

    #[test]
    fn engine_error_does_not_report_a_nil_job_id() {
        let error = engine_err(
            "pending gate insert",
            crate::gate::store::GateStoreError::AlreadyExists,
        );
        assert_eq!(
            error.to_string(),
            "Engine V2 error during pending gate insert: a gate is already pending for this thread"
        );
        assert!(
            !error
                .to_string()
                .contains("00000000-0000-0000-0000-000000000000")
        );
    }

    #[tokio::test]
    async fn pending_gate_approval_returns_empty_and_sends_one_status() {
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let message = IncomingMessage::new("xmpp", "alice", "run a tool");
        let gate = sample_pending_gate(
            "alice",
            lunarwing_engine::ThreadId::new(),
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );

        let result = insert_and_notify_pending_gate(&manager, &state, &message, gate)
            .await
            .expect("gate notify should succeed");

        // The status carries the prompt; the bridge returns the empty sentinel
        // so no duplicate terminal message is sent (would double-prompt WASM).
        assert_eq!(result, Some(String::new()));

        // Exactly one ApprovalNeeded status reached the channel.
        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        assert!(matches!(captured[0], StatusUpdate::ApprovalNeeded { .. }));
    }

    #[tokio::test]
    async fn execute_time_gate_uses_shared_notification_path() {
        use crate::testing::StubChannel;
        use futures::StreamExt;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let store = Arc::new(TestStore::new());
        let mut state = make_expected_test_state(store);
        let sse = Arc::new(SseManager::new());
        let mut events = sse
            .subscribe_raw(Some("alice".to_string()))
            .expect("SSE subscription should be available");
        state.sse = Some(sse);

        let message = IncomingMessage::new("xmpp", "alice", "run a tool");
        let conversation_id = lunarwing_engine::ConversationId::new();
        let thread_id = lunarwing_engine::ThreadId::new();
        let outcome = ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "http".into(),
            call_id: "call-http".into(),
            parameters: serde_json::json!({"url": "https://example.com", "method": "POST"}),
            resume_kind: lunarwing_engine::ResumeKind::Approval { allow_always: true },
            resume_output: None,
        };

        let result = persist_and_notify_thread_gate(
            &manager,
            &state,
            &message,
            conversation_id,
            thread_id,
            outcome,
        )
        .await
        .expect("execute-time gate should be persisted and announced");

        assert_eq!(result, Some(String::new()));
        let pending = state.pending_gates.list_for_user("alice").await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].thread_id, thread_id);
        assert_eq!(pending[0].conversation_id, conversation_id);
        assert_eq!(pending[0].action_name, "http");

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .expect("GateRequired should be broadcast")
            .expect("SSE stream should remain open");
        assert!(matches!(
            event,
            crate::channels::web::types::SseEvent::GateRequired {
                ref request_id,
                ref tool_name,
                thread_id: Some(ref event_thread_id),
                ..
            } if request_id == &pending[0].request_id.to_string()
                && tool_name == "http"
                && event_thread_id == &thread_id.to_string()
        ));

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        assert!(matches!(captured[0], StatusUpdate::ApprovalNeeded { .. }));
    }

    #[tokio::test]
    async fn mission_gate_prompt_redacts_webhook_secret() {
        // WI#308 (run-33 AQ-2/AQ-9): every display surface of a mission
        // approval prompt is redacted while the persisted gate keeps the real
        // parameters for execution, and a run-spawning verb's prompt discloses
        // that mission runs execute unsupervised.
        use crate::testing::StubChannel;
        use futures::StreamExt;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let store = Arc::new(TestStore::new());
        let mut state = make_expected_test_state(store);
        let sse = Arc::new(SseManager::new());
        let mut events = sse
            .subscribe_raw(Some("alice".to_string()))
            .expect("SSE subscription should be available");
        state.sse = Some(sse);

        let message = IncomingMessage::new("xmpp", "alice", "run a tool");
        let conversation_id = lunarwing_engine::ConversationId::new();
        let thread_id = lunarwing_engine::ThreadId::new();
        let secret = "whsec-live-signing-key";
        let outcome = ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "mission_create".into(),
            call_id: "call-mission-create".into(),
            parameters: serde_json::json!({
                "name": "digest",
                "goal": "summarize the day",
                "cadence": "webhook:events",
                "webhook_secret": secret,
            }),
            resume_kind: lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
            resume_output: None,
        };

        let result = persist_and_notify_thread_gate(
            &manager,
            &state,
            &message,
            conversation_id,
            thread_id,
            outcome,
        )
        .await
        .expect("mission gate should be persisted and announced");
        assert_eq!(result, Some(String::new()));

        let pending = state.pending_gates.list_for_user("alice").await;
        assert_eq!(pending.len(), 1);
        // The persisted gate keeps the real parameters for execution…
        assert_eq!(pending[0].parameters["webhook_secret"], secret);
        // …while every display surface is redacted.
        let display = pending[0]
            .display_parameters
            .clone()
            .expect("display parameters");
        assert_eq!(display["webhook_secret"], "[REDACTED]");
        assert_eq!(display["name"], "digest");
        assert!(
            pending[0].description.contains("unsupervised"),
            "run-spawning approvals must disclose unsupervised runs: {}",
            pending[0].description
        );
        // WI#356 (run-40 BF-1): the prompt must also disclose the fan-out —
        // the spawned thread may steer any of the owner's missions.
        assert!(
            pending[0]
                .description
                .contains("may steer any of your missions"),
            "run-spawning approvals must disclose the fan-out: {}",
            pending[0].description
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .expect("GateRequired should be broadcast")
            .expect("SSE stream should remain open");
        match event {
            crate::channels::web::types::SseEvent::GateRequired {
                ref parameters,
                ref tool_name,
                ..
            } => {
                assert_eq!(tool_name, "mission_create");
                assert!(parameters.contains("[REDACTED]"), "{parameters}");
                assert!(!parameters.contains(secret), "{parameters}");
            }
            other => panic!("expected GateRequired, got {other:?}"),
        }

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        match &captured[0] {
            StatusUpdate::ApprovalNeeded {
                parameters,
                allow_always,
                ..
            } => {
                assert_eq!(parameters["webhook_secret"], "[REDACTED]");
                assert!(!parameters.to_string().contains(secret));
                assert!(!allow_always);
            }
            other => panic!("expected ApprovalNeeded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_gate_prompt_redacts_credentials() {
        // WI#392 (FI-5): the approval prompt's display_parameters used only
        // the tool's sensitive_params — empty for http — so raw
        // `Authorization` headers and `?api_key=…` URLs reached channels and
        // the web UI even though the persisted event was redacted.
        use crate::testing::StubChannel;
        use futures::StreamExt;

        struct GateHttpTool;
        #[async_trait::async_trait]
        impl crate::tools::Tool for GateHttpTool {
            fn name(&self) -> &str {
                "http"
            }
            fn description(&self) -> &str {
                "test double for the http surface"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                _: serde_json::Value,
                _: &crate::context::JobContext,
            ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
                unreachable!("a gated tool must never execute in this test")
            }
        }

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let store = Arc::new(TestStore::new());
        let mut state = make_expected_test_state(store);
        state
            .effect_adapter
            .tools()
            .register_sync(Arc::new(GateHttpTool));
        let sse = Arc::new(SseManager::new());
        let mut events = sse
            .subscribe_raw(Some("alice".to_string()))
            .expect("SSE subscription should be available");
        state.sse = Some(sse);

        let message = IncomingMessage::new("xmpp", "alice", "run a tool");
        let conversation_id = lunarwing_engine::ConversationId::new();
        let thread_id = lunarwing_engine::ThreadId::new();
        let header_secret = "prompt-header-secret";
        let query_secret = "prompt-query-secret";
        let bearer = format!("Bearer {header_secret}");
        let outcome = ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "http".into(),
            call_id: "call-http".into(),
            parameters: serde_json::json!({
                "method": "GET",
                "url": format!("https://api.example.com/data?api_key={query_secret}&page=2"),
                "headers": {"Authorization": bearer},
            }),
            resume_kind: lunarwing_engine::ResumeKind::Approval { allow_always: true },
            resume_output: None,
        };

        let result = persist_and_notify_thread_gate(
            &manager,
            &state,
            &message,
            conversation_id,
            thread_id,
            outcome,
        )
        .await
        .expect("http gate should be persisted and announced");
        assert_eq!(result, Some(String::new()));

        let pending = state.pending_gates.list_for_user("alice").await;
        assert_eq!(pending.len(), 1);
        // The persisted gate keeps the real parameters for execution…
        assert_eq!(pending[0].parameters["headers"]["Authorization"], bearer);
        assert!(
            pending[0].parameters["url"]
                .as_str()
                .expect("url")
                .contains(query_secret)
        );
        // …while every display surface is redacted.
        let display = pending[0]
            .display_parameters
            .clone()
            .expect("display parameters");
        let display_serialized = display.to_string();
        assert!(
            !display_serialized.contains(header_secret),
            "header credential leaked: {display_serialized}"
        );
        assert!(
            !display_serialized.contains(query_secret),
            "query credential leaked: {display_serialized}"
        );
        assert_eq!(display["headers"]["Authorization"], "[REDACTED]");
        assert!(
            display["url"].as_str().expect("url").contains("page=2"),
            "safe query param dropped: {display_serialized}"
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .expect("GateRequired should be broadcast")
            .expect("SSE stream should remain open");
        match event {
            crate::channels::web::types::SseEvent::GateRequired {
                ref parameters,
                ref tool_name,
                ..
            } => {
                assert_eq!(tool_name, "http");
                assert!(parameters.contains("[REDACTED]"), "{parameters}");
                assert!(!parameters.contains(header_secret), "{parameters}");
                assert!(!parameters.contains(query_secret), "{parameters}");
            }
            other => panic!("expected GateRequired, got {other:?}"),
        }

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        match &captured[0] {
            StatusUpdate::ApprovalNeeded { parameters, .. } => {
                assert_eq!(parameters["headers"]["Authorization"], "[REDACTED]");
                assert!(!parameters.to_string().contains(header_secret));
                assert!(!parameters.to_string().contains(query_secret));
            }
            other => panic!("expected ApprovalNeeded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_gate_prompt_redacts_credentials_without_a_registry_tool() {
        // Run-131 IM-4: the no-registry-tool fallback branch of
        // `persist_and_notify_thread_gate` (e.g. an extension unloaded
        // mid-gate) must still apply the http surface instead of cloning raw
        // parameters. Same shape as `http_gate_prompt_redacts_credentials`
        // but with no `http` tool registered.
        use crate::testing::StubChannel;

        let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
        let (stub, _tx) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);

        let message = IncomingMessage::new("xmpp", "alice", "run a tool");
        let conversation_id = lunarwing_engine::ConversationId::new();
        let thread_id = lunarwing_engine::ThreadId::new();
        let header_secret = "fallback-header-secret";
        let query_secret = "fallback-query-secret";
        let outcome = ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "http".into(),
            call_id: "call-http-unregistered".into(),
            parameters: serde_json::json!({
                "method": "GET",
                "url": format!("https://api.example.com/data?api_key={query_secret}&page=2"),
                "headers": {"Authorization": format!("Bearer {header_secret}")},
            }),
            resume_kind: lunarwing_engine::ResumeKind::Approval { allow_always: true },
            resume_output: None,
        };

        let result = persist_and_notify_thread_gate(
            &manager,
            &state,
            &message,
            conversation_id,
            thread_id,
            outcome,
        )
        .await
        .expect("http gate should be persisted and announced");
        assert_eq!(result, Some(String::new()));

        let pending = state.pending_gates.list_for_user("alice").await;
        assert_eq!(pending.len(), 1);
        // The persisted gate keeps the real parameters for execution…
        assert!(
            pending[0].parameters["url"]
                .as_str()
                .expect("url")
                .contains(query_secret)
        );
        // …while the display copy is redacted even with no registry tool.
        let display = pending[0]
            .display_parameters
            .clone()
            .expect("display parameters");
        let display_serialized = display.to_string();
        assert!(
            !display_serialized.contains(header_secret),
            "header credential leaked: {display_serialized}"
        );
        assert!(
            !display_serialized.contains(query_secret),
            "query credential leaked: {display_serialized}"
        );
        assert!(
            display["url"].as_str().expect("url").contains("page=2"),
            "safe query param dropped: {display_serialized}"
        );

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        match &captured[0] {
            StatusUpdate::ApprovalNeeded { parameters, .. } => {
                assert!(!parameters.to_string().contains(header_secret));
                assert!(!parameters.to_string().contains(query_secret));
            }
            other => panic!("expected ApprovalNeeded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn run_spawning_gate_prompts_disclose_mission_fanout() {
        // WI#356 (run-40 BF-1): every run-spawning verb's approval prompt
        // discloses that the approved run is unsupervised and may steer any
        // of the owner's missions; a non-run-spawning verb keeps the plain
        // description.
        use crate::testing::StubChannel;

        async fn gate_description_for(action_name: &str) -> String {
            let manager = std::sync::Arc::new(crate::channels::ChannelManager::new());
            let (stub, _tx) = StubChannel::new("xmpp");
            manager.add(Box::new(stub)).await;
            let store = Arc::new(TestStore::new());
            let state = make_expected_test_state(store);
            let message = IncomingMessage::new("xmpp", "alice", "run a tool");
            let outcome = ThreadOutcome::GatePaused {
                gate_name: "approval".into(),
                action_name: action_name.into(),
                call_id: format!("call-{action_name}"),
                parameters: serde_json::json!({"name": "digest"}),
                resume_kind: lunarwing_engine::ResumeKind::Approval {
                    allow_always: false,
                },
                resume_output: None,
            };
            persist_and_notify_thread_gate(
                &manager,
                &state,
                &message,
                lunarwing_engine::ConversationId::new(),
                lunarwing_engine::ThreadId::new(),
                outcome,
            )
            .await
            .expect("mission gate should be persisted and announced");
            let pending = state.pending_gates.list_for_user("alice").await;
            assert_eq!(pending.len(), 1, "{action_name}: one gate persisted");
            pending[0].description.clone()
        }

        for verb in crate::bridge::effect_adapter::MISSION_RUN_SPAWNING_ACTION_NAMES {
            let description = gate_description_for(verb).await;
            assert!(
                description.contains("unsupervised")
                    && description.contains("may steer any of your missions"),
                "{verb} approval must disclose the unsupervised fan-out: {description}"
            );
        }

        let plain = gate_description_for("mission_pause").await;
        assert!(
            !plain.contains("unsupervised"),
            "a non-run-spawning verb keeps the plain description: {plain}"
        );
    }

    // ── Phase 5: scoped control routing ──────────────────────────

    fn gate_in_conversation(
        user_id: &str,
        source_channel: &str,
        conversation_id: lunarwing_engine::ConversationId,
        resume_kind: lunarwing_engine::ResumeKind,
    ) -> PendingGate {
        let thread_id = lunarwing_engine::ThreadId::new();
        PendingGate {
            request_id: uuid::Uuid::new_v4(),
            gate_name: resume_kind.kind_name().to_string(),
            user_id: user_id.into(),
            thread_id,
            conversation_id,
            source_channel: source_channel.into(),
            action_name: "shell".into(),
            call_id: format!("call-{thread_id}"),
            parameters: serde_json::json!({}),
            display_parameters: None,
            description: "gate".into(),
            resume_kind,
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + DEFAULT_PENDING_GATE_EXPIRY,
            original_message: None,
            resume_output: None,
        }
    }

    #[tokio::test]
    async fn approval_matcher_is_conversation_scoped() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);

        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-b", "alice")
            .await
            .unwrap();

        let gate_a = gate_in_conversation(
            "alice",
            "gateway",
            conv_a,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let gate_b = gate_in_conversation(
            "alice",
            "gateway",
            conv_b,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let tid_a = gate_a.thread_id;
        state.pending_gates.insert(gate_a).await.unwrap();
        state.pending_gates.insert(gate_b).await.unwrap();

        // A "yes" scoped to thread-a resolves only thread-a's gate, never B's.
        let msg =
            IncomingMessage::new("gateway", "alice", "yes").with_conversation_scope("thread-a");
        let matched = matching_engine_approval_gate(&state, &msg, None).await;
        assert_eq!(matched.map(|gate| gate.thread_id), Some(tid_a));
    }

    #[tokio::test]
    async fn pending_gate_blocks_only_its_scoped_conversation() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-b", "alice")
            .await
            .unwrap();
        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "gateway",
                conv_a,
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();

        let message_a = IncomingMessage::new("gateway", "alice", "another request")
            .with_conversation_scope("thread-a");
        let message_b = IncomingMessage::new("gateway", "alice", "unrelated request")
            .with_conversation_scope("thread-b");

        assert!(has_scoped_pending_gate(&state, &message_a).await);
        assert!(!has_scoped_pending_gate(&state, &message_b).await);
    }

    #[tokio::test]
    async fn approval_matcher_ignores_authentication_gates() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);
        let conv = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "gateway",
                conv,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "github".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        let msg =
            IncomingMessage::new("gateway", "alice", "yes").with_conversation_scope("thread-a");
        assert!(
            matching_engine_approval_gate(&state, &msg, None)
                .await
                .is_none(),
            "authentication gates must not be classified as approvals"
        );
    }

    #[tokio::test]
    async fn has_active_engine_thread_is_scoped() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;
        let mut events = state.thread_manager.subscribe_events();

        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        let tid_a = state
            .conversation_manager
            .handle_user_message(
                conv_a,
                "hi",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();

        let wait = async {
            while let Ok(evt) = events.recv().await {
                if matches!(evt.kind, lunarwing_engine::EventKind::ResponseDelta { .. }) {
                    break;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait)
            .await
            .expect("stream should start");

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let scoped_a =
            IncomingMessage::new("gateway", "alice", "/stop").with_conversation_scope("thread-a");
        let scoped_b =
            IncomingMessage::new("gateway", "alice", "/stop").with_conversation_scope("thread-b");
        assert!(has_active_engine_thread(&scoped_a).await);
        assert!(!has_active_engine_thread(&scoped_b).await);

        // Clean up the running thread and clear global engine state.
        {
            let guard = lock.read().await;
            let state = guard.as_ref().unwrap();
            let _ = state.thread_manager.stop_thread(tid_a, "alice").await;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.thread_manager.join_thread(tid_a),
            )
            .await;
        }
        *lock.write().await = None;
    }

    // ── WI#502: forged gateway thread id ────────────────────────

    /// The gateway router hands the caller-supplied `thread_id` straight to the
    /// engine as `preferred_thread_id`. A second user sending with the first
    /// user's UUID must be refused and the victim's record left byte-identical
    /// (WI#502 acceptance, exercised through the same
    /// `conversation_manager.handle_user_message` entry the router uses).
    #[tokio::test]
    async fn forged_gateway_thread_id_cannot_overwrite_another_users_thread() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(Arc::clone(&store));
        let project_id = state.default_project_id;

        let mut victim = lunarwing_engine::Thread::new(
            "victim goal",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "victim",
            ThreadConfig::default(),
        );
        victim.state = lunarwing_engine::ThreadState::Done;
        victim.add_message(lunarwing_engine::ThreadMessage::user("victim private"));
        let victim_id = victim.id;
        store.save_thread(&victim).await.unwrap();
        let before = serde_json::to_value(store.load_thread(victim_id).await.unwrap().unwrap())
            .expect("serialize victim thread");

        let attacker_conv = state
            .conversation_manager
            .get_or_create_conversation("gateway:attacker-thread", "attacker")
            .await
            .unwrap();
        // Exactly what the router derives from the gateway message scope
        // (`parse_engine_thread_id(message.conversation_scope())`).
        let forged = IncomingMessage::new("gateway", "attacker", "attacker message")
            .with_conversation_scope(victim_id.to_string());
        let preferred_thread_id = parse_engine_thread_id(forged.conversation_scope());
        assert_eq!(preferred_thread_id, Some(victim_id));

        let error = state
            .conversation_manager
            .handle_user_message(
                attacker_conv,
                "attacker message",
                project_id,
                "attacker",
                ThreadConfig::default(),
                preferred_thread_id,
            )
            .await
            .expect_err("a forged gateway thread_id must be refused");
        assert!(
            matches!(error, lunarwing_engine::EngineError::AccessDenied { .. }),
            "expected AccessDenied, got {error:?}"
        );

        let after = serde_json::to_value(store.load_thread(victim_id).await.unwrap().unwrap())
            .expect("serialize victim thread");
        assert_eq!(
            after, before,
            "the victim's thread record is byte-identical"
        );
        assert!(
            !state.thread_manager.is_running(victim_id).await,
            "no live thread may be registered under the victim's id"
        );

        // The attacker still gets a working (fresh) thread for the same turn.
        let fresh = state
            .conversation_manager
            .handle_user_message(
                attacker_conv,
                "attacker message",
                project_id,
                "attacker",
                ThreadConfig::default(),
                None,
            )
            .await
            .expect("the attacker's own turn still proceeds");
        assert_ne!(fresh, victim_id);
        let _ = state.thread_manager.stop_thread(fresh, "attacker").await;
    }

    #[tokio::test]
    async fn completed_thread_gate_makes_scoped_engine_state_interruptible() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "gateway",
                conv_a,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "fixture".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let scoped_a = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("thread-a");
        let scoped_b = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("thread-b");
        assert!(!has_active_engine_thread(&scoped_a).await);
        assert!(has_interruptible_engine_state(&scoped_a).await);
        assert!(!has_interruptible_engine_state(&scoped_b).await);

        *lock.write().await = None;
    }

    // ── Phase 4: scoped interrupt + outcome mapping ──────────────

    #[test]
    fn engine_conversation_key_includes_non_gateway_scope() {
        let msg =
            IncomingMessage::new("xmpp", "alice", "hi").with_conversation_scope("room@example.org");
        assert_eq!(engine_conversation_key(&msg), "xmpp:room@example.org");
    }

    #[test]
    fn engine_conversation_key_without_scope_is_channel() {
        let msg = IncomingMessage::new("gateway", "alice", "hi");
        assert_eq!(engine_conversation_key(&msg), "gateway");
    }

    #[test]
    fn stopped_outcome_uses_empty_response_sentinel() {
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::Stopped),
            Some(String::new())
        );
    }

    #[test]
    fn completed_outcome_returns_its_text() {
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::Completed {
                response: Some("final".into()),
            }),
            Some("final".into())
        );
    }

    #[test]
    fn completed_outcome_without_text_uses_empty_response_sentinel() {
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::Completed { response: None }),
            Some(String::new())
        );
    }

    #[test]
    fn thread_outcome_response_maps_terminal_outcomes() {
        // The normal outbound handler relies on this mapping for terminal
        // delivery now that the direct SSE Response is gone.
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::MaxIterations),
            Some(
                "Reached maximum iterations after a final recovery attempt. Retry with narrower scope or a higher iteration limit."
                    .into()
            )
        );
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::Failed {
                kind: lunarwing_engine::ThreadFailureKind::Unknown,
                error: "private engine detail".into()
            }),
            Some("Error: The turn failed before it finished. Please try again.".into())
        );
        assert_eq!(
            thread_outcome_response(&ThreadOutcome::Failed {
                kind: lunarwing_engine::ThreadFailureKind::Orchestrator,
                error: "actionable failure".into()
            }),
            Some("Error: actionable failure".into())
        );
    }

    #[test]
    fn engine_v2_channel_policy_is_gateway_default_and_exact_opt_in() {
        let cases = [
            (false, None, "gateway", false),
            (false, Some("xmpp"), "xmpp", false),
            (true, None, "gateway", true),
            (true, None, "xmpp", false),
            (true, Some(""), "gateway", true),
            (true, Some(""), "darkirc", false),
            (true, Some(" xmpp, DARKIRC ,weechat "), "xmpp", true),
            (true, Some(" xmpp, DARKIRC ,weechat "), "darkirc", true),
            (true, Some(" xmpp, DARKIRC ,weechat "), "weechat", true),
            (true, Some("notxmpp"), "xmpp", false),
            (true, Some("xmpp-extra"), "xmpp", false),
            (true, Some("telegram"), "telegram", false),
            (true, Some(",,xmpp,,"), "xmpp", true),
        ];

        for (engine_enabled, configured, channel, expected) in cases {
            assert_eq!(
                engine_v2_channel_allowed(engine_enabled, configured, channel),
                expected,
                "enabled={engine_enabled}, configured={configured:?}, channel={channel}",
            );
        }
    }

    /// Backend whose stream emits one delta then stays pending, so only a stop
    /// ends it.
    struct InterruptTestLlm;

    #[async_trait::async_trait]
    impl lunarwing_engine::LlmBackend for InterruptTestLlm {
        async fn complete(
            &self,
            _: &[lunarwing_engine::ThreadMessage],
            _: &[lunarwing_engine::ActionDef],
            _: &lunarwing_engine::LlmCallConfig,
        ) -> Result<lunarwing_engine::LlmOutput, lunarwing_engine::EngineError> {
            Err(lunarwing_engine::EngineError::Llm {
                kind: lunarwing_engine::ModelFailureKind::Internal,
                reason: "blocking completion must not be called".into(),
            })
        }

        async fn complete_stream<'a>(
            &'a self,
            _: &[lunarwing_engine::ThreadMessage],
            _: &[lunarwing_engine::ActionDef],
            _: &lunarwing_engine::LlmCallConfig,
        ) -> Result<lunarwing_engine::LlmStream<'a>, lunarwing_engine::EngineError> {
            use futures::StreamExt;
            Ok(
                futures::stream::iter([Ok(lunarwing_engine::LlmStreamChunk::TextDelta(
                    "before-cancel".into(),
                ))])
                .chain(futures::stream::pending())
                .boxed(),
            )
        }

        fn model_name(&self) -> &str {
            "interrupt-pending"
        }
    }

    struct InterruptTestEffects;

    #[async_trait::async_trait]
    impl lunarwing_engine::EffectExecutor for InterruptTestEffects {
        async fn execute_action(
            &self,
            _: &str,
            _: serde_json::Value,
            _: &lunarwing_engine::CapabilityLease,
            _: &lunarwing_engine::ThreadExecutionContext,
        ) -> Result<lunarwing_engine::ActionResult, lunarwing_engine::EngineError> {
            unreachable!("pending stream never reaches action execution")
        }

        async fn available_actions(
            &self,
            _: &[lunarwing_engine::CapabilityLease],
        ) -> Result<Vec<lunarwing_engine::ActionDef>, lunarwing_engine::EngineError> {
            Ok(vec![])
        }
    }

    // WI#1215: exercise the workspace serializer and global sweep across
    // cold HybridStore instances. The engine tests capture the live provider
    // cuts; here a spent retry and a reported interruption on the same mission
    // must remain separate across durable round trips.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn workspace_recovery_refuses_spent_forced_request() {
        use lunarwing_engine::{Mission, MissionCadence, Thread, ThreadState, ThreadType};

        let (db, _dir) = crate::testing::test_db().await;
        let workspace = Arc::new(crate::workspace::Workspace::new_with_db("alice", db));
        let project = lunarwing_engine::ProjectId::new();
        let mut mission = Mission::new(project, "alice", "probe", "probe", MissionCadence::Manual);
        let mut thread = Thread::new(
            "probe",
            ThreadType::Mission,
            project,
            "alice",
            ThreadConfig::default(),
        );
        thread.transition_to(ThreadState::Running, None).unwrap();
        thread.metadata = serde_json::json!({
            "runtime_checkpoint": {
                "origin": "in_run",
                "persisted_state": {
                    "trigger_payload": {"source_thread_id": "src-1"},
                    "_failure_recovery": {
                        "schema_version": 1,
                        "active_terminal": "no_progress",
                        "final_text_used": true,
                        "pending_final_text": null,
                        "model_recovery_total_attempts": 1,
                        "pending_model_error": {"kind": "transient"}
                    }
                }
            }
        });
        mission.record_thread(thread.id);
        // Another fire lost both terminal writes. Its interruption has rolled
        // out of the history, leaving only the mission's per-thread record.
        let mut stale = Thread::new(
            "probe",
            ThreadType::Mission,
            project,
            "alice",
            ThreadConfig::default(),
        );
        stale.transition_to(ThreadState::Running, None).unwrap();
        stale.metadata = serde_json::json!({
            "runtime_checkpoint": {"origin": "in_run", "persisted_state": {"last_return": 7}}
        });
        mission.record_thread(stale.id);
        mission.pending_interrupted_threads.insert(stale.id);
        let writer = HybridStore::new(Some(workspace.clone()));
        writer.save_mission(&mission).await.unwrap();
        writer.save_thread(&thread).await.unwrap();
        writer.save_thread(&stale).await.unwrap();
        drop(writer);

        for first_boot in [true, false] {
            let store = Arc::new(HybridStore::new(Some(workspace.clone())));
            store.load_state_from_workspace().await.unwrap();
            let before = store.list_all_threads_global().await.unwrap();
            assert_eq!(before.len(), 2);
            if first_boot {
                let spent = before.iter().find(|row| row.id == thread.id).unwrap();
                assert_eq!(spent.metadata, thread.metadata);
            }
            let tm = Arc::new(ThreadManager::new(
                Arc::new(InterruptTestLlm),
                Arc::new(InterruptTestEffects),
                store.clone(),
                Arc::new(CapabilityRegistry::new()),
                Arc::new(LeaseManager::new()),
                Arc::new(PolicyEngine::new()),
            ));
            let mgr = Arc::new(MissionManager::new(store.clone(), tm.clone()));
            mgr.arm_retry_wake().await;
            tm.recover_all_threads_global().await.unwrap();
            mgr.bootstrap_project(project).await.unwrap();
            mgr.bootstrap_all_projects().await.unwrap();
            assert!(mgr.resume_recoverable_threads().await.unwrap().is_empty());
            assert!(
                mgr.recover_pending_mission_retries()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let recorded = mgr.record_restart_interrupted_missions().await.unwrap();
            assert_eq!(recorded.len(), usize::from(first_boot));
            let saved = store.load_thread(thread.id).await.unwrap().unwrap();
            assert!(saved.is_failed_by_restart() && saved.is_restart_failure_recorded());
            let repaired = store.load_thread(stale.id).await.unwrap().unwrap();
            assert_eq!(repaired.state, ThreadState::Failed);
            assert!(repaired.metadata.get("runtime_checkpoint").is_none());
            let saved = store.load_mission(mission.id).await.unwrap().unwrap();
            assert_eq!(saved.thread_history, [thread.id, stale.id]);
            assert!(saved.pending_interrupted_threads.is_empty());
            assert_eq!(saved.approach_history.len(), 1);
            assert!(saved.approach_history[0].contains(&thread.id.to_string()));
            mgr.shutdown().await;
        }
    }

    fn make_interrupt_test_state(store: Arc<TestStore>) -> EngineState {
        let store_dyn: Arc<dyn Store> = store;
        let effect_adapter = Arc::new(EffectBridgeAdapter::new(
            Arc::new(crate::tools::ToolRegistry::new()),
            Arc::new(lunarwing_safety::SafetyLayer::new(
                &lunarwing_safety::SafetyConfig {
                    max_output_length: 10_000,
                    injection_check_enabled: false,
                },
            )),
            Arc::new(crate::hooks::HookRegistry::default()),
        ));

        let tm = Arc::new(ThreadManager::new(
            Arc::new(InterruptTestLlm),
            Arc::new(InterruptTestEffects),
            store_dyn.clone(),
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        ));

        let cm = Arc::new(ConversationManager::new(Arc::clone(&tm), store_dyn.clone()));

        EngineState {
            thread_manager: tm,
            conversation_manager: cm,
            effect_adapter,
            store: store_dyn,
            default_project_id: lunarwing_engine::ProjectId::new(),
            owner_user_id: "alice".to_string(),
            skill_catalog: lunarwing_skills::catalog::shared_catalog(),
            pending_gates: Arc::new(crate::gate::store::PendingGateStore::in_memory()),
            sse: None,
            db: None,
            secrets_store: None,
            auth_manager: None,
            pending_gate_expiry: DEFAULT_PENDING_GATE_EXPIRY,
        }
    }

    #[tokio::test]
    async fn interrupt_only_stops_the_scoped_conversation() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;

        let mut events = state.thread_manager.subscribe_events();

        // Two scoped gateway conversations for the same user.
        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-b", "alice")
            .await
            .unwrap();

        let tid_a = state
            .conversation_manager
            .handle_user_message(
                conv_a,
                "hi a",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let tid_b = state
            .conversation_manager
            .handle_user_message(
                conv_b,
                "hi b",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();

        // Wait until both threads' streams are active.
        let wait_two = async {
            let mut seen = 0;
            while let Ok(evt) = events.recv().await {
                if matches!(evt.kind, lunarwing_engine::EventKind::ResponseDelta { .. }) {
                    seen += 1;
                    if seen >= 2 {
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait_two)
            .await
            .expect("both streams should start");

        // Interrupt only thread-a's scope.
        let msg = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("thread-a");
        let result = interrupt_engine_conversation(&state, &msg)
            .await
            .expect("interrupt should succeed");
        assert_eq!(result, Some("Interrupted.".to_string()));

        // Thread A stops; thread B is untouched.
        let outcome_a = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(tid_a),
        )
        .await
        .expect("thread A should stop promptly")
        .expect("thread A should join");
        assert!(matches!(outcome_a, ThreadOutcome::Stopped));
        assert!(state.thread_manager.is_running(tid_b).await);

        // Clean up thread B.
        let _ = state.thread_manager.stop_thread(tid_b, "alice").await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(tid_b),
        )
        .await;
    }

    #[tokio::test]
    async fn steer_targets_running_scope_and_persists_idle_scope() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;
        let mut events = state.thread_manager.subscribe_events();

        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        let tid_a = state
            .conversation_manager
            .handle_user_message(
                conv_a,
                "hi a",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();

        // Wait until the thread's stream is active.
        let wait = async {
            while let Ok(evt) = events.recv().await {
                if matches!(evt.kind, lunarwing_engine::EventKind::ResponseDelta { .. }) {
                    break;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait)
            .await
            .expect("stream should start");

        let msg = IncomingMessage::new("gateway", "alice", "/steer focus on tests first")
            .with_conversation_scope("thread-a");
        let result = steer_engine_conversation(&state, &msg, "focus on tests first")
            .await
            .expect("steer should succeed");
        assert_eq!(
            result,
            Some("Steer note queued — the agent will see it after the current step.".to_string())
        );

        let idle = IncomingMessage::new("gateway", "alice", "/steer nobody home")
            .with_conversation_scope("thread-b");
        let result = steer_engine_conversation(&state, &idle, "nobody home")
            .await
            .expect("idle steer should succeed");
        assert_eq!(
            result,
            Some(
                "Steer note queued — the agent will see it when the next turn starts.".to_string()
            )
        );
        let idle_conv_id = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-b", "alice")
            .await
            .unwrap();
        let idle_conv = state
            .conversation_manager
            .get_conversation(idle_conv_id)
            .await
            .unwrap();
        assert_eq!(idle_conv.pending_steer_notes.len(), 1);
        assert!(idle_conv.pending_steer_notes[0].contains("nobody home"));

        // Clean up the running thread.
        let _ = state.thread_manager.stop_thread(tid_a, "alice").await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(tid_a),
        )
        .await;
    }

    #[tokio::test]
    async fn idle_xmpp_steer_queue_is_bounded() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let msg = IncomingMessage::new("xmpp", "alice", "/steer hello")
            .with_conversation_scope("alice@example.org");

        for index in 0..lunarwing_engine::types::conversation::MAX_PENDING_STEER_NOTES {
            let note = format!("note {index}");
            let result = steer_engine_conversation(&state, &msg, &note)
                .await
                .expect("idle steer should succeed");
            assert_eq!(
                result,
                Some(
                    "Steer note queued — the agent will see it when the next turn starts."
                        .to_string()
                )
            );
        }

        let overflow = steer_engine_conversation(&state, &msg, "overflow")
            .await
            .expect("overflow should return a response");
        assert_eq!(
            overflow,
            Some(
                "Steer note queue full (4 notes pending). Wait for the agent to pick them up."
                    .to_string()
            )
        );
    }

    #[tokio::test]
    async fn steer_after_xmpp_interrupt_reaches_next_turn() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(Arc::clone(&store));
        let mut events = state.thread_manager.subscribe_events();
        let conv_id = state
            .conversation_manager
            .get_or_create_conversation("xmpp:alice@example.org", "alice")
            .await
            .unwrap();
        let thread_id = state
            .conversation_manager
            .handle_user_message(
                conv_id,
                "start work",
                state.default_project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let wait = async {
            while let Ok(event) = events.recv().await {
                if matches!(
                    event.kind,
                    lunarwing_engine::EventKind::ResponseDelta { .. }
                ) {
                    break;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait)
            .await
            .expect("stream should start");

        let interrupt = IncomingMessage::new("xmpp", "alice", "/interrupt")
            .with_conversation_scope("alice@example.org");
        assert_eq!(
            interrupt_engine_conversation(&state, &interrupt)
                .await
                .unwrap(),
            Some("Interrupted.".to_string())
        );
        let steer = IncomingMessage::new("xmpp", "alice", "/steer switch to tests")
            .with_conversation_scope("alice@example.org");
        assert_eq!(
            steer_engine_conversation(&state, &steer, "switch to tests")
                .await
                .unwrap(),
            Some(
                "Steer note queued — the agent will see it when the next turn starts.".to_string()
            )
        );

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(thread_id),
        )
        .await
        .expect("interrupted thread should stop promptly")
        .unwrap();
        state
            .conversation_manager
            .record_thread_outcome(conv_id, thread_id, &outcome)
            .await
            .unwrap();

        let next_thread = state
            .conversation_manager
            .handle_user_message(
                conv_id,
                "continue",
                state.default_project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let saved = store.load_thread(next_thread).await.unwrap().unwrap();
        let wrapped = crate::agent::wrap_steer_note("switch to tests");
        assert!(
            saved
                .messages
                .iter()
                .any(|message| message.content == wrapped)
        );
        assert!(
            state
                .conversation_manager
                .get_conversation(conv_id)
                .await
                .unwrap()
                .pending_steer_notes
                .is_empty()
        );

        let _ = state.thread_manager.stop_thread(next_thread, "alice").await;
        let _ = state.thread_manager.join_thread(next_thread).await;
    }

    #[tokio::test]
    async fn interrupt_cancels_resolving_window_and_finalizes_waiting_thread() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;

        let conv = state
            .conversation_manager
            .get_or_create_conversation("gateway:resolving", "alice")
            .await
            .unwrap();

        // Track a thread in the conversation, then retire it so its record can
        // be re-saved as Waiting under the same id — production resolving
        // threads are Waiting and absent from the running map.
        let tid = state
            .conversation_manager
            .handle_user_message(
                conv,
                "hi",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let _ = state.thread_manager.stop_thread(tid, "alice").await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(tid),
        )
        .await;

        let mut waiting = lunarwing_engine::Thread::new(
            "waiting",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            ThreadConfig::default(),
        );
        waiting.id = tid;
        waiting
            .transition_to(lunarwing_engine::ThreadState::Running, None)
            .unwrap();
        waiting
            .transition_to(lunarwing_engine::ThreadState::Waiting, None)
            .unwrap();
        state.store.save_thread(&waiting).await.unwrap();

        // Mark the resolving window (approved action executing inline).
        let token = state.thread_manager.begin_resolving(tid).await;

        let msg = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("resolving");
        let result = interrupt_engine_conversation(&state, &msg)
            .await
            .expect("interrupt should succeed");

        assert_eq!(result, Some("Interrupted.".to_string()));
        assert!(
            token.is_cancelled(),
            "interrupt must cancel the resolving token"
        );
        let saved = state.store.load_thread(tid).await.unwrap().unwrap();
        assert!(
            saved.state.is_terminal(),
            "waiting thread must be finalized, got {:?}",
            saved.state
        );
        let conv_after = state
            .conversation_manager
            .get_conversation(conv)
            .await
            .unwrap();
        assert!(
            conv_after.active_threads.is_empty(),
            "finalized thread must be untracked"
        );
    }

    /// An approved action that blocks until the test releases it.
    #[cfg(feature = "libsql")]
    struct BlockingApprovedAction {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[cfg(feature = "libsql")]
    #[async_trait::async_trait]
    impl crate::tools::Tool for BlockingApprovedAction {
        fn name(&self) -> &str {
            "blocking_probe"
        }

        fn description(&self) -> &str {
            "Blocks until the test releases it"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(crate::tools::ToolOutput::success(
                serde_json::json!({"done": true}),
                std::time::Duration::from_millis(1),
            ))
        }
    }

    /// A Waiting thread tracked in `conversation`, paused on `action_name`, with a lease
    /// that covers the action, and its approval gate.
    #[cfg(feature = "libsql")]
    async fn tracked_waiting_gate(
        state: &EngineState,
        conversation: lunarwing_engine::ConversationId,
        action_name: &str,
    ) -> PendingGate {
        let project_id = state.default_project_id;
        let tid = state
            .conversation_manager
            .handle_user_message(
                conversation,
                "hi",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .expect("tracked thread");
        let _ = state.thread_manager.stop_thread(tid, "alice").await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.thread_manager.join_thread(tid),
        )
        .await;
        let mut waiting = lunarwing_engine::Thread::new(
            "waiting",
            lunarwing_engine::ThreadType::Foreground,
            project_id,
            "alice",
            ThreadConfig::default(),
        );
        waiting.id = tid;
        waiting
            .transition_to(lunarwing_engine::ThreadState::Running, None)
            .expect("running");
        waiting
            .transition_to(lunarwing_engine::ThreadState::Waiting, None)
            .expect("waiting");
        state.store.save_thread(&waiting).await.expect("saved");
        state
            .thread_manager
            .leases
            .grant(
                tid,
                "tools",
                lunarwing_engine::GrantedActions::All,
                None,
                None,
            )
            .await
            .expect("lease");
        let mut gate = sample_pending_gate(
            "alice",
            tid,
            lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
        );
        gate.conversation_id = conversation;
        gate.source_channel = "gateway".into();
        gate.action_name = action_name.into();
        gate.parameters = serde_json::json!({});
        gate
    }

    /// TUI design 8.2.3: `/interrupt` while the approved action runs inline (the
    /// resolving window) finishes the approval message `interrupted`, not `no_reply`.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn interrupted_inline_gate_action_finishes_interrupted() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        state
            .effect_adapter
            .tools()
            .register(Arc::new(BlockingApprovedAction {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }))
            .await;
        let conversation = state
            .conversation_manager
            .get_or_create_conversation("gateway:resolving", "alice")
            .await
            .expect("conversation");
        let pending = tracked_waiting_gate(&state, conversation, "blocking_probe").await;

        let harness = crate::testing::TestHarnessBuilder::new().build().await;
        let channels = Arc::new(crate::channels::ChannelManager::new());
        let (probe, log) = LifecycleProbe::new("gateway");
        channels.add(Box::new(probe)).await;
        let agent = Agent::new(
            crate::config::AgentConfig::for_testing(),
            harness.deps,
            Arc::clone(&channels),
            None,
            None,
            None,
            None,
            None,
        );
        let approval =
            IncomingMessage::new("gateway", "alice", "yes").with_conversation_scope("resolving");
        let interrupt = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("resolving");
        let approve = PendingActionApproval {
            already_granted: true,
            event: Some((pending.call_id.clone(), true)),
            enable_always: false,
        };

        let run = async {
            tokio::join!(
                execute_pending_gate_action(&agent, &state, &approval, &pending, approve),
                async {
                    started.notified().await;
                    let reply = interrupt_engine_conversation(&state, &interrupt).await;
                    release.notify_one();
                    reply
                }
            )
        };
        let (outcome, interrupted) = tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("the approved action and the interrupt finish");

        assert_eq!(
            interrupted.expect("interrupt").as_deref(),
            Some(INTERRUPTED_RESPONSE)
        );
        let outcome = outcome.expect("a stopped action is not an error");
        assert!(matches!(outcome, PendingActionOutcome::ExecutionStopped));
        // The empty sentinel reads as `no_reply`; the hint reports the interrupt.
        assert_eq!(outcome.into_response().as_deref(), Some(""));
        assert_eq!(
            reported_finish(&channels, &log, &approval, TurnOutcome::NoReply).await,
            Some(TurnOutcome::Interrupted)
        );
    }

    #[tokio::test]
    async fn interrupt_discards_completed_thread_gate_in_scoped_conversation() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-a", "alice")
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation("gateway:thread-b", "alice")
            .await
            .unwrap();
        let gate_a = gate_in_conversation(
            "alice",
            "gateway",
            conv_a,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "fixture-a".into(),
                instructions: "paste token".into(),
                auth_url: None,
            },
        );
        let gate_b = gate_in_conversation(
            "alice",
            "gateway",
            conv_b,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "fixture-b".into(),
                instructions: "paste token".into(),
                auth_url: None,
            },
        );
        let thread_b = gate_b.thread_id;
        state.pending_gates.insert(gate_a).await.unwrap();
        state.pending_gates.insert(gate_b).await.unwrap();

        let message = IncomingMessage::new("gateway", "alice", "/interrupt")
            .with_conversation_scope("thread-a");
        let response = interrupt_engine_conversation(&state, &message)
            .await
            .unwrap();

        assert_eq!(response, Some("Interrupted.".into()));
        let remaining = state.pending_gates.list_for_user("alice").await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].thread_id, thread_b);
    }

    #[tokio::test]
    async fn clear_discards_completed_thread_gate_and_preserves_other_scopes() {
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let conv_a = state
            .conversation_manager
            .get_or_create_conversation("weechat:weechat:group:chpar:#a", "alice")
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation("weechat:weechat:group:chpar:#b", "alice")
            .await
            .unwrap();
        let gate_a = gate_in_conversation(
            "alice",
            "weechat",
            conv_a,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "fixture-a".into(),
                instructions: "paste token".into(),
                auth_url: None,
            },
        );
        let gate_b = gate_in_conversation(
            "alice",
            "weechat",
            conv_b,
            lunarwing_engine::ResumeKind::Authentication {
                credential_name: "fixture-b".into(),
                instructions: "paste token".into(),
                auth_url: None,
            },
        );
        let thread_b = gate_b.thread_id;
        state.pending_gates.insert(gate_a).await.unwrap();
        state.pending_gates.insert(gate_b).await.unwrap();

        let message = IncomingMessage::new("weechat", "alice", "/clear")
            .with_conversation_scope("weechat:group:chpar:#a");
        let discarded = discard_scoped_pending_gates(&state, &message, conv_a).await;

        assert_eq!(discarded, 1);
        let remaining = state.pending_gates.list_for_user("alice").await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].thread_id, thread_b);
    }

    // ── Phase 5: explicit DarkIRC / WeeChat scope isolation ─────

    #[tokio::test]
    async fn darkirc_dm_scopes_do_not_cross_match_controls() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);

        let scope_a = "darkirc:dm:user-a";
        let scope_b = "darkirc:dm:user-b";

        let conv_a = state
            .conversation_manager
            .get_or_create_conversation(
                &engine_conversation_key(
                    &IncomingMessage::new("darkirc", "alice", "hi")
                        .with_conversation_scope(scope_a),
                ),
                "alice",
            )
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation(
                &engine_conversation_key(
                    &IncomingMessage::new("darkirc", "alice", "hi")
                        .with_conversation_scope(scope_b),
                ),
                "alice",
            )
            .await
            .unwrap();

        let approval_a = gate_in_conversation(
            "alice",
            "darkirc",
            conv_a,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let tid_a = approval_a.thread_id;
        let req_a = approval_a.request_id;
        state.pending_gates.insert(approval_a).await.unwrap();

        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "darkirc",
                conv_b,
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();

        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "darkirc",
                conv_a,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "github".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        // An approval scoped to scope_a with an explicit request_id must not
        // resolve the gate in scope_b.
        let msg_a =
            IncomingMessage::new("darkirc", "alice", "yes").with_conversation_scope(scope_a);
        let matched = matching_engine_approval_gate(&state, &msg_a, Some(req_a)).await;
        assert_eq!(
            matched.map(|gate| gate.thread_id),
            Some(tid_a),
            "exact request_id from scope_a must match only scope_a's gate"
        );

        let msg_b =
            IncomingMessage::new("darkirc", "alice", "yes").with_conversation_scope(scope_b);
        let matched_b = matching_engine_approval_gate(&state, &msg_b, Some(req_a)).await;
        assert!(
            matched_b.is_none(),
            "request_id from scope_a must not resolve a gate in scope_b"
        );

        // An auth token from scope_a must leave scope_b's pending auth gate
        // unresolved.
        let auth_resolution_a = matching_engine_auth_gate(&state, &msg_a).await;
        assert!(
            matches!(auth_resolution_a, PendingGateResolution::Resolved(_)),
            "scope_a should find its own auth gate"
        );

        // scope_b has no auth gate, so it should resolve to None.
        let auth_resolution_b = matching_engine_auth_gate(&state, &msg_b).await;
        assert!(
            matches!(auth_resolution_b, PendingGateResolution::None),
            "scope_b should not resolve scope_a's auth gate"
        );
    }

    #[tokio::test]
    async fn weechat_dm_and_group_scopes_do_not_cross_match_controls() {
        let store = Arc::new(TestStore::new());
        let state = make_expected_test_state(store);

        let scope_dm = "weechat:dm:buddy";
        let scope_group = "weechat:group:#room";

        let conv_dm = state
            .conversation_manager
            .get_or_create_conversation(
                &engine_conversation_key(
                    &IncomingMessage::new("weechat", "alice", "hi")
                        .with_conversation_scope(scope_dm),
                ),
                "alice",
            )
            .await
            .unwrap();
        let conv_group = state
            .conversation_manager
            .get_or_create_conversation(
                &engine_conversation_key(
                    &IncomingMessage::new("weechat", "alice", "hi")
                        .with_conversation_scope(scope_group),
                ),
                "alice",
            )
            .await
            .unwrap();

        let approval_dm = gate_in_conversation(
            "alice",
            "weechat",
            conv_dm,
            lunarwing_engine::ResumeKind::Approval { allow_always: true },
        );
        let tid_dm = approval_dm.thread_id;
        let req_dm = approval_dm.request_id;
        state.pending_gates.insert(approval_dm).await.unwrap();

        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "weechat",
                conv_group,
                lunarwing_engine::ResumeKind::Approval { allow_always: true },
            ))
            .await
            .unwrap();

        state
            .pending_gates
            .insert(gate_in_conversation(
                "alice",
                "weechat",
                conv_group,
                lunarwing_engine::ResumeKind::Authentication {
                    credential_name: "linear".into(),
                    instructions: "paste token".into(),
                    auth_url: None,
                },
            ))
            .await
            .unwrap();

        // An approval from the DM scope must not resolve the group scope's gate.
        let msg_dm =
            IncomingMessage::new("weechat", "alice", "yes").with_conversation_scope(scope_dm);
        let matched_dm = matching_engine_approval_gate(&state, &msg_dm, Some(req_dm)).await;
        assert_eq!(
            matched_dm.map(|gate| gate.thread_id),
            Some(tid_dm),
            "DM scope approval must match only the DM gate"
        );

        let msg_group =
            IncomingMessage::new("weechat", "alice", "yes").with_conversation_scope(scope_group);
        let matched_group = matching_engine_approval_gate(&state, &msg_group, Some(req_dm)).await;
        assert!(
            matched_group.is_none(),
            "DM scope request_id must not resolve a group scope gate"
        );

        // An auth token from the group scope must leave the DM scope without
        // a resolvable auth gate (the DM scope has no auth gate of its own).
        let auth_dm = matching_engine_auth_gate(&state, &msg_dm).await;
        assert!(
            matches!(auth_dm, PendingGateResolution::None),
            "DM scope has no auth gate and must not resolve the group scope's"
        );

        let auth_group = matching_engine_auth_gate(&state, &msg_group).await;
        assert!(
            matches!(auth_group, PendingGateResolution::Resolved(_)),
            "group scope should find its own auth gate"
        );
    }

    // ── Phase 5: DarkIRC / WeeChat live thread scope isolation ──

    #[tokio::test]
    async fn darkirc_active_thread_is_scoped_to_dm() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;

        let scope_a = "darkirc:dm:user-a";
        let scope_b = "darkirc:dm:user-b";

        let key_a = engine_conversation_key(
            &IncomingMessage::new("darkirc", "alice", "hi").with_conversation_scope(scope_a),
        );
        let key_b = engine_conversation_key(
            &IncomingMessage::new("darkirc", "alice", "hi").with_conversation_scope(scope_b),
        );

        let conv_a = state
            .conversation_manager
            .get_or_create_conversation(&key_a, "alice")
            .await
            .unwrap();
        let conv_b = state
            .conversation_manager
            .get_or_create_conversation(&key_b, "alice")
            .await
            .unwrap();

        let mut events = state.thread_manager.subscribe_events();

        let tid_a = state
            .conversation_manager
            .handle_user_message(
                conv_a,
                "hi a",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let tid_b = state
            .conversation_manager
            .handle_user_message(
                conv_b,
                "hi b",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();

        let wait_two = async {
            let mut seen = 0;
            while let Ok(evt) = events.recv().await {
                if matches!(evt.kind, lunarwing_engine::EventKind::ResponseDelta { .. }) {
                    seen += 1;
                    if seen >= 2 {
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait_two)
            .await
            .expect("both darkirc streams should start");

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let msg_a =
            IncomingMessage::new("darkirc", "alice", "/interrupt").with_conversation_scope(scope_a);
        let msg_b =
            IncomingMessage::new("darkirc", "alice", "/interrupt").with_conversation_scope(scope_b);

        assert!(
            has_active_engine_thread(&msg_a).await,
            "scope_a should report an active thread"
        );
        assert!(
            has_active_engine_thread(&msg_b).await,
            "scope_b should report an active thread"
        );

        let result_a = {
            let guard = lock.read().await;
            interrupt_engine_conversation(guard.as_ref().unwrap(), &msg_a)
                .await
                .expect("interrupt should succeed")
        };
        assert_eq!(result_a, Some("Interrupted.".to_string()));

        let outcome_a = {
            let guard = lock.read().await;
            let state = guard.as_ref().unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.thread_manager.join_thread(tid_a),
            )
            .await
            .expect("thread A should stop promptly")
            .expect("thread A should join")
        };
        assert!(matches!(outcome_a, ThreadOutcome::Stopped));

        assert!(
            !has_active_engine_thread(&msg_a).await,
            "scope_a thread should be stopped after interrupt"
        );
        assert!(
            has_active_engine_thread(&msg_b).await,
            "scope_b thread must remain active after interrupting scope_a"
        );

        {
            let guard = lock.read().await;
            let state = guard.as_ref().unwrap();
            let _ = state.thread_manager.stop_thread(tid_b, "alice").await;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.thread_manager.join_thread(tid_b),
            )
            .await;
        }
        *lock.write().await = None;
    }

    #[tokio::test]
    async fn weechat_active_thread_is_scoped_between_dm_and_group() {
        let _guard = ENGINE_STATE_TEST_LOCK.lock().await;
        let store = Arc::new(TestStore::new());
        let state = make_interrupt_test_state(store);
        let project_id = state.default_project_id;

        let scope_dm = "weechat:dm:buddy";
        let scope_group = "weechat:group:#room";

        let key_dm = engine_conversation_key(
            &IncomingMessage::new("weechat", "alice", "hi").with_conversation_scope(scope_dm),
        );
        let key_group = engine_conversation_key(
            &IncomingMessage::new("weechat", "alice", "hi").with_conversation_scope(scope_group),
        );

        let conv_dm = state
            .conversation_manager
            .get_or_create_conversation(&key_dm, "alice")
            .await
            .unwrap();
        let conv_group = state
            .conversation_manager
            .get_or_create_conversation(&key_group, "alice")
            .await
            .unwrap();

        let mut events = state.thread_manager.subscribe_events();

        let tid_dm = state
            .conversation_manager
            .handle_user_message(
                conv_dm,
                "hi dm",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();
        let tid_group = state
            .conversation_manager
            .handle_user_message(
                conv_group,
                "hi group",
                project_id,
                "alice",
                ThreadConfig::default(),
                None,
            )
            .await
            .unwrap();

        let wait_two = async {
            let mut seen = 0;
            while let Ok(evt) = events.recv().await {
                if matches!(evt.kind, lunarwing_engine::EventKind::ResponseDelta { .. }) {
                    seen += 1;
                    if seen >= 2 {
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), wait_two)
            .await
            .expect("both weechat streams should start");

        let lock = ENGINE_STATE.get_or_init(|| RwLock::new(None));
        *lock.write().await = Some(state);

        let msg_dm = IncomingMessage::new("weechat", "alice", "/interrupt")
            .with_conversation_scope(scope_dm);
        let msg_group = IncomingMessage::new("weechat", "alice", "/interrupt")
            .with_conversation_scope(scope_group);

        assert!(
            has_active_engine_thread(&msg_dm).await,
            "DM scope should report an active thread"
        );
        assert!(
            has_active_engine_thread(&msg_group).await,
            "group scope should report an active thread"
        );

        let result_dm = {
            let guard = lock.read().await;
            interrupt_engine_conversation(guard.as_ref().unwrap(), &msg_dm)
                .await
                .expect("interrupt should succeed")
        };
        assert_eq!(result_dm, Some("Interrupted.".to_string()));

        let outcome_dm = {
            let guard = lock.read().await;
            let state = guard.as_ref().unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.thread_manager.join_thread(tid_dm),
            )
            .await
            .expect("DM thread should stop promptly")
            .expect("DM thread should join")
        };
        assert!(matches!(outcome_dm, ThreadOutcome::Stopped));

        assert!(
            !has_active_engine_thread(&msg_dm).await,
            "DM scope thread should be stopped after interrupt"
        );
        assert!(
            has_active_engine_thread(&msg_group).await,
            "group scope thread must remain active after interrupting DM scope"
        );

        {
            let guard = lock.read().await;
            let state = guard.as_ref().unwrap();
            let _ = state.thread_manager.stop_thread(tid_group, "alice").await;
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.thread_manager.join_thread(tid_group),
            )
            .await;
        }
        *lock.write().await = None;
    }

    // ── WI#442 F7: v1-history import gates (run-237 PP-1/PP-2 fixes) ─────
    //
    // These drive the real `import_v1_history_if_needed` against a real
    // libSQL v1 database, so they pin the ownership gate (a forged
    // conversation UUID must not copy another user's history into the
    // caller's surface) and the new-surface gate (a tenant already on
    // Engine V2 records the marker without a backfill, so `/clear` and
    // existing threads keep their context untouched).

    /// Build an EngineState like `make_expected_test_state` but with a real
    /// libSQL v1 `Database` attached to `state.db`.
    #[cfg(feature = "libsql")]
    async fn make_v1_import_test_state()
    -> (EngineState, Arc<dyn crate::db::Database>, tempfile::TempDir) {
        let store = Arc::new(TestStore::new());
        let mut state = make_expected_test_state(store);
        let (db, temp) = crate::testing::test_db().await;
        state.db = Some(db.clone());
        (state, db, temp)
    }

    /// Seed a v1 conversation owned by `owner` with the given rows. The caller
    /// must create the engine surface afterwards so the surface's
    /// `created_at` is strictly newer than every seeded row.
    #[cfg(feature = "libsql")]
    async fn seed_v1_history(
        db: &Arc<dyn crate::db::Database>,
        owner: &str,
        rows: &[(&str, &str)],
    ) -> uuid::Uuid {
        let conv = db
            .create_conversation("gateway", owner, None)
            .await
            .expect("create v1 conversation");
        for (role, content) in rows {
            db.add_conversation_message(conv, role, content)
                .await
                .expect("seed v1 message");
        }
        // libSQL stamps rows from the daemon clock; a small sleep keeps the
        // surface-vs-row ordering deterministic without relying on clock
        // resolution.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        conv
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_history_import_never_copies_a_foreign_conversation() {
        let (state, db, _temp) = make_v1_import_test_state().await;

        let victim_conv = seed_v1_history(
            &db,
            "victim",
            &[
                ("user", "victim private question"),
                ("assistant", "victim private answer"),
            ],
        )
        .await;
        assert!(
            !crate::db::ConversationStore::conversation_belongs_to_user(
                db.as_ref(),
                victim_conv,
                "attacker"
            )
            .await
            .expect("ownership lookup"),
            "precondition: the victim's conversation is not the attacker's"
        );

        let (conv_id, created) = state
            .conversation_manager
            .get_or_create_conversation_with_created("gateway", "attacker")
            .await
            .expect("attacker engine surface");
        assert!(created, "the attacker's surface is brand new");

        let imported = v1_history_import::import_v1_history_if_needed(
            &state,
            conv_id,
            victim_conv,
            "attacker",
            true,
        )
        .await;

        assert_eq!(imported, 0, "a foreign conversation imports nothing");
        let surface = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .expect("attacker surface");
        assert!(
            surface.entries.is_empty(),
            "the victim's rows must not reach the attacker's surface: {:?}",
            surface
                .entries
                .iter()
                .map(|e| &e.content)
                .collect::<Vec<_>>()
        );
        // The attacker must not even stamp the marker onto the victim's row.
        let metadata = db
            .get_conversation_metadata(victim_conv)
            .await
            .expect("victim metadata");
        let marked = metadata
            .as_ref()
            .is_some_and(|m| m.get(v1_history_import::IMPORTED_MARKER).is_some());
        assert!(!marked, "the victim's conversation must not be marked");
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_history_import_marks_an_existing_surface_without_backfilling() {
        let (state, db, _temp) = make_v1_import_test_state().await;

        let v1_conv = seed_v1_history(&db, "alice", &[("user", "pre-switch question")]).await;

        // First message after the switch creates the engine surface and,
        // because it is new, imports the pre-switch rows once.
        let (conv_id, created) = state
            .conversation_manager
            .get_or_create_conversation_with_created("gateway", "alice")
            .await
            .expect("first lookup creates the surface");
        assert!(created, "the first lookup creates the surface");
        let imported =
            v1_history_import::import_v1_history_if_needed(&state, conv_id, v1_conv, "alice", true)
                .await;
        assert_eq!(imported, 1, "the brand-new surface backfills once");

        // The tenant is now on Engine V2. A second message reuses the surface
        // (created == false), so the import must NOT backfill again even if the
        // marker is somehow absent — the new-surface gate is the real guard,
        // not just the marker.
        let (conv_id_again, created_again) = state
            .conversation_manager
            .get_or_create_conversation_with_created("gateway", "alice")
            .await
            .expect("second lookup reuses the surface");
        assert_eq!(conv_id_again, conv_id, "the same surface is reused");
        assert!(!created_again, "the second lookup did not create a surface");

        db.update_conversation_metadata_field(
            v1_conv,
            v1_history_import::IMPORTED_MARKER,
            &serde_json::Value::Null,
        )
        .await
        .expect("clear marker");
        let imported_again = v1_history_import::import_v1_history_if_needed(
            &state, conv_id, v1_conv, "alice", false,
        )
        .await;

        assert_eq!(imported_again, 0, "an existing surface never backfills");
        let surface = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .expect("engine surface");
        assert_eq!(
            surface.entries.len(),
            1,
            "no extra rows are prepended to a surface the user already chats on"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_history_import_seeds_a_new_surface_once() {
        let (state, db, _temp) = make_v1_import_test_state().await;

        let v1_conv = seed_v1_history(
            &db,
            "alice",
            &[
                ("user", "pre-switch question"),
                ("assistant", "pre-switch answer"),
                ("tool_calls", "[]"),
            ],
        )
        .await;

        let (conv_id, created) = state
            .conversation_manager
            .get_or_create_conversation_with_created("gateway", "alice")
            .await
            .expect("new engine surface");
        assert!(created, "the first lookup creates the surface");

        let imported =
            v1_history_import::import_v1_history_if_needed(&state, conv_id, v1_conv, "alice", true)
                .await;
        assert_eq!(imported, 2, "only user/assistant rows import");

        let surface = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .expect("engine surface");
        let contents: Vec<&str> = surface.entries.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(
            contents,
            ["pre-switch question", "pre-switch answer"],
            "imported rows precede live entries in v1 order"
        );
        assert!(matches!(
            surface.entries[1].sender,
            lunarwing_engine::EntrySender::ImportedAgent
        ));

        // The marker makes the second call a no-op (duplicate-free retry).
        let again =
            v1_history_import::import_v1_history_if_needed(&state, conv_id, v1_conv, "alice", true)
                .await;
        assert_eq!(again, 0, "the marker prevents a re-import");
        let surface = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .expect("engine surface");
        assert_eq!(surface.entries.len(), 2, "no duplicated entries");
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn v1_history_import_skips_rows_written_after_the_surface_existed() {
        let (state, db, _temp) = make_v1_import_test_state().await;

        let v1_conv = db
            .create_conversation("gateway", "alice", None)
            .await
            .expect("create v1 conversation");

        let (conv_id, created) = state
            .conversation_manager
            .get_or_create_conversation_with_created("gateway", "alice")
            .await
            .expect("new engine surface");
        assert!(created);

        // Forward dual-write rows from a v2 turn: created after the surface.
        db.add_conversation_message(v1_conv, "user", "v2 question")
            .await
            .expect("add dual-write row");

        let imported =
            v1_history_import::import_v1_history_if_needed(&state, conv_id, v1_conv, "alice", true)
                .await;

        assert_eq!(
            imported, 0,
            "the forward dual-write's own rows stay out of the import"
        );
        let surface = state
            .conversation_manager
            .get_conversation(conv_id)
            .await
            .expect("engine surface");
        assert!(surface.entries.is_empty());
    }
}
