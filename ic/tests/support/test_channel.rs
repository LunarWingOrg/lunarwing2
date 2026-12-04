//! TestChannel -- an in-process Channel for E2E testing.
//!
//! Injects messages into the agent loop via an mpsc sender and captures
//! responses and status events for assertion in tests.

#![allow(dead_code)] // Public API consumed by later test modules (Task 3+).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

type StdMutex<T> = std::sync::Mutex<T>;

/// Read a std lock, ignoring poisoning: every holder here pushes and cannot
/// leave the guarded data invalid, so a panic mid-hold must not take the
/// capture down with it.
macro_rules! read_lock {
    ($lock:expr) => {
        $lock.lock().unwrap_or_else(PoisonError::into_inner)
    };
}
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use lunarwing::channels::{
    Channel, IncomingMessage, MessageLifecycle, MessageStream, OutgoingResponse, StatusUpdate,
};
use lunarwing::error::ChannelError;

// ---------------------------------------------------------------------------
// TestChannel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum CapturedDelivery {
    Status(StatusUpdate),
    Response {
        message: Box<IncomingMessage>,
        response: OutgoingResponse,
    },
}

/// One `Channel::message_lifecycle` call, in arrival order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleRecord {
    /// `IncomingMessage::id` of the message the event belongs to.
    pub message_id: Uuid,
    /// The event, with outcome hints already applied by the `ChannelManager`.
    pub event: MessageLifecycle,
    /// Number of entries in `captured_deliveries()` when the event arrived, so a test can
    /// check that a reply was delivered before its `Finished`.
    pub deliveries_before: usize,
}

/// A `Channel` implementation for injecting messages and capturing responses
/// in integration tests.
pub struct TestChannel {
    /// Channel name returned by `Channel::name()`.
    channel_name: String,
    /// Sender half for injecting `IncomingMessage`s into the stream.
    tx: mpsc::Sender<IncomingMessage>,
    /// Receiver half, wrapped in Option so `start()` can take it exactly once.
    rx: Mutex<Option<mpsc::Receiver<IncomingMessage>>>,
    /// Captured outgoing responses. A std lock (never held across `.await`), so
    /// the sync snapshot accessors never fail or block a runtime worker.
    pub responses: Arc<StdMutex<Vec<OutgoingResponse>>>,
    /// Captured status events. Std lock for the same reason as `responses`.
    status_events: Arc<StdMutex<Vec<StatusUpdate>>>,
    /// Signalled after every captured response or status event, so waits wake
    /// on delivery instead of polling.
    delivery_notify: Arc<Notify>,
    /// Statuses and responses in the exact order delivered through the channel.
    /// Std lock for the same reason as `responses`.
    deliveries: Arc<StdMutex<Vec<CapturedDelivery>>>,
    /// Lifecycle events reported by the agent, in arrival order. A std lock (never held
    /// across `.await`), so readers never fail on contention.
    lifecycle: Arc<std::sync::Mutex<Vec<LifecycleRecord>>>,
    /// Tracks when each tool started (by name). Supports nested/overlapping tools
    /// by using a Vec of start times per tool name.
    tool_start_times: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
    /// Completed tool timings: (name, duration_ms).
    tool_timings: Arc<StdMutex<Vec<(String, u64)>>>,
    /// Default user ID for injected messages.
    user_id: String,
    /// Shutdown signal: when set to `true`, signals the agent to stop.
    shutdown: Arc<AtomicBool>,
    /// Sender half of the ready signal, fired when `start()` is called.
    ready_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    /// Receiver half of the ready signal, taken by the test rig before awaiting.
    ready_rx: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl TestChannel {
    /// Create a new TestChannel with the default user ID "test-user".
    pub fn new() -> Self {
        Self::with_user_id("test-user")
    }

    /// Create a new TestChannel with a custom user ID.
    pub fn with_user_id(user_id: impl Into<String>) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let (ready_tx, ready_rx) = oneshot::channel();
        Self {
            channel_name: "test".to_string(),
            tx,
            rx: Mutex::new(Some(rx)),
            responses: Arc::new(StdMutex::new(Vec::new())),
            status_events: Arc::new(StdMutex::new(Vec::new())),
            delivery_notify: Arc::new(Notify::new()),
            deliveries: Arc::new(StdMutex::new(Vec::new())),
            lifecycle: Arc::new(std::sync::Mutex::new(Vec::new())),
            tool_start_times: Arc::new(Mutex::new(HashMap::new())),
            tool_timings: Arc::new(StdMutex::new(Vec::new())),
            user_id: user_id.into(),
            shutdown: Arc::new(AtomicBool::new(false)),
            ready_tx: Arc::new(Mutex::new(Some(ready_tx))),
            ready_rx: Arc::new(Mutex::new(Some(ready_rx))),
        }
    }

