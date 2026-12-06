//! Channel trait and message types.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::Stream;
use uuid::Uuid;

use crate::channels::lifecycle::MessageLifecycle;
use crate::error::ChannelError;

/// Kind of attachment carried on an incoming message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentKind {
    /// Audio content (voice notes, audio files).
    Audio,
    /// Image content (photos, screenshots).
    Image,
    /// Document content (PDFs, files).
    Document,
}

impl AttachmentKind {
    /// Infer attachment kind from MIME type.
    pub fn from_mime_type(mime: &str) -> Self {
        let base = mime.split(';').next().unwrap_or(mime).trim();
        if base.starts_with("audio/") {
            Self::Audio
        } else if base.starts_with("image/") {
            Self::Image
        } else {
            Self::Document
        }
    }
}

/// A file or media attachment on an incoming message.
#[derive(Debug, Clone)]
pub struct IncomingAttachment {
    /// Unique identifier within the channel (e.g., attachment-123).
    pub id: String,
    /// What kind of content this is.
    pub kind: AttachmentKind,
    /// MIME type (e.g., "image/jpeg", "audio/ogg", "application/pdf").
    pub mime_type: String,
    /// Original filename, if known.
    pub filename: Option<String>,
    /// File size in bytes, if known.
    pub size_bytes: Option<u64>,
    /// URL to download the file from the channel's API.
    pub source_url: Option<String>,
    /// Opaque key for host-side storage (e.g., after download/caching).
    pub storage_key: Option<String>,
    /// Extracted text content (e.g., OCR result, PDF text, audio transcript).
    pub extracted_text: Option<String>,
    /// Raw file bytes (for small files downloaded by the channel).
    pub data: Vec<u8>,
    /// Duration in seconds (for audio/video).
    pub duration_secs: Option<u32>,
}

/// A message received from an external channel.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// Unique message ID.
    pub id: Uuid,
    /// Channel this message came from.
    pub channel: String,
    /// Storage/persistence scope for this interaction.
    ///
    /// For owner-capable channels this is the stable instance owner ID when the
    /// configured owner is speaking; otherwise it can be a guest/sender-scoped
    /// identifier to preserve isolation.
    pub user_id: String,
    /// Stable instance owner scope for this LunarWing deployment.
    pub owner_id: String,
    /// Channel-specific sender/actor identifier.
    pub sender_id: String,
    /// Optional display name.
    pub user_name: Option<String>,
    /// Message content.
    pub content: String,
    /// Thread/conversation ID for threaded conversations.
    pub thread_id: Option<String>,
    /// Stable channel/chat/thread scope for this conversation.
    pub conversation_scope_id: Option<String>,
    /// When the message was received.
    pub received_at: DateTime<Utc>,
    /// Channel-specific metadata.
    pub metadata: serde_json::Value,
    /// IANA timezone string from the client (e.g. "America/New_York").
    pub timezone: Option<String>,
    /// File or media attachments on this message.
    pub attachments: Vec<IncomingAttachment>,
    /// Internal-only flag: message was generated inside the process (e.g. job
    /// monitor) and must bypass the normal user-input pipeline. This field is
    /// not settable via metadata, so external channels cannot spoof it.
    pub(crate) is_internal: bool,
    /// Dedicated gateway credential control; never parsed as chat input.
    pub(crate) auth_gate_submission: Option<crate::bridge::router::auth::AuthGateSubmission>,
}

impl IncomingMessage {
    /// Create a new incoming message.
    pub fn new(
        channel: impl Into<String>,
        user_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        let user_id = user_id.into();
        Self {
            id: Uuid::new_v4(),
            channel: channel.into(),
            owner_id: user_id.clone(),
            sender_id: user_id.clone(),
            user_id,
            user_name: None,
            content: content.into(),
            thread_id: None,
            conversation_scope_id: None,
            received_at: Utc::now(),
            metadata: serde_json::Value::Null,
            timezone: None,
            attachments: Vec::new(),
            is_internal: false,
            auth_gate_submission: None,
        }
    }

