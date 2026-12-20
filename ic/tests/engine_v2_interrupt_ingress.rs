mod support;

use std::future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rust_decimal::Decimal;
use tokio::sync::Notify;
use uuid::Uuid;

use lunarwing::channels::{IncomingMessage, OutgoingResponse};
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

/// How long a barrier that must *not* fire is watched.
///
/// The only waits that keep a short bound are the two negative assertions:
/// "no later provider call while a same-thread follow-up is queued" and "no
/// leaked reply after the detached handler finishes". They cannot be made
/// event-driven, because the thing being asserted is the absence of an event.
/// A loaded runner makes the *negative* direction safe (a stall cannot fake an
/// early start), so these are deliberately generous; what they cost is only the
/// wall-clock time of the test, never a red pipeline.
const QUIET_WINDOW: Duration = Duration::from_secs(5);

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

/// Await a `Notify` barrier that the system is expected to reach.
///
/// The wait is bounded only by [`BARRIER_BOUND`], so a slow runner extends the
/// wait instead of failing the assertion the way a fixed per-step margin did
/// (WI#1151). A timeout here means the system is genuinely stuck, not slow.
async fn await_barrier(notify: &Notify, what: &str) {
    tokio::time::timeout(BARRIER_BOUND, notify.notified())
        .await
        .unwrap_or_else(|_| panic!("{what} did not start within {BARRIER_BOUND:?}"));
}

/// Hard ceiling on a re-armed drain wait, so a pathological case cannot hang a lane.
///
/// The per-delivery bound below only catches a *stall*; a drain that keeps
/// delivering the wrong thing forever would re-arm indefinitely. This ceiling is
/// far above any measured drain (job 268914's slowest sibling took 508 s for the
/// whole binary) and is only ever reached by a genuine defect.
const DRAIN_TOTAL_CEILING: Duration = Duration::from_secs(600);

/// Wait for a long serial drain, re-arming the bound on every delivered response.
///
/// [`await_responses`] applies [`BARRIER_BOUND`] to the *whole* wait, so a drain
/// of N deferred messages has to fit inside it. That is a throughput budget, not
/// the stall guard the bound is documented to be: the deferred queue holds
/// non-`UserInput` submissions, which get no parallel key, so
/// `MessageScheduler::next_ready` hands them out one at a time behind
/// `exclusive_active`, and each one is a full supervised task doing a
/// libSQL-backed `handle_clear`. Under runner load that serial drain legitimately
/// takes longer than any fixed bound while still making steady progress, which
/// turns a slow runner into a red pipeline (WI#1239, jobs 268914 and 270408).
///
/// This waits for one *more* response at a time, so [`BARRIER_BOUND`] measures
/// the gap between two deliveries — a genuine stall — instead of the total drain
/// time. The count itself is still asserted by the caller, so nothing is
/// weakened: only the wait stops assuming a drain rate.
async fn await_drain_progressing(rig: &support::test_rig::TestRig, expected: usize, what: &str) {
    let ceiling = tokio::time::Instant::now() + DRAIN_TOTAL_CEILING;
    let mut seen = rig.captured_responses().len();
    while seen < expected {
        let progressed = rig
            .wait_for_delivery(BARRIER_BOUND, |responses, _| responses.len() >= seen + 1)
            .await;
        assert!(
            progressed,
            "{what}: stalled at {seen}/{expected} responses, no new delivery within {BARRIER_BOUND:?}"
        );
        seen = rig.captured_responses().len();
        assert!(
            tokio::time::Instant::now() < ceiling,
            "{what}: only {seen}/{expected} responses after {DRAIN_TOTAL_CEILING:?}"
        );
    }
}

