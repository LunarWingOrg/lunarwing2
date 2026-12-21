//! Request and response DTOs for the web gateway API.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::history::ActivityId;

// --- Chat ---

/// Base64-encoded image data sent from the web frontend.
#[derive(Debug, Clone, Deserialize)]
pub struct ImageData {
    /// MIME type (e.g., "image/png", "image/jpeg").
    pub media_type: String,
    /// Base64-encoded image data (without data: URL prefix).
    pub data: String,
}

#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
    pub thread_id: Option<String>,
    pub timezone: Option<String>,
    /// Optional images attached to the message.
    #[serde(default)]
    pub images: Vec<ImageData>,
    /// Client id of the turn (`^[A-Za-z0-9_-]{1,64}$`), echoed on every SSE event the
    /// message causes (TUI design 4.1). An invalid id is rejected with 400.
    #[serde(default)]
    pub client_turn_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SendMessageResponse {
    pub message_id: Uuid,
    pub status: &'static str,
}

/// `GET /api/chat/capabilities` (TUI design 4.2.2). A daemon that answers 404 predates
/// correlation, lifecycle events and image validation; clients then use legacy mode.
#[derive(Debug, Serialize)]
pub struct ChatCapabilitiesResponse {
    pub api_version: u32,
    pub server_version: &'static str,
    /// `"v2"` when Engine V2 handles chat, else `"v1"`.
    pub engine: &'static str,
    /// Names from `lunarwing_common::client_caps::FEATURES_CANONICAL`, in that order.
    pub features: Vec<&'static str>,
    pub limits: lunarwing_common::WireLimits,
    pub voice: VoiceCapabilities,
    /// `"master"` for the gateway auth token; `"client"` for a client token.
    pub credential: &'static str,
}

/// The `voice` object of [`ChatCapabilitiesResponse`].
#[derive(Debug, Serialize)]
pub struct VoiceCapabilities {
    /// `"lunarvoice"` when the voice API is configured, else `null`.
    pub provider: Option<&'static str>,
    pub stt: bool,
    pub tts: bool,
}

