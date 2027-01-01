//! Channel manager for coordinating multiple input channels.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::stream;
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;

use crate::channels::lifecycle::{MessageLifecycle, OutcomeHints, TurnOutcome};
use crate::channels::{
    Channel, IncomingMessage, MessageStream, OutgoingResponse, StatusUpdate,
    routing_target_from_metadata,
};
use crate::error::ChannelError;
use crate::hooks::coordination::DEFAULT_MAX_MESSAGE_LENGTH;
use crate::hooks::coordination_task::check_task_publish;

const COORD_ENABLED_ENV: &str = "COORD_ENABLED";
const COORD_CHANNELS_ENV: &str = "COORD_CHANNELS";
const COORD_XMPP_STATUS_UPDATES_ENV: &str = "COORD_XMPP_STATUS_UPDATES";
const COORD_KNOWLEDGE_PUBLISH_ENV: &str = "COORD_KNOWLEDGE_PUBLISH";
const COORD_TASK_PUBLISH_ENV: &str = "COORD_TASK_PUBLISH";

#[derive(Debug, Clone, Default)]
struct CoordinationStatusPolicy {
    enabled: bool,
    xmpp_status_updates: bool,
    knowledge_publish_enabled: bool,
    task_publish_enabled: bool,
    coordination_channels: Vec<String>,
}

