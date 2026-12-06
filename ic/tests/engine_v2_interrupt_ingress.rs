mod support;

use std::future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rust_decimal::Decimal;
use tokio::sync::Notify;
use uuid::Uuid;

use lunarwing::channels::IncomingMessage;
use lunarwing::error::LlmError;
use lunarwing::llm::{
    CompletionRequest, CompletionResponse, FinishReason, LlmProvider, ToolCompletionRequest,
    ToolCompletionResponse,
};

use support::engine_v2_env::{ENGINE_V2_ENV_LOCK, EngineV2EnvGuard};
use support::test_rig::TestRigBuilder;

struct DropProbe(Arc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct PendingLlm {
    started: Notify,
    dropped: Arc<AtomicUsize>,
}

struct FirstPendingThenReplyLlm {
    calls: AtomicUsize,
    first_started: Notify,
    later_started: Notify,
    release_first: Notify,
    first_dropped: Arc<AtomicUsize>,
}

impl FirstPendingThenReplyLlm {
    fn new(first_dropped: Arc<AtomicUsize>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            first_started: Notify::new(),
            later_started: Notify::new(),
            release_first: Notify::new(),
            first_dropped,
        }
    }

    async fn next_content(&self) -> String {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let _probe = DropProbe(Arc::clone(&self.first_dropped));
            self.first_started.notify_one();
            self.release_first.notified().await;
            "late-first-response".to_string()
        } else {
            self.later_started.notify_one();
            format!("response-{call}")
        }
    }
}

#[async_trait]
impl LlmProvider for FirstPendingThenReplyLlm {
    fn model_name(&self) -> &str {
        "first-pending-then-reply"
    }

    fn cost_per_token(&self) -> (Decimal, Decimal) {
        (Decimal::ZERO, Decimal::ZERO)
    }