#[derive(Debug, Serialize)]
pub struct ThreadInfo {
    pub id: Uuid,
    pub state: String,
    pub turn_count: usize,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ThreadListResponse {
    /// The pinned assistant thread (always present after first load).
    pub assistant_thread: Option<ThreadInfo>,
    /// Regular conversation threads.
    pub threads: Vec<ThreadInfo>,
    pub active_thread: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct TurnInfo {
    pub turn_number: usize,
    pub user_input: String,
    pub response: Option<String>,
    /// Prose introducing the first batch of tool calls (WI#1263).
    ///
    /// Kept out of `response` so it never reads as a second answer, and out
    /// of the raw tool-call JSON so the call itself stays visible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preamble: Option<String>,
    /// Imported prose following the last named call and preceding the answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_tools: Option<String>,
    /// Durable standalone-notice row identity, also carried by its live event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice_id: Option<Uuid>,
    pub state: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub tool_calls: Vec<ToolCallInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningSummary>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<TurnRecoveryInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecoveryInfo {
    pub failure_kind: String,
    pub recovery_state: String,
    pub recovery_attempt: u64,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct ToolCallInfo {
    pub name: String,
    /// Prose introducing a later batch, shown immediately before this call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preamble: Option<String>,
    /// No source output could be associated with this imported call.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub result_missing: bool,
    pub has_result: bool,
    pub has_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ReasoningSummary {
    pub narrative: String,
    pub decisions: Vec<ToolDecisionDto>,
}

#[derive(Debug, Serialize)]
pub struct HistoryResponse {
    pub thread_id: Uuid,
    pub turns: Vec<TurnInfo>,
    /// Whether there are older messages available.
    #[serde(default)]
    pub has_more: bool,
    /// Cursor for the next page (ISO8601 timestamp of the oldest message returned).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_timestamp: Option<String>,
    /// Id of the oldest message returned. Send it back as `before_id` together
    /// with `oldest_timestamp` so rows sharing that timestamp stay reachable
    /// (WI#1211).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_message_id: Option<String>,
    /// Pending tool approval that needs user action (re-rendered on thread switch).
    ///
    /// Populated from the legacy in-memory session turns, or from the Engine V2
    /// pending-gate store when durable history is served (WI#520); the carried
    /// `request_id` is what `POST /api/chat/approval` accepts. Only
    /// `ResumeKind::Approval` gates surface here: authentication and external
    /// gates are not resolvable as approvals and live solely on
    /// `GET /api/chat/pending-gates`. `None` therefore means "no live approval
    /// gate for this thread in this envelope", not "nothing is pending
    /// anywhere" — clients that need every gate must poll `pending-gates` or
    /// follow the `approval_needed` SSE event. A legacy in-memory approval is
    /// dropped by a server restart; Engine V2 gates persist until resolved or
    /// expired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApprovalInfo>,
}

/// Lightweight DTO for a pending tool approval (excludes context_messages).
#[derive(Debug, Serialize)]
pub struct PendingApprovalInfo {
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    pub parameters: String,
}

impl From<&crate::agent::session::PendingApproval> for PendingApprovalInfo {
    fn from(pending: &crate::agent::session::PendingApproval) -> Self {
        Self {
            request_id: pending.request_id.to_string(),
            tool_name: pending.tool_name.clone(),
            description: pending.description.clone(),
            // Same snapshot as live delivery, including for legacy approvals
            // with no display parameters: never fall back to raw credentials.
            parameters: serde_json::to_string_pretty(&pending.display_parameters)
                .unwrap_or_default(),
        }
    }
}

impl From<&crate::gate::pending::PendingGateView> for PendingApprovalInfo {
    fn from(gate: &crate::gate::pending::PendingGateView) -> Self {
        Self {
            request_id: gate.request_id.clone(),
            tool_name: gate.tool_name.clone(),
            description: gate.description.clone(),
            // The view already carries only redacted display parameters.
            parameters: gate.parameters.clone(),
        }
    }
}

/// Durable, user-scoped recovery snapshot for SSE/WebSocket clients.
#[derive(Debug, Serialize)]
pub struct PendingGatesResponse {
    pub gates: Vec<crate::gate::pending::PendingGateView>,
}

// --- Approval ---

#[derive(Debug, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    /// "approve", "always", or "deny"
    pub action: String,
    /// Thread that owns the pending approval (so the agent loop finds the right session).
    pub thread_id: Option<String>,
    /// Client id of the turn that paused at this approval: the resumed turn's events
    /// carry it (TUI design 4.1, rule 4). Validated like `SendMessageRequest`.
    #[serde(default)]
    pub client_turn_id: Option<String>,
}

// --- SSE Event Types ---

#[derive(Debug, Clone, Serialize)]
pub struct ToolDecisionDto {
    pub tool_name: String,
    pub rationale: String,
}

impl From<crate::channels::ToolDecision> for ToolDecisionDto {
    fn from(decision: crate::channels::ToolDecision) -> Self {
        Self {
            tool_name: decision.tool_name,
            rationale: decision.rationale,
        }
    }
}

pub type AppEvent = SseEvent;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum SseEvent {
    /// The agent started handling a gateway message (TUI design 8.2.4).
    #[serde(rename = "turn_started")]
    TurnStarted { thread_id: String },
    /// The agent finished handling a gateway message. Any `response` for the
    /// message was broadcast before this event.
    #[serde(rename = "turn_finished")]
    TurnFinished {
        thread_id: String,
        outcome: lunarwing_common::TurnOutcome,
    },
    #[serde(rename = "response")]
    Response {
        content: String,
        thread_id: String,
        /// Independent notice identity; never a user-message correlation.
        #[serde(skip_serializing_if = "Option::is_none")]
        notice_id: Option<Uuid>,
        /// Destination of a notice's durable history row. `thread_id` remains
        /// the originating mission thread, which can differ from this inbox.
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_id: Option<Uuid>,
        /// Emotes parsed from the agent's roleplay action phrases by
        /// [`crate::channels::web::emote`]; drives the mascot widget's sprite
        /// state machine. Skipped when the reply carries no action phrases.
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        emotes: Vec<String>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "tool_started")]
    ToolStarted {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "tool_completed")]
    ToolCompleted {
        name: String,
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        parameters: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        name: String,
        preview: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "stream_chunk")]
    StreamChunk {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "stream_gap")]
    StreamGap { missed_events: u64 },
    #[serde(rename = "status")]
    Status {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "job_started")]
    JobStarted {
        job_id: String,
        title: String,
        browse_url: String,
    },
    #[serde(rename = "approval_needed")]
    ApprovalNeeded {
        request_id: String,
        tool_name: String,
        description: String,
        parameters: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        /// Whether the "always" auto-approve option should be shown.
        allow_always: bool,
    },
    #[serde(rename = "auth_required")]
    AuthRequired {
        extension_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        auth_url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        setup_url: Option<String>,
    },
    #[serde(rename = "auth_completed")]
    AuthCompleted {
        extension_name: String,
        success: bool,
        message: String,
    },
    #[serde(rename = "error")]
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "heartbeat")]
    Heartbeat,

    // Sandbox worker job streaming events. `event_id` is shared with the
    // history envelope. Unstamped AppEvents retain the original wire shape.
    #[serde(rename = "job_message")]
    JobMessage {
        #[serde(skip_serializing_if = "Option::is_none")]
        event_id: Option<ActivityId>,
        job_id: String,
        role: String,
        content: String,
    },
    #[serde(rename = "job_tool_use")]
    JobToolUse {
        #[serde(skip_serializing_if = "Option::is_none")]
        event_id: Option<ActivityId>,
        job_id: String,
        tool_name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "job_tool_result")]
    JobToolResult {
        #[serde(skip_serializing_if = "Option::is_none")]
        event_id: Option<ActivityId>,
        job_id: String,
        tool_name: String,
        output: String,
        /// Explicit tool outcome (WI#1214). `None` means the producer did not
        /// report one; the Activity UI renders that as unknown, never success.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        success: Option<bool>,
    },
    #[serde(rename = "job_status")]
    JobStatus {
        #[serde(skip_serializing_if = "Option::is_none")]
        event_id: Option<ActivityId>,
        job_id: String,
        message: String,
    },
    #[serde(rename = "job_result")]
    JobResult {
        #[serde(skip_serializing_if = "Option::is_none")]
        event_id: Option<ActivityId>,
        job_id: String,
        status: String,
        /// Explicit terminal outcome (WI#1214). `None` means the producer did
        /// not report one; the Activity UI renders that as unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        success: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        fallback_deliverable: Option<serde_json::Value>,
    },

    /// An image was generated by a tool.
    #[serde(rename = "image_generated")]
    ImageGenerated {
        data_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Suggested follow-up messages for the user.
    #[serde(rename = "suggestions")]
    Suggestions {
        suggestions: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Per-turn token usage and cost summary.
    #[serde(rename = "turn_cost")]
    TurnCost {
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Extension activation status change (WASM channels).
    #[serde(rename = "extension_status")]
    ExtensionStatus {
        extension_name: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },

    /// Tool-selection reasoning or an opt-in bounded live provider snapshot.
    #[serde(rename = "reasoning_update")]
    ReasoningUpdate {
        narrative: String,
        decisions: Vec<ToolDecisionDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Skills activated for this conversation turn.
    #[serde(rename = "skill_activated")]
    SkillActivated {
        skill_names: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Engine v2 gate requires user input.
    #[serde(rename = "gate_required")]
    GateRequired {
        request_id: String,
        gate_name: String,
        tool_name: String,
        description: String,
        parameters: String,
        resume_kind: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    /// Engine v2 gate was resolved.
    #[serde(rename = "gate_resolved")]
    GateResolved {
        request_id: String,
        gate_name: String,
        tool_name: String,
        resolution: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },

    #[serde(rename = "turn_recovery")]
    TurnRecovery {
        thread_id: String,
        failure_kind: String,
        recovery_state: String,
        recovery_attempt: u64,
        message: String,
    },

    /// Engine thread changed state.
    #[serde(rename = "thread_state_changed")]
    ThreadStateChanged {
        thread_id: String,
        from_state: String,
        to_state: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// A child thread was spawned by a parent thread.
    #[serde(rename = "child_thread_spawned")]
    ChildThreadSpawned {
        parent_thread_id: String,
        child_thread_id: String,
        goal: String,
    },
}

impl SseEvent {
    /// The SSE `event:` name, identical to the `type` tag of the JSON payload.
    pub fn event_name(&self) -> &'static str {
        match self {
            SseEvent::TurnStarted { .. } => "turn_started",
            SseEvent::TurnFinished { .. } => "turn_finished",
            SseEvent::Response { .. } => "response",
            SseEvent::Thinking { .. } => "thinking",
            SseEvent::ToolStarted { .. } => "tool_started",
            SseEvent::ToolCompleted { .. } => "tool_completed",
            SseEvent::ToolResult { .. } => "tool_result",
            SseEvent::StreamChunk { .. } => "stream_chunk",
            SseEvent::StreamGap { .. } => "stream_gap",
            SseEvent::Status { .. } => "status",
            SseEvent::JobStarted { .. } => "job_started",
            SseEvent::ApprovalNeeded { .. } => "approval_needed",
            SseEvent::AuthRequired { .. } => "auth_required",
            SseEvent::AuthCompleted { .. } => "auth_completed",
            SseEvent::Error { .. } => "error",
            SseEvent::Heartbeat => "heartbeat",
            SseEvent::JobMessage { .. } => "job_message",
            SseEvent::JobToolUse { .. } => "job_tool_use",
            SseEvent::JobToolResult { .. } => "job_tool_result",
            SseEvent::JobStatus { .. } => "job_status",
            SseEvent::JobResult { .. } => "job_result",
            SseEvent::ImageGenerated { .. } => "image_generated",
            SseEvent::Suggestions { .. } => "suggestions",
            SseEvent::TurnCost { .. } => "turn_cost",
            SseEvent::ExtensionStatus { .. } => "extension_status",
            SseEvent::ReasoningUpdate { .. } => "reasoning_update",
            SseEvent::SkillActivated { .. } => "skill_activated",
            SseEvent::GateRequired { .. } => "gate_required",
            SseEvent::GateResolved { .. } => "gate_resolved",
            SseEvent::TurnRecovery { .. } => "turn_recovery",
            SseEvent::ThreadStateChanged { .. } => "thread_state_changed",
            SseEvent::ChildThreadSpawned { .. } => "child_thread_spawned",
        }
    }
}

impl From<lunarwing_common::AppEvent> for SseEvent {
    fn from(ev: lunarwing_common::AppEvent) -> Self {
        use lunarwing_common::AppEvent as AE;
        match ev {
            AE::Response { content, thread_id } => {
                // Gateway outgoing-message hook: parse roleplay action phrases
                // (`*stamps hooves*`) so the mascot widget can mirror them.
                let emotes = crate::channels::web::emote::emote_names(&content);
                SseEvent::Response {
                    content,
                    thread_id,
                    notice_id: None,
                    conversation_id: None,
                    emotes,
                }
            }
            AE::Thinking { message, thread_id } => SseEvent::Thinking { message, thread_id },
            AE::ToolStarted { name, thread_id } => SseEvent::ToolStarted { name, thread_id },
            AE::ToolCompleted {
                name,
                success,
                error,
                parameters,
                thread_id,
            } => SseEvent::ToolCompleted {
                name,
                success,
                error,
                parameters,
                thread_id,
            },
            AE::ToolResult {
                name,
                preview,
                thread_id,
            } => SseEvent::ToolResult {
                name,
                preview,
                thread_id,
            },
            AE::StreamChunk { content, thread_id } => SseEvent::StreamChunk { content, thread_id },
            AE::Status { message, thread_id } => SseEvent::Status { message, thread_id },
            AE::JobStarted {
                job_id,
                title,
                browse_url,
            } => SseEvent::JobStarted {
                job_id,
                title,
                browse_url,
            },
            AE::ApprovalNeeded {
                request_id,
                tool_name,
                description,
                parameters,
                thread_id,
                allow_always,
            } => SseEvent::ApprovalNeeded {
                request_id,
                tool_name,
                description,
                parameters,
                thread_id,
                allow_always,
            },
            AE::AuthRequired {
                extension_name,
                instructions,
                auth_url,
                setup_url,
                ..
            } => SseEvent::AuthRequired {
                extension_name,
                instructions,
                auth_url,
                setup_url,
            },
            AE::AuthCompleted {
                extension_name,
                success,
                message,
                ..
            } => SseEvent::AuthCompleted {
                extension_name,
                success,
                message,
            },
            AE::GateRequired {
                request_id,
                gate_name,
                tool_name,
                description,
                parameters,
                resume_kind,
                thread_id,
            } => SseEvent::GateRequired {
                request_id,
                gate_name,
                tool_name,
                description,
                parameters,
                resume_kind,
                thread_id,
            },
            AE::GateResolved {
                request_id,
                gate_name,
                tool_name,
                resolution,
                message,
                thread_id,
            } => SseEvent::GateResolved {
                request_id,
                gate_name,
                tool_name,
                resolution,
                message,
                thread_id,
            },
            AE::Error { message, thread_id } => SseEvent::Error { message, thread_id },
            AE::Heartbeat => SseEvent::Heartbeat,
            AE::JobMessage {
                job_id,
                role,
                content,
            } => SseEvent::JobMessage {
                event_id: None,
                job_id,
                role,
                content,
            },
            AE::JobToolUse {
                job_id,
                tool_name,
                input,
            } => SseEvent::JobToolUse {
                event_id: None,
                job_id,
                tool_name,
                input,
            },
            AE::JobToolResult {
                job_id,
                tool_name,
                output,
                success,
            } => SseEvent::JobToolResult {
                event_id: None,
                job_id,
                tool_name,
                output,
                success,
            },
            AE::JobStatus { job_id, message } => SseEvent::JobStatus {
                event_id: None,
                job_id,
                message,
            },
            AE::JobResult {
                job_id,
                status,
                success,
                session_id,
                fallback_deliverable,
            } => SseEvent::JobResult {
                event_id: None,
                job_id,
                status,
                success,
                session_id,
                fallback_deliverable,
            },
            AE::ImageGenerated {
                data_url,
                path,
                thread_id,
            } => SseEvent::ImageGenerated {
                data_url,
                path,
                thread_id,
            },
            AE::Suggestions {
                suggestions,
                thread_id,
            } => SseEvent::Suggestions {
                suggestions,
                thread_id,
            },
            AE::TurnCost {
                input_tokens,
                output_tokens,
                cost_usd,
                thread_id,
            } => SseEvent::TurnCost {
                input_tokens,
                output_tokens,
                cost_usd,
                thread_id,
            },
            AE::SkillActivated {
                skill_names,
                thread_id,
            } => SseEvent::SkillActivated {
                skill_names,
                thread_id,
            },
            AE::ExtensionStatus {
                extension_name,
                status,
                message,
            } => SseEvent::ExtensionStatus {
                extension_name,
                status,
                message,
            },
            AE::ReasoningUpdate {
                narrative,
                decisions,
                thread_id,
            } => SseEvent::ReasoningUpdate {
                narrative,
                decisions: decisions
                    .into_iter()
                    .map(|d| ToolDecisionDto {
                        tool_name: d.tool_name,
                        rationale: d.rationale,
                    })
                    .collect(),
                thread_id,
            },
            AE::TurnRecovery {
                thread_id,
                failure_kind,
                recovery_state,
                recovery_attempt,
                message,
            } => SseEvent::TurnRecovery {
                thread_id,
                failure_kind,
                recovery_state,
                recovery_attempt,
                message,
            },
            AE::ThreadStateChanged {
                thread_id,
                from_state,
                to_state,
                reason,
            } => SseEvent::ThreadStateChanged {
                thread_id,
                from_state,
                to_state,
                reason,
            },
            AE::ChildThreadSpawned {
                parent_thread_id,
                child_thread_id,
                goal,
            } => SseEvent::ChildThreadSpawned {
                parent_thread_id,
                child_thread_id,
                goal,
            },
            // Variants with no local equivalent are silently dropped
            _ => SseEvent::Status {
                message: String::new(),
                thread_id: None,
            },
        }
    }
}

// --- Memory ---

#[derive(Debug, Serialize)]
pub struct MemoryTreeResponse {
    pub entries: Vec<TreeEntry>,
}

#[derive(Debug, Serialize)]
pub struct TreeEntry {
    pub path: String,
    pub is_dir: bool,
}

#[derive(Debug, Serialize)]
pub struct MemoryListResponse {
    pub path: String,
    pub entries: Vec<ListEntry>,
}

#[derive(Debug, Serialize)]
pub struct ListEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryReadResponse {
    pub path: String,
    pub content: String,
    pub updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MemoryWriteRequest {
    pub path: String,
    pub content: String,
    /// Optional layer to write to. When present, uses `write_to_layer()`
    /// which enables privacy classification and redirect.
    pub layer: Option<String>,
    /// When true and a layer is specified, appends to existing content
    /// instead of replacing it.
    #[serde(default)]
    pub append: bool,
    /// Skip privacy classification and write directly to the specified layer.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Serialize)]
pub struct MemoryWriteResponse {
    pub path: String,
    pub status: &'static str,
    /// Whether the write was redirected to a different layer (e.g., sensitive
    /// content redirected from shared to private).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected: Option<bool>,
    /// The layer the content was actually written to (may differ from requested
    /// layer if privacy redirect occurred).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_layer: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MemorySearchRequest {
    pub query: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct MemorySearchResponse {
    pub results: Vec<SearchHit>,
    pub total_matches: usize,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    pub path: String,
    pub content: String,
    pub score: f64,
}

// --- Jobs ---

#[derive(Debug, Serialize)]
pub struct JobInfo {
    pub id: Uuid,
    pub title: String,
    pub state: String,
    pub user_id: String,
    pub created_at: String,
    pub started_at: Option<String>,
    /// Historical duration of comparable completed local runs, frozen when
    /// the job was dispatched (WI#318 C1). Omitted when timing display is
    /// off, when the model was still cold, or for sandbox/external jobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_duration_secs: Option<u64>,
    /// Job mode (`external:kimi`, `harness`, …), omitted when the job has no
    /// non-default mode. Same omission rule as [`JobDetailResponse`] (WI#479).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_mode: Option<String>,
    /// Worker lane name for external jobs (mirrors the `external:<name>`
    /// suffix), omitted for every other mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
}

/// Derive the worker lane name from an `external:<name>` job mode.
pub fn worker_name_from_mode(mode: Option<&str>) -> Option<String> {
    mode.and_then(|m| m.strip_prefix("external:"))
        .map(|name| name.to_string())
        .filter(|name| !name.is_empty())
}

#[derive(Debug, Serialize)]
pub struct JobListResponse {
    pub jobs: Vec<JobInfo>,
}

#[derive(Debug, Serialize)]
pub struct JobSummaryResponse {
    pub total: usize,
    pub pending: usize,
    pub in_progress: usize,
    pub completed: usize,
    pub failed: usize,
    pub stuck: usize,
}

#[derive(Debug, Serialize)]
pub struct JobDetailResponse {
    pub id: Uuid,
    pub title: String,
    pub description: String,
    pub state: String,
    pub user_id: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub elapsed_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browse_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_mode: Option<String>,
    pub transitions: Vec<TransitionInfo>,
    /// Whether this job can be restarted from the UI.
    #[serde(default)]
    pub can_restart: bool,
    /// Whether follow-up prompts can be sent to this job.
    #[serde(default)]
    pub can_prompt: bool,
    /// The kind of job: "sandbox" or "agent".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_kind: Option<String>,
    /// WI#475: live runtime state the sandbox record does not carry. `stuck`
    /// is set when the daemon flagged the job; `repair_attempts` counts the
    /// state flips self-repair performed on it. Absent when the daemon has no
    /// in-memory context for the job (restart, eviction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stuck: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_attempts: Option<u32>,
    /// Measured elapsed time and, when timing display is enabled, the frozen
    /// historical duration for a local job (WI#318 C1/C4). Remaining time is
    /// `unknown` for an open-ended job and is never invented.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing: Option<crate::estimation::JobTimingView>,
}

// --- Project Files ---

#[derive(Debug, Serialize)]
pub struct ProjectFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Debug, Serialize)]
pub struct ProjectFilesResponse {
    pub entries: Vec<ProjectFileEntry>,
}

#[derive(Debug, Serialize)]
pub struct ProjectFileReadResponse {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct TransitionInfo {
    pub from: String,
    pub to: String,
    pub timestamp: String,
    pub reason: Option<String>,
}

// --- Extensions ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionActivationStatus {
    Installed,
    Configured,
    Pairing,
    Active,
    Failed,
}

pub fn classify_wasm_channel_activation(
    ext: &crate::extensions::InstalledExtension,
    has_paired: bool,
    has_owner_binding: bool,
) -> Option<ExtensionActivationStatus> {
    if ext.kind != crate::extensions::ExtensionKind::WasmChannel {
        return None;
    }

    Some(if ext.activation_error.is_some() {
        ExtensionActivationStatus::Failed
    } else if !ext.authenticated {
        ExtensionActivationStatus::Installed
    } else if ext.active {
        if has_paired || has_owner_binding {
            ExtensionActivationStatus::Active
        } else {
            ExtensionActivationStatus::Pairing
        }
    } else {
        ExtensionActivationStatus::Configured
    })
}

#[derive(Debug, Serialize)]
pub struct ExtensionInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub kind: String,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::tools::mcp::McpPlacement>,
    pub authenticated: bool,
    pub active: bool,
    /// MCP runtime is rebuilding or waiting for retry.
    #[serde(default)]
    pub recovering: bool,
    /// Desired startup state for MCP servers. Omitted for other extension kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub tools: Vec<String>,
    /// Whether this extension has configurable secrets (setup schema).
    #[serde(default)]
    pub needs_setup: bool,
    /// Whether this extension has an auth configuration (OAuth or manual token).
    #[serde(default)]
    pub has_auth: bool,
    /// WASM channel activation status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation_status: Option<ExtensionActivationStatus>,
    /// Human-readable error when activation_status is "failed".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation_error: Option<String>,
    /// Extension version (semver).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExtensionListResponse {
    pub extensions: Vec<ExtensionInfo>,
}

#[derive(Debug, Serialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Serialize)]
pub struct ToolListResponse {
    pub tools: Vec<ToolInfo>,
}

#[derive(Debug, Deserialize)]
pub struct InstallExtensionRequest {
    pub name: String,
    pub url: Option<String>,
    pub kind: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub env_secrets: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub header_secrets: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub component: Option<std::path::PathBuf>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub fuel: Option<u64>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub gateway_mode: Option<String>,
    #[serde(default)]
    pub gateway_route: Option<String>,
    #[serde(default)]
    pub placement: Option<WebMcpPlacement>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebMcpPlacement {
    Host,
    #[serde(alias = "job-worker")]
    JobWorker,
}

impl From<WebMcpPlacement> for crate::tools::mcp::McpPlacement {
    fn from(value: WebMcpPlacement) -> Self {
        match value {
            WebMcpPlacement::Host => Self::Host,
            WebMcpPlacement::JobWorker => Self::JobWorker,
        }
    }
}

impl InstallExtensionRequest {
    pub fn mcp_config(&self) -> Result<Option<crate::tools::mcp::McpServerConfig>, String> {
        use crate::tools::mcp::McpPlacement;

        let placement = self.placement.map(Into::into).unwrap_or_default();
        if self.kind.as_deref() != Some("mcp_server") && self.transport.is_none() {
            return if placement == McpPlacement::JobWorker {
                Err("Job-worker placement requires an explicit stdio MCP server".to_string())
            } else {
                Ok(None)
            };
        }
        let config = match self.transport.as_deref() {
            Some("stdio") => {
                let command = self.command.as_deref().ok_or_else(|| {
                    "MCP server command is required for stdio transport".to_string()
                })?;
                crate::tools::mcp::McpServerConfig::new_stdio_with_secrets(
                    &self.name,
                    command,
                    self.args.clone(),
                    self.env.clone(),
                    self.env_secrets.clone(),
                )
            }
            Some("http") => {
                if self.url.is_none() {
                    return Err("MCP server URL is required for HTTP transport".to_string());
                }
                if placement == McpPlacement::JobWorker {
                    return Err("Job-worker MCP servers only support stdio transport".to_string());
                }
                if self.headers.is_empty() && self.header_secrets.is_empty() {
                    return Ok(None);
                }
                let mut config = crate::tools::mcp::McpServerConfig::new(
                    &self.name,
                    self.url.as_deref().expect("url checked above"),
                );
                if !self.headers.is_empty() {
                    config = config.with_headers(self.headers.clone());
                }
                if !self.header_secrets.is_empty() {
                    config = config.with_header_secrets(self.header_secrets.clone());
                }
                return Ok(Some(config));
            }
            Some("wasm") => {
                let component = self.component.clone().ok_or_else(|| {
                    "MCP component path is required for WASM transport".to_string()
                })?;
                crate::tools::mcp::McpServerConfig::new_wasm(&self.name, component)
                    .with_wasm_limits(
                        self.memory_mb.unwrap_or(64),
                        self.fuel.unwrap_or(crate::tools::wasm::DEFAULT_FUEL_LIMIT),
                        self.timeout_seconds.unwrap_or(60),
                    )
            }
            Some("gateway") => {
                let endpoint = self.url.as_deref().ok_or_else(|| {
                    "MCP gateway endpoint URL is required for gateway transport".to_string()
                })?;
                let normalized_mode = self
                    .gateway_mode
                    .as_deref()
                    .unwrap_or("dedicated")
                    .trim()
                    .to_ascii_lowercase();
                let mode = match normalized_mode.as_str() {
                    "dedicated" => crate::tools::mcp::McpGatewayMode::Dedicated,
                    "shared" => crate::tools::mcp::McpGatewayMode::Shared,
                    other => return Err(format!("Unsupported MCP gateway mode '{other}'")),
                };
                crate::tools::mcp::McpServerConfig::new_gateway(
                    &self.name,
                    endpoint,
                    mode,
                    self.gateway_route
                        .as_deref()
                        .map(str::trim)
                        .filter(|route| !route.is_empty())
                        .map(str::to_string),
                )
            }
            Some(other) => return Err(format!("Unsupported MCP transport '{other}'")),
            None if self.url.is_some()
                && (!self.headers.is_empty() || !self.header_secrets.is_empty()) =>
            {
                // Headers default the transport to http when a url is present.
                if placement == McpPlacement::JobWorker {
                    return Err("Job-worker MCP servers only support stdio transport".to_string());
                }
                let mut config = crate::tools::mcp::McpServerConfig::new(
                    &self.name,
                    self.url.as_deref().expect("url checked above"),
                );
                if !self.headers.is_empty() {
                    config = config.with_headers(self.headers.clone());
                }
                if !self.header_secrets.is_empty() {
                    config = config.with_header_secrets(self.header_secrets.clone());
                }
                return Ok(Some(config));
            }
            None if self.command.is_some()
                || !self.args.is_empty()
                || !self.env.is_empty()
                || !self.env_secrets.is_empty()
                || self.component.is_some()
                || self.gateway_mode.is_some()
                || self.gateway_route.is_some() =>
            {
                return Err(
                    "MCP transport is required when runtime-specific fields are provided"
                        .to_string(),
                );
            }
            None => {
                if placement == McpPlacement::JobWorker {
                    return Err(
                        "Job-worker MCP installation requires explicit stdio transport".to_string(),
                    );
                }
                return Ok(None);
            }
        };

        let config = config.with_placement(placement);
        config.validate().map_err(|e| e.to_string())?;
        Ok(Some(config))
    }

    pub fn mcp_update_config(
        &self,
        name: &str,
        existing: &crate::tools::mcp::McpServerConfig,
    ) -> Result<crate::tools::mcp::McpServerConfig, String> {
        use crate::tools::mcp::config::EffectiveTransport;

        let mut config = match self.transport.as_deref() {
            Some("stdio") => {
                let command = self.command.as_deref().ok_or_else(|| {
                    "MCP server command is required for stdio transport".to_string()
                })?;
                crate::tools::mcp::McpServerConfig::new_stdio_with_secrets(
                    name,
                    command,
                    self.args.clone(),
                    self.env.clone(),
                    self.env_secrets.clone(),
                )
            }
            Some("http") => crate::tools::mcp::McpServerConfig::new(
                name,
                self.url
                    .as_deref()
                    .filter(|url| !url.is_empty())
                    .unwrap_or(&existing.url),
            ),
            Some(other) => return Err(format!("Unsupported MCP update transport '{other}'")),
            None => match existing.effective_transport() {
                EffectiveTransport::Stdio {
                    command,
                    args,
                    env,
                    env_secrets,
                } => crate::tools::mcp::McpServerConfig::new_stdio_with_secrets(
                    name,
                    self.command.as_deref().unwrap_or(command),
                    if self.args.is_empty() {
                        args.to_vec()
                    } else {
                        self.args.clone()
                    },
                    if self.env.is_empty() {
                        env.clone()
                    } else {
                        self.env.clone()
                    },
                    if self.env_secrets.is_empty() {
                        env_secrets.clone()
                    } else {
                        self.env_secrets.clone()
                    },
                ),
                EffectiveTransport::Unix { .. } | EffectiveTransport::Wasm { .. } => {
                    existing.clone()
                }
                EffectiveTransport::External { .. } => existing.clone(),
                EffectiveTransport::Gateway { .. } => {
                    let mut current = existing.clone();
                    if let Some(url) = self.url.as_deref().filter(|url| !url.is_empty()) {
                        current.url = url.to_string();
                    }
                    current
                }
                EffectiveTransport::Http => {
                    let mut current = existing.clone();
                    if let Some(url) = self.url.as_deref().filter(|url| !url.is_empty()) {
                        current.url = url.to_string();
                    }
                    current
                }
            },
        };

        config.placement = self.placement.map(Into::into).unwrap_or(existing.placement);
        config.validate().map_err(|error| error.to_string())?;
        Ok(config)
    }
}

// --- Extension Setup ---

#[derive(Debug, Serialize)]
pub struct ExtensionSetupResponse {
    pub name: String,
    pub kind: String,
    pub secrets: Vec<SecretFieldInfo>,
    pub fields: Vec<SetupFieldInfo>,
}

#[derive(Debug, Serialize)]
pub struct SecretFieldInfo {
    pub name: String,
    pub prompt: String,
    pub optional: bool,
    /// Whether this secret is already stored.
    pub provided: bool,
    /// Whether the secret will be auto-generated if left empty.
    pub auto_generate: bool,
}

#[derive(Debug, Serialize)]
pub struct SetupFieldInfo {
    pub name: String,
    pub prompt: String,
    pub optional: bool,
    /// Whether this field already has a stored value.
    pub provided: bool,
    /// Input type for web UI rendering.
    pub input_type: crate::tools::wasm::ToolSetupFieldInputType,
}

#[derive(Debug, Deserialize)]
pub struct ExtensionSetupRequest {
    #[serde(default)]
    pub secrets: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub fields: std::collections::HashMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct ActionResponse {
    pub success: bool,
    pub message: String,
    /// Auth URL to open (when activation requires OAuth).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    /// Whether the extension is waiting for a manual token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awaiting_token: Option<bool>,
    /// Instructions for manual token entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Whether the channel was successfully activated after setup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activated: Option<bool>,
    /// Whether a restart is required for the new configuration to take effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_restart: Option<bool>,
    /// Pending manual verification challenge (for XMPP owner binding, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<crate::extensions::VerificationChallenge>,
}

impl ActionResponse {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            success: true,
            message: message.into(),
            auth_url: None,
            awaiting_token: None,
            instructions: None,
            activated: None,
            needs_restart: None,
            verification: None,
        }
    }

    pub fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            auth_url: None,
            awaiting_token: None,
            instructions: None,
            activated: None,
            needs_restart: None,
            verification: None,
        }
    }
}

// --- Registry ---

#[derive(Debug, Serialize)]
pub struct RegistryEntryInfo {
    pub name: String,
    pub display_name: String,
    pub kind: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RegistrySearchResponse {
    pub entries: Vec<RegistryEntryInfo>,
}

#[derive(Debug, Deserialize)]
pub struct RegistrySearchQuery {
    pub query: Option<String>,
}

// --- Pairing ---

#[derive(Debug, Serialize)]
pub struct PairingListResponse {
    pub channel: String,
    pub requests: Vec<PairingRequestInfo>,
}

#[derive(Debug, Serialize)]
pub struct PairingRequestInfo {
    pub code: String,
    pub sender_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct PairingApproveRequest {
    pub code: String,
}

// --- Skills ---

#[derive(Debug, Serialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub version: String,
    pub trust: String,
    pub source: String,
    pub bundled: bool,
    pub max_context_tokens: usize,
    pub keywords: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct SkillListResponse {
    pub skills: Vec<SkillInfo>,
    pub count: usize,
}

#[derive(Debug, Deserialize)]
pub struct SkillSearchRequest {
    pub query: String,
}

#[derive(Debug, Serialize)]
pub struct SkillSearchResponse {
    pub catalog: Vec<serde_json::Value>,
    pub installed: Vec<SkillInfo>,
    pub registry_url: String,
    /// If the catalog registry was unreachable or errored, a human-readable message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SkillInstallRequest {
    pub name: String,
    /// Registry slug (e.g. "owner/skill-name"). Preferred over `name` for
    /// constructing the download URL when fetching from ClawHub.
    pub slug: Option<String>,
    /// Registry version selected by the catalog UI.
    #[serde(default)]
    pub version: Option<String>,
    /// Registry publisher selected by the catalog UI.
    #[serde(default)]
    pub publisher: Option<String>,
    pub url: Option<String>,
    pub content: Option<String>,
}

// --- Auth Token ---

/// Request to submit an auth token for an extension (dedicated endpoint).
#[derive(Debug, Deserialize)]
pub struct AuthTokenRequest {
    pub extension_name: String,
    pub token: String,
    /// Exact recovered gate identity. Both IDs must be supplied together.
    pub request_id: Option<Uuid>,
    pub thread_id: Option<Uuid>,
    /// Client id of the turn waiting for this credential: the resumed Engine V2 turn's
    /// events carry it (TUI design 8.3.1, F1). Validated like `SendMessageRequest`.
    #[serde(default)]
    pub client_turn_id: Option<String>,
}

/// Request to cancel an in-progress auth flow.
#[derive(Debug, Deserialize)]
pub struct AuthCancelRequest {
    pub extension_name: String,
    pub request_id: Option<Uuid>,
    pub thread_id: Option<Uuid>,
    /// Client id of the turn waiting for the credential. Validated, otherwise unused:
    /// a cancellation runs outside the agent loop and emits no lifecycle events.
    #[serde(default)]
    pub client_turn_id: Option<String>,
}

// --- WebSocket ---

/// Message sent by a WebSocket client to the server.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum WsClientMessage {
    /// Send a chat message to the agent.
    #[serde(rename = "message")]
    Message {
        content: String,
        thread_id: Option<String>,
        timezone: Option<String>,
        /// Optional images attached to the message.
        #[serde(default)]
        images: Vec<ImageData>,
    },
    /// Approve or deny a pending tool execution.
    #[serde(rename = "approval")]
    Approval {
        request_id: String,
        /// "approve", "always", or "deny"
        action: String,
        /// Thread that owns the pending approval.
        thread_id: Option<String>,
    },
    /// Submit an auth token for an extension (bypasses message pipeline).
    #[serde(rename = "auth_token")]
    AuthToken {
        extension_name: String,
        token: String,
    },
    /// Cancel an in-progress auth flow.
    #[serde(rename = "auth_cancel")]
    AuthCancel { extension_name: String },
    /// Client heartbeat ping.
    #[serde(rename = "ping")]
    Ping,
}

/// Message sent by the server to a WebSocket client.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum WsServerMessage {
    /// An SSE-style event forwarded over WebSocket.
    #[serde(rename = "event")]
    Event {
        /// The event sub-type (response, thinking, tool_started, etc.)
        event_type: String,
        /// The event payload as a JSON value.
        data: serde_json::Value,
    },
    /// Server heartbeat pong.
    #[serde(rename = "pong")]
    Pong,
    /// Error message.
    #[serde(rename = "error")]
    Error { message: String },
}

impl WsServerMessage {
    /// Create a WsServerMessage from an SseEvent.
    ///
    /// WebSocket clients receive no correlation fields; only the SSE stream merges them.
    pub fn from_sse_event(event: &SseEvent) -> Self {
        let data = serde_json::to_value(event).unwrap_or(serde_json::Value::Null);
        WsServerMessage::Event {
            event_type: event.event_name().to_string(),
            data,
        }
    }
}

// --- Routines ---

#[derive(Debug, Serialize)]
pub struct RoutineInfo {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub trigger_type: String,
    pub trigger_raw: String,
    pub trigger_summary: String,
    pub action_type: String,
    pub last_run_at: Option<String>,
    pub next_fire_at: Option<String>,
    pub run_count: u64,
    pub consecutive_failures: u32,
    pub status: String,
}

impl RoutineInfo {
    /// Convert a `Routine` to the trimmed `RoutineInfo` for list display.
    pub fn from_routine(r: &crate::agent::routine::Routine) -> Self {
        let (trigger_type, trigger_raw, trigger_summary) = match &r.trigger {
            crate::agent::routine::Trigger::Cron { schedule, timezone } => (
                "cron".to_string(),
                schedule.clone(),
                crate::agent::routine::describe_cron(schedule, timezone.as_deref()),
            ),
            crate::agent::routine::Trigger::Event {
                pattern, channel, ..
            } => {
                let ch = channel.as_deref().unwrap_or("any");
                (
                    "event".to_string(),
                    String::new(),
                    format!("on {} /{}/", ch, pattern),
                )
            }
            crate::agent::routine::Trigger::SystemEvent {
                source, event_type, ..
            } => (
                "system_event".to_string(),
                String::new(),
                format!("event: {}.{}", source, event_type),
            ),
            crate::agent::routine::Trigger::Webhook { path, .. } => {
                let p = path.as_deref().unwrap_or("default");
                (
                    "webhook".to_string(),
                    String::new(),
                    format!("webhook: /api/webhooks/{}", p),
                )
            }
            crate::agent::routine::Trigger::Manual => (
                "manual".to_string(),
                String::new(),
                "manual only".to_string(),
            ),
        };

        let action_type = match &r.action {
            crate::agent::routine::RoutineAction::Lightweight { .. } => "lightweight",
            crate::agent::routine::RoutineAction::FullJob { .. } => "full_job",
        };

        let status = if !r.enabled {
            "disabled"
        } else if r.consecutive_failures > 0 {
            "failing"
        } else {
            "active"
        };

        RoutineInfo {
            id: r.id,
            name: r.name.clone(),
            description: r.description.clone(),
            enabled: r.enabled,
            trigger_type,
            trigger_raw,
            trigger_summary,
            action_type: action_type.to_string(),
            last_run_at: r.last_run_at.map(|dt| dt.to_rfc3339()),
            next_fire_at: r.next_fire_at.map(|dt| dt.to_rfc3339()),
            run_count: r.run_count,
            consecutive_failures: r.consecutive_failures,
            status: status.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RoutineListResponse {
    pub routines: Vec<RoutineInfo>,
}

#[derive(Debug, Serialize)]
pub struct RoutineSummaryResponse {
    pub total: u64,
    pub enabled: u64,
    pub disabled: u64,
    pub failing: u64,
    pub runs_today: u64,
}

#[derive(Debug, Serialize)]
pub struct RoutineDetailResponse {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub trigger_type: String,
    pub trigger_raw: String,
    pub trigger_summary: String,
    pub trigger: serde_json::Value,
    pub action: serde_json::Value,
    pub guardrails: serde_json::Value,
    pub notify: serde_json::Value,
    pub last_run_at: Option<String>,
    pub next_fire_at: Option<String>,
    pub run_count: u64,
    pub consecutive_failures: u32,
    pub created_at: String,
    pub recent_runs: Vec<RoutineRunInfo>,
}

#[derive(Debug, Serialize)]
pub struct RoutineRunInfo {
    pub id: Uuid,
    pub trigger_type: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub status: String,
    pub result_summary: Option<String>,
    pub tokens_used: Option<i32>,
    pub job_id: Option<Uuid>,
}

// --- Settings ---

#[derive(Debug, Serialize)]
pub struct SettingResponse {
    pub key: String,
    pub value: serde_json::Value,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct SettingsListResponse {
    pub settings: Vec<SettingResponse>,
}

#[derive(Debug, Deserialize)]
pub struct SettingWriteRequest {
    pub value: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct SettingsImportRequest {
    pub settings: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct SettingsExportResponse {
    pub settings: std::collections::HashMap<String, serde_json::Value>,
}

// --- Health ---

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub channel: &'static str,
}

#[cfg(test)]
mod tests {
    #[test]
    fn approval_recovery_preserves_frozen_hint_and_never_exposes_raw_parameters() {
        let description = "Approve?\n\nTypical tool runtime: ~2.00s (EMA, 5 completed calls, low confidence). Excludes approval wait; not a deadline.";
        for display in [
            serde_json::Value::Null,
            serde_json::json!({"token":"[REDACTED]"}),
        ] {
            let pending: crate::agent::session::PendingApproval =
                serde_json::from_value(serde_json::json!({
                    "request_id": uuid::Uuid::new_v4(), "tool_name": "tool",
                    "description": description, "parameters": {"token": "must-not-leak"},
                    "display_parameters": display, "tool_call_id": "call-1", "context_messages": [],
                }))
                .unwrap();
            let view = super::PendingApprovalInfo::from(&pending);
            assert_eq!(view.description, description);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&view.parameters).unwrap(),
                display
            );
            assert!(
                !serde_json::to_string(&view)
                    .unwrap()
                    .contains("must-not-leak")
            );
            assert_eq!(pending.parameters["token"], "must-not-leak");
        }
    }

    /// WI#520: an Engine V2 gate view converts into the same history DTO the
    /// legacy in-memory approval uses, carrying the redacted display snapshot
    /// and the request id `POST /api/chat/approval` accepts.
    #[test]
    fn engine_gate_view_converts_to_history_pending_approval() {
        let view = crate::gate::pending::PendingGateView {
            request_id: uuid::Uuid::new_v4().to_string(),
            thread_id: uuid::Uuid::new_v4().to_string(),
            gate_name: "approval".to_string(),
            tool_name: "shell".to_string(),
            description: "Run shell command".to_string(),
            parameters: "{\n  \"cmd\": \"ls\"\n}".to_string(),
            resume_kind: lunarwing_engine::ResumeKind::Approval { allow_always: true },
        };

        let info = super::PendingApprovalInfo::from(&view);
        assert_eq!(info.request_id, view.request_id);
        assert_eq!(info.tool_name, "shell");
        assert_eq!(info.description, "Run shell command");
        assert_eq!(info.parameters, view.parameters);
    }

    use super::*;

    // ---- WsClientMessage deserialization tests ----

    #[test]
    fn test_ws_client_message_parse() {
        let json = r#"{"type":"message","content":"hello","thread_id":"t1"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::Message {
                content, thread_id, ..
            } => {
                assert_eq!(content, "hello");
                assert_eq!(thread_id.as_deref(), Some("t1"));
            }
            _ => panic!("Expected Message variant"),
        }
    }

    #[test]
    fn test_ws_client_message_no_thread() {
        let json = r#"{"type":"message","content":"hi"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::Message {
                content, thread_id, ..
            } => {
                assert_eq!(content, "hi");
                assert!(thread_id.is_none());
            }
            _ => panic!("Expected Message variant"),
        }
    }

    #[test]
    fn test_ws_client_approval_parse() {
        let json =
            r#"{"type":"approval","request_id":"abc-123","action":"approve","thread_id":"t1"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::Approval {
                request_id,
                action,
                thread_id,
            } => {
                assert_eq!(request_id, "abc-123");
                assert_eq!(action, "approve");
                assert_eq!(thread_id.as_deref(), Some("t1"));
            }
            _ => panic!("Expected Approval variant"),
        }
    }

    #[test]
    fn test_ws_client_approval_parse_no_thread() {
        let json = r#"{"type":"approval","request_id":"abc-123","action":"deny"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::Approval {
                request_id,
                action,
                thread_id,
            } => {
                assert_eq!(request_id, "abc-123");
                assert_eq!(action, "deny");
                assert!(thread_id.is_none());
            }
            _ => panic!("Expected Approval variant"),
        }
    }

    #[test]
    fn test_ws_client_ping_parse() {
        let json = r#"{"type":"ping"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        assert!(matches!(msg, WsClientMessage::Ping));
    }

    #[test]
    fn test_ws_client_unknown_type_fails() {
        let json = r#"{"type":"unknown"}"#;
        let result: Result<WsClientMessage, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    // ---- WsServerMessage serialization tests ----

    #[test]
    fn test_ws_server_pong_serialize() {
        let msg = WsServerMessage::Pong;
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"pong"}"#);
    }

    #[test]
    fn test_ws_server_error_serialize() {
        let msg = WsServerMessage::Error {
            message: "bad request".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["message"], "bad request");
    }

    #[test]
    fn test_ws_server_from_sse_response() {
        let sse = SseEvent::Response {
            content: "hello".to_string(),
            thread_id: "t1".to_string(),
            notice_id: None,
            conversation_id: None,
            emotes: vec!["greet".to_string(), "walk".to_string()],
        };
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "response");
                assert_eq!(data["content"], "hello");
                assert_eq!(data["thread_id"], "t1");
                assert_eq!(data["emotes"], serde_json::json!(["greet", "walk"]));
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_sse_response_omits_empty_emotes() {
        let sse = SseEvent::Response {
            content: "plain reply".to_string(),
            thread_id: "t1".to_string(),
            notice_id: None,
            conversation_id: None,
            emotes: Vec::new(),
        };
        let json = serde_json::to_string(&sse).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed.get("emotes").is_none());
    }

    #[test]
    fn test_stream_gap_serializes_for_sse_and_websocket() {
        let gap = SseEvent::StreamGap { missed_events: 7 };
        let json = serde_json::to_value(&gap).unwrap();
        assert_eq!(json["type"], "stream_gap");
        assert_eq!(json["missed_events"], 7);

        match WsServerMessage::from_sse_event(&gap) {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "stream_gap");
                assert_eq!(data["missed_events"], 7);
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_response_conversion_populates_emotes() {
        let event = lunarwing_common::AppEvent::Response {
            content: "*stamps hooves* All set, and *ears perk up*.".to_string(),
            thread_id: "t1".to_string(),
        };
        match SseEvent::from(event) {
            SseEvent::Response { emotes, .. } => {
                assert_eq!(emotes, vec!["jump".to_string(), "alert".to_string()]);
                let json = serde_json::to_string(&SseEvent::Response {
                    content: String::new(),
                    thread_id: "t1".to_string(),
                    notice_id: None,
                    conversation_id: None,
                    emotes,
                })
                .unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["emotes"][0], "jump");
            }
            other => panic!("Expected Response, got {other:?}"),
        }

        let plain = lunarwing_common::AppEvent::Response {
            content: "No actions here.".to_string(),
            thread_id: "t1".to_string(),
        };
        match SseEvent::from(plain) {
            SseEvent::Response { emotes, .. } => assert!(emotes.is_empty()),
            other => panic!("Expected Response, got {other:?}"),
        }
    }

    #[test]
    fn test_ws_server_from_sse_thinking() {
        let sse = SseEvent::Thinking {
            message: "reasoning...".to_string(),
            thread_id: None,
        };
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "thinking");
                assert_eq!(data["message"], "reasoning...");
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_ws_server_from_sse_approval_needed() {
        let sse = SseEvent::ApprovalNeeded {
            request_id: "r1".to_string(),
            tool_name: "shell".to_string(),
            description: "Run ls".to_string(),
            parameters: "{}".to_string(),
            thread_id: Some("t1".to_string()),
            allow_always: true,
        };
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "approval_needed");
                assert_eq!(data["tool_name"], "shell");
                assert_eq!(data["thread_id"], "t1");
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_ws_server_from_sse_heartbeat() {
        let sse = SseEvent::Heartbeat;
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, .. } => {
                assert_eq!(event_type, "heartbeat");
            }
            _ => panic!("Expected Event variant"),
        }
    }

    // ---- Auth type tests ----

    #[test]
    fn test_ws_client_auth_token_parse() {
        let json = r#"{"type":"auth_token","extension_name":"notion","token":"sk-123"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::AuthToken {
                extension_name,
                token,
            } => {
                assert_eq!(extension_name, "notion");
                assert_eq!(token, "sk-123");
            }
            _ => panic!("Expected AuthToken variant"),
        }
    }

    #[test]
    fn test_ws_client_auth_cancel_parse() {
        let json = r#"{"type":"auth_cancel","extension_name":"notion"}"#;
        let msg: WsClientMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsClientMessage::AuthCancel { extension_name } => {
                assert_eq!(extension_name, "notion");
            }
            _ => panic!("Expected AuthCancel variant"),
        }
    }

    #[test]
    fn test_sse_auth_required_serialize() {
        let event = SseEvent::AuthRequired {
            extension_name: "notion".to_string(),
            instructions: Some("Get your token from...".to_string()),
            auth_url: None,
            setup_url: Some("https://notion.so/integrations".to_string()),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["type"], "auth_required");
        assert_eq!(parsed["extension_name"], "notion");
        assert_eq!(parsed["instructions"], "Get your token from...");
        assert!(parsed.get("auth_url").is_none());
        assert_eq!(parsed["setup_url"], "https://notion.so/integrations");
    }

    #[test]
    fn test_sse_auth_completed_serialize() {
        let event = SseEvent::AuthCompleted {
            extension_name: "notion".to_string(),
            success: true,
            message: "notion authenticated (3 tools loaded)".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["type"], "auth_completed");
        assert_eq!(parsed["extension_name"], "notion");
        assert_eq!(parsed["success"], true);
    }

    #[test]
    fn test_ws_server_from_sse_auth_required() {
        let sse = SseEvent::AuthRequired {
            extension_name: "openai".to_string(),
            instructions: Some("Enter API key".to_string()),
            auth_url: None,
            setup_url: None,
        };
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "auth_required");
                assert_eq!(data["extension_name"], "openai");
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_ws_server_from_sse_auth_completed() {
        let sse = SseEvent::AuthCompleted {
            extension_name: "weechat".to_string(),
            success: false,
            message: "Invalid token".to_string(),
        };
        let ws = WsServerMessage::from_sse_event(&sse);
        match ws {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "auth_completed");
                assert_eq!(data["success"], false);
            }
            _ => panic!("Expected Event variant"),
        }
    }

    #[test]
    fn test_auth_token_request_deserialize() {
        let json = r#"{"extension_name":"xmpp","token":"bot12345"}"#;
        let req: AuthTokenRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.extension_name, "xmpp");
        assert_eq!(req.token, "bot12345");
    }

    #[test]
    fn test_auth_cancel_request_deserialize() {
        let json = r#"{"extension_name":"xmpp"}"#;
        let req: AuthCancelRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.extension_name, "xmpp");
    }

    #[test]
    fn test_extension_setup_request_defaults() {
        let json = r#"{}"#;
        let req: ExtensionSetupRequest = serde_json::from_str(json).unwrap();
        assert!(req.secrets.is_empty());
        assert!(req.fields.is_empty());
    }

    #[test]
    fn test_install_extension_request_builds_stdio_mcp_config() {
        use crate::tools::mcp::config::{EffectiveTransport, McpServerConfig};

        let json = r#"{
            "name": "filesystem",
            "kind": "mcp_server",
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"],
            "env": {"NODE_ENV": "production"},
            "env_secrets": {"API_TOKEN": "api_token"}
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");
        let config: McpServerConfig = req
            .mcp_config()
            .expect("valid stdio request")
            .expect("explicit MCP config");

        assert!(matches!(
            config.effective_transport(),
            EffectiveTransport::Stdio {
                command,
                args,
                env,
                env_secrets,
            }
                if command == "npx"
                    && args == ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
                    && env.get("NODE_ENV").map(String::as_str) == Some("production")
                    && env_secrets.get("API_TOKEN").map(String::as_str) == Some("api_token")
        ));
        assert_eq!(config.placement, crate::tools::mcp::McpPlacement::Host);
    }

    #[test]
    fn test_install_extension_request_applies_job_worker_placement() {
        let req: InstallExtensionRequest = serde_json::from_str(
            r#"{
                "name":"worker-files",
                "kind":"mcp_server",
                "transport":"stdio",
                "command":"worker-files-mcp",
                "placement":"job-worker"
            }"#,
        )
        .expect("request");
        let config = req
            .mcp_config()
            .expect("valid worker request")
            .expect("explicit MCP config");

        assert_eq!(config.placement, crate::tools::mcp::McpPlacement::JobWorker);
    }

    #[test]
    fn test_install_extension_request_rejects_job_worker_http_and_registry() {
        for json in [
            r#"{"name":"remote","kind":"mcp_server","transport":"http","url":"https://example.com/mcp","placement":"job_worker"}"#,
            r#"{"name":"catalog","kind":"mcp_server","placement":"job_worker"}"#,
        ] {
            let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");
            let error = req.mcp_config().expect_err("worker non-stdio must fail");
            assert!(error.contains("Job-worker MCP"));
        }
    }

    #[test]
    fn test_update_extension_request_preserves_and_switches_placement() {
        use crate::tools::mcp::{McpPlacement, McpServerConfig};

        let existing = McpServerConfig::new_stdio("worker", "old", vec![], Default::default())
            .with_placement(McpPlacement::JobWorker);
        let preserve: InstallExtensionRequest =
            serde_json::from_str(r#"{"name":"worker"}"#).expect("request");
        assert_eq!(
            preserve
                .mcp_update_config("worker", &existing)
                .expect("preserved config")
                .placement,
            McpPlacement::JobWorker
        );
        assert!(matches!(
            preserve
                .mcp_update_config("worker", &existing)
                .expect("updated config")
                .effective_transport(),
            crate::tools::mcp::config::EffectiveTransport::Stdio { command: "old", .. }
        ));

        let switch: InstallExtensionRequest = serde_json::from_str(
            r#"{"name":"worker","transport":"stdio","command":"new","placement":"host"}"#,
        )
        .expect("request");
        assert_eq!(
            switch
                .mcp_update_config("worker", &existing)
                .expect("switched config")
                .placement,
            McpPlacement::Host
        );
    }

    #[test]
    fn test_install_extension_request_builds_wasm_mcp_config() {
        use crate::tools::mcp::config::EffectiveTransport;

        let json = r#"{
            "name": "portable",
            "kind": "mcp_server",
            "transport": "wasm",
            "component": "/opt/lunarwing/mcp/portable.wasm",
            "memory_mb": 96,
            "fuel": 123456,
            "timeout_seconds": 12
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");
        let config = req
            .mcp_config()
            .expect("valid WASM request")
            .expect("explicit MCP config");

        assert!(matches!(
            config.effective_transport(),
            EffectiveTransport::Wasm {
                memory_mb: 96,
                fuel: 123456,
                timeout_seconds: 12,
                ..
            }
        ));
    }

    #[test]
    fn test_install_extension_request_builds_shared_gateway_config() {
        use crate::tools::mcp::config::{EffectiveTransport, McpGatewayMode};

        let json = r#"{
            "name": "shared-tools",
            "kind": "mcp_server",
            "transport": "gateway",
            "url": "https://gateway.example.com/mcp",
            "gateway_mode": " SHARED ",
            "gateway_route": " project-tools "
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");
        let config = req
            .mcp_config()
            .expect("valid gateway request")
            .expect("explicit MCP config");

        assert!(matches!(
            config.effective_transport(),
            EffectiveTransport::Gateway {
                mode: McpGatewayMode::Shared,
                route: Some("project-tools")
            }
        ));
    }

    #[test]
    fn test_install_extension_request_rejects_unknown_mcp_transport() {
        let json = r#"{
            "name": "bad",
            "kind": "mcp_server",
            "transport": "socket"
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");
        let error = req.mcp_config().expect_err("unknown transport must fail");

        assert!(error.contains("Unsupported MCP transport"));
    }

    #[test]
    fn test_install_extension_request_defers_registry_mcp_install() {
        let json = r#"{
            "name": "local-files",
            "kind": "mcp_server"
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");

        assert!(req.mcp_config().expect("valid registry request").is_none());
    }

    #[test]
    fn test_install_extension_request_defers_http_mcp_install() {
        let json = r#"{
            "name": "hosted-server",
            "kind": "mcp_server",
            "transport": "http",
            "url": "https://example.com/mcp"
        }"#;
        let req: InstallExtensionRequest = serde_json::from_str(json).expect("request");

        assert!(req.mcp_config().expect("valid HTTP request").is_none());
    }

    #[test]
    fn test_extension_setup_request_deserialize_with_fields() {
        let json = r#"{
            "secrets": { "api_key": "sk-123" },
            "fields": { "llm_backend": "openai_compatible", "selected_model": "gpt-4o" }
        }"#;
        let req: ExtensionSetupRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.secrets.get("api_key").unwrap(), "sk-123");
        assert_eq!(req.fields.get("llm_backend").unwrap(), "openai_compatible");
        assert_eq!(req.fields.get("selected_model").unwrap(), "gpt-4o");
    }

    #[test]
    fn test_setup_field_info_serializes_input_type_as_enum_string() {
        let field = SetupFieldInfo {
            name: "selected_model".to_string(),
            prompt: "Model".to_string(),
            optional: false,
            provided: true,
            input_type: crate::tools::wasm::ToolSetupFieldInputType::Password,
        };

        let json = serde_json::to_value(field).unwrap();
        assert_eq!(json["input_type"], "password");
    }

    // ---- ThreadInfo channel field tests ----

    #[test]
    fn test_thread_info_channel_serialized() {
        let info = ThreadInfo {
            id: Uuid::nil(),
            state: "Idle".to_string(),
            turn_count: 0,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            title: None,
            thread_type: None,
            channel: Some("xmpp".to_string()),
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["channel"], "xmpp");
    }

    #[test]
    fn test_thread_info_channel_omitted_when_none() {
        let info = ThreadInfo {
            id: Uuid::nil(),
            state: "Idle".to_string(),
            turn_count: 0,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            title: None,
            thread_type: None,
            channel: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed.get("channel").is_none());
    }

    // ---- TUI gateway contract (design 4.2) ----

    #[test]
    fn turn_lifecycle_events_serialize_with_type_tag_and_outcome() {
        let started = SseEvent::TurnStarted {
            thread_id: "t-1".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&started).unwrap(),
            serde_json::json!({"type": "turn_started", "thread_id": "t-1"})
        );
        assert_eq!(started.event_name(), "turn_started");

        let finished = SseEvent::TurnFinished {
            thread_id: "t-1".to_string(),
            outcome: lunarwing_common::TurnOutcome::NoReply,
        };
        assert_eq!(
            serde_json::to_value(&finished).unwrap(),
            serde_json::json!({"type": "turn_finished", "thread_id": "t-1", "outcome": "no_reply"})
        );
        match WsServerMessage::from_sse_event(&finished) {
            WsServerMessage::Event { event_type, data } => {
                assert_eq!(event_type, "turn_finished");
                assert_eq!(data["outcome"], "no_reply");
            }
            other => panic!("expected an event, got {other:?}"),
        }
    }

    #[test]
    fn chat_requests_accept_an_optional_client_turn_id() {
        let send: SendMessageRequest =
            serde_json::from_str(r#"{"content":"hi","thread_id":"t"}"#).unwrap();
        assert_eq!(send.client_turn_id, None);
        let send: SendMessageRequest =
            serde_json::from_str(r#"{"content":"hi","thread_id":"t","client_turn_id":"c-0007"}"#)
                .unwrap();
        assert_eq!(send.client_turn_id.as_deref(), Some("c-0007"));

        let approval: ApprovalRequest =
            serde_json::from_str(r#"{"request_id":"r","action":"approve","client_turn_id":null}"#)
                .unwrap();
        assert_eq!(approval.client_turn_id, None);

        let token: AuthTokenRequest =
            serde_json::from_str(r#"{"extension_name":"x","token":"y","client_turn_id":"t-0003"}"#)
                .unwrap();
        assert_eq!(token.client_turn_id.as_deref(), Some("t-0003"));
        let cancel: AuthCancelRequest =
            serde_json::from_str(r#"{"extension_name":"x","client_turn_id":"t-0003"}"#).unwrap();
        assert_eq!(cancel.client_turn_id.as_deref(), Some("t-0003"));
    }

    #[test]
    fn voice_capabilities_serialize_a_null_provider() {
        let voice = VoiceCapabilities {
            provider: None,
            stt: false,
            tts: false,
        };
        assert_eq!(
            serde_json::to_value(&voice).unwrap(),
            serde_json::json!({"provider": null, "stt": false, "tts": false})
        );
    }
}
