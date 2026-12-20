//! Background job monitor that forwards worker output to the main agent loop.
//!
//! Fire-and-forget jobs stream progress via broadcast. Released waits reserve
//! a reply slot and use the worker's final result directly. Both produce
//! internal replies that bypass user-input processing and go to outbound hooks.
//!
//! ```text
//!   Container ──NDJSON──► Orchestrator ──broadcast──► JobMonitor
//!                                                        │
//!                                                  inject_tx (mpsc)
//!                                                        │
//!                                                        ▼
//!                                                   Agent Loop
//! ```

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::channels::IncomingMessage;
use crate::channels::web::types::SseEvent;
use crate::context::{ContextManager, JobContext, JobState};
use crate::safety::LeakDetector;

/// Default timeout for job monitors when no explicit value is provided.
/// 11 minutes = 10-minute max container runtime + 1-minute grace period.
const DEFAULT_MONITOR_TIMEOUT: Duration = Duration::from_secs(660);

fn job_state_from_result_status(status: &str) -> (JobState, Option<String>) {
    match status {
        "completed" => (JobState::Completed, None),
        "stuck" | "approval_required" => (
            JobState::Stuck,
            Some("Container is awaiting approval or manual attention".to_string()),
        ),
        other => (
            JobState::Failed,
            Some(format!("Container finished: {}", other)),
        ),
    }
}

/// Route context for forwarding job monitor events back to the user's channel.
#[derive(Debug, Clone)]
pub struct JobMonitorRoute {
    pub channel: String,
    pub user_id: String,
    pub thread_id: Option<String>,
}

/// Spawn a background task that watches for events from a specific job and
/// injects assistant messages into the agent loop.
///
/// The monitor forwards:
/// - `SseEvent::JobMessage` (assistant role): injected as incoming messages so
///   the main agent can read and relay to the user.
/// - `SseEvent::JobResult`: injected as a completion notice, then the task exits.
///
/// Tool use/result and status events are intentionally skipped (too noisy for
/// the main agent's context window).
pub fn spawn_job_monitor(
    job_id: Uuid,
    event_rx: broadcast::Receiver<(Uuid, String, SseEvent)>,
    inject_tx: mpsc::Sender<IncomingMessage>,
    route: JobMonitorRoute,
) -> JoinHandle<()> {
    spawn_job_monitor_with_context(
        job_id,
        event_rx,
        inject_tx,
        route,
        None,
        DEFAULT_MONITOR_TIMEOUT,
    )
}

/// Like `spawn_job_monitor`, but also transitions the job's in-memory state
/// when it receives a `JobResult` event. This ensures fire-and-forget sandbox
/// jobs don't stay `InProgress` forever in the `ContextManager`.
pub fn spawn_job_monitor_with_context(
    job_id: Uuid,
    mut event_rx: broadcast::Receiver<(Uuid, String, SseEvent)>,
    inject_tx: mpsc::Sender<IncomingMessage>,
    route: JobMonitorRoute,
    context_manager: Option<Arc<ContextManager>>,
    monitor_timeout: Duration,
) -> JoinHandle<()> {
    let short_id = job_id.to_string()[..8].to_string();

    tokio::spawn(async move {
        tracing::info!(job_id = %short_id, "Job monitor started successfully");

        let deadline = tokio::time::Instant::now() + monitor_timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());

            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(Ok((ev_job_id, _user_id, event))) => {
                    if ev_job_id != job_id {
                        continue;
                    }

                    match event {
                        SseEvent::JobMessage { role, content, .. } if role == "assistant" => {
                            let mut msg = IncomingMessage::new(
                                route.channel.clone(),
                                route.user_id.clone(),
                                format!("[Job {}] Worker: {}", short_id, content),
                            )
                            .into_internal();
                            if let Some(ref thread_id) = route.thread_id {
                                msg = msg.with_thread(thread_id.clone());
                            }
                            if inject_tx.send(msg).await.is_err() {
                                tracing::debug!(
                                    job_id = %short_id,
                                    "Inject channel closed, stopping monitor"
                                );
                                break;
                            }
                        }
                        SseEvent::JobResult { status, .. } => {
                            if let Some(ref cm) = context_manager {
                                let (target, reason) = job_state_from_result_status(&status);
                                let _ = cm
                                    .update_context(job_id, |ctx| {
                                        let _ = ctx.transition_to(target, reason);
                                    })
                                    .await;
                            }

                            let mut msg = IncomingMessage::new(
                                route.channel.clone(),
                                route.user_id.clone(),
                                format!(
                                    "[Job {}] Container finished (status: {})",
                                    short_id, status
                                ),
                            )
                            .into_internal();
                            if let Some(ref thread_id) = route.thread_id {
                                msg = msg.with_thread(thread_id.clone());
                            }
                            let _ = inject_tx.send(msg).await;
                            tracing::debug!(
                                job_id = %short_id,
                                status = %status,
                                "Job monitor exiting (job finished)"
                            );
                            break;
                        }
                        _ => {}
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                    tracing::warn!(
                        job_id = %short_id,
                        skipped = n,
                        "Job monitor lagged, some events were dropped"
                    );
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    tracing::warn!(
                        job_id = %short_id,
                        "Broadcast channel closed, stopping monitor"
                    );
                    if let Some(ref cm) = context_manager {
                        let _ = cm
                            .update_context(job_id, |ctx| {
                                let _ = ctx.transition_to(
                                    JobState::Failed,
                                    Some("Broadcast channel closed before completion".to_string()),
                                );
                            })
                            .await;
                    }
                    break;
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        job_id = %short_id,
                        timeout_secs = monitor_timeout.as_secs(),
                        "Job monitor timed out — marking job as failed"
                    );
                    if let Some(ref cm) = context_manager {
                        let _ = cm
                            .update_context(job_id, |ctx| {
                                let _ = ctx.transition_to(
                                    JobState::Failed,
                                    Some("Monitor timed out waiting for completion".to_string()),
                                );
                            })
                            .await;
                    }
                    break;
                }
            }
        }
    })
}