    async fn complete(&self, _request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        Ok(CompletionResponse {
            content: self.next_content().await,
            input_tokens: 1,
            output_tokens: 1,
            reasoning: None,
            reasoning_tokens: 0,
            finish_reason: FinishReason::Stop,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, LlmError> {
        Ok(ToolCompletionResponse {
            content: Some(self.next_content().await),
            tool_calls: Vec::new(),
            input_tokens: 1,
            output_tokens: 1,
            reasoning: None,
            reasoning_tokens: 0,
            finish_reason: FinishReason::Stop,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
        })
    }
}

impl PendingLlm {
    fn new(dropped: Arc<AtomicUsize>) -> Self {
        Self {
            started: Notify::new(),
            dropped,
        }
    }

    async fn wait_forever<T>(&self) -> T {
        let _probe = DropProbe(Arc::clone(&self.dropped));
        self.started.notify_one();
        future::pending::<T>().await
    }
}

#[async_trait]
impl LlmProvider for PendingLlm {
    fn model_name(&self) -> &str {
        "pending-test"
    }

    fn cost_per_token(&self) -> (Decimal, Decimal) {
        (Decimal::ZERO, Decimal::ZERO)
    }

    async fn complete(&self, _request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.wait_forever().await
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, LlmError> {
        self.wait_forever().await
    }
}

fn gateway_message_for_user(user_id: &str, thread_id: Uuid, content: &str) -> IncomingMessage {
    IncomingMessage::new("gateway", user_id, content)
        .with_thread(thread_id.to_string())
        .with_metadata(serde_json::json!({
            "thread_id": thread_id,
            "user_id": user_id,
        }))
}

fn gateway_message(thread_id: Uuid, content: &str) -> IncomingMessage {
    gateway_message_for_user("test-user", thread_id, content)
}

/// Bound for an event-driven barrier wait: the barrier itself wakes the test, so
/// only a genuinely stuck dispatcher/watcher spends this. A loaded runner stalls
/// a little between events but never has to fit the whole turn in this window.
/// Shared runners have needed far longer than the first 10 s for the 258-message
/// drain below (WI#1067), so the bound is a stall guard, not a throughput budget.
const BARRIER_BOUND: Duration = Duration::from_secs(30);

/// Poll `check` until it holds, with `bound` serving as a stuck-system guard.
///
/// Only barriers that expose no notification use this; interval polling adds no
/// per-test workload deadline, just a stall bound.
async fn wait_until<F, Fut>(bound: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + bound;
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "event barrier not reached within {bound:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn gateway_interrupt_is_dispatched_while_llm_acquisition_is_pending() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let pending = Arc::new(PendingLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = pending.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(thread_id, "produce a long response"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), pending.started.notified())
        .await
        .expect("LLM acquisition should start");

    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;
    let responses = rig.wait_for_responses(1, Duration::from_secs(2)).await;

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].content, "Interrupted.");
    tokio::time::timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("interrupt should drop the pending LLM future");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.captured_responses().len(), 1);

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn aborting_agent_task_cancels_the_active_handler() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let pending = Arc::new(PendingLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = pending.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;

    rig.send_incoming(gateway_message(Uuid::new_v4(), "stay pending"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), pending.started.notified())
        .await
        .expect("LLM acquisition should start");

    rig.shutdown_and_wait().await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("aborting the agent task should drop the active LLM future");
    env.cleanup().await;
}

#[tokio::test]
async fn interrupt_overtaking_a_queued_prompt_cancels_it_and_acknowledges() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(FirstPendingThenReplyLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = provider.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let first_thread_id = Uuid::new_v4();
    let queued_thread_id = Uuid::new_v4();

    // User one's turn starts and parks on a pending LLM call.
    rig.send_incoming(gateway_message_for_user(
        "user-one",
        first_thread_id,
        "first",
    ))
    .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .expect("first provider call should start");

    // A different user is a fairness barrier, so user two's prompt queues
    // behind the active turn instead of running.
    rig.send_incoming(gateway_message_for_user(
        "user-two",
        queued_thread_id,
        "queued prompt",
    ))
    .await;

    // The interrupt overtakes the queue. Goal #9 race: it used to answer
    // "Nothing to interrupt." and the queued prompt ran anyway. Now the
    // queued prompt is cancelled and the user gets an honest acknowledgement.
    rig.send_incoming(gateway_message_for_user(
        "user-two",
        queued_thread_id,
        "/interrupt",
    ))
    .await;
    let responses = rig.wait_for_responses(1, Duration::from_secs(2)).await;
    assert_eq!(responses[0].content, "Interrupted.");

    // Release user one's turn; it completes normally.
    provider.release_first.notify_one();
    let responses = rig.wait_for_responses(2, Duration::from_secs(2)).await;
    assert_eq!(responses[1].content, "late-first-response");

    // The cancelled prompt never reached the provider.
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn queued_same_thread_message_starts_after_interrupt_acknowledgement() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(FirstPendingThenReplyLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = provider.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(thread_id, "first")).await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .expect("first provider call should start");
    rig.send_incoming(gateway_message(thread_id, "second"))
        .await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            provider.later_started.notified()
        )
        .await
        .is_err(),
        "same-thread follow-up must remain queued"
    );
    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;

    tokio::time::timeout(Duration::from_secs(2), provider.later_started.notified())
        .await
        .expect("deferred ordinary message should start after cancellation");
    let at_second_start = rig.captured_responses();
    assert_eq!(
        at_second_start
            .iter()
            .map(|response| response.content.as_str())
            .collect::<Vec<_>>(),
        vec!["Interrupted."]
    );

