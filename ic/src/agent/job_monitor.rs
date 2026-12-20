//! Background job monitor that forwards worker output to the main agent loop.
//!
//! When the main agent kicks off a sandbox job, this monitor subscribes to the
//! broadcast event channel and injects relevant
//! assistant messages back into the channel manager's stream. This lets the
//! main agent see what the sub-agent is producing and surface it to the user.
//!
//! ```text
//!   Container ──NDJSON──► Orchestrator ──broadcast──► JobMonitor
//!                                                        │
//!                                                  inject_tx (mpsc)
//!                                                        │
//!                                                        ▼
//!                                                   Agent Loop
//! ```

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::channels::IncomingMessage;
use crate::channels::web::types::SseEvent;
use crate::context::{ContextManager, JobState};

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

/// One terminal event of a `wait=true` job whose originating turn was released.
///
/// Every terminal path of a synchronous job resolves to exactly one of these:
/// the worker's own `JobResult`, a broadcast channel that closed, or the
/// watcher deadline. A deferred-result watcher injects exactly one notice and
/// then exits, so a released turn never receives a duplicate or zero results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredJobOutcome {
    /// The job reported a terminal `JobResult` with this status.
    Reported(&'static str),
    /// The event broadcast closed before the job reported a result.
    BroadcastClosed,
    /// The watcher deadline elapsed before the job reported a result.
    TimedOut,
}

impl DeferredJobOutcome {
    /// The wire status this outcome reports to the released turn.
    pub fn status(self) -> &'static str {
        match self {
            Self::Reported(status) => status,
            Self::BroadcastClosed => "failed",
            Self::TimedOut => "failed",
        }
    }

    /// Whether the job itself reported a successful terminal result.
    pub fn success(self) -> bool {
        matches!(self, Self::Reported("completed"))
    }
}

fn deferred_job_outcome(
    event: Result<(Uuid, String, SseEvent), broadcast::error::RecvError>,
    job_id: Uuid,
) -> Option<DeferredJobOutcome> {
    match event {
        Ok((ev_job_id, _user_id, SseEvent::JobResult { status, .. })) if ev_job_id == job_id => {
            Some(DeferredJobOutcome::Reported(terminal_job_status(&status)))
        }
        Ok(_) => None,
        Err(broadcast::error::RecvError::Lagged(_)) => None,
        Err(broadcast::error::RecvError::Closed) => Some(DeferredJobOutcome::BroadcastClosed),
    }
}

/// Map a worker-reported terminal status onto the watcher's bounded vocabulary.
///
/// The status travels into the released turn's context, so an unrecognized
/// worker string is normalized instead of forwarded verbatim.
fn terminal_job_status(status: &str) -> &'static str {
    match status {
        "completed" => "completed",
        "cancelled" => "cancelled",
        "stuck" | "approval_required" => "stuck",
        "timed_out" => "timed_out",
        _ => "failed",
    }
}

/// The single notice a released turn receives when its deferred job resolves.
fn deferred_result_notice(short_id: &str, outcome: DeferredJobOutcome) -> String {
    let detail = match outcome {
        DeferredJobOutcome::Reported(status) => format!("status: {status}"),
        DeferredJobOutcome::BroadcastClosed => {
            "status: failed (job event stream closed before a result)".to_string()
        }
        DeferredJobOutcome::TimedOut => {
            "status: failed (no result before the deferred-result deadline)".to_string()
        }
    };
    format!(
        "[Job {short_id}] Deferred result for the job you started (wait=true). \
         It finished with {detail}. Read the output with job_events or job_status \
         and report it to the user on this thread. Do not re-run the job."
    )
}

fn deferred_result_message(
    route: &JobMonitorRoute,
    short_id: &str,
    outcome: DeferredJobOutcome,
) -> IncomingMessage {
    let mut msg = IncomingMessage::new(
        route.channel.clone(),
        route.user_id.clone(),
        deferred_result_notice(short_id, outcome),
    )
    .into_internal();
    if let Some(ref thread_id) = route.thread_id {
        msg = msg.with_thread(thread_id.clone());
    }
    msg
}