/// Wait for at least `n` responses, failing if they never arrive.
///
/// `TestRig::wait_for_responses` returns whatever has been captured when its
/// bound elapses, so the caller cannot tell "arrived" from "gave up". Every
/// assertion here indexes or counts that slice, so a short bound turns a slow
/// runner into a misleading panic (or, worse, a silent pass). This asserts the
/// barrier was actually reached.
async fn await_responses(rig: &support::test_rig::TestRig, n: usize) -> Vec<OutgoingResponse> {
    let delivered = rig
        .wait_for_delivery(BARRIER_BOUND, |responses, _| responses.len() >= n)
        .await;
    assert!(
        delivered,
        "expected {n} response(s) within {BARRIER_BOUND:?}, captured {}",
        rig.captured_responses().len()
    );
    rig.captured_responses()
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
    await_barrier(&pending.started, "LLM acquisition").await;

    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;
    let responses = await_responses(&rig, 1).await;

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].content, "Interrupted.");
    wait_until(BARRIER_BOUND, || async {
        dropped.load(Ordering::SeqCst) != 0
    })
    .await;
    // The drop barrier above is the real synchronisation; this settle window
    // only exists so a leaked second reply would be visible in the count below.
    tokio::time::sleep(QUIET_WINDOW).await;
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
    await_barrier(&pending.started, "LLM acquisition").await;

    rig.shutdown_and_wait().await;
    wait_until(BARRIER_BOUND, || async {
        dropped.load(Ordering::SeqCst) != 0
    })
    .await;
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
    await_barrier(&provider.first_started, "first provider call").await;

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
    let responses = await_responses(&rig, 1).await;
    assert_eq!(responses[0].content, "Interrupted.");

    // Release user one's turn; it completes normally.
    provider.release_first.notify_one();
    let responses = await_responses(&rig, 2).await;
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
    await_barrier(&provider.first_started, "first provider call").await;
    rig.send_incoming(gateway_message(thread_id, "second"))
        .await;
    assert!(
        tokio::time::timeout(QUIET_WINDOW, provider.later_started.notified())
            .await
            .is_err(),
        "same-thread follow-up must remain queued"
    );
    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;

    await_barrier(&provider.later_started, "deferred ordinary message").await;
    let at_second_start = rig.captured_responses();
    assert_eq!(
        at_second_start
            .iter()
            .map(|response| response.content.as_str())
            .collect::<Vec<_>>(),
        vec!["Interrupted."]
    );

    let responses = await_responses(&rig, 2).await;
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
    await_barrier(&provider.first_started, "first provider call").await;
    rig.send_incoming(gateway_message(second_thread_id, "second"))
        .await;

    await_barrier(&provider.later_started, "independent gateway thread").await;
    let responses = await_responses(&rig, 1).await;
    assert_eq!(responses[0].content, "response-1");
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    rig.send_incoming(gateway_message(first_thread_id, "/interrupt"))
        .await;
    let responses = await_responses(&rig, 2).await;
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
    await_barrier(&pending.started, "active provider call").await;
    rig.send_incoming(gateway_message(unmatched_thread_id, "/interrupt"))
        .await;

    let responses = await_responses(&rig, 1).await;
    assert_eq!(
        responses[0].content,
        "Error: Invalid or unauthorized thread ID."
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    rig.send_incoming(gateway_message(active_thread_id, "/interrupt"))
        .await;
    let responses = await_responses(&rig, 2).await;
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
    await_barrier(&provider.first_started, "active provider call").await;
    // No bound on the flood itself: it is pure local channel writes and the
    // dispatcher drains them at whatever rate the runner allows. The busy
    // response below is the barrier that proves the dispatcher kept up.
    for _ in 0..255 {
        rig.send_incoming(gateway_message(thread_id, "/clear"))
            .await;
    }
    rig.send_incoming(gateway_message(thread_id, "drain sentinel"))
        .await;
    rig.send_incoming(gateway_message(thread_id, "/clear"))
        .await;

    let responses = await_responses(&rig, 1).await;
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].content,
        "Agent is busy and its deferred message queue is full. Try again after the active turn finishes."
    );

    rig.send_incoming(gateway_message(thread_id, "/interrupt"))
        .await;
    let responses = await_responses(&rig, 2).await;
    assert_eq!(responses[1].content, "Interrupted.");

    // The sentinel is the last deferred message, and is delivered before its
    // provider call runs. Waiting for its reply is a FIFO barrier: every
    // earlier clear has responded, however long the loaded runner needed to
    // drain. No fixed sleep or drain deadline; the bound only covers a stuck
    // dispatcher.
    //
    // The drain is serial (see `await_drain_progressing`), so the bound is
    // re-armed per delivery rather than covering all 258 at once.
    await_drain_progressing(&rig, 258, "the sentinel and every deferred clear").await;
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
    // the first soft-times out, so its call budget has to survive a loaded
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
    await_barrier(&provider.first_started, "first provider call").await;
    rig.send_incoming(gateway_message_for_user(
        "other-user",
        Uuid::new_v4(),
        "second",
    ))
    .await;

    // This wait spans the first turn's soft timeout plus the queued second
    // turn, so it is a stall guard over two turns rather than one deadline.
    let responses = await_responses(&rig, 2).await;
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
    tokio::time::sleep(QUIET_WINDOW).await;
    assert_eq!(
        rig.captured_responses().len(),
        2,
        "the released original handler must stay suppressed, not deliver a third reply"
    );

    rig.shutdown_and_wait().await;
    env.cleanup().await;
}