/// A single-use reply to a released `wait=true` turn. Holding a permit also
/// bounds the number of jobs whose results can be pending outside the scheduler.
pub(crate) struct DeferredReply {
    slot: mpsc::OwnedPermit<IncomingMessage>,
    message: IncomingMessage,
}

impl DeferredReply {
    pub(crate) fn reserve(ctx: &JobContext, tx: &mpsc::Sender<IncomingMessage>) -> Option<Self> {
        let channel = ctx.metadata.get("notify_channel")?.as_str()?.trim();
        let thread = ctx
            .metadata
            .get("notify_thread_id")
            .and_then(|v| v.as_str());
        // HTTP has only a one-shot waiter keyed by the original request ID.
        // The gateway needs both the authenticated owner and an explicit thread.
        if channel.is_empty() || channel == "http" || ctx.user_id.trim().is_empty() {
            return None;
        }
        let target = ctx.metadata.get("notify_user").and_then(|v| v.as_str());
        if channel == "gateway" {
            if thread.is_none_or(|id| id.trim().is_empty())
                || target.is_some_and(|user| user != ctx.user_id)
            {
                return None;
            }
        } else if ctx.metadata.get("notify_metadata").is_none() {
            // A routine can name a proactive notification target without
            // providing the original channel's reply metadata.
            return None;
        }

        // notify_user can be a room or chat ID. Keep the job owner as the
        // security scope and pass the original adapter metadata to respond().
        let mut message = IncomingMessage::new(channel, &ctx.user_id, "")
            .with_sender_id(ctx.requester_id.as_deref().unwrap_or(&ctx.user_id))
            .with_metadata(ctx.metadata["notify_metadata"].clone())
            .into_internal();
        // The gateway treats a stamped message as a foreground turn. The job
        // result is an independent notice, even when its chat turn had IDs.
        if channel == "gateway"
            && let Some(metadata) = message.metadata.as_object_mut()
        {
            metadata.remove("message_id");
            metadata.remove("client_turn_id");
        }
        if target.is_some_and(|id| message.routing_target().as_deref() != Some(id)) {
            return None;
        }
        if let Some(thread) = thread {
            message = message.with_thread(thread);
        }
        if let Some(scope) = ctx.metadata["notify_conversation_scope"].as_str() {
            message = message.with_conversation_scope(scope);
        }
        let slot = tx.clone().try_reserve_owned().ok()?;
        Some(Self { slot, message })
    }

    pub(crate) fn owner(&self) -> &str {
        &self.message.user_id
    }

    pub(crate) fn send(mut self, job_id: Uuid, state: JobState, output: &str) {
        let status = match state {
            JobState::Completed | JobState::Submitted | JobState::Accepted => "completed",
            JobState::Stuck => "needs attention",
            JobState::Cancelled => "cancelled",
            JobState::Failed => "failed",
            JobState::Pending | JobState::InProgress => "completion unconfirmed",
        };
        self.message.content = format!("[Job {}] {status}", &job_id.to_string()[..8]);
        let budget = MAX_REPLY_BYTES - self.message.content.len() - 1;
        let detail = scrub_worker_reply(output, budget);
        if !detail.is_empty() {
            self.message.content.push('\n');
            self.message.content.push_str(&detail);
        }
        self.slot.send(self.message);
    }
}