    /// Set the thread ID.
    pub fn with_thread(mut self, thread_id: impl Into<String>) -> Self {
        let thread_id = thread_id.into();
        self.conversation_scope_id = Some(thread_id.clone());
        self.thread_id = Some(thread_id);
        self
    }

    /// Set the stable owner scope for this message.
    pub fn with_owner_id(mut self, owner_id: impl Into<String>) -> Self {
        self.owner_id = owner_id.into();
        self
    }

    /// Set the channel-specific sender/actor identifier.
    pub fn with_sender_id(mut self, sender_id: impl Into<String>) -> Self {
        self.sender_id = sender_id.into();
        self
    }

    /// Set the conversation scope for this message.
    pub fn with_conversation_scope(mut self, scope_id: impl Into<String>) -> Self {
        self.conversation_scope_id = Some(scope_id.into());
        self
    }

    /// Set metadata.
    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }

    /// Whether this message belongs to a room/group where multiple actors can
    /// share one conversation scope.
    ///
    /// This is the single source of truth for group-ness across prompt building,
    /// lorebook gating, and tool/image gates. Channels must stamp their metadata
    /// explicitly; an unstamped message is treated as private, regardless of its
    /// channel name. Custom `*-relay` channels that omit `chat_type` are warned
    /// about once per channel because they relied on the removed suffix rule.
    pub fn is_shared_conversation(&self) -> bool {
        self.warn_if_unstamped_relay();
        let chat_type = self
            .metadata
            .get("chat_type")
            .and_then(|value| value.as_str());
        matches!(chat_type, Some("group" | "channel" | "supergroup"))
            || self
                .metadata
                .get("xmpp_type")
                .and_then(|value| value.as_str())
                == Some("groupchat")
    }

    fn warn_if_unstamped_relay(&self) {
        static WARNED_CHANNELS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

        if !self.channel.ends_with("-relay") || self.metadata.get("chat_type").is_some() {
            return;
        }
        let warned = WARNED_CHANNELS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut warned = warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warned.insert(self.channel.clone()) {
            drop(warned);
            tracing::warn!(
                channel = %self.channel,
                "relay channel message has no chat_type stamp; without another shared-conversation stamp it is treated as private, disabling room gates; stamp chat_type to restore the intended gates"
            );
        }
    }

    /// Set user name.
    pub fn with_user_name(mut self, name: impl Into<String>) -> Self {
        self.user_name = Some(name.into());
        self
    }

    /// Set the client timezone.
    pub fn with_timezone(mut self, tz: impl Into<String>) -> Self {
        self.timezone = Some(tz.into());
        self
    }

    /// Set attachments.
    pub fn with_attachments(mut self, attachments: Vec<IncomingAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// Mark this message as internal (bypasses user-input pipeline).
    pub(crate) fn into_internal(mut self) -> Self {
        self.is_internal = true;
        self
    }

    /// Effective conversation scope, falling back to thread_id for legacy callers.
    pub fn conversation_scope(&self) -> Option<&str> {
        self.conversation_scope_id
            .as_deref()
            .or(self.thread_id.as_deref())
    }

    /// Best-effort routing target for proactive replies on the current channel.
    pub fn routing_target(&self) -> Option<String> {
        routing_target_from_metadata(&self.metadata).or_else(|| {
            if self.sender_id.is_empty() {
                None
            } else {
                Some(self.sender_id.clone())
            }
        })
    }
}

