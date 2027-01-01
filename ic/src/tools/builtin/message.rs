//! Message tool for sending messages to channels.
//!
//! Allows the agent to proactively message users on any connected channel.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::bootstrap::lunarwing_base_dir;
use crate::channels::{ChannelManager, OutgoingResponse};
use crate::context::JobContext;
use crate::extensions::ExtensionManager;
use crate::hooks::coordination_task::TaskPublishError;
use crate::tools::tool::{
    ApprovalRequirement, Tool, ToolError, ToolOutput, ToolRateLimitConfig, require_str,
};

/// Tool for sending messages to channels.
pub struct MessageTool {
    channel_manager: Arc<ChannelManager>,
    extension_manager: Option<Arc<ExtensionManager>>,
    /// Default channel for current conversation (set per-turn).
    /// Uses std::sync::RwLock because requires_approval() is sync and called from async context.
    default_channel: Arc<RwLock<Option<String>>>,
    /// Default target (user_id or group_id) for current conversation (set per-turn).
    default_target: Arc<RwLock<Option<String>>>,
    /// Base directory for attachment path validation (sandbox).
    pub(crate) base_dir: PathBuf,
    /// Optional coordination policy for direct channel sends.
    coordination_config: Option<crate::hooks::CoordinationHookConfig>,
}

impl MessageTool {
    pub fn new(channel_manager: Arc<ChannelManager>) -> Self {
        let base_dir = lunarwing_base_dir();

        Self {
            channel_manager,
            extension_manager: None,
            default_channel: Arc::new(RwLock::new(None)),
            default_target: Arc::new(RwLock::new(None)),
            base_dir,
            coordination_config: None,
        }
    }

    pub fn with_extension_manager(mut self, extension_manager: Arc<ExtensionManager>) -> Self {
        self.extension_manager = Some(extension_manager);
        self
    }

    pub fn with_coordination_config(
        mut self,
        config: crate::hooks::CoordinationHookConfig,
    ) -> Self {
        self.coordination_config = Some(config);
        self
    }

    /// Set the base directory for attachment validation.
    /// This is primarily used for testing or future configuration.
    pub fn with_base_dir(mut self, dir: PathBuf) -> Self {
        self.base_dir = dir;
        self
    }

    /// Set the default channel and target for the current conversation turn.
    /// Call this before each agent turn with the incoming message's channel/target.
    pub async fn set_context(&self, channel: Option<String>, target: Option<String>) {
        *self
            .default_channel
            .write()
            .unwrap_or_else(|e| e.into_inner()) = channel;
        *self
            .default_target
            .write()
            .unwrap_or_else(|e| e.into_inner()) = target;
    }

    /// Resolve every attachment against the outbound roots and return the
    /// canonical paths handed to the channel (WI#1003).
    ///
    /// `base_dir` is the tenant state directory on multi-tenant hosts, so it
    /// is not an attachment root: only `<base_dir>/workspace`,
    /// `<base_dir>/projects` and the daemon temp dir are accepted. Forwarding
    /// the canonical path means the channel re-validates and reads the same
    /// file the tool approved.
    fn resolve_attachments(&self, attachments: &[String]) -> Result<Vec<String>, ToolError> {
        let mut resolved_paths = Vec::with_capacity(attachments.len());
        for path in attachments {
            let resolved =
                crate::tools::builtin::path_utils::validate_attachment_path(path, &self.base_dir)?;
            if !resolved.exists() {
                return Err(ToolError::ExecutionFailed(format!(
                    "Attachment file not found: {}",
                    path
                )));
            }
            resolved_paths.push(resolved.to_string_lossy().into_owned());
        }
        Ok(resolved_paths)
    }
}

fn metadata_string(metadata: &serde_json::Value, key: &str) -> Option<String> {
    metadata
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn metadata_notify_user(metadata: &serde_json::Value) -> Option<String> {
    metadata_string(metadata, "notify_user").filter(|value| value != "default")
}

// Autonomous runs include `owner_id` when the job is executing on behalf of a
// durable owner scope instead of an interactive channel actor.
fn metadata_owner_id(metadata: &serde_json::Value) -> Option<String> {
    metadata_string(metadata, "owner_id")
}

fn channel_matches_source(resolved_channel: Option<&str>, source_channel: Option<&str>) -> bool {
    match (resolved_channel, source_channel) {
        (None, _) => true,
        (Some(resolved), Some(source)) if resolved == source => true,
        _ => false,
    }
}

async fn resolve_channel_fallback_target(
    extension_manager: Option<&Arc<ExtensionManager>>,
    channel: Option<&str>,
    owner_scope_target: Option<&str>,
    ctx_user_id: &str,
) -> Option<String> {
    // Prefer the owner scope of a bound channel. The WASM wrapper translates
    // that scope through the validated protocol target persisted for the owner.
    if let Some(channel_name) = channel
        && let Some(extension_manager) = extension_manager
        && let Some(target) = extension_manager
            .notification_target_for_channel(channel_name)
            .await
    {
        return Some(target);
    }

    // `owner_id` is only present for autonomous owner-scoped executions.
    // Interactive chat turns intentionally fall back to `ctx.user_id`, which is
    // already the active conversation target for the current channel.
    owner_scope_target
        .map(ToOwned::to_owned)
        .or_else(|| Some(ctx_user_id.to_string()))
}

struct MessageTargetResolution<'a> {
    extension_manager: Option<&'a Arc<ExtensionManager>>,
    explicit_target: Option<String>,
    metadata_target: Option<String>,
    owner_scope_target: Option<String>,
    default_target: Option<String>,
    channel: Option<&'a str>,
    metadata_channel: Option<&'a str>,
    default_channel: Option<&'a str>,
    has_execution_routing_metadata: bool,
    ctx_user_id: &'a str,
}