const MAX_REPLY_BYTES: usize = 4096;

fn scrub_worker_reply(output: &str, budget: usize) -> String {
    // The worker managers scrub granted values. Scan again before cutting so
    // a credential spanning the display limit cannot leak a partial value.
    static DETECTOR: LazyLock<LeakDetector> = LazyLock::new(LeakDetector::new);
    let mut text = output.trim().to_owned();
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let Ok(mut clean) = DETECTOR.scan_and_clean(&text) else {
        return "[Worker output withheld because it may contain a secret.]".to_string();
    };
    if clean.len() > budget {
        const NOTE: &str = "\n[Worker output truncated]";
        clean.truncate(clean.floor_char_boundary(budget - NOTE.len()));
        clean.push_str(NOTE);
    }
    clean
}

/// Lightweight watcher that only transitions ContextManager state on job
/// completion. Used when monitor routing metadata is absent (no channel to
/// inject messages into) but we still need to free the `max_jobs` slot.
pub fn spawn_completion_watcher(
    job_id: Uuid,
    mut event_rx: broadcast::Receiver<(Uuid, String, SseEvent)>,
    context_manager: Arc<ContextManager>,
    monitor_timeout: Duration,
) -> JoinHandle<()> {
    let short_id = job_id.to_string()[..8].to_string();

    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + monitor_timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());

            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(Ok((ev_job_id, _user_id, SseEvent::JobResult { status, .. })))
                    if ev_job_id == job_id =>
                {
                    let (target, reason) = job_state_from_result_status(&status);
                    let _ = context_manager
                        .update_context(job_id, |ctx| {
                            let _ = ctx.transition_to(target, reason);
                        })
                        .await;
                    tracing::debug!(
                        job_id = %short_id,
                        status = %status,
                        "Completion watcher exiting (job finished)"
                    );
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                    tracing::warn!(
                        job_id = %short_id,
                        skipped = n,
                        "Completion watcher lagged"
                    );
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    tracing::warn!(
                        job_id = %short_id,
                        "Broadcast channel closed, stopping completion watcher"
                    );
                    let _ = context_manager
                        .update_context(job_id, |ctx| {
                            let _ = ctx.transition_to(
                                JobState::Failed,
                                Some("Broadcast channel closed before completion".to_string()),
                            );
                        })
                        .await;
                    break;
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        job_id = %short_id,
                        timeout_secs = monitor_timeout.as_secs(),
                        "Completion watcher timed out — marking job as failed"
                    );
                    let _ = context_manager
                        .update_context(job_id, |ctx| {
                            let _ = ctx.transition_to(
                                JobState::Failed,
                                Some("Monitor timed out waiting for completion".to_string()),
                            );
                        })
                        .await;
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_route() -> JobMonitorRoute {
        JobMonitorRoute {
            channel: "cli".to_string(),
            user_id: "user-1".to_string(),
            thread_id: Some("thread-1".to_string()),
        }
    }

    #[tokio::test]
    async fn test_monitor_forwards_assistant_messages() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let job_id = Uuid::new_v4();
        let _handle = spawn_job_monitor(job_id, event_tx.subscribe(), inject_tx, test_route());

        // Send an assistant message
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobMessage {
                    event_id: None,
                    job_id: job_id.to_string(),
                    role: "assistant".to_string(),
                    content: "I found a bug".to_string(),
                },
            ))
            .unwrap();

        let msg = tokio::time::timeout(std::time::Duration::from_secs(1), inject_rx.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(msg.channel, "cli");
        assert_eq!(msg.user_id, "user-1");
        assert_eq!(msg.thread_id, Some("thread-1".to_string()));
        assert_eq!(
            msg.content,
            format!("[Job {}] Worker: I found a bug", &job_id.to_string()[..8])
        );
        assert!(msg.is_internal, "monitor messages must be marked internal");
    }

    #[tokio::test]
    async fn test_monitor_ignores_other_jobs() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let job_id = Uuid::new_v4();
        let other_job_id = Uuid::new_v4();
        let _handle = spawn_job_monitor(job_id, event_tx.subscribe(), inject_tx, test_route());

        // Send a message for a different job
        event_tx
            .send((
                other_job_id,
                "test-user".to_string(),
                SseEvent::JobMessage {
                    event_id: None,
                    job_id: other_job_id.to_string(),
                    role: "assistant".to_string(),
                    content: "wrong job".to_string(),
                },
            ))
            .unwrap();

        // Should not receive anything
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(100), inject_rx.recv()).await;
        assert!(
            result.is_err(),
            "should have timed out, no message expected"
        );
    }

    #[tokio::test]
    async fn test_monitor_exits_on_job_result() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let job_id = Uuid::new_v4();
        let handle = spawn_job_monitor(job_id, event_tx.subscribe(), inject_tx, test_route());

        // Send a completion event
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobResult {
                    event_id: None,
                    job_id: job_id.to_string(),
                    status: "completed".to_string(),
                    success: Some(true),
                    session_id: None,
                    fallback_deliverable: None,
                },
            ))
            .unwrap();

        // Should receive the completion message
        let msg = tokio::time::timeout(std::time::Duration::from_secs(1), inject_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(msg.content.contains("finished"));

        // The monitor task should exit
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("monitor should have exited")
            .expect("monitor task should not panic");
    }

    #[tokio::test]
    async fn test_monitor_skips_tool_events() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let job_id = Uuid::new_v4();
        let _handle = spawn_job_monitor(job_id, event_tx.subscribe(), inject_tx, test_route());

        // Send tool use event (should be skipped)
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobToolUse {
                    event_id: None,
                    job_id: job_id.to_string(),
                    tool_name: "shell".to_string(),
                    input: serde_json::json!({"command": "ls"}),
                },
            ))
            .unwrap();

        // Send user message (should be skipped)
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobMessage {
                    event_id: None,
                    job_id: job_id.to_string(),
                    role: "user".to_string(),
                    content: "user prompt".to_string(),
                },
            ))
            .unwrap();

        // Should not receive anything for tool events or user messages
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(100), inject_rx.recv()).await;
        assert!(
            result.is_err(),
            "should have timed out, no message expected"
        );
    }

    /// Regression test: external channels must not be able to spoof the
    /// `is_internal` flag via metadata keys. A message created through
    /// the normal `IncomingMessage::new` + `with_metadata` path must
    /// always have `is_internal == false`, regardless of metadata content.
    #[test]
    fn test_external_metadata_cannot_spoof_internal_flag() {
        let msg = IncomingMessage::new("wasm_channel", "attacker", "pwned").with_metadata(
            serde_json::json!({
                "__internal_job_monitor": true,
                "is_internal": true,
            }),
        );
        assert!(
            !msg.is_internal,
            "with_metadata must not set is_internal — only into_internal() can"
        );
    }

    #[test]
    fn test_into_internal_sets_flag() {
        let msg = IncomingMessage::new("monitor", "system", "test").into_internal();
        assert!(msg.is_internal);
    }

    // === Regression: fire-and-forget sandbox jobs must transition out of InProgress ===
    // Before this fix, spawn_job_monitor only forwarded SSE messages but never
    // updated ContextManager. Background sandbox jobs stayed InProgress forever,
    // permanently consuming a max_jobs slot.

    #[tokio::test]
    async fn test_monitor_transitions_context_on_completion() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let handle = spawn_job_monitor_with_context(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Some(Arc::clone(&cm)),
            Duration::from_secs(10),
        );

        // Send completion event
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobResult {
                    event_id: None,
                    job_id: job_id.to_string(),
                    status: "completed".to_string(),
                    success: Some(true),
                    session_id: None,
                    fallback_deliverable: None,
                },
            ))
            .unwrap();

        // Drain the injected message
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), inject_rx.recv()).await;

        // Wait for monitor to exit
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("monitor should exit")
            .expect("monitor should not panic");

        // Job should now be Completed, not InProgress
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Completed);
    }

    #[tokio::test]
    async fn test_monitor_transitions_context_on_failure() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let handle = spawn_job_monitor_with_context(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Some(Arc::clone(&cm)),
            Duration::from_secs(10),
        );

        // Send failure event
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobResult {
                    event_id: None,
                    job_id: job_id.to_string(),
                    status: "failed".to_string(),
                    success: Some(false),
                    session_id: None,
                    fallback_deliverable: None,
                },
            ))
            .unwrap();

        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), inject_rx.recv()).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("monitor should exit")
            .expect("monitor should not panic");

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Failed);
    }

    #[tokio::test]
    async fn test_monitor_transitions_context_on_stuck() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let handle = spawn_job_monitor_with_context(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Some(Arc::clone(&cm)),
            Duration::from_secs(10),
        );

        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobResult {
                    event_id: None,
                    job_id: job_id.to_string(),
                    status: "stuck".to_string(),
                    success: Some(false),
                    session_id: None,
                    fallback_deliverable: None,
                },
            ))
            .unwrap();

        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), inject_rx.recv()).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("monitor should exit")
            .expect("monitor should not panic");

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Stuck);
    }

    // === Regression: completion watcher (no route metadata) ===
    // When monitor_route_from_ctx() returns None, spawn_completion_watcher
    // must still transition the job so the max_jobs slot is freed.

    #[tokio::test]
    async fn test_completion_watcher_transitions_on_result() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let handle = spawn_completion_watcher(
            job_id,
            event_tx.subscribe(),
            Arc::clone(&cm),
            Duration::from_secs(10),
        );

        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobResult {
                    event_id: None,
                    job_id: job_id.to_string(),
                    status: "completed".to_string(),
                    success: Some(true),
                    session_id: None,
                    fallback_deliverable: None,
                },
            ))
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("watcher should exit")
            .expect("watcher should not panic");

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Completed);
    }

    // === Regression: monitor timeout transitions job to Failed ===

    #[tokio::test]
    async fn test_monitor_timeout_marks_job_failed() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, _inject_rx) = mpsc::channel::<IncomingMessage>(16);

        let handle = spawn_job_monitor_with_context(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Some(Arc::clone(&cm)),
            Duration::from_millis(100),
        );

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("monitor should exit after timeout")
            .expect("monitor should not panic");

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Failed);
    }

    #[test]
    fn deferred_reply_scrubs_before_cutting_at_a_utf8_boundary() {
        let long = "🍉".repeat(MAX_REPLY_BYTES);
        let preview = scrub_worker_reply(&long, MAX_REPLY_BYTES);
        assert!(preview.starts_with('🍉'));
        assert!(preview.len() <= MAX_REPLY_BYTES);
        assert!(preview.ends_with("[Worker output truncated]"));
        let key = format!("ghp_{}", "x".repeat(36));
        let crossing = format!("{} {key}", "a".repeat(MAX_REPLY_BYTES - 38));
        assert!(!scrub_worker_reply(&crossing, MAX_REPLY_BYTES).contains("ghp_xxxx"));
        assert!(!scrub_worker_reply(&key, MAX_REPLY_BYTES).contains(&key));
        assert_eq!(
            scrub_worker_reply("done\u{1b}\r\nok", MAX_REPLY_BYTES),
            "done\nok"
        );
    }

    #[test]
    fn deferred_reply_preserves_owner_actor_and_adapter_route_under_pressure() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut ctx = JobContext::with_user("owner", "chat", "test").with_requester_id("actor");
        ctx.metadata = serde_json::json!({
            "notify_channel": "xmpp", "notify_user": "room", "notify_thread_id": "thread",
            "notify_conversation_scope": "room/thread",
            "notify_metadata": {"xmpp_target":"room", "message_id":"stanza", "client_turn_id":"local"},
        });
        let reply = DeferredReply::reserve(&ctx, &tx).unwrap();
        assert!(DeferredReply::reserve(&ctx, &tx).is_none());
        reply.send(Uuid::new_v4(), JobState::Failed, "compile error");
        assert!(DeferredReply::reserve(&ctx, &tx).is_none());
        let message = rx.try_recv().unwrap();
        assert!(message.is_internal);
        assert_eq!(message.user_id, "owner");
        assert_eq!(message.sender_id, "actor");
        assert_eq!(message.metadata, ctx.metadata["notify_metadata"]);
        assert_eq!(message.routing_target().as_deref(), Some("room"));
        assert_eq!(message.thread_id.as_deref(), Some("thread"));
        assert_eq!(message.conversation_scope(), Some("room/thread"));
        assert!(message.content.ends_with("failed\ncompile error"));
        assert!(DeferredReply::reserve(&ctx, &tx).is_some());
        ctx.metadata["notify_user"] = serde_json::json!("elsewhere");
        assert!(DeferredReply::reserve(&ctx, &tx).is_none());
        ctx.metadata["notify_user"] = serde_json::json!("room");
        drop(rx);
        assert!(DeferredReply::reserve(&ctx, &tx).is_none());
    }

    #[tokio::test]
    async fn test_completion_watcher_timeout_marks_job_failed() {
        use crate::context::{ContextManager, JobState};

        let cm = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "Build app", "desc")
            .await
            .unwrap();

        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let handle = spawn_completion_watcher(
            job_id,
            event_tx.subscribe(),
            Arc::clone(&cm),
            Duration::from_millis(100),
        );

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("watcher should exit after timeout")
            .expect("watcher should not panic");

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Failed);
    }
}