    let responses = rig.wait_for_responses(2, Duration::from_secs(2)).await;
    assert_eq!(responses[1].content, "response-1");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn distinct_gateway_threads_do_not_head_of_line_block() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(FirstPendingThenReplyLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = provider.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let first_thread_id = Uuid::new_v4();
    let second_thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(first_thread_id, "first"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .expect("first provider call should start");
    rig.send_incoming(gateway_message(second_thread_id, "second"))
        .await;

    tokio::time::timeout(Duration::from_secs(2), provider.later_started.notified())
        .await
        .expect("an independent gateway thread should start without waiting for the first");
    let responses = rig.wait_for_responses(1, Duration::from_secs(2)).await;
    assert_eq!(responses[0].content, "response-1");
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    rig.send_incoming(gateway_message(first_thread_id, "/interrupt"))
        .await;
    let responses = rig.wait_for_responses(2, Duration::from_secs(2)).await;
    assert_eq!(responses[1].content, "Interrupted.");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn unmatched_scoped_interrupt_falls_back_without_stopping_the_active_engine_thread() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let pending = Arc::new(PendingLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = pending.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let active_thread_id = Uuid::new_v4();
    let unmatched_thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(active_thread_id, "active"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), pending.started.notified())
        .await
        .expect("active provider call should start");
    rig.send_incoming(gateway_message(unmatched_thread_id, "/interrupt"))
        .await;

    let responses = rig.wait_for_responses(1, Duration::from_secs(2)).await;
    assert_eq!(
        responses[0].content,
        "Error: Invalid or unauthorized thread ID."
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    rig.send_incoming(gateway_message(active_thread_id, "/interrupt"))
        .await;
    let responses = rig.wait_for_responses(2, Duration::from_secs(2)).await;
    assert_eq!(responses[1].content, "Interrupted.");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn deferred_queue_overflow_gets_one_explicit_busy_response() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(FirstPendingThenReplyLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = provider.clone();
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_llm(llm)
        .build()
        .await;
    let thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(thread_id, "active"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .expect("active provider call should start");
    tokio::time::timeout(Duration::from_secs(2), async {
        for _ in 0..255 {
            rig.send_incoming(gateway_message(thread_id, "/clear"))
                .await;
        }
        rig.send_incoming(gateway_message(thread_id, "drain sentinel"))
            .await;
        rig.send_incoming(gateway_message(thread_id, "/clear"))
            .await;
    })
    .await
    .expect("dispatcher should keep draining channel input while the turn is active");

    let responses = rig.wait_for_responses(1, Duration::from_secs(2)).await;
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].content,
        "Agent is busy and its deferred message queue is full. Try again after the active turn finishes."
    );

    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;
    let responses = rig.wait_for_responses(2, Duration::from_secs(2)).await;
    assert_eq!(responses[1].content, "Interrupted.");

    // The sentinel is the last deferred message, and is delivered before its
    // provider call runs. Waiting for its reply is a FIFO barrier: every
    // earlier clear has responded, however long the loaded runner needed to
    // drain. No fixed sleep or drain deadline; the bound only covers a stuck
    // dispatcher.
    let delivered = rig
        .wait_for_delivery(BARRIER_BOUND, |responses, _| responses.len() >= 258)
        .await;
    assert!(
        delivered,
        "the sentinel and every deferred clear should have responded"
    );
    let responses = rig.captured_responses();
    assert_eq!(responses.len(), 258);
    assert!(
        responses[2..257]
            .iter()
            .all(|response| response.content == "Conversation cleared."),
        "every deferred /clear before the sentinel must have responded"
    );
    assert_eq!(responses[257].content, "response-1");

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}

#[tokio::test]
async fn soft_timeout_detaches_and_suppresses_the_original_handler() {
    let _env_lock = ENGINE_V2_ENV_LOCK.lock().await;
    let env = EngineV2EnvGuard::enable(None);
    lunarwing::bridge::reset_engine_state().await;

    let dropped = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(FirstPendingThenReplyLlm::new(Arc::clone(&dropped)));
    let llm: Arc<dyn LlmProvider> = provider.clone();
    // The second user's turn is queued behind the first and only starts when
    // the first soft-times out, so its 2 s call budget has to survive a loaded
    // runner too. At 2 s the reply itself timed out before it was delivered
    // (WI#1067); 5 s still detaches the first handler quickly but leaves the
    // second turn enough room to answer.
    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .with_handle_message_timeout(Duration::from_secs(5))
        .with_llm(llm)
        .build()
        .await;
    let first_thread_id = Uuid::new_v4();

    rig.send_incoming(gateway_message(first_thread_id, "first"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .expect("first provider call should start");
    rig.send_incoming(gateway_message_for_user(
        "other-user",
        Uuid::new_v4(),
        "second",
    ))
    .await;

    // This wait spans the first turn's soft timeout plus the queued second
    // turn, so it is a stall guard over two turns rather than one deadline.
    let responses = rig.wait_for_responses(2, BARRIER_BOUND).await;
    assert_eq!(
        responses[0].content,
        "Sorry, your request timed out. Please try again."
    );
    assert_eq!(responses[1].content, "response-1");
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    provider.release_first.notify_one();

    // The detached original handler completes when the thread's run ends; only
    // then can the suppressed first reply reach the channel. Wait for the run to
    // stop instead of sleeping a fixed second, then give the suppressor one
    // scheduler turn so a leaked reply would be visible. The run-ending event is
    // the barrier; the extra wake is not a deadline for the turn.
    wait_until(BARRIER_BOUND, || async {
        !lunarwing::bridge::has_active_engine_thread(&gateway_message(first_thread_id, "probe"))
            .await
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        rig.captured_responses().len(),
        2,
        "the released original handler must stay suppressed, not deliver a third reply"
    );

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}