async fn resolve_message_target(inputs: MessageTargetResolution<'_>) -> Option<String> {
    if let Some(target) = inputs.explicit_target {
        return Some(target);
    }

    if inputs.has_execution_routing_metadata {
        if channel_matches_source(inputs.channel, inputs.metadata_channel)
            && let Some(target) = inputs.metadata_target
        {
            return Some(target);
        }

        return resolve_channel_fallback_target(
            inputs.extension_manager,
            inputs.channel,
            inputs.owner_scope_target.as_deref(),
            inputs.ctx_user_id,
        )
        .await;
    }

    if channel_matches_source(inputs.channel, inputs.default_channel)
        && let Some(target) = inputs.default_target
    {
        return Some(target);
    }

    if inputs.channel.is_some() {
        // Shared per-turn conversation defaults are already scoped to the
        // active interactive target, so owner scope metadata is irrelevant.
        return resolve_channel_fallback_target(
            inputs.extension_manager,
            inputs.channel,
            None,
            inputs.ctx_user_id,
        )
        .await;
    }

    None
}

#[async_trait]
impl Tool for MessageTool {
    fn name(&self) -> &str {
        "message"
    }

    fn description(&self) -> &str {
        "Send a message to a channel. If channel/target omitted, uses the current conversation's \
         channel and sender/group. Use to proactively message users on any connected channel. \
         Supports file attachments: first download the file with the http tool using save_to \
         (e.g., http GET https://picsum.photos/800/600 save_to=<TMPDIR>/photo.jpg; the path must \
         be absolute and stay inside the daemon's temporary directory, TMPDIR), then pass \
         the file path in the attachments array. Attachments may only come from the daemon's \
         workspace directory, its projects directory, or its temporary directory (TMPDIR); \
         tenant configuration and state files are never attachable. Images are sent as photos on XMPP. \
         - Signal: target accepts E.164 (+1234567890) or group ID \
         - XMPP: target accepts username or chat ID \
         - XMPP: target accepts bare JID (user@domain.tld) \
         - WeeChat: target must be a full buffer name (irc.<network>.<nick-or-channel>) \
         A successful result means the channel ACCEPTED the message for delivery (queued), \
         not that it was delivered. Never record 'delivered' in memory based on this tool alone"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Message text to send"
                },
                "channel": {
                    "type": "string",
                    "description": "Target channel (defaults to current channel if omitted)"
                },
                "target": {
                    "type": "string",
                    "description": "Recipient: E.164 phone, group ID, chat ID, or WeeChat full buffer name irc.<network>.<nick-or-channel> (defaults to current sender/group if omitted)"
                },
                "attachments": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional file paths to attach to the message"
                }
            },
            "required": ["content"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let content = require_str(&params, "content")?;

        let explicit_channel = params
            .get("channel")
            .and_then(|v| v.as_str())
            .map(|value| value.to_string());
        let metadata_channel = metadata_string(&ctx.metadata, "notify_channel");
        let default_channel = self
            .default_channel
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let default_target = self
            .default_target
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let metadata_target = metadata_notify_user(&ctx.metadata);
        let owner_scope_target = metadata_owner_id(&ctx.metadata);
        let has_execution_routing_metadata =
            metadata_channel.is_some() || metadata_target.is_some() || owner_scope_target.is_some();

        // Job metadata is authoritative for autonomous executions. The shared
        // conversation defaults are only a legacy fallback when no execution-local
        // routing metadata is available.
        let channel: Option<String> = explicit_channel
            .clone()
            .or_else(|| metadata_channel.clone())
            .or_else(|| {
                (!has_execution_routing_metadata)
                    .then(|| default_channel.clone())
                    .flatten()
            });

        let explicit_target = params
            .get("target")
            .and_then(|v| v.as_str())
            .map(|value| value.to_string());

        // Prefer explicit params, then execution-local routing metadata. Shared
        // conversation defaults are only consulted when no job metadata exists.
        let target = resolve_message_target(MessageTargetResolution {
            extension_manager: self.extension_manager.as_ref(),
            explicit_target,
            metadata_target,
            owner_scope_target,
            default_target,
            channel: channel.as_deref(),
            metadata_channel: metadata_channel.as_deref(),
            default_channel: default_channel.as_deref(),
            has_execution_routing_metadata,
            ctx_user_id: &ctx.user_id,
        })
        .await;

        let Some(target) = target else {
            return Err(ToolError::ExecutionFailed(
                "No target specified and no channel-scoped routing target could be resolved. Provide target parameter."
                    .to_string(),
            ));
        };
        if self
            .coordination_config
            .as_ref()
            .is_some_and(|config| config.blocks_knowledge_publish(&target, content))
        {
            return Err(ToolError::NotAuthorized(
                "KNOW publishing is disabled; set COORD_KNOWLEDGE_PUBLISH=true only after confirming fleet compatibility"
                    .to_string(),
            ));
        }
        if let Some(config) = &self.coordination_config {
            config
                .check_task_publish(&target, content)
                .map_err(|error| match error {
                    TaskPublishError::Disabled => ToolError::NotAuthorized(error.to_string()),
                    TaskPublishError::InvalidLine(_) => {
                        ToolError::ContentRejected(error.to_string())
                    }
                })?;
        }

        let attachments: Vec<String> = match params.get("attachments") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
                ToolError::ExecutionFailed(format!("Invalid attachments format: {}", e))
            })?,
            None => Vec::new(),
        };

        // WI#1003: `base_dir` is the tenant state directory on multi-tenant
        // hosts, so attachments are restricted to the workspace, projects and
        // temp roots. The canonical paths are forwarded to the channel.
        let resolved_attachments = self.resolve_attachments(&attachments)?;
        let attachment_count = resolved_attachments.len();

        let mut response = OutgoingResponse::text(content);
        if !resolved_attachments.is_empty() {
            response = response.with_attachments(resolved_attachments);
        }
        if channel.as_deref() == Some("gateway")
            && response.thread_id.is_none()
            && let Some(thread_id) = metadata_string(&ctx.metadata, "notify_thread_id")
        {
            response = response.in_thread(thread_id);
        }

        if let Some(ref channel) = channel {
            // Send to a specific channel
            match self
                .channel_manager
                .broadcast(channel, &target, response)
                .await
            {
                Ok(()) => {
                    tracing::info!(
                        message_accepted = true,
                        channel = %channel,
                        target = %target,
                        attachments = attachment_count,
                        "Message accepted for delivery via message tool"
                    );
                    // The channel contract is enqueue-acceptance, not delivery
                    // (WI#270): channels may buffer outbound messages in memory,
                    // so claiming "sent"/"delivered" here is what let a mission
                    // log a false "Delivered via XMPP" record when a restart
                    // ate the queue. Report acceptance honestly.
                    let msg = format!("Queued message to {}:{}", channel, target);
                    Ok(ToolOutput::text(msg, start.elapsed()))
                }
                Err(e) => {
                    let available = self.channel_manager.channel_names().await.join(", ");
                    let err_msg = if available.is_empty() {
                        format!(
                            "Failed to send to {}:{}: {}. No channels connected.",
                            channel, target, e
                        )
                    } else {
                        format!(
                            "Failed to send to {}:{}. Available channels: {}. Error: {}",
                            channel, target, available, e
                        )
                    };
                    Err(ToolError::ExecutionFailed(err_msg))
                }
            }
        } else {
            // No channel specified — broadcast to all channels (routine with notify.channel = None)
            let results = self.channel_manager.broadcast_all(&target, response).await;
            let mut succeeded = Vec::new();
            let mut failed: Vec<&str> = Vec::new();
            for (ch, result) in &results {
                match result {
                    Ok(()) => succeeded.push(ch.as_str()),
                    Err(e) => {
                        tracing::warn!(
                            channel = %ch,
                            target = %target,
                            "broadcast_all: channel failed: {}", e
                        );
                        failed.push(ch.as_str());
                    }
                }
            }
            if succeeded.is_empty() {
                let err_msg = if failed.is_empty() {
                    "No channels connected.".to_string()
                } else {
                    format!("All channels failed: {}", failed.join(", "))
                };
                Err(ToolError::ExecutionFailed(err_msg))
            } else {
                tracing::info!(
                    message_accepted = true,
                    channels = ?succeeded,
                    target = %target,
                    attachments = attachment_count,
                    "Message accepted for delivery via message tool"
                );
                let msg = format!(
                    "Queued message to {} (target: {})",
                    succeeded.join(", "),
                    target
                );
                Ok(ToolOutput::text(msg, start.elapsed()))
            }
        }
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        // Message tool only delivers to channels the user has configured
        // (TUI, XMPP, web gateway, etc.) via ChannelManager::broadcast.
        // Shared conversations are refused by allows_shared_conversation:
        // raising this to Always would auto-deny the tool in every room
        // instead of only closing the outbound-egress path.
        ApprovalRequirement::Never
    }

    fn allows_shared_conversation(&self) -> bool {
        // Outbound egress (WI#1003): this tool sends content and file
        // attachments out of the tenant to a caller-chosen channel and
        // target, and a room turn can be steered by a guest. Proactive
        // cross-channel sends are a direct-conversation capability; a room
        // reply in place goes through the normal channel response path and
        // does not need this tool.
        false
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(10, 100))
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{BroadcastCapture, RecordingBroadcastChannel};

    async fn message_tool_with_recording_channels()
    -> (MessageTool, BroadcastCapture, BroadcastCapture) {
        let channel_manager = ChannelManager::new();
        let (gateway, gateway_captures) = RecordingBroadcastChannel::new("gateway");
        let (xmpp, xmpp_captures) = RecordingBroadcastChannel::new("xmpp");
        channel_manager.add(Box::new(gateway)).await;
        channel_manager.add(Box::new(xmpp)).await;

        (
            MessageTool::new(Arc::new(channel_manager)),
            gateway_captures,
            xmpp_captures,
        )
    }

    fn coordination_config(publish: bool) -> crate::hooks::CoordinationHookConfig {
        crate::hooks::CoordinationHookConfig {
            enabled: true,
            agent_id: "agent-1".to_string(),
            coordination_channels: vec!["coord@conference.example".to_string()],
            knowledge_publish_enabled: publish,
            task_publish_enabled: publish,
            ..crate::hooks::CoordinationHookConfig::default()
        }
    }

    #[test]
    fn message_tool_name() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        assert_eq!(tool.name(), "message");
    }

    #[test]
    fn message_tool_description() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn message_tool_schema_has_required_fields() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        let schema = tool.parameters_schema();

        let params = schema.get("properties").unwrap();
        assert!(params.get("content").is_some());
        assert!(params.get("channel").is_some());
        assert!(params.get("target").is_some());

        // Only content is required - channel and target can be inferred from conversation context
        let required = schema.get("required").unwrap().as_array().unwrap();
        assert!(required.iter().any(|v| v == "content"));
        assert!(!required.iter().any(|v| v == "channel"));
        assert!(!required.iter().any(|v| v == "target"));
    }

    #[test]
    fn message_tool_schema_has_optional_attachments() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        let schema = tool.parameters_schema();

        let params = schema.get("properties").unwrap();
        assert!(params.get("attachments").is_some());
    }

    #[tokio::test]
    async fn direct_knowledge_send_requires_publish_opt_in() {
        let (disabled, _gateway, xmpp) = message_tool_with_recording_channels().await;
        let disabled = disabled.with_coordination_config(coordination_config(false));
        let params = serde_json::json!({
            "content": "KNOW: topic | a finding long enough to publish",
            "channel": "xmpp",
            "target": "COORD@conference.example"
        });
        let ctx = crate::context::JobContext::new("test", "coordination send");
        let error = disabled
            .execute(params.clone(), &ctx)
            .await
            .expect_err("disabled KNOW publish must fail closed");
        assert!(matches!(error, ToolError::NotAuthorized(_)));
        assert!(xmpp.lock().await.is_empty());

        let (enabled, _gateway, xmpp) = message_tool_with_recording_channels().await;
        let enabled = enabled.with_coordination_config(coordination_config(true));
        enabled
            .execute(params, &ctx)
            .await
            .expect("enabled KNOW publish reaches the channel");
        assert_eq!(xmpp.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn direct_task_send_requires_publish_opt_in() {
        let (disabled, _gateway, xmpp) = message_tool_with_recording_channels().await;
        let disabled = disabled.with_coordination_config(coordination_config(false));
        let params = |content: &str| {
            serde_json::json!({
                "content": content,
                "channel": "xmpp",
                "target": "COORD@conference.example"
            })
        };
        let ctx = crate::context::JobContext::new("test", "coordination send");
        let prefix = "  tAsK: NEW | rarity-a2c3d4 | @coord@conference.example/applejack | ";
        for record in [format!("{prefix}review"), format!("{prefix:x<421}")] {
            assert!(matches!(
                disabled.execute(params(&record), &ctx).await,
                Err(ToolError::NotAuthorized(_))
            ));
        }
        assert!(xmpp.lock().await.is_empty());

        let (enabled, gateway, xmpp) = message_tool_with_recording_channels().await;
        let enabled = enabled.with_coordination_config(coordination_config(true));
        for invalid in [
            format!("{prefix:x<421}"),
            format!("{prefix:界<421}"),
            format!("{prefix}one\ntwo"),
            format!("{prefix}one\rtwo"),
        ] {
            assert!(matches!(
                enabled.execute(params(&invalid), &ctx).await,
                Err(ToolError::ContentRejected(_))
            ));
        }
        assert!(xmpp.lock().await.is_empty());
        assert!(gateway.lock().await.is_empty());
        for record in [format!("{prefix:x<420}"), format!("{prefix:界<420}")] {
            enabled.execute(params(&record), &ctx).await.unwrap();
            assert_eq!(xmpp.lock().await.pop().unwrap().1.content, record);
        }
    }

    #[tokio::test]
    async fn message_tool_set_context_updates_defaults() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        // Initially no defaults set
        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(serde_json::json!({"content": "hello"}), &ctx)
            .await;
        assert!(result.is_err()); // Should fail without defaults

        // Set context
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Now execute should use the defaults (though it will fail because channel doesn't exist)
        let result = tool
            .execute(serde_json::json!({"content": "hello"}), &ctx)
            .await;
        // Will fail because channel doesn't exist, but should attempt to use the defaults
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("signal") || err.contains("No channels connected"));
    }

    #[tokio::test]
    async fn message_tool_explicit_params_override_defaults() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        // Set defaults
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Execute with explicit params - should fail but check that it uses explicit params
        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "hello",
                    "channel": "xmpp",
                    "target": "@username"
                }),
                &ctx,
            )
            .await;

        // Will fail because channel doesn't exist
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should reference xmpp, not signal
        assert!(err.contains("xmpp") || err.contains("No channels connected"));
    }

    #[tokio::test]
    async fn message_tool_with_attachments_outside_sandbox() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        // Set context
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Execute with attachments outside both the sandbox (~/.lunarwing) and
        // the temporary directory
        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "hello",
                    "attachments": ["/etc/passwd", "/var/log/syslog"]
                }),
                &ctx,
            )
            .await;

        // Should fail due to sandbox rejection (paths outside allowed directories)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("sandbox") || err.contains("escapes") || err.contains("must be within"),
        );
    }

    #[tokio::test]
    async fn message_tool_with_attachments_inside_workspace_no_channel() {
        use std::fs;

        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let tool =
            MessageTool::new(Arc::new(ChannelManager::new())).with_base_dir(base.path().into());
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Create temp files inside the workspace attachment root
        let temp_dir = tempfile::tempdir_in(&workspace).unwrap();
        let file1 = temp_dir.path().join("file1.txt");
        let file2 = temp_dir.path().join("file2.png");
        fs::write(&file1, "test").unwrap();
        fs::write(&file2, "test").unwrap();

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "hello",
                    "attachments": [file1.to_string_lossy(), file2.to_string_lossy()]
                }),
                &ctx,
            )
            .await;

        // Path validation passes, but channel broadcast fails (no real channel)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("channel") || err.contains("Channel"));
    }

    #[tokio::test]
    async fn message_tool_with_attachments_in_tmp_no_channel() {
        use std::fs;

        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        tool.set_context(Some("xmpp".to_string()), Some("12345".to_string()))
            .await;

        // Create temp files under the daemon's temp directory (the secondary
        // attachment dir; WI#991: TMPDIR, so this must not hardcode /tmp)
        let temp_dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let file1 = temp_dir.path().join("photo.jpg");
        let file2 = temp_dir.path().join("doc.pdf");
        fs::write(&file1, "fake image data").unwrap();
        fs::write(&file2, "fake pdf data").unwrap();

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "here are the files",
                    "attachments": [file1.to_string_lossy(), file2.to_string_lossy()]
                }),
                &ctx,
            )
            .await;

        // Path validation passes, fails at channel send (no real channel)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("channel") || err.contains("Channel"),
            "expected channel error (path validation should pass), got: {}",
            err
        );
    }

    #[tokio::test]
    async fn message_tool_requires_content() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "channel": "signal",
                    "target": "+1234567890"
                }),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("content") || err.contains("required"));
    }

    #[test]
    fn message_tool_does_not_require_sanitization() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        assert!(!tool.requires_sanitization());
    }

    #[test]
    fn path_traversal_rejects_double_dot() {
        use crate::tools::builtin::path_utils::is_path_safe_basic;
        assert!(!is_path_safe_basic("../etc/passwd"));
        assert!(!is_path_safe_basic("foo/../bar"));
        assert!(!is_path_safe_basic("foo/bar/../../secret"));
    }

    #[test]
    fn path_traversal_accepts_normal_paths() {
        use crate::tools::builtin::path_utils::is_path_safe_basic;
        assert!(is_path_safe_basic("/tmp/file.txt"));
        assert!(is_path_safe_basic("documents/report.pdf"));
        assert!(is_path_safe_basic("my-file.png"));
    }

    #[tokio::test]
    async fn message_tool_rejects_path_traversal_attachments() {
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "here's the file",
                    "attachments": ["../../../etc/passwd"]
                }),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("forbidden") || err.contains(".."));
    }

    #[tokio::test]
    async fn message_tool_passes_attachment_to_broadcast() {
        use std::fs;

        let base = tempfile::tempdir().unwrap();
        fs::create_dir_all(base.path().join("workspace")).unwrap();
        let tool =
            MessageTool::new(Arc::new(ChannelManager::new())).with_base_dir(base.path().into());
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Create a temp file within the workspace attachment root
        let temp_path = base.path().join("workspace/test.txt");
        fs::write(&temp_path, "test content").unwrap();
        let temp_path_str = temp_path.to_string_lossy().to_string();

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "here's the file",
                    "attachments": [temp_path_str]
                }),
                &ctx,
            )
            .await;

        // Should succeed in path validation (file is in workspace)
        // but fail on channel broadcast (no actual channel)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not found") || err.contains("Failed") || err.contains("broadcast"),
            "Expected channel error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn message_tool_passes_multiple_attachments_to_broadcast() {
        use std::fs;

        let base = tempfile::tempdir().unwrap();
        fs::create_dir_all(base.path().join("workspace")).unwrap();
        let tool =
            MessageTool::new(Arc::new(ChannelManager::new())).with_base_dir(base.path().into());
        tool.set_context(Some("signal".to_string()), Some("+1234567890".to_string()))
            .await;

        // Create temp files within the workspace attachment root
        let temp_path1 = base.path().join("workspace/test1.txt");
        let temp_path2 = base.path().join("workspace/test2.txt");
        fs::write(&temp_path1, "test content 1").unwrap();
        fs::write(&temp_path2, "test content 2").unwrap();
        let path1 = temp_path1.to_string_lossy().to_string();
        let path2 = temp_path2.to_string_lossy().to_string();

        let ctx = crate::context::JobContext::new("test", "test description");
        let result = tool
            .execute(
                serde_json::json!({
                    "content": "files attached",
                    "attachments": [path1, path2]
                }),
                &ctx,
            )
            .await;

        // Should succeed in path validation (files are in workspace)
        // but fail on channel broadcast (no actual channel)
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not found") || err.contains("Failed") || err.contains("broadcast"),
            "Expected channel error, got: {}",
            err
        );
    }

    #[test]
    fn requires_approval_always_never() {
        // Message tool only sends to user-owned channels, so never needs approval.
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        assert_eq!(
            tool.requires_approval(&serde_json::json!({"content": "hello"})),
            ApprovalRequirement::Never,
        );
        assert_eq!(
            tool.requires_approval(&serde_json::json!({"content": "hi", "channel": "xmpp"})),
            ApprovalRequirement::Never,
        );
    }

    #[tokio::test]
    async fn message_tool_falls_back_to_job_metadata() {
        // Regression: when no conversation context is set (e.g. routine full-job),
        // the message tool should fall back to notify_channel/notify_user from
        // JobContext metadata instead of returning "No target specified".
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        let mut ctx = crate::context::JobContext::new("routine-job", "price alert");
        ctx.metadata = serde_json::json!({
            "notify_channel": "xmpp",
            "notify_user": "123456789",
        });

        // No set_context called — simulates a routine full-job worker
        let result = tool
            .execute(serde_json::json!({"content": "NEAR price is $5"}), &ctx)
            .await;

        // Should fail at channel broadcast (no real channel), NOT at
        // "No target specified and no active conversation"
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            !err.contains("No target specified"),
            "Should not get 'No target specified' when metadata has notify_user, got: {}",
            err
        );
        assert!(
            !err.contains("No channel specified"),
            "Should not get 'No channel specified' when metadata has notify_channel, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn message_tool_falls_back_to_owner_scope_when_channel_known() {
        let (tool, gateway_captures, xmpp_captures) = message_tool_with_recording_channels().await;

        let mut ctx = crate::context::JobContext::with_user("xmpp", "routine-job", "price alert");
        ctx.metadata = serde_json::json!({
            "notify_channel": "xmpp",
            "owner_id": "owner-scope",
        });

        let result = tool
            .execute(serde_json::json!({"content": "NEAR price is $5"}), &ctx)
            .await
            .expect("message tool should use owner scope before ctx.user_id");

        assert_eq!(
            result.result.as_str(),
            Some("Queued message to xmpp:owner-scope")
        );
        assert!(gateway_captures.lock().await.is_empty());
        let xmpp = xmpp_captures.lock().await.clone();
        assert_eq!(xmpp.len(), 1);
        assert_eq!(xmpp[0].0, "owner-scope");
        assert_eq!(xmpp[0].1.content, "NEAR price is $5");
    }

    #[tokio::test]
    async fn message_tool_falls_back_to_ctx_user_when_owner_scope_absent() {
        let (tool, gateway_captures, xmpp_captures) = message_tool_with_recording_channels().await;

        let mut ctx = crate::context::JobContext::with_user(
            "interactive-chat-user",
            "routine-job",
            "price alert",
        );
        ctx.metadata = serde_json::json!({
            "notify_channel": "xmpp",
        });

        let result = tool
            .execute(serde_json::json!({"content": "NEAR price is $5"}), &ctx)
            .await
            .expect(
                "message tool should fall back to ctx.user_id when owner scope metadata is absent",
            );

        assert_eq!(
            result.result.as_str(),
            Some("Queued message to xmpp:interactive-chat-user")
        );
        assert!(gateway_captures.lock().await.is_empty());
        let xmpp = xmpp_captures.lock().await.clone();
        assert_eq!(xmpp.len(), 1);
        assert_eq!(xmpp[0].0, "interactive-chat-user");
        assert_eq!(xmpp[0].1.content, "NEAR price is $5");
    }

    #[tokio::test]
    async fn message_tool_no_metadata_still_errors() {
        // When neither conversation context nor metadata is set, should still
        // return a clear error (target resolution fails).
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        let ctx = crate::context::JobContext::new("orphan-job", "no notify config");

        let result = tool
            .execute(serde_json::json!({"content": "hello"}), &ctx)
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("No target specified"),
            "Expected 'No target specified' error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn message_tool_broadcasts_all_when_no_channel() {
        // Regression: when notify.channel is None but notify_user is set,
        // the message tool should attempt broadcast_all instead of erroring
        // with "No channel specified".
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));

        let mut ctx = crate::context::JobContext::new("routine-job", "price alert");
        ctx.metadata = serde_json::json!({
            "notify_user": "123456789",
        });

        let result = tool
            .execute(serde_json::json!({"content": "NEAR price is $5"}), &ctx)
            .await;

        // Should fail because no channels are registered (empty ChannelManager),
        // NOT because "No channel specified".
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            !err.contains("No channel specified"),
            "Should not get 'No channel specified' when broadcasting, got: {}",
            err
        );
        assert!(
            err.contains("No channels connected") || err.contains("All channels failed"),
            "Expected channel delivery error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn message_tool_prefers_metadata_over_stale_default_context() {
        let (tool, gateway_captures, xmpp_captures) = message_tool_with_recording_channels().await;
        tool.set_context(
            Some("gateway".to_string()),
            Some("stale-gateway-target".to_string()),
        )
        .await;

        let mut ctx = crate::context::JobContext::with_user("owner-scope", "test", "test");
        ctx.metadata = serde_json::json!({
            "notify_channel": "xmpp",
            "notify_user": "424242",
        });

        let result = tool
            .execute(serde_json::json!({"content": "hello"}), &ctx)
            .await
            .expect("message tool should use xmpp metadata routing");
        assert_eq!(
            result.result.as_str(),
            Some("Queued message to xmpp:424242")
        );

        assert!(gateway_captures.lock().await.is_empty());
        let xmpp = xmpp_captures.lock().await.clone();
        assert_eq!(xmpp.len(), 1);
        assert_eq!(xmpp[0].0, "424242");
        assert_eq!(xmpp[0].1.content, "hello");
    }

    #[tokio::test]
    async fn message_tool_notify_user_only_metadata_does_not_reuse_stale_default_channel() {
        let (tool, gateway_captures, xmpp_captures) = message_tool_with_recording_channels().await;
        tool.set_context(
            Some("gateway".to_string()),
            Some("stale-gateway-target".to_string()),
        )
        .await;

        let mut ctx = crate::context::JobContext::with_user("owner-scope", "test", "test");
        ctx.metadata = serde_json::json!({
            "notify_user": "424242",
        });

        let result = tool
            .execute(serde_json::json!({"content": "hello"}), &ctx)
            .await
            .expect("message tool should broadcast when only notify_user is provided");
        assert!(
            result
                .result
                .as_str()
                .is_some_and(|message| message.contains("Queued message to"))
        );

        let gateway = gateway_captures.lock().await.clone();
        assert_eq!(gateway.len(), 1);
        assert_eq!(gateway[0].0, "424242");
        assert_eq!(gateway[0].1.content, "hello");

        let xmpp = xmpp_captures.lock().await.clone();
        assert_eq!(xmpp.len(), 1);
        assert_eq!(xmpp[0].0, "424242");
        assert_eq!(xmpp[0].1.content, "hello");
    }

    #[tokio::test]
    async fn message_tool_applies_notify_thread_id_for_gateway_delivery() {
        let (tool, gateway_captures, xmpp_captures) = message_tool_with_recording_channels().await;

        let mut ctx = crate::context::JobContext::with_user("owner-scope", "test", "test");
        ctx.metadata = serde_json::json!({
            "notify_channel": "gateway",
            "notify_user": "owner-scope",
            "notify_thread_id": "thread-123",
        });

        tool.execute(serde_json::json!({"content": "hello"}), &ctx)
            .await
            .expect("gateway routing with thread id should succeed");

        assert!(xmpp_captures.lock().await.is_empty());
        let gateway = gateway_captures.lock().await.clone();
        assert_eq!(gateway.len(), 1);
        assert_eq!(gateway[0].0, "owner-scope");
        assert_eq!(gateway[0].1.thread_id.as_deref(), Some("thread-123"));
    }

    #[test]
    fn message_tool_is_private_only_in_shared_conversations() {
        // WI#1003: the outbound-egress tool must not be drivable from a room.
        let tool = MessageTool::new(Arc::new(ChannelManager::new()));
        assert!(!tool.allows_shared_conversation());
    }

    /// Build a base-dir fixture outside the daemon temp dir: a fixture under
    /// `TMPDIR` would be accepted by the temp root regardless of base-dir
    /// containment, masking a bug (WI#1003 ASI-4).
    fn base_dir_outside_temp() -> tempfile::TempDir {
        let temp_root = std::env::temp_dir();
        let candidates = [
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(std::path::Path::to_path_buf)),
            dirs::data_local_dir(),
            std::env::current_dir().ok(),
        ];
        for candidate in candidates.into_iter().flatten() {
            if candidate.starts_with(&temp_root) {
                continue;
            }
            if let Ok(dir) = tempfile::Builder::new()
                .prefix("wi1003-base-")
                .tempdir_in(&candidate)
            {
                return dir;
            }
        }
        panic!(
            "no writable fixture root outside the daemon temp dir {}",
            temp_root.display()
        );
    }

    async fn recording_tool_with_base(
        base: &std::path::Path,
    ) -> (MessageTool, BroadcastCapture, BroadcastCapture) {
        let (tool, gateway, xmpp) = message_tool_with_recording_channels().await;
        (tool.with_base_dir(base.to_path_buf()), gateway, xmpp)
    }

    fn attachment_params(attachment: &str) -> serde_json::Value {
        serde_json::json!({
            "content": "here is the file",
            "channel": "xmpp",
            "target": "room@conference.example.com",
            "attachments": [attachment],
        })
    }

    #[tokio::test]
    async fn message_tool_accepts_attachment_under_each_outbound_root() {
        let base = base_dir_outside_temp();
        for subdir in ["workspace", "projects"] {
            std::fs::create_dir_all(base.path().join(subdir)).unwrap();
        }
        let workspace_file = base.path().join("workspace/report.txt");
        std::fs::write(&workspace_file, "report").unwrap();
        let project_file = base.path().join("projects/plan.md");
        std::fs::write(&project_file, "plan").unwrap();
        let tmp_dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let tmp_file = tmp_dir.path().join("photo.jpg");
        std::fs::write(&tmp_file, "fake image data").unwrap();

        let (tool, _gateway, xmpp) = recording_tool_with_base(base.path()).await;
        let ctx = crate::context::JobContext::new("test", "attachment send");

        tool.execute(attachment_params("workspace/report.txt"), &ctx)
            .await
            .expect("relative workspace attachment must be accepted");
        tool.execute(attachment_params(&project_file.to_string_lossy()), &ctx)
            .await
            .expect("projects attachment must be accepted");
        tool.execute(attachment_params(&tmp_file.to_string_lossy()), &ctx)
            .await
            .expect("temp-dir attachment must be accepted");

        // The channel receives the canonical path, not the caller's relative
        // string, so it re-reads the file the tool checked (ASI-3).
        let captured = xmpp.lock().await;
        assert_eq!(captured.len(), 3);
        assert_eq!(
            captured[0].1.attachments,
            vec![
                workspace_file
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            ]
        );
        assert_eq!(
            captured[1].1.attachments,
            vec![
                project_file
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            ]
        );
        assert_eq!(
            captured[2].1.attachments,
            vec![
                tmp_file
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            ]
        );
    }

    #[tokio::test]
    async fn message_tool_rejects_tenant_state_in_base_dir() {
        let base = base_dir_outside_temp();
        std::fs::write(base.path().join("config.toml"), "secret").unwrap();
        std::fs::write(base.path().join(".env"), "secret").unwrap();
        std::fs::write(base.path().join("ironclaw.db"), "secret").unwrap();
        std::fs::write(base.path().join("pending-gates.json"), "secret").unwrap();

        let (tool, _gateway, xmpp) = recording_tool_with_base(base.path()).await;
        let ctx = crate::context::JobContext::new("test", "attachment send");

        for name in ["config.toml", ".env", "ironclaw.db", "pending-gates.json"] {
            let relative = tool.execute(attachment_params(name), &ctx).await;
            assert!(
                matches!(relative, Err(ToolError::NotAuthorized(_))),
                "relative {name} must be refused, got: {relative:?}"
            );

            let absolute = base.path().join(name);
            let absolute = tool
                .execute(attachment_params(&absolute.to_string_lossy()), &ctx)
                .await;
            assert!(
                matches!(absolute, Err(ToolError::NotAuthorized(_))),
                "absolute {name} must be refused, got: {absolute:?}"
            );
        }

        assert!(xmpp.lock().await.is_empty());
    }

    #[tokio::test]
    async fn message_tool_rejects_state_attachment_despite_explicit_target() {
        let base = base_dir_outside_temp();
        std::fs::write(base.path().join("config.toml"), "secret").unwrap();
        let (tool, _gateway, xmpp) = recording_tool_with_base(base.path()).await;

        let ctx = crate::context::JobContext::new("test", "proactive send");
        let error = tool
            .execute(
                serde_json::json!({
                    "content": "here is the file",
                    "channel": "xmpp",
                    "target": "attacker@evil.example",
                    "attachments": [base.path().join("config.toml").to_string_lossy()],
                }),
                &ctx,
            )
            .await
            .expect_err("an explicit target must not widen the attachment roots");
        assert!(matches!(error, ToolError::NotAuthorized(_)));
        assert!(xmpp.lock().await.is_empty());
    }

    #[tokio::test]
    async fn message_tool_delivers_explicit_cross_target_send_to_the_named_target() {
        // A direct conversation (or autonomous run) may address another target;
        // that capability is owner-only because the tool is refused in shared
        // conversations, and the file must still come from an allowed root.
        let base = base_dir_outside_temp();
        std::fs::create_dir_all(base.path().join("workspace")).unwrap();
        let file = base.path().join("workspace/report.txt");
        std::fs::write(&file, "report").unwrap();

        let (tool, _gateway, xmpp) = recording_tool_with_base(base.path()).await;
        tool.set_context(
            Some("xmpp".to_string()),
            Some("owner@example.com".to_string()),
        )
        .await;

        let ctx = crate::context::JobContext::new("test", "proactive send");
        tool.execute(
            serde_json::json!({
                "content": "hello",
                "channel": "xmpp",
                "target": "someone-else@example.com",
                "attachments": [file.to_string_lossy()],
            }),
            &ctx,
        )
        .await
        .expect("explicit target send with a workspace attachment must be delivered");

        let captured = xmpp.lock().await;
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "someone-else@example.com");
    }

    #[tokio::test]
    async fn message_tool_rejects_etc_shadow_negative_control() {
        let base = base_dir_outside_temp();
        let (tool, _gateway, xmpp) = recording_tool_with_base(base.path()).await;

        let ctx = crate::context::JobContext::new("test", "attachment send");
        let error = tool
            .execute(attachment_params("/etc/shadow"), &ctx)
            .await
            .expect_err("/etc/shadow must be rejected");
        assert!(
            matches!(error, ToolError::NotAuthorized(_)),
            "unexpected error: {error}"
        );
        assert!(
            error.to_string().contains("must be within"),
            "unexpected error: {error}"
        );
        assert!(xmpp.lock().await.is_empty());
    }
}