/// Watch a `wait=true` job whose originating turn was released, and deliver
/// exactly one terminal result notice back to that turn's channel and thread.
///
/// WI#1259: a synchronous worker job no longer occupies its originating turn
/// when a route exists. This watcher is what makes the released turn whole —
/// the job's own terminal `JobResult` (or a closed stream, or the deadline)
/// produces one injected notice routed to the original owner and thread, and
/// the watcher then exits. It deliberately forwards no intermediate assistant
/// messages: the released turn already answered the user, so only the terminal
/// result needs to reopen the conversation.
///
/// The caller subscribes before dispatch, so a job that finishes immediately
/// cannot be missed. State transitions stay with the job's own producers; this
/// watcher only routes the result.
pub fn spawn_deferred_result_watcher(
    job_id: Uuid,
    mut event_rx: broadcast::Receiver<(Uuid, String, SseEvent)>,
    inject_tx: mpsc::Sender<IncomingMessage>,
    route: JobMonitorRoute,
    monitor_timeout: Duration,
) -> JoinHandle<()> {
    let short_id = job_id.to_string()[..8].to_string();

    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + monitor_timeout;
        let outcome = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(event) => {
                    if let Some(outcome) = deferred_job_outcome(event, job_id) {
                        break outcome;
                    }
                }
                Err(_elapsed) => break DeferredJobOutcome::TimedOut,
            }
        };

        tracing::info!(
            job_id = %short_id,
            status = outcome.status(),
            success = outcome.success(),
            "Deferred job result resolved; notifying the released turn"
        );

        if inject_tx
            .send(deferred_result_message(&route, &short_id, outcome))
            .await
            .is_err()
        {
            tracing::warn!(
                job_id = %short_id,
                "Inject channel closed; deferred job result could not be delivered"
            );
        }
    })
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

    // === WI#1259: a released turn gets exactly one terminal result ===

    fn job_result_event(job_id: Uuid, status: &str) -> (Uuid, String, SseEvent) {
        (
            job_id,
            "test-user".to_string(),
            SseEvent::JobResult {
                event_id: None,
                job_id: job_id.to_string(),
                status: status.to_string(),
                success: Some(status == "completed"),
                session_id: None,
                fallback_deliverable: None,
            },
        )
    }

    async fn next_injected(rx: &mut mpsc::Receiver<IncomingMessage>) -> Option<IncomingMessage> {
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .ok()
            .flatten()
    }

    #[test]
    fn deferred_outcome_only_resolves_on_this_jobs_terminal_result() {
        let job_id = Uuid::new_v4();
        let other = Uuid::new_v4();

        assert_eq!(
            deferred_job_outcome(Ok(job_result_event(job_id, "completed")), job_id),
            Some(DeferredJobOutcome::Reported("completed"))
        );
        assert_eq!(
            deferred_job_outcome(Ok(job_result_event(other, "completed")), job_id),
            None
        );
        assert_eq!(
            deferred_job_outcome(
                Ok((
                    job_id,
                    "test-user".to_string(),
                    SseEvent::JobStatus {
                        event_id: None,
                        job_id: job_id.to_string(),
                        message: "still running".to_string(),
                    },
                )),
                job_id
            ),
            None
        );
        assert_eq!(
            deferred_job_outcome(Err(broadcast::error::RecvError::Lagged(3)), job_id),
            None
        );
        assert_eq!(
            deferred_job_outcome(Err(broadcast::error::RecvError::Closed), job_id),
            Some(DeferredJobOutcome::BroadcastClosed)
        );
    }

    #[test]
    fn deferred_outcome_normalizes_worker_reported_statuses() {
        assert_eq!(terminal_job_status("completed"), "completed");
        assert_eq!(terminal_job_status("cancelled"), "cancelled");
        assert_eq!(terminal_job_status("approval_required"), "stuck");
        assert_eq!(terminal_job_status("timed_out"), "timed_out");
        assert_eq!(terminal_job_status("anything-else"), "failed");
        assert!(DeferredJobOutcome::Reported("completed").success());
        assert!(!DeferredJobOutcome::TimedOut.success());
        assert!(!DeferredJobOutcome::BroadcastClosed.success());
    }

    #[tokio::test]
    async fn deferred_watcher_delivers_exactly_one_terminal_notice() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);
        let job_id = Uuid::new_v4();

        let handle = spawn_deferred_result_watcher(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Duration::from_secs(10),
        );

        // An intermediate worker message must not reopen the released turn.
        event_tx
            .send((
                job_id,
                "test-user".to_string(),
                SseEvent::JobMessage {
                    event_id: None,
                    job_id: job_id.to_string(),
                    role: "assistant".to_string(),
                    content: "half done".to_string(),
                },
            ))
            .unwrap();
        assert!(
            next_injected(&mut inject_rx).await.is_none(),
            "intermediate worker output must not reach the released turn"
        );

        event_tx
            .send(job_result_event(job_id, "completed"))
            .unwrap();

        let notice = next_injected(&mut inject_rx)
            .await
            .expect("terminal result must reach the released turn");
        assert_eq!(notice.channel, "cli");
        assert_eq!(notice.user_id, "user-1");
        assert_eq!(notice.thread_id.as_deref(), Some("thread-1"));
        assert!(notice.is_internal, "deferred notices must stay internal");
        assert!(notice.content.contains("completed"));
        assert!(notice.content.contains(&job_id.to_string()[..8]));

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("watcher should exit")
            .expect("watcher should not panic");
        assert!(
            next_injected(&mut inject_rx).await.is_none(),
            "exactly one terminal notice per released job"
        );
    }

    #[tokio::test]
    async fn deferred_watcher_reports_timeout_once() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);
        let job_id = Uuid::new_v4();

        let handle = spawn_deferred_result_watcher(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Duration::from_millis(100),
        );

        let notice = next_injected(&mut inject_rx)
            .await
            .expect("deadline must still produce one notice");
        assert!(notice.content.contains("failed"));
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("watcher should exit")
            .expect("watcher should not panic");
    }

    #[tokio::test]
    async fn deferred_watcher_reports_closed_stream_once() {
        let (event_tx, _) = broadcast::channel::<(Uuid, String, SseEvent)>(16);
        let (inject_tx, mut inject_rx) = mpsc::channel::<IncomingMessage>(16);
        let job_id = Uuid::new_v4();

        let handle = spawn_deferred_result_watcher(
            job_id,
            event_tx.subscribe(),
            inject_tx,
            test_route(),
            Duration::from_secs(10),
        );

        drop(event_tx);

        let notice = next_injected(&mut inject_rx)
            .await
            .expect("a closed stream must still produce one notice");
        assert!(notice.content.contains("failed"));
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("watcher should exit")
            .expect("watcher should not panic");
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