/// Extract a channel-specific proactive routing target from message metadata.
pub fn routing_target_from_metadata(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("signal_target")
        .and_then(|value| match value {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .or_else(|| {
            metadata.get("chat_id").and_then(|value| match value {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        })
        .or_else(|| {
            metadata.get("target").and_then(|value| match value {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        })
        .or_else(|| {
            metadata.get("xmpp_target").and_then(|value| match value {
                serde_json::Value::String(s) => Some(s.clone()),
                _ => None,
            })
        })
        .or_else(|| {
            metadata.get("xmpp_room").and_then(|value| match value {
                serde_json::Value::String(s) => Some(s.clone()),
                _ => None,
            })
        })
}

/// Stream of incoming messages.
pub type MessageStream = Pin<Box<dyn Stream<Item = IncomingMessage> + Send>>;

/// Response to send back to a channel.
#[derive(Debug, Clone)]
pub struct OutgoingResponse {
    /// The content to send.
    pub content: String,
    /// Optional thread ID to reply in.
    pub thread_id: Option<String>,
    /// Optional file paths to attach.
    pub attachments: Vec<String>,
    /// Channel-specific metadata for the response.
    pub metadata: serde_json::Value,
}

impl OutgoingResponse {
    /// Create a simple text response.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            thread_id: None,
            attachments: Vec::new(),
            metadata: serde_json::Value::Null,
        }
    }

    /// Set the thread ID for the response.
    pub fn in_thread(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = Some(thread_id.into());
        self
    }

    /// Add attachments to the response.
    pub fn with_attachments(mut self, paths: Vec<String>) -> Self {
        self.attachments = paths;
        self
    }
}

/// A single tool decision within a reasoning update.
#[derive(Debug, Clone)]
pub struct ToolDecision {
    /// Tool name.
    pub tool_name: String,
    /// User-facing rationale for choosing this tool.
    pub rationale: String,
}

impl ToolDecision {
    /// Build a bounded, user-facing rationale without exposing model internals.
    pub fn for_tool_name(tool_name: &str) -> Self {
        let rationale = match tool_name {
            "web_search" | "web_fetch" | "http" | "http_request" => {
                "Gather current external information relevant to the request."
            }
            "memory_search" | "memory_read" => "Retrieve relevant saved context.",
            "file_read" | "read_file" => "Inspect relevant project files.",
            "file_write" | "write_file" | "edit" | "apply_patch" => {
                "Apply the requested project change."
            }
            "shell" => "Inspect or execute work in the environment and verify the result.",
            "llm_context" | "llm_query" | "rlm_query" => "Analyze gathered context.",
            _ => "Complete a required step for the request.",
        };
        Self {
            tool_name: tool_name.to_string(),
            rationale: rationale.to_string(),
        }
    }
}

/// Status update types for showing agent activity.
#[derive(Debug, Clone)]
pub enum StatusUpdate {
    /// Agent is thinking/processing.
    Thinking(String),
    /// Tool execution started.
    ToolStarted { name: String },
    /// Tool execution completed.
    ///
    /// Use [`StatusUpdate::tool_completed`] to construct this variant — it
    /// handles redaction of sensitive parameters and keeps the 9-line pattern
    /// in one place.
    ToolCompleted {
        name: String,
        success: bool,
        /// Error message when success is false.
        error: Option<String>,
        /// Tool input parameters (JSON string) for display on failure.
        /// Only populated when `success` is `false`. Values listed in the
        /// tool's `sensitive_params()` are replaced with `"[REDACTED]"`.
        parameters: Option<String>,
    },
    /// Brief preview of tool execution output.
    ToolResult { name: String, preview: String },
    /// Streaming text chunk.
    StreamChunk(String),
    /// General status message.
    Status(String),
    /// Engine execution is paused pending an external callback.
    ExternalWaiting { gate_name: String },
    /// A sandbox job has started (shown as a clickable card in the UI).
    JobStarted {
        job_id: String,
        title: String,
        browse_url: String,
    },
    /// Tool requires user approval before execution.
    ApprovalNeeded {
        request_id: String,
        tool_name: String,
        description: String,
        parameters: serde_json::Value,
        /// When `true`, the UI should offer an "always" option that auto-approves
        /// future calls to this tool. Tools choose this independently from their
        /// base approval requirement; most `Always` tools keep it disabled.
        allow_always: bool,
    },
    /// Extension needs user authentication (token or OAuth).
    AuthRequired {
        extension_name: String,
        instructions: Option<String>,
        auth_url: Option<String>,
        setup_url: Option<String>,
    },
    /// Extension authentication completed.
    AuthCompleted {
        extension_name: String,
        success: bool,
        message: String,
    },
    /// An image was generated by a tool.
    ImageGenerated {
        /// Base64 data URL of the generated image.
        data_url: String,
        /// Optional workspace path where the image was saved.
        path: Option<String>,
    },
    /// Suggested follow-up messages for the user.
    Suggestions { suggestions: Vec<String> },
    /// Skills activated for this conversation turn.
    SkillActivated { skill_names: Vec<String> },
    /// Tool-selection reasoning summary.
    ReasoningUpdate {
        /// Human-readable summary of the selected tools.
        narrative: String,
        /// Per-tool decisions.
        decisions: Vec<ToolDecision>,
    },
    /// Opt-in live provider reasoning for gateway clients, including the TUI.
    ReasoningStream(String),
    /// Per-turn token usage and cost summary (shown as subtle metadata).
    TurnCost {
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: String,
    },
}

impl StatusUpdate {
    /// Build a safe reasoning summary from selected tool names.
    pub fn reasoning_for_tools(tool_names: &[String]) -> Option<Self> {
        if tool_names.is_empty() {
            return None;
        }
        let count = tool_names.len();
        let tool_word = if count == 1 { "tool" } else { "tools" };
        Some(Self::ReasoningUpdate {
            narrative: format!(
                "Selected {count} {tool_word} based on task requirements and available context."
            ),
            decisions: tool_names
                .iter()
                .map(|name| ToolDecision::for_tool_name(name))
                .collect(),
        })
    }

    /// User-facing text for an external gate pause.
    pub fn external_waiting_message(gate_name: &str) -> String {
        format!("Waiting for external confirmation (gate: {gate_name})...")
    }

    /// Build a `ToolCompleted` status with redacted parameters.
    ///
    /// On failure, serializes the tool's input parameters as pretty JSON after
    /// replacing any keys listed in the tool's `sensitive_params()` with
    /// `"[REDACTED]"` (plus the shared http-surface redaction for
    /// `http`/`web_fetch`, which declare no sensitive params — run-131 IM-1).
    /// On success, no parameters or error are included.
    ///
    /// Pass the resolved `Tool` reference (if available) so this method can
    /// query `sensitive_params()` directly — callers don't need to manage the
    /// borrow lifetime of the sensitive slice.
    pub fn tool_completed(
        name: String,
        result: &Result<String, crate::error::Error>,
        params: &serde_json::Value,
        tool: Option<&dyn crate::tools::Tool>,
    ) -> Self {
        let success = result.is_ok();
        let sensitive = tool.map(|t| t.sensitive_params()).unwrap_or(&[]);
        // Run-131 IM-1: http declares no sensitive_params, so the failure
        // status needs the shared http-surface redaction too (WI#392 FI-5).
        let parameters = if !success {
            let safe = crate::tools::redact_display_params(&name, params, sensitive);
            Some(serde_json::to_string_pretty(&safe).unwrap_or_else(|_| safe.to_string()))
        } else {
            None
        };
        Self::ToolCompleted {
            name,
            success,
            error: result.as_ref().err().map(|e| e.to_string()),
            parameters,
        }
    }
}

/// Trait for message channels.
///
/// Channels receive messages from external sources and convert them to
/// a unified format. They also handle sending responses back.
#[async_trait]
pub trait Channel: Send + Sync {
    /// Get the channel name (e.g., "cli", "xmpp", "signal", "http").
    fn name(&self) -> &str;

    /// Start listening for messages.
    ///
    /// Returns a stream of incoming messages. The channel should handle
    /// reconnection and error recovery internally.
    async fn start(&self) -> Result<MessageStream, ChannelError>;

    /// Send a response back to the user.
    ///
    /// The response is sent in the context of the original message
    /// (same channel, same thread if applicable).
    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError>;

    /// Send a status update (thinking, tool execution, etc.).
    ///
    /// The metadata contains channel-specific routing info (e.g., XMPP chat_id)
    /// needed to deliver the status to the correct destination.
    ///
    /// Default implementation does nothing (for channels that don't support status).
    async fn send_status(
        &self,
        _status: StatusUpdate,
        _metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Agent-side lifecycle of a message this channel produced (TUI design 8.2).
    ///
    /// `Started` fires when the agent dequeues the message; `Finished` fires after any
    /// reply was handed to [`Channel::respond`], exactly once per message, except that
    /// `Finished(Detached)` is followed by exactly one more `Finished` from the late
    /// watcher. Priority controls and scheduler rejections may report `Finished` without
    /// `Started`. Outcome hints recorded on the `ChannelManager` are already applied.
    ///
    /// Must not block: enqueue and return. Default implementation does nothing.
    async fn message_lifecycle(&self, _msg: &IncomingMessage, _event: MessageLifecycle) {}

    /// Send a proactive message without a prior incoming message.
    ///
    /// Used for alerts, heartbeat notifications, and other agent-initiated communication.
    /// The user_id helps target a specific user within the channel.
    ///
    /// The default is an explicit [`ChannelError::MissingRoutingTarget`] rather
    /// than a silent `Ok(())`: a channel with no override cannot deliver a
    /// broadcast, and reporting acceptance anyway recorded notifications as
    /// delivered while nothing left the daemon (WI#1060).
    async fn broadcast(
        &self,
        _user_id: &str,
        _response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        Err(ChannelError::MissingRoutingTarget {
            name: self.name().to_string(),
            reason: "channel does not implement broadcast".to_string(),
        })
    }

    /// Check if the channel is healthy.
    async fn health_check(&self) -> Result<(), ChannelError>;

    /// Get conversation context from message metadata for system prompt.
    ///
    /// Returns key-value pairs like "sender", "sender_uuid", "group" that
    /// help the LLM understand who it's talking to.
    ///
    /// Default implementation returns empty map.
    fn conversation_context(&self, _metadata: &serde_json::Value) -> HashMap<String, String> {
        HashMap::new()
    }

    /// Gracefully shut down the channel.
    async fn shutdown(&self) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// Trait for channels that support hot-secret-swapping during SIGHUP reload.
///
/// This allows channels to update authentication credentials without restarting,
/// enabling zero-downtime configuration reloads. Channels that don't support
/// secret updates can simply not implement this trait.
#[async_trait]
pub trait ChannelSecretUpdater: Send + Sync {
    /// Update the secret for this channel.
    ///
    /// Called during SIGHUP configuration reload. Implementation should:
    /// - Apply the new secret atomically
    /// - Not fail the entire reload if secret update fails
    /// - Log appropriate errors/info messages
    ///
    /// The secret is optional (may be None if secret is no longer configured).
    async fn update_secret(&self, new_secret: Option<secrecy::SecretString>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::credentials::TEST_REDACT_SECRET_123;

    #[test]
    fn reasoning_for_tools_is_bounded_and_user_facing() {
        let names = vec!["web_search".to_string(), "shell".to_string()];
        let status = StatusUpdate::reasoning_for_tools(&names).expect("reasoning update");
        let StatusUpdate::ReasoningUpdate {
            narrative,
            decisions,
        } = status
        else {
            panic!("expected ReasoningUpdate");
        };
        assert_eq!(decisions.len(), 2);
        assert!(narrative.contains("Selected 2 tools"));
        assert_eq!(decisions[0].tool_name, "web_search");
        assert!(decisions[0].rationale.contains("external information"));
        assert_eq!(decisions[1].tool_name, "shell");
        assert!(decisions[1].rationale.contains("environment"));
    }

    #[test]
    fn reasoning_for_no_tools_is_absent() {
        assert!(StatusUpdate::reasoning_for_tools(&[]).is_none());
    }

    /// Stub tool that marks `"value"` as sensitive.
    struct SecretTool;

    #[async_trait]
    impl crate::tools::Tool for SecretTool {
        fn name(&self) -> &str {
            "secret_save"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            unreachable!()
        }
        fn sensitive_params(&self) -> &[&str] {
            &["value"]
        }
    }

    #[test]
    fn tool_completed_redacts_http_credentials_on_failure() {
        // Run-131 IM-1: http declares no sensitive_params; the v1 failure
        // status must still not echo the Authorization header or URL key.
        let params = serde_json::json!({
            "method": "GET",
            "url": "https://api.example.com/x?api_key=status-query-secret",
            "headers": {"Authorization": "Bearer status-header-secret"},
        });
        let err: Result<String, crate::error::Error> =
            Err(crate::error::ToolError::ExecutionFailed {
                name: "http".into(),
                reason: "timeout".into(),
            }
            .into());
        let tool = crate::tools::builtin::HttpTool::new();
        let status = StatusUpdate::tool_completed(
            "http".into(),
            &err,
            &params,
            Some(&tool as &dyn crate::tools::Tool),
        );
        let StatusUpdate::ToolCompleted { parameters, .. } = &status else {
            panic!("expected ToolCompleted");
        };
        let shown = parameters.as_deref().expect("failure shows parameters");
        assert!(!shown.contains("status-query-secret"), "{shown}");
        assert!(!shown.contains("status-header-secret"), "{shown}");
    }

    #[test]
    fn tool_completed_redacts_sensitive_params_on_failure() {
        let params = serde_json::json!({"name": "api_key", "value": TEST_REDACT_SECRET_123});
        let err: Result<String, crate::error::Error> =
            Err(crate::error::ToolError::ExecutionFailed {
                name: "secret_save".into(),
                reason: "db error".into(),
            }
            .into());
        let tool = SecretTool;

        let status = StatusUpdate::tool_completed(
            "secret_save".into(),
            &err,
            &params,
            Some(&tool as &dyn crate::tools::Tool),
        );

        if let StatusUpdate::ToolCompleted {
            success,
            error,
            parameters,
            ..
        } = &status
        {
            assert!(!success);
            let err_msg = error.as_deref().expect("should have error");
            assert!(err_msg.contains("db error"), "error: {}", err_msg);
            let param_str = parameters
                .as_ref()
                .expect("should have parameters on failure");
            assert!(
                param_str.contains("[REDACTED]"),
                "sensitive value should be redacted: {}",
                param_str
            );
            assert!(
                !param_str.contains(TEST_REDACT_SECRET_123),
                "raw secret should not appear: {}",
                param_str
            );
            assert!(
                param_str.contains("api_key"),
                "non-sensitive params should be preserved: {}",
                param_str
            );
        } else {
            panic!("expected ToolCompleted variant");
        }
    }

    #[test]
    fn tool_completed_no_params_on_success() {
        let params = serde_json::json!({"name": "key", "value": "secret"});
        let ok: Result<String, crate::error::Error> = Ok("done".into());

        let status = StatusUpdate::tool_completed("secret_save".into(), &ok, &params, None);

        if let StatusUpdate::ToolCompleted {
            success,
            error,
            parameters,
            ..
        } = &status
        {
            assert!(success);
            assert!(error.is_none());
            assert!(parameters.is_none(), "no params should be sent on success");
        } else {
            panic!("expected ToolCompleted variant");
        }
    }

    #[test]
    fn tool_completed_no_tool_passes_params_unredacted() {
        let params = serde_json::json!({"cmd": "ls -la"});
        let err: Result<String, crate::error::Error> =
            Err(crate::error::ToolError::ExecutionFailed {
                name: "shell".into(),
                reason: "timeout".into(),
            }
            .into());

        let status = StatusUpdate::tool_completed("shell".into(), &err, &params, None);

        if let StatusUpdate::ToolCompleted { parameters, .. } = &status {
            let param_str = parameters.as_ref().expect("should have parameters");
            assert!(
                param_str.contains("ls -la"),
                "non-sensitive params should pass through: {}",
                param_str
            );
        } else {
            panic!("expected ToolCompleted variant");
        }
    }

    #[test]
    fn test_incoming_message_with_timezone() {
        let msg = IncomingMessage::new("test", "user1", "hello").with_timezone("America/New_York");
        assert_eq!(msg.timezone.as_deref(), Some("America/New_York"));
    }

    #[test]
    fn shared_conversation_detects_groups_but_not_direct_messages() {
        let xmpp_room = IncomingMessage::new("xmpp", "room@example", "hello")
            .with_metadata(serde_json::json!({"xmpp_type": "groupchat"}));
        let signal_group = IncomingMessage::new("signal", "group", "hello")
            .with_metadata(serde_json::json!({"chat_type": "group"}));
        let telegram_channel = IncomingMessage::new("telegram", "room", "hello")
            .with_metadata(serde_json::json!({"chat_type": "channel"}));
        let telegram_supergroup = IncomingMessage::new("telegram", "room", "hello")
            .with_metadata(serde_json::json!({"chat_type": "supergroup"}));
        let unstamped_relay = IncomingMessage::new("darkirc-relay", "room", "hello")
            .with_metadata(serde_json::json!({"event_type": "channel_message"}));
        let xmpp_dm = IncomingMessage::new("xmpp", "alice@example", "hello")
            .with_metadata(serde_json::json!({"chat_type": "private", "xmpp_type": "chat"}));
        // WI#933: the WeeChat channel used to stamp no chat_type at all, so
        // every IRC room read as private. Its guest now emits the same stamp
        // shape as Signal, and the channel name ("weechat") must not matter.
        let weechat_room = IncomingMessage::new("weechat", "nick:libera:alice", "hello")
            .with_metadata(serde_json::json!({
                "buffer": "irc.libera.#lunarwing",
                "is_dm": false,
                "chat_type": "group",
            }));
        let weechat_dm = IncomingMessage::new("weechat", "nick:libera:alice", "hello")
            .with_metadata(serde_json::json!({
                "buffer": "irc.libera.alice",
                "is_dm": true,
                "chat_type": "private",
            }));

        assert!(xmpp_room.is_shared_conversation());
        assert!(signal_group.is_shared_conversation());
        assert!(telegram_channel.is_shared_conversation());
        assert!(telegram_supergroup.is_shared_conversation());
        assert!(weechat_room.is_shared_conversation());
        assert!(!unstamped_relay.is_shared_conversation());
        assert!(!xmpp_dm.is_shared_conversation());
        assert!(!weechat_dm.is_shared_conversation());
    }

    #[tracing_test::traced_test]
    #[test]
    fn unstamped_relay_warns_once_per_channel() {
        const WARNING: &str = "relay channel message has no chat_type stamp";

        for content in ["first", "second"] {
            let message = IncomingMessage::new("wi961-alpha-relay", "room", content);
            assert!(!message.is_shared_conversation());
            assert!(!message.is_shared_conversation());
        }
        let other_channel = IncomingMessage::new("wi961-beta-relay", "room", "hello");
        assert!(!other_channel.is_shared_conversation());

        let stamped = IncomingMessage::new("wi961-stamped-relay", "alice", "hello")
            .with_metadata(serde_json::json!({"chat_type": "private"}));
        assert!(!stamped.is_shared_conversation());
        let not_a_relay = IncomingMessage::new("wi961-custom", "room", "hello");
        assert!(!not_a_relay.is_shared_conversation());

        logs_assert(|lines| {
            let warning_count = |channel: &str| {
                lines
                    .iter()
                    .filter(|line| {
                        line.contains("WARN") && line.contains(WARNING) && line.contains(channel)
                    })
                    .count()
            };
            let alpha = warning_count("wi961-alpha-relay");
            let beta = warning_count("wi961-beta-relay");
            let stamped = warning_count("wi961-stamped-relay");
            let not_a_relay = warning_count("wi961-custom");
            if alpha == 1 && beta == 1 && stamped == 0 && not_a_relay == 0 {
                Ok(())
            } else {
                Err(format!(
                    "expected one warning per unstamped relay and none for the controls; alpha={alpha}, beta={beta}, stamped={stamped}, not_a_relay={not_a_relay}; lines: {lines:?}"
                ))
            }
        });
    }

    #[test]
    fn routing_target_from_metadata_supports_xmpp() {
        let metadata = serde_json::json!({
            "xmpp_target": "room@conference.example",
            "xmpp_room": "room@conference.example",
        });
        assert_eq!(
            routing_target_from_metadata(&metadata).as_deref(),
            Some("room@conference.example")
        );
    }
}