impl CoordinationStatusPolicy {
    fn from_env() -> Self {
        Self {
            enabled: env_flag(COORD_ENABLED_ENV),
            xmpp_status_updates: env_flag(COORD_XMPP_STATUS_UPDATES_ENV),
            knowledge_publish_enabled: env_flag(COORD_KNOWLEDGE_PUBLISH_ENV),
            task_publish_enabled: env_flag(COORD_TASK_PUBLISH_ENV),
            coordination_channels: std::env::var(COORD_CHANNELS_ENV)
                .map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn suppresses(
        &self,
        channel_name: &str,
        status: &StatusUpdate,
        metadata: &serde_json::Value,
    ) -> bool {
        if !self.enabled
            || self.xmpp_status_updates
            || !channel_name.eq_ignore_ascii_case("xmpp")
            || !is_transient_progress(status)
        {
            return false;
        }

        let Some(scope) = routing_target_from_metadata(metadata) else {
            return false;
        };
        self.is_coordination_target(&scope)
    }

    fn is_coordination_target(&self, target: &str) -> bool {
        self.coordination_channels
            .iter()
            .any(|configured| configured.eq_ignore_ascii_case(target))
    }

    /// Proactive sends can skip the response hooks. Enforce publication
    /// switches and TASK line limits before handing text to a channel.
    fn check_publish(
        &self,
        channel: &str,
        target: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        if !self.enabled || !self.is_coordination_target(target) {
            return Ok(());
        }
        if !self.knowledge_publish_enabled
            && crate::hooks::coordination::is_knowledge_share_record(content)
        {
            return Err(ChannelError::SendFailed {
                name: channel.to_string(),
                reason: "KNOW publishing is disabled; set COORD_KNOWLEDGE_PUBLISH=true only after confirming fleet compatibility".into(),
            });
        }
        check_task_publish(
            content,
            self.task_publish_enabled,
            DEFAULT_MAX_MESSAGE_LENGTH,
        )
        .map_err(|error| ChannelError::SendFailed {
            name: channel.to_string(),
            reason: error.to_string(),
        })
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn is_transient_progress(status: &StatusUpdate) -> bool {
    matches!(
        status,
        StatusUpdate::Thinking(_)
            | StatusUpdate::ToolStarted { .. }
            | StatusUpdate::ToolCompleted { .. }
            | StatusUpdate::ToolResult { .. }
            | StatusUpdate::StreamChunk(_)
            | StatusUpdate::ReasoningUpdate { .. }
            | StatusUpdate::ReasoningStream(_)
    )
}

fn startup_failure(name: &str) -> ChannelError {
    ChannelError::StartupFailed {
        name: name.to_string(),
        reason: "channel failed to start; see daemon logs".to_string(),
    }
}

/// Manages multiple input channels and merges their message streams.
///
/// Includes an injection channel so background tasks (e.g., job monitors) can
/// push messages into the agent loop without being a full `Channel` impl.
pub struct ChannelManager {
    channels: Arc<RwLock<HashMap<String, Arc<dyn Channel>>>>,
    /// Runtime startup failures retain no guest-controlled error text.
    start_failures: RwLock<HashSet<String>>,
    /// Host-generated validation errors are safe to show to operators.
    config_errors: RwLock<HashMap<String, String>>,
    inject_tx: mpsc::Sender<IncomingMessage>,
    /// Taken once in `start_all()` and merged into the stream.
    inject_rx: tokio::sync::Mutex<Option<mpsc::Receiver<IncomingMessage>>>,
    /// A released wait reserves a slot before dispatch. Keep completed replies
    /// separate from ordinary ingress until the scheduler has room for them.
    job_result_tx: mpsc::Sender<IncomingMessage>,
    job_result_rx: tokio::sync::Mutex<mpsc::Receiver<IncomingMessage>>,
    coordination_status_policy: CoordinationStatusPolicy,
    /// Turn outcome refinements applied when a message reports `Finished`.
    outcome_hints: OutcomeHints,
}

impl ChannelManager {
    /// Create a new channel manager.
    pub fn new() -> Self {
        Self::with_coordination_status_policy(CoordinationStatusPolicy::from_env())
    }

    fn with_coordination_status_policy(
        coordination_status_policy: CoordinationStatusPolicy,
    ) -> Self {
        let (inject_tx, inject_rx) = mpsc::channel(64);
        let (job_result_tx, job_result_rx) = mpsc::channel(64);
        Self {
            channels: Arc::new(RwLock::new(HashMap::new())),
            start_failures: RwLock::new(HashSet::new()),
            config_errors: RwLock::new(HashMap::new()),
            inject_tx,
            inject_rx: tokio::sync::Mutex::new(Some(inject_rx)),
            job_result_tx,
            job_result_rx: tokio::sync::Mutex::new(job_result_rx),
            coordination_status_policy,
            outcome_hints: OutcomeHints::default(),
        }
    }

    /// Get a clone of the injection sender.
    ///
    /// Background tasks (like job monitors) use this to push messages into the
    /// agent loop without being a full `Channel` implementation.
    pub fn inject_sender(&self) -> mpsc::Sender<IncomingMessage> {
        self.inject_tx.clone()
    }

    pub(crate) fn job_result_sender(&self) -> mpsc::Sender<IncomingMessage> {
        self.job_result_tx.clone()
    }

    pub(crate) async fn recv_job_result(&self) -> Option<IncomingMessage> {
        self.job_result_rx.lock().await.recv().await
    }

    /// Return channels whose latest runtime startup attempt failed.
    pub async fn start_failures(&self) -> HashSet<String> {
        self.start_failures.read().await.clone()
    }

    /// Return host-generated configuration errors by channel name.
    pub async fn config_errors(&self) -> HashMap<String, String> {
        self.config_errors.read().await.clone()
    }

    /// Record a runtime startup failure without retaining guest-controlled text.
    pub async fn record_start_failure(&self, name: String) {
        self.config_errors.write().await.remove(&name);
        self.start_failures.write().await.insert(name);
    }

    /// Record a host-generated validation failure separately from runtime health.
    pub async fn record_config_error(&self, name: String, reason: String) {
        self.start_failures.write().await.remove(&name);
        self.config_errors.write().await.insert(name, reason);
    }

    /// Clear startup and configuration failures after success or removal.
    pub async fn clear_start_failure(&self, name: &str) {
        self.start_failures.write().await.remove(name);
        self.config_errors.write().await.remove(name);
    }

    /// Add a channel to the manager.
    pub async fn add(&self, channel: Box<dyn Channel>) {
        let name = channel.name().to_string();
        self.clear_start_failure(&name).await;
        self.channels
            .write()
            .await
            .insert(name.clone(), Arc::from(channel));
        tracing::debug!("Added channel: {}", name);
    }

    /// Hot-add a channel to a running agent.
    ///
    /// Starts the channel, registers it in the channels map for `respond()`/`broadcast()`,
    /// and spawns a task that forwards its stream messages through `inject_tx` into
    /// the agent loop.
    pub async fn hot_add(&self, channel: Box<dyn Channel>) -> Result<(), ChannelError> {
        let name = channel.name().to_string();

        // Shut down any existing channel with the same name to avoid parallel consumers.
        // The old forwarding task will stop when the channel's stream ends after shutdown.
        if let Some(existing) = self.get_channel(&name).await {
            tracing::debug!(channel = %name, "Shutting down existing channel before hot-add replacement");
            let _ = existing.shutdown().await;
        }

        let stream = match channel.start().await {
            Ok(stream) => {
                self.clear_start_failure(&name).await;
                stream
            }
            Err(error) => {
                self.record_start_failure(name).await;
                return Err(error);
            }
        };

        // Register for respond/broadcast/send_status
        self.channels
            .write()
            .await
            .insert(name.clone(), Arc::from(channel));

        // Forward stream messages through inject_tx
        let tx = self.inject_tx.clone();
        tokio::spawn(async move {
            use futures::StreamExt;
            let mut stream = stream;
            while let Some(msg) = stream.next().await {
                if tx.send(msg).await.is_err() {
                    tracing::warn!(channel = %name, "Inject channel closed, stopping hot-added channel");
                    break;
                }
            }
            tracing::debug!(channel = %name, "Hot-added channel stream ended");
        });

        Ok(())
    }

    /// Start all channels and return a merged stream of messages.
    ///
    /// Also merges the injection channel so background tasks can push messages
    /// into the same stream.
    pub async fn start_all(&self) -> Result<MessageStream, ChannelError> {
        let channels: Vec<(String, Arc<dyn Channel>)> = self
            .channels
            .read()
            .await
            .iter()
            .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
            .collect();
        let mut streams: Vec<MessageStream> = Vec::new();

        for (name, channel) in channels.iter() {
            match channel.start().await {
                Ok(stream) => {
                    self.clear_start_failure(name).await;
                    tracing::debug!("Started channel: {}", name);
                    streams.push(stream);
                }
                Err(error) => {
                    self.record_start_failure(name.clone()).await;
                    tracing::error!("Failed to start channel {}: {}", name, error);
                    // Continue with other channels, don't fail completely
                }
            }
        }

        if streams.is_empty() {
            return Err(ChannelError::StartupFailed {
                name: "all".to_string(),
                reason: "No channels started successfully".to_string(),
            });
        }

        // Take the injection receiver (can only be taken once)
        if let Some(inject_rx) = self.inject_rx.lock().await.take() {
            let inject_stream = tokio_stream::wrappers::ReceiverStream::new(inject_rx);
            streams.push(Box::pin(inject_stream));
            tracing::debug!("Injection channel merged into message stream");
        }

        // Merge all streams into one
        let merged = stream::select_all(streams);
        Ok(Box::pin(merged))
    }

    /// Send a response to a specific channel.
    pub async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        let target = msg.routing_target().unwrap_or_else(|| msg.user_id.clone());
        self.coordination_status_policy
            .check_publish(&msg.channel, &target, &response.content)?;
        if let Some(channel) = self.get_channel(&msg.channel).await {
            channel.respond(msg, response).await
        } else {
            Err(ChannelError::SendFailed {
                name: msg.channel.clone(),
                reason: "Channel not found".to_string(),
            })
        }
    }

    /// Send a status update to a specific channel.
    ///
    /// The metadata contains channel-specific routing info (e.g., XMPP chat_id)
    /// needed to deliver the status to the correct destination.
    pub async fn send_status(
        &self,
        channel_name: &str,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        if self
            .coordination_status_policy
            .suppresses(channel_name, &status, metadata)
        {
            tracing::debug!(
                channel = channel_name,
                scope = ?routing_target_from_metadata(metadata),
                "Suppressed transient status in coordination channel"
            );
            return Ok(());
        }

        if let Some(channel) = self.get_channel(channel_name).await {
            channel.send_status(status, metadata).await
        } else {
            // Silently ignore if channel not found (status is best-effort)
            Ok(())
        }
    }

    /// Record a refinement of how message `message_id` finished (TUI design 8.2).
    ///
    /// Called by the code that knows more than the agent loop's result: the V1 result
    /// arms (`Paused`, `Interrupted`, `Failed`), the V2 completion and the V2 detach.
    /// The hint is applied once, by the next `Finished` reported for the message; a hint
    /// for a message that already finished is dropped.
    pub fn note_turn_outcome(&self, message_id: Uuid, hint: TurnOutcome) {
        self.outcome_hints.note(message_id, hint);
    }

    /// True once a `Finished` other than `Detached` was reported for message `message_id`
    /// (remembered for the 1024 most recent finishes, each for the longest V2 late-turn
    /// window — 42 minutes 10 seconds — so the late watcher still sees the message
    /// finished when it reports its own `Finished`).
    ///
    /// The Engine V2 late watcher reports a second `Finished` only after `Detached`: when
    /// the agent loop's soft timeout fired first, `timed_out` was the message's last one.
    pub fn has_finished(&self, message_id: Uuid) -> bool {
        self.outcome_hints.has_finished(message_id)
    }

    /// Report a lifecycle event of `msg` to the channel that produced it.
    ///
    /// Applies a recorded outcome hint to `Finished`, then delegates through
    /// `get_channel` (an `Arc` clone), so no registry lock is held while the channel
    /// handles the event. Unknown channels are ignored.
    pub async fn message_lifecycle(&self, msg: &IncomingMessage, event: MessageLifecycle) {
        let event = match event {
            MessageLifecycle::Finished(computed) => {
                MessageLifecycle::Finished(self.outcome_hints.resolve(msg.id, computed))
            }
            MessageLifecycle::Started => MessageLifecycle::Started,
        };
        if let Some(channel) = self.get_channel(&msg.channel).await {
            channel.message_lifecycle(msg, event).await;
        }
    }

    /// Broadcast a message to a specific user on a specific channel.
    ///
    /// Used for proactive notifications like heartbeat alerts.
    pub async fn broadcast(
        &self,
        channel_name: &str,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.coordination_status_policy
            .check_publish(channel_name, user_id, &response.content)?;
        if let Some(channel) = self.get_channel(channel_name).await {
            channel.broadcast(user_id, response).await
        } else {
            Err(ChannelError::SendFailed {
                name: channel_name.to_string(),
                reason: "Channel not found".to_string(),
            })
        }
    }

    /// Broadcast a message to all channels.
    ///
    /// Sends to the specified user on every registered channel.
    pub async fn broadcast_all(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Vec<(String, Result<(), ChannelError>)> {
        let channels: Vec<(String, Arc<dyn Channel>)> = self
            .channels
            .read()
            .await
            .iter()
            .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
            .collect();
        let mut results = Vec::new();

        for (name, channel) in channels.iter() {
            let result = match self.coordination_status_policy.check_publish(
                name,
                user_id,
                &response.content,
            ) {
                Ok(()) => channel.broadcast(user_id, response.clone()).await,
                Err(error) => Err(error),
            };
            results.push((name.clone(), result));
        }

        results
    }

    /// Check health of all channels.
    pub async fn health_check_all(&self) -> HashMap<String, Result<(), ChannelError>> {
        let channels: Vec<(String, Arc<dyn Channel>)> = self
            .channels
            .read()
            .await
            .iter()
            .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
            .collect();
        let start_failures = self.start_failures.read().await.clone();
        let mut results = HashMap::new();

        for (name, channel) in channels.iter() {
            let result = if start_failures.contains(name) {
                Err(startup_failure(name))
            } else {
                channel.health_check().await
            };
            results.insert(name.clone(), result);
        }
        for name in start_failures {
            if !results.contains_key(&name) {
                results.insert(name.clone(), Err(startup_failure(&name)));
            }
        }

        results
    }

    /// Shutdown all channels.
    pub async fn shutdown_all(&self) -> Result<(), ChannelError> {
        let channels: Vec<(String, Arc<dyn Channel>)> = self
            .channels
            .read()
            .await
            .iter()
            .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
            .collect();
        for (name, channel) in channels.iter() {
            if let Err(e) = channel.shutdown().await {
                tracing::error!("Error shutting down channel {}: {}", name, e);
            }
        }
        Ok(())
    }

    /// Get list of channel names.
    pub async fn channel_names(&self) -> Vec<String> {
        self.channels.read().await.keys().cloned().collect()
    }

    /// Get a channel by name.
    pub async fn get_channel(&self, name: &str) -> Option<Arc<dyn Channel>> {
        self.channels.read().await.get(name).cloned()
    }

    /// Remove a channel from the manager.
    pub async fn remove(&self, name: &str) -> Option<Arc<dyn Channel>> {
        self.start_failures.write().await.remove(name);
        self.channels.write().await.remove(name)
    }
}

impl Default for ChannelManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::IncomingMessage;
    use crate::testing::StubChannel;
    use futures::StreamExt;

    fn coordination_policy(xmpp_status_updates: bool) -> CoordinationStatusPolicy {
        CoordinationStatusPolicy {
            enabled: true,
            xmpp_status_updates,
            knowledge_publish_enabled: false,
            task_publish_enabled: false,
            coordination_channels: vec!["ops@conference.example".to_string()],
        }
    }

    #[tokio::test]
    async fn coordination_xmpp_suppresses_transient_status_only_in_configured_room() {
        let manager = ChannelManager::with_coordination_status_policy(coordination_policy(false));
        let (stub, _) = StubChannel::new("xmpp");
        let statuses = stub.captured_statuses_handle();
        manager.add(Box::new(stub)).await;

        let coord_metadata = serde_json::json!({
            "xmpp_target": "OPS@conference.example",
            "xmpp_type": "groupchat"
        });
        let other_metadata = serde_json::json!({
            "xmpp_target": "general@conference.example",
            "xmpp_type": "groupchat"
        });
        let reasoning = StatusUpdate::reasoning_for_tools(&["memory_read".to_string()])
            .expect("reasoning status");

        manager
            .send_status("xmpp", reasoning.clone(), &coord_metadata)
            .await
            .expect("coordination status suppression");
        manager
            .send_status("xmpp", reasoning, &other_metadata)
            .await
            .expect("normal room status delivery");
        manager
            .send_status(
                "xmpp",
                StatusUpdate::Status("service warning".to_string()),
                &coord_metadata,
            )
            .await
            .expect("non-transient coordination status delivery");

        let captured = statuses.lock().expect("poisoned");
        assert_eq!(captured.len(), 2);
        assert!(matches!(captured[0], StatusUpdate::ReasoningUpdate { .. }));
        assert!(matches!(captured[1], StatusUpdate::Status(_)));
    }

    #[test]
    fn coordination_xmpp_status_override_restores_progress() {
        let policy = coordination_policy(true);
        let metadata = serde_json::json!({ "xmpp_target": "ops@conference.example" });
        let status = StatusUpdate::Thinking("working".to_string());
        assert!(!policy.suppresses("xmpp", &status, &metadata));
    }

    #[tokio::test]
    async fn channel_boundary_blocks_knowledge_publish_until_enabled() {
        use crate::testing::RecordingBroadcastChannel;

        let manager = ChannelManager::with_coordination_status_policy(coordination_policy(false));
        let (channel, captures) = RecordingBroadcastChannel::new("xmpp");
        manager.add(Box::new(channel)).await;
        let record = OutgoingResponse::text("KNOW: topic | finding long enough");

        assert!(
            manager
                .broadcast("xmpp", "OPS@conference.example", record.clone())
                .await
                .is_err()
        );
        assert!(captures.lock().await.is_empty());
        let results = manager
            .broadcast_all("ops@conference.example", record.clone())
            .await;
        assert!(results.iter().all(|(_, result)| result.is_err()));
        assert!(captures.lock().await.is_empty());

        let mut policy = coordination_policy(false);
        policy.knowledge_publish_enabled = true;
        let manager = ChannelManager::with_coordination_status_policy(policy);
        let (channel, captures) = RecordingBroadcastChannel::new("xmpp");
        manager.add(Box::new(channel)).await;
        manager
            .broadcast("xmpp", "ops@conference.example", record)
            .await
            .expect("enabled KNOW publish reaches channel boundary");
        assert_eq!(captures.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn task_publish_opt_in_is_independent_for_broadcasts_and_replies() {
        use crate::testing::RecordingBroadcastChannel;

        let room = "OPS@conference.example";
        let record = OutgoingResponse::text("  tAsK: NEW | ops-a2c3d4 | @peer | review");
        let message = IncomingMessage::new("xmpp", "owner", "request")
            .with_sender_id("ops@conference.example/peer")
            .with_metadata(serde_json::json!({"xmpp_target": room}));

        for enabled in [false, true] {
            let mut policy = coordination_policy(false);
            policy.task_publish_enabled = enabled;
            policy.knowledge_publish_enabled = !enabled;
            let manager = ChannelManager::with_coordination_status_policy(policy);
            let (channel, captures) = RecordingBroadcastChannel::new("xmpp");
            manager.add(Box::new(channel)).await;

            let result = manager.broadcast("xmpp", room, record.clone()).await;
            assert_eq!(result.is_ok(), enabled);
            if let Err(error) = result {
                assert!(error.to_string().contains("COORD_TASK_PUBLISH"));
            }
            let results = manager.broadcast_all(room, record.clone()).await;
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].1.is_ok(), enabled);
            assert_eq!(captures.lock().await.len(), if enabled { 2 } else { 0 });
            manager
                .broadcast("xmpp", "other@conference.example", record.clone())
                .await
                .unwrap();
            manager
                .broadcast("xmpp", room, OutgoingResponse::text("STATUS: ready"))
                .await
                .unwrap();
            let know = OutgoingResponse::text("KNOW: topic | finding long enough");
            assert_eq!(
                manager.broadcast("xmpp", room, know).await.is_ok(),
                !enabled
            );

            let (stub, _) = StubChannel::new("xmpp");
            let replies = stub.captured_responses_handle();
            manager.add(Box::new(stub)).await;
            assert_eq!(
                manager.respond(&message, record.clone()).await.is_ok(),
                enabled
            );
            assert_eq!(replies.lock().unwrap().len(), usize::from(enabled));
        }
    }

    #[tokio::test]
    async fn task_line_limits_apply_before_broadcast_and_reply_delivery() {
        use crate::testing::RecordingBroadcastChannel;

        let room = "OPS@conference.example";
        let mut policy = coordination_policy(false);
        policy.task_publish_enabled = true;
        let manager = ChannelManager::with_coordination_status_policy(policy);
        let (channel, captures) = RecordingBroadcastChannel::new("xmpp");
        manager.add(Box::new(channel)).await;
        let (stub, _) = StubChannel::new("other");
        let replies = stub.captured_responses_handle();
        manager.add(Box::new(stub)).await;
        let message = IncomingMessage::new("other", "owner", "request")
            .with_metadata(serde_json::json!({"xmpp_target": room}));

        let prefix = "  tAsK: NEW | ops-a2c3d4 | @ops@conference.example/peer | ";
        for invalid in [
            format!("{prefix:x<421}"),
            format!("{prefix:界<421}"),
            format!("{prefix}one\r\ntwo"),
        ] {
            let record = OutgoingResponse::text(invalid);
            let error = manager
                .broadcast("xmpp", room, record.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("420 characters"));
            let results = manager.broadcast_all(room, record.clone()).await;
            assert_eq!(results.len(), 2);
            assert!(results.iter().all(|(_, result)| result.is_err()));
            assert!(manager.respond(&message, record).await.is_err());
        }
        assert!(captures.lock().await.is_empty());
        assert!(replies.lock().unwrap().is_empty());

        for valid in [format!("{prefix:x<420}"), format!("{prefix:界<420}")] {
            let record = OutgoingResponse::text(&valid);
            manager
                .broadcast("xmpp", room, record.clone())
                .await
                .unwrap();
            assert_eq!(captures.lock().await.pop().unwrap().1.content, valid);
            manager.respond(&message, record).await.unwrap();
        }
        assert_eq!(replies.lock().unwrap().len(), 2);

        // The TASK wire limit is scoped to coordination rooms and TASK records.
        for (target, text) in [
            ("casual@conference.example", format!("{prefix:x<421}")),
            (room, format!("STATUS: {}", "x".repeat(421))),
        ] {
            manager
                .broadcast("xmpp", target, OutgoingResponse::text(text))
                .await
                .unwrap();
        }
        assert_eq!(captures.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn response_boundary_blocks_knowledge_publish_until_enabled() {
        let manager = ChannelManager::with_coordination_status_policy(coordination_policy(false));
        let (stub, _) = StubChannel::new("xmpp");
        let responses = stub.captured_responses_handle();
        manager.add(Box::new(stub)).await;
        let message = IncomingMessage::new("xmpp", "owner", "request")
            .with_sender_id("ops@conference.example");

        assert!(
            manager
                .respond(
                    &message,
                    OutgoingResponse::text("KNOW: topic | finding long enough"),
                )
                .await
                .is_err()
        );
        assert!(responses.lock().expect("poisoned").is_empty());
    }

    #[tokio::test]
    async fn test_add_and_start_all() {
        let manager = ChannelManager::new();
        let (stub, sender) = StubChannel::new("test");

        manager.add(Box::new(stub)).await;

        let mut stream = manager.start_all().await.expect("start_all failed");

        // Inject a message through the stub
        sender
            .send(IncomingMessage::new("test", "user1", "hello"))
            .await
            .expect("send failed");

        // Should appear in the merged stream
        let msg = stream.next().await.expect("stream ended");
        assert_eq!(msg.content, "hello");
        assert_eq!(msg.channel, "test");
    }

    #[tokio::test]
    async fn test_respond_routes_to_correct_channel() {
        let manager = ChannelManager::new();
        let (stub, _sender) = StubChannel::new("alpha");

        // Keep a reference for response inspection
        let responses = stub.captured_responses_handle();
        manager.add(Box::new(stub)).await;

        let msg = IncomingMessage::new("alpha", "user1", "request");
        manager
            .respond(&msg, OutgoingResponse::text("reply"))
            .await
            .expect("respond failed");

        // Verify the stub captured the response
        let captured = responses.lock().expect("poisoned");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].1.content, "reply");
    }

    #[tokio::test]
    async fn test_respond_unknown_channel_errors() {
        let manager = ChannelManager::new();
        let msg = IncomingMessage::new("nonexistent", "user1", "test");
        let result = manager.respond(&msg, OutgoingResponse::text("hi")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_health_check_all() {
        let manager = ChannelManager::new();
        let (stub1, _) = StubChannel::new("healthy");
        let (stub2, _) = StubChannel::new("sick");
        stub2.set_healthy(false);

        manager.add(Box::new(stub1)).await;
        manager.add(Box::new(stub2)).await;

        let results = manager.health_check_all().await;
        assert!(results["healthy"].is_ok());
        assert!(results["sick"].is_err());
    }

    struct SecretStartFailure;

    #[async_trait::async_trait]
    impl Channel for SecretStartFailure {
        fn name(&self) -> &str {
            "multica"
        }

        async fn start(&self) -> Result<MessageStream, ChannelError> {
            Err(ChannelError::StartupFailed {
                name: "multica".to_string(),
                reason: "guest failed with planted-secret".to_string(),
            })
        }

        async fn respond(
            &self,
            _msg: &IncomingMessage,
            _response: OutgoingResponse,
        ) -> Result<(), ChannelError> {
            Ok(())
        }

        async fn health_check(&self) -> Result<(), ChannelError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn startup_failure_health_never_exposes_guest_secret() {
        let manager = ChannelManager::new();
        let startup_error = match manager.hot_add(Box::new(SecretStartFailure)).await {
            Ok(()) => panic!("guest startup must fail"),
            Err(error) => error,
        };
        assert!(startup_error.to_string().contains("planted-secret"));

        let health = manager.health_check_all().await;
        let health_error = health["multica"]
            .as_ref()
            .expect_err("failed hot activation must be unhealthy")
            .to_string();
        assert!(health_error.contains("see daemon logs"), "{health_error}");
        assert!(!health_error.contains("planted-secret"), "{health_error}");
    }

    #[tokio::test]
    async fn startup_failure_overrides_optimistic_channel_health_until_replaced() {
        let manager = ChannelManager::new();
        let (stub, _) = StubChannel::new("optional");
        manager.add(Box::new(stub)).await;

        let _stream = manager.start_all().await.expect("initial start");
        let second_start = manager.start_all().await;
        assert!(second_start.is_err());

        let results = manager.health_check_all().await;
        let error = results["optional"]
            .as_ref()
            .expect_err("failed startup must make channel unhealthy")
            .to_string();
        assert!(error.contains("failed to start"), "{error}");
        assert!(!error.contains("start() already called"), "{error}");
        assert!(manager.start_failures().await.contains("optional"));

        let (replacement, _) = StubChannel::new("optional");
        manager.add(Box::new(replacement)).await;
        assert!(manager.health_check_all().await["optional"].is_ok());
        assert!(manager.start_failures().await.is_empty());
    }

    #[tokio::test]
    async fn pre_registration_config_error_is_separate_from_runtime_health() {
        let manager = ChannelManager::new();
        manager.record_start_failure("multica".to_string()).await;
        manager
            .record_config_error(
                "multica".to_string(),
                "required field 'multica_url' is not configured".to_string(),
            )
            .await;

        assert!(manager.start_failures().await.is_empty());
        assert_eq!(
            manager.config_errors().await.get("multica"),
            Some(&"required field 'multica_url' is not configured".to_string())
        );
        assert!(manager.health_check_all().await.is_empty());

        manager.clear_start_failure("multica").await;
        assert!(manager.config_errors().await.is_empty());
    }

    #[tokio::test]
    async fn test_start_all_no_channels_errors() {
        let manager = ChannelManager::new();
        let result = manager.start_all().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_injection_channel_merges() {
        let manager = ChannelManager::new();
        let (stub, _sender) = StubChannel::new("real");
        manager.add(Box::new(stub)).await;

        let mut stream = manager.start_all().await.expect("start_all failed");

        // Use the injection channel (simulating background task)
        let inject_tx = manager.inject_sender();
        inject_tx
            .send(IncomingMessage::new(
                "injected",
                "system",
                "background alert",
            ))
            .await
            .expect("inject failed");

        let msg = stream.next().await.expect("stream ended");
        assert_eq!(msg.content, "background alert");
    }

    #[tokio::test]
    async fn test_hot_add_replaces_existing_channel() {
        // Regression: hot_add must shut down the existing channel before replacing it,
        // to prevent duplicate SSE consumers from running in parallel.
        let manager = ChannelManager::new();
        let (stub1, _tx1) = StubChannel::new("relay");
        manager.add(Box::new(stub1)).await;
        let mut stream = manager.start_all().await.expect("start_all");

        // Hot-add a replacement channel with the same name
        let (stub2, tx2) = StubChannel::new("relay");
        manager.hot_add(Box::new(stub2)).await.expect("hot_add");

        // Send through the new channel — should arrive in the merged stream
        tx2.send(IncomingMessage::new("relay", "u1", "from new"))
            .await
            .expect("send");
        let msg = stream.next().await.expect("stream");
        assert_eq!(msg.content, "from new");

        // Verify only one channel entry exists
        let channels = manager.channels.read().await;
        assert_eq!(channels.len(), 1);
        assert!(channels.contains_key("relay"));
    }

    type LifecycleCapture = Arc<std::sync::Mutex<Vec<(Uuid, MessageLifecycle)>>>;

    /// Records `message_lifecycle` calls; optionally blocks each call until released.
    struct LifecycleRecorder {
        name: &'static str,
        events: LifecycleCapture,
        gate: Option<Arc<tokio::sync::Notify>>,
        entered: Arc<tokio::sync::Notify>,
    }

    impl LifecycleRecorder {
        fn new(name: &'static str) -> (Self, LifecycleCapture) {
            let events: LifecycleCapture = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorder = Self {
                name,
                events: Arc::clone(&events),
                gate: None,
                entered: Arc::new(tokio::sync::Notify::new()),
            };
            (recorder, events)
        }

        fn gated(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
            self.gate = Some(gate);
            self
        }
    }

    #[async_trait::async_trait]
    impl Channel for LifecycleRecorder {
        fn name(&self) -> &str {
            self.name
        }

        async fn start(&self) -> Result<MessageStream, ChannelError> {
            Ok(Box::pin(futures::stream::empty::<IncomingMessage>()))
        }

        async fn respond(
            &self,
            _msg: &IncomingMessage,
            _response: OutgoingResponse,
        ) -> Result<(), ChannelError> {
            Ok(())
        }

        async fn health_check(&self) -> Result<(), ChannelError> {
            Ok(())
        }

        async fn message_lifecycle(&self, msg: &IncomingMessage, event: MessageLifecycle) {
            self.entered.notify_one();
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            self.events.lock().expect("poisoned").push((msg.id, event));
        }
    }

    fn recorded(events: &LifecycleCapture) -> Vec<(Uuid, MessageLifecycle)> {
        events.lock().expect("poisoned").clone()
    }

    #[tokio::test]
    async fn message_lifecycle_reaches_owning_channel() {
        let manager = ChannelManager::new();
        let (gateway, gateway_events) = LifecycleRecorder::new("gateway");
        let (other, other_events) = LifecycleRecorder::new("other");
        manager.add(Box::new(gateway)).await;
        manager.add(Box::new(other)).await;
        // A channel that keeps the default no-op implementation is unaffected.
        let (stub, _) = StubChannel::new("stub");
        manager.add(Box::new(stub)).await;

        let msg = IncomingMessage::new("gateway", "user1", "hello");
        manager
            .message_lifecycle(&msg, MessageLifecycle::Started)
            .await;
        manager
            .message_lifecycle(&msg, MessageLifecycle::Finished(TurnOutcome::Replied))
            .await;
        let stub_msg = IncomingMessage::new("stub", "user1", "hello");
        manager
            .message_lifecycle(&stub_msg, MessageLifecycle::Started)
            .await;

        assert_eq!(
            recorded(&gateway_events),
            vec![
                (msg.id, MessageLifecycle::Started),
                (msg.id, MessageLifecycle::Finished(TurnOutcome::Replied)),
            ]
        );
        assert!(recorded(&other_events).is_empty());
    }

    #[tokio::test]
    async fn message_lifecycle_applies_outcome_hint() {
        let manager = ChannelManager::new();
        let (channel, events) = LifecycleRecorder::new("gateway");
        manager.add(Box::new(channel)).await;
        let paused = IncomingMessage::new("gateway", "user1", "needs approval");
        let timed_out = IncomingMessage::new("gateway", "user1", "slow");

        manager.note_turn_outcome(paused.id, TurnOutcome::Paused);
        manager.note_turn_outcome(timed_out.id, TurnOutcome::Interrupted);
        // `Started` leaves the hint in place for the finish.
        manager
            .message_lifecycle(&paused, MessageLifecycle::Started)
            .await;
        manager
            .message_lifecycle(&paused, MessageLifecycle::Finished(TurnOutcome::NoReply))
            .await;
        // Consumed: a second finish reports the computed outcome.
        manager
            .message_lifecycle(&paused, MessageLifecycle::Finished(TurnOutcome::NoReply))
            .await;
        // An authoritative computed outcome wins over the hint.
        manager
            .message_lifecycle(
                &timed_out,
                MessageLifecycle::Finished(TurnOutcome::TimedOut),
            )
            .await;

        assert_eq!(
            recorded(&events),
            vec![
                (paused.id, MessageLifecycle::Started),
                (paused.id, MessageLifecycle::Finished(TurnOutcome::Paused)),
                (paused.id, MessageLifecycle::Finished(TurnOutcome::NoReply)),
                (
                    timed_out.id,
                    MessageLifecycle::Finished(TurnOutcome::TimedOut)
                ),
            ]
        );
        assert_eq!(manager.outcome_hints.len(), 0);
    }

    #[tokio::test]
    async fn message_lifecycle_for_unknown_channel_is_noop() {
        let manager = ChannelManager::new();
        let (channel, events) = LifecycleRecorder::new("gateway");
        manager.add(Box::new(channel)).await;
        let stray = IncomingMessage::new("nonexistent", "user1", "hello");
        manager.note_turn_outcome(stray.id, TurnOutcome::Paused);

        manager
            .message_lifecycle(&stray, MessageLifecycle::Started)
            .await;
        manager
            .message_lifecycle(&stray, MessageLifecycle::Finished(TurnOutcome::NoReply))
            .await;

        assert!(recorded(&events).is_empty());
        // The finish still consumed the hint, so nothing lingers for that id.
        assert_eq!(manager.outcome_hints.len(), 0);
    }

    #[tokio::test]
    async fn has_finished_after_any_finish_but_detached() {
        let manager = ChannelManager::new();
        let (channel, events) = LifecycleRecorder::new("gateway");
        manager.add(Box::new(channel)).await;
        let detached = IncomingMessage::new("gateway", "user1", "long task");
        let timed_out = IncomingMessage::new("gateway", "user1", "slow task");

        manager.note_turn_outcome(detached.id, TurnOutcome::Detached);
        manager
            .message_lifecycle(&detached, MessageLifecycle::Finished(TurnOutcome::NoReply))
            .await;
        // `detached` is followed by the late finish, so the message is still open.
        assert!(!manager.has_finished(detached.id));
        manager
            .message_lifecycle(&detached, MessageLifecycle::Finished(TurnOutcome::Replied))
            .await;
        assert!(manager.has_finished(detached.id));

        manager
            .message_lifecycle(
                &timed_out,
                MessageLifecycle::Finished(TurnOutcome::TimedOut),
            )
            .await;
        assert!(manager.has_finished(timed_out.id));
        // A hint recorded after the finish is dropped, not kept for a finish to come.
        manager.note_turn_outcome(timed_out.id, TurnOutcome::Detached);
        assert_eq!(manager.outcome_hints.len(), 0);

        assert_eq!(
            recorded(&events),
            vec![
                (
                    detached.id,
                    MessageLifecycle::Finished(TurnOutcome::Detached)
                ),
                (
                    detached.id,
                    MessageLifecycle::Finished(TurnOutcome::Replied)
                ),
                (
                    timed_out.id,
                    MessageLifecycle::Finished(TurnOutcome::TimedOut)
                ),
            ]
        );
    }

    #[tokio::test]
    async fn message_lifecycle_does_not_hold_registry_lock() {
        let manager = Arc::new(ChannelManager::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let (channel, events) = LifecycleRecorder::new("gateway");
        let channel = channel.gated(Arc::clone(&gate));
        let entered = Arc::clone(&channel.entered);
        manager.add(Box::new(channel)).await;

        let msg = IncomingMessage::new("gateway", "user1", "hello");
        let msg_id = msg.id;
        let task = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move {
                manager
                    .message_lifecycle(&msg, MessageLifecycle::Started)
                    .await;
            }
        });
        entered.notified().await;

        // The registry write lock is free while the channel is still handling the event.
        let (extra, _) = StubChannel::new("extra");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.add(Box::new(extra)),
        )
        .await
        .expect("registry lock must not be held across the channel await");

        gate.notify_one();
        task.await.expect("lifecycle task");
        assert_eq!(recorded(&events), vec![(msg_id, MessageLifecycle::Started)]);
    }

    struct GatedChannel {
        name: &'static str,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Channel for GatedChannel {
        fn name(&self) -> &str {
            self.name
        }

        async fn start(&self) -> Result<MessageStream, ChannelError> {
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn respond(
            &self,
            _msg: &IncomingMessage,
            _response: OutgoingResponse,
        ) -> Result<(), ChannelError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }

        async fn send_status(
            &self,
            _status: StatusUpdate,
            _metadata: &serde_json::Value,
        ) -> Result<(), ChannelError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }

        async fn health_check(&self) -> Result<(), ChannelError> {
            Ok(())
        }
    }

    fn gated_channel() -> (
        GatedChannel,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        (
            GatedChannel {
                name: "blocked",
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            },
            entered,
            release,
        )
    }

    #[tokio::test]
    async fn respond_does_not_hold_registry_lock_while_channel_blocks() {
        let manager = Arc::new(ChannelManager::new());
        let (channel, entered, release) = gated_channel();
        manager.add(Box::new(channel)).await;
        let task = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move {
                manager
                    .respond(
                        &IncomingMessage::new("blocked", "owner", "hello"),
                        OutgoingResponse::text("reply"),
                    )
                    .await
            }
        });
        entered.notified().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), manager.remove("other"))
            .await
            .expect("respond must not hold the registry lock");
        release.notify_one();
        task.await.expect("respond task").expect("respond result");
    }

    #[tokio::test]
    async fn send_status_does_not_hold_registry_lock_while_channel_blocks() {
        let manager = Arc::new(ChannelManager::new());
        let (channel, entered, release) = gated_channel();
        manager.add(Box::new(channel)).await;
        let task = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move {
                manager
                    .send_status(
                        "blocked",
                        StatusUpdate::Thinking("working".to_string()),
                        &serde_json::Value::Null,
                    )
                    .await
            }
        });
        entered.notified().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), manager.remove("other"))
            .await
            .expect("send_status must not hold the registry lock");
        release.notify_one();
        task.await.expect("status task").expect("status result");
    }
}