    /// Override the channel name (default: "test").
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.channel_name = name.into();
        self
    }

    /// Signal the channel (and any listening agent) to shut down.
    pub fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// Take the ready signal receiver. Returns `None` if already taken.
    ///
    /// The receiver resolves when the agent calls `start()` on this channel,
    /// providing a race-free alternative to sleep-based startup waits.
    pub async fn take_ready_rx(&self) -> Option<oneshot::Receiver<()>> {
        self.ready_rx.lock().await.take()
    }

    /// Inject a user message into the channel stream.
    pub async fn send_message(&self, content: &str) {
        let msg = IncomingMessage::new(&self.channel_name, &self.user_id, content);
        self.tx.send(msg).await.expect("TestChannel tx closed");
    }

    /// Inject a raw `IncomingMessage` (for tests that need attachments, etc.).
    pub async fn send_incoming(&self, msg: IncomingMessage) {
        self.tx.send(msg).await.expect("TestChannel tx closed");
    }

    /// Inject a user message with a specific thread ID.
    pub async fn send_message_in_thread(&self, content: &str, thread_id: &str) {
        let msg =
            IncomingMessage::new(&self.channel_name, &self.user_id, content).with_thread(thread_id);
        self.tx.send(msg).await.expect("TestChannel tx closed");
    }

    /// Return a snapshot of all captured responses.
    ///
    /// Sync, so it works in assert expressions and closures. The guarded push is
    /// a single allocation-free move under the lock, so the snapshot only spins
    /// for a few instructions of another thread's push.
    pub fn captured_responses(&self) -> Vec<OutgoingResponse> {
        read_lock!(self.responses).clone()
    }

    /// Wait until at least `n` responses have been captured, or `timeout` elapses.
    ///
    /// Returns whatever responses have been collected when the condition is met
    /// or the timeout expires. Wakes on delivery, so the wait itself does not
    /// add polling load to a busy runner.
    pub async fn wait_for_responses(&self, n: usize, timeout: Duration) -> Vec<OutgoingResponse> {
        self.wait_for_delivery(timeout, |responses, _| responses.len() >= n)
            .await;
        self.captured_responses()
    }

    /// Wait until `ready` accepts the captured deliveries, or `timeout` elapses.
    ///
    /// Wakes on every response and status delivery instead of polling, so a
    /// loaded runner is not polled by the test itself. Returns whether `ready`
    /// was satisfied before the deadline.
    pub async fn wait_for_delivery<F>(&self, timeout: Duration, mut ready: F) -> bool
    where
        F: FnMut(&[OutgoingResponse], &[StatusUpdate]) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register before checking, so a delivery that lands between the
            // check and the select still wakes this waiter.
            let notified = self.delivery_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let responses = read_lock!(self.responses);
                let statuses = read_lock!(self.status_events);
                if ready(&responses, &statuses) {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(deadline) => return false,
            }
        }
    }

    /// Return a snapshot of all captured status events.
    ///
    /// Sync, so it works in assert expressions and closures; see
    /// [`TestChannel::captured_responses`].
    pub fn captured_status_events(&self) -> Vec<StatusUpdate> {
        read_lock!(self.status_events).clone()
    }

    /// Return a snapshot of status and response deliveries in call order.
    pub fn captured_deliveries(&self) -> Vec<CapturedDelivery> {
        read_lock!(self.deliveries).clone()
    }

    /// Return `(message id, event)` for every lifecycle event captured so far.
    pub fn captured_lifecycle(&self) -> Vec<(Uuid, MessageLifecycle)> {
        self.captured_lifecycle_records()
            .into_iter()
            .map(|record| (record.message_id, record.event))
            .collect()
    }

    /// Return every lifecycle event captured so far, with its delivery position.
    pub fn captured_lifecycle_records(&self) -> Vec<LifecycleRecord> {
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Wait until at least `n` lifecycle events have been captured, or `timeout` elapses.
    ///
    /// The agent reports `Finished` after the reply was handed to `respond()`, so a test
    /// that waited for a response may still have to wait briefly for the finish.
    pub async fn wait_for_lifecycle(
        &self,
        n: usize,
        timeout: Duration,
    ) -> Vec<(Uuid, MessageLifecycle)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut interval = Duration::from_millis(20);
        let max_interval = Duration::from_millis(200);
        loop {
            let ready = self
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len()
                >= n;
            if ready || tokio::time::Instant::now() >= deadline {
                return self.captured_lifecycle();
            }
            tokio::time::sleep(interval).await;
            interval = (interval * 2).min(max_interval);
        }
    }

    /// Return the names of all `ToolStarted` events captured so far.
    pub fn tool_calls_started(&self) -> Vec<String> {
        self.captured_status_events()
            .iter()
            .filter_map(|s| match s {
                StatusUpdate::ToolStarted { name } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Return `(name, success)` for all `ToolCompleted` events captured so far.
    pub fn tool_calls_completed(&self) -> Vec<(String, bool)> {
        self.captured_status_events()
            .iter()
            .filter_map(|s| match s {
                StatusUpdate::ToolCompleted { name, success, .. } => Some((name.clone(), *success)),
                _ => None,
            })
            .collect()
    }

    /// Return `(name, preview)` for all `ToolResult` events captured so far.
    pub fn tool_results(&self) -> Vec<(String, String)> {
        self.captured_status_events()
            .iter()
            .filter_map(|s| match s {
                StatusUpdate::ToolResult { name, preview } => Some((name.clone(), preview.clone())),
                _ => None,
            })
            .collect()
    }

    /// Return `(name, duration_ms)` for all completed tools with timing data.
    ///
    /// Sync, so it works in assert expressions and closures; see
    /// [`TestChannel::captured_responses`].
    pub fn tool_timings(&self) -> Vec<(String, u64)> {
        read_lock!(self.tool_timings).clone()
    }

    /// Clear all captured responses and status events.
    pub async fn clear(&self) {
        read_lock!(self.responses).clear();
        read_lock!(self.status_events).clear();
        read_lock!(self.deliveries).clear();
        read_lock!(self.lifecycle).clear();
        self.tool_start_times.lock().await.clear();
        read_lock!(self.tool_timings).clear();
    }
}

// ---------------------------------------------------------------------------
// TestChannelHandle -- wraps Arc<TestChannel> as Box<dyn Channel>
// ---------------------------------------------------------------------------

/// A thin wrapper around `Arc<TestChannel>` that implements `Channel`.
///
/// This lets us hand a `Box<dyn Channel>` to `ChannelManager::add()` while
/// keeping an `Arc<TestChannel>` in the test rig for sending messages and
/// reading captures. The `name_override` allows different test harnesses
/// to present the channel under different names (e.g. "gateway" vs "test").
pub struct TestChannelHandle {
    inner: Arc<TestChannel>,
    name: String,
}

impl TestChannelHandle {
    /// Create a handle that delegates `name()` to the inner `TestChannel`.
    pub fn new(inner: Arc<TestChannel>) -> Self {
        Self {
            name: inner.name().to_string(),
            inner,
        }
    }

    /// Create a handle with a custom channel name.
    pub fn with_name(inner: Arc<TestChannel>, name: impl Into<String>) -> Self {
        Self {
            inner,
            name: name.into(),
        }
    }
}

#[async_trait]
impl Channel for TestChannelHandle {
    fn name(&self) -> &str {
        &self.name
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        self.inner.start().await
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.inner.respond(msg, response).await
    }

    async fn send_status(
        &self,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        self.inner.send_status(status, metadata).await
    }

    async fn message_lifecycle(&self, msg: &IncomingMessage, event: MessageLifecycle) {
        self.inner.message_lifecycle(msg, event).await;
    }

    async fn broadcast(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.inner.broadcast(user_id, response).await
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        self.inner.health_check().await
    }

    fn conversation_context(&self, metadata: &serde_json::Value) -> HashMap<String, String> {
        self.inner.conversation_context(metadata)
    }
}

// ---------------------------------------------------------------------------
// Channel trait implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl Channel for TestChannel {
    fn name(&self) -> &str {
        &self.channel_name
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        let rx = self
            .rx
            .lock()
            .await
            .take()
            .ok_or_else(|| ChannelError::StartupFailed {
                name: self.channel_name.clone(),
                reason: "start() already called".to_string(),
            })?;

        let stream = ReceiverStream::new(rx).boxed();

        // Signal that the channel has started and the agent is ready.
        if let Some(tx) = self.ready_tx.lock().await.take() {
            let _ = tx.send(());
        }

        Ok(stream)
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        read_lock!(self.deliveries).push(CapturedDelivery::Response {
            message: Box::new(msg.clone()),
            response: response.clone(),
        });
        read_lock!(self.responses).push(response);
        self.delivery_notify.notify_waiters();
        Ok(())
    }

    async fn send_status(
        &self,
        status: StatusUpdate,
        _metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        read_lock!(self.deliveries).push(CapturedDelivery::Status(status.clone()));
        // Capture timing before pushing to events.
        match &status {
            StatusUpdate::ToolStarted { name } => {
                self.tool_start_times
                    .lock()
                    .await
                    .entry(name.clone())
                    .or_default()
                    .push(Instant::now());
            }
            StatusUpdate::ToolCompleted { name, .. } => {
                if let Some(starts) = self.tool_start_times.lock().await.get_mut(name)
                    && let Some(start) = starts.pop()
                {
                    read_lock!(self.tool_timings)
                        .push((name.clone(), start.elapsed().as_millis() as u64));
                }
            }
            _ => {}
        }
        read_lock!(self.status_events).push(status);
        self.delivery_notify.notify_waiters();
        Ok(())
    }

    async fn message_lifecycle(&self, msg: &IncomingMessage, event: MessageLifecycle) {
        // Record while still holding the deliveries lock, so the position is exact even if
        // a delivery for another message races with this event.
        let deliveries = read_lock!(self.deliveries);
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LifecycleRecord {
                message_id: msg.id,
                event,
                deliveries_before: deliveries.len(),
            });
    }

    async fn broadcast(
        &self,
        _user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        read_lock!(self.responses).push(response);
        self.delivery_notify.notify_waiters();
        Ok(())
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        Ok(())
    }

    fn conversation_context(&self, _metadata: &serde_json::Value) -> HashMap<String, String> {
        HashMap::new()
    }
}
