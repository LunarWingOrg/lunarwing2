//! Total turn-budget timeout for LLM providers.
//!
//! Wraps any [`LlmProvider`] so a single logical call — *including* all internal
//! retries, backoff, and failover — can never exceed `budget`.
//!
//! Without this cap, a hung backend lets [`crate::llm::retry::RetryProvider`]
//! stack `max_retries + 1` attempts of `request_timeout_secs` each (e.g.
//! 4 × 120s ≈ 487s) can consume most of the agent's 630s `handle_message`
//! turn budget.
//! The agent then *hard-kills* the turn and clears its pending queue, silently
//! dropping the user's queued follow-up. By failing *gracefully* with a
//! retryable [`LlmError`] before the turn budget is hit, the turn instead
//! completes normally (with an error response) and its pending messages are
//! drained rather than discarded.
//!
//! Placed near the *outside* of the provider chain (after retry/failover) so the
//! budget bounds the whole operation, not a single attempt.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use rust_decimal::Decimal;

use crate::llm::error::LlmError;
use crate::llm::provider::{
    CompletionRequest, CompletionResponse, LlmProvider, LlmStream, LlmStreamChunk, ModelMetadata,
    ToolCompletionRequest, ToolCompletionResponse,
};

/// Bounds each `complete` / `complete_with_tools` call (with all of its internal
/// retries) by a total wall-clock `budget`. On elapse it returns a retryable
/// `LlmError::RequestFailed` instead of letting the call run away.
pub struct TimeoutProvider {
    inner: Arc<dyn LlmProvider>,
    budget: Duration,
}

impl TimeoutProvider {
    pub fn new(inner: Arc<dyn LlmProvider>, budget: Duration) -> Self {
        Self { inner, budget }
    }

    fn elapsed_error(&self) -> LlmError {
        LlmError::RequestFailed {
            provider: self.inner.model_name().to_string(),
            reason: format!(
                "LLM call exceeded the {}s turn budget (backend hung or retries stacked); \
                 failed gracefully so the turn can recover",
                self.budget.as_secs()
            ),
        }
    }

    fn deadline_stream<'a>(
        &'a self,
        inner: LlmStream<'a>,
        deadline: tokio::time::Instant,
    ) -> LlmStream<'a> {
        futures::stream::unfold((inner, false), move |(mut inner, finished)| async move {
            if finished {
                return None;
            }

            match tokio::time::timeout_at(deadline, inner.next()).await {
                Ok(Some(item)) => {
                    let terminal = matches!(&item, Ok(LlmStreamChunk::Done { .. }) | Err(_));
                    Some((item, (inner, terminal)))
                }
                Ok(None) => None,
                Err(_) => Some((Err(self.elapsed_error()), (inner, true))),
            }
        })
        .boxed()
    }
}

#[async_trait]
impl LlmProvider for TimeoutProvider {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn cost_per_token(&self) -> (Decimal, Decimal) {
        self.inner.cost_per_token()
    }

    fn cache_write_multiplier(&self) -> Decimal {
        self.inner.cache_write_multiplier()
    }

    fn cache_read_discount(&self) -> Decimal {
        self.inner.cache_read_discount()
    }

    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        match tokio::time::timeout(self.budget, self.inner.complete(request)).await {
            Ok(result) => result,
            Err(_elapsed) => {
                tracing::warn!(
                    provider = self.inner.model_name(),
                    budget_secs = self.budget.as_secs(),
                    "LLM complete() exceeded turn budget — failing gracefully"
                );
                Err(self.elapsed_error())
            }
        }
    }

    async fn complete_stream(&self, request: CompletionRequest) -> Result<LlmStream<'_>, LlmError> {
        let deadline = tokio::time::Instant::now() + self.budget;
        match tokio::time::timeout_at(deadline, self.inner.complete_stream(request)).await {
            Ok(Ok(stream)) => Ok(self.deadline_stream(stream, deadline)),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                tracing::warn!(
                    provider = self.inner.model_name(),
                    budget_secs = self.budget.as_secs(),
                    "LLM complete_stream() exceeded turn budget - failing gracefully"
                );
                Err(self.elapsed_error())
            }
        }
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, LlmError> {
        match tokio::time::timeout(self.budget, self.inner.complete_with_tools(request)).await {
            Ok(result) => result,
            Err(_elapsed) => {
                tracing::warn!(
                    provider = self.inner.model_name(),
                    budget_secs = self.budget.as_secs(),
                    "LLM complete_with_tools() exceeded turn budget — failing gracefully"
                );
                Err(self.elapsed_error())
            }
        }
    }

    async fn complete_with_tools_stream(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<LlmStream<'_>, LlmError> {
        let deadline = tokio::time::Instant::now() + self.budget;
        match tokio::time::timeout_at(deadline, self.inner.complete_with_tools_stream(request))
            .await
        {
            Ok(Ok(stream)) => Ok(self.deadline_stream(stream, deadline)),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                tracing::warn!(
                    provider = self.inner.model_name(),
                    budget_secs = self.budget.as_secs(),
                    "LLM complete_with_tools_stream() exceeded turn budget - failing gracefully"
                );
                Err(self.elapsed_error())
            }
        }
    }

    async fn list_models(&self) -> Result<Vec<String>, LlmError> {
        self.inner.list_models().await
    }

    async fn model_metadata(&self) -> Result<ModelMetadata, LlmError> {
        self.inner.model_metadata().await
    }

    fn effective_model_name(&self, requested_model: Option<&str>) -> String {
        self.inner.effective_model_name(requested_model)
    }

    fn cache_key_model_name(&self, requested_model: Option<&str>) -> Option<String> {
        self.inner.cache_key_model_name(requested_model)
    }

    fn active_model_name(&self) -> String {
        self.inner.active_model_name()
    }

    fn set_model(&self, model: &str) -> Result<(), LlmError> {
        self.inner.set_model(model)
    }

    fn calculate_cost(&self, input_tokens: u32, output_tokens: u32) -> Decimal {
        self.inner.calculate_cost(input_tokens, output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::StreamExt;

    use crate::llm::provider::{FinishReason, LlmStream, LlmStreamChunk};
    use crate::llm::retry::is_retryable;
    use crate::testing::StubLlm;
    use crate::testing::fault_injection::{FaultAction, FaultInjector};

    struct TimedStreamingProvider {
        first_delay: Duration,
        terminal_delay: Duration,
    }

    impl TimedStreamingProvider {
        fn new(first_delay: Duration, terminal_delay: Duration) -> Self {
            Self {
                first_delay,
                terminal_delay,
            }
        }

        fn timed_stream(&self, first: LlmStreamChunk, finish_reason: &str) -> LlmStream<'static> {
            let first_delay = self.first_delay;
            let terminal_delay = self.terminal_delay;
            let finish_reason = finish_reason.to_string();
            let first = futures::stream::once(async move {
                tokio::time::sleep(first_delay).await;
                Ok(first)
            });
            let terminal = futures::stream::once(async move {
                tokio::time::sleep(terminal_delay).await;
                Ok(LlmStreamChunk::Done {
                    usage: None,
                    finish_reason,
                })
            });
            first.chain(terminal).boxed()
        }
    }

    #[async_trait]
    impl LlmProvider for TimedStreamingProvider {
        fn model_name(&self) -> &str {
            "timed"
        }

        fn cost_per_token(&self) -> (Decimal, Decimal) {
            (Decimal::ZERO, Decimal::ZERO)
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: "blocking response".to_string(),
                reasoning: None,
                input_tokens: 1,
                output_tokens: 1,
                reasoning_tokens: 0,
                finish_reason: FinishReason::Stop,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            })
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
        ) -> Result<LlmStream<'_>, LlmError> {
            Ok(self.timed_stream(LlmStreamChunk::TextDelta("visible".to_string()), "stop"))
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, LlmError> {
            Ok(ToolCompletionResponse {
                content: None,
                tool_calls: Vec::new(),
                reasoning: None,
                input_tokens: 1,
                output_tokens: 1,
                reasoning_tokens: 0,
                finish_reason: FinishReason::ToolUse,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            })
        }

        async fn complete_with_tools_stream(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<LlmStream<'_>, LlmError> {
            Ok(self.timed_stream(
                LlmStreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".to_string()),
                    name: Some("search".to_string()),
                    args_delta: "{}".to_string(),
                },
                "tool_calls",
            ))
        }
    }

    fn make_request() -> CompletionRequest {
        CompletionRequest::new(vec![crate::llm::ChatMessage::user("hello")])
    }

    fn make_tool_request() -> ToolCompletionRequest {
        ToolCompletionRequest::new(vec![crate::llm::ChatMessage::user("hello")], vec![])
    }

    #[tokio::test(start_paused = true)]
    async fn complete_stream_times_out_before_first_chunk() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(100),
            Duration::ZERO,
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(20));

        let chunks = timeout
            .complete_stream(make_request())
            .await
            .expect("stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await;

        assert_eq!(chunks.len(), 1);
        assert!(matches!(
            chunks.first(),
            Some(Err(LlmError::RequestFailed { reason, .. })) if reason.contains("turn budget")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn complete_stream_times_out_after_visible_chunk() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(5),
            Duration::from_millis(100),
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(20));

        let chunks = timeout
            .complete_stream(make_request())
            .await
            .expect("stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await;

        assert_eq!(chunks.len(), 2);
        assert!(matches!(
            &chunks[0],
            Ok(LlmStreamChunk::TextDelta(text)) if text == "visible"
        ));
        assert!(matches!(
            &chunks[1],
            Err(LlmError::RequestFailed { reason, .. }) if reason.contains("turn budget")
        ));
        assert!(
            !chunks
                .iter()
                .any(|chunk| matches!(chunk, Ok(LlmStreamChunk::Done { .. })))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn complete_stream_finishes_within_total_budget() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(5),
            Duration::from_millis(5),
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(100));

        let chunks = timeout
            .complete_stream(make_request())
            .await
            .expect("stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("stream should finish within budget");

        assert_eq!(
            chunks,
            vec![
                LlmStreamChunk::TextDelta("visible".to_string()),
                LlmStreamChunk::Done {
                    usage: None,
                    finish_reason: "stop".to_string(),
                },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tool_stream_uses_same_total_budget() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(5),
            Duration::from_millis(100),
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(20));

        let chunks = timeout
            .complete_with_tools_stream(make_tool_request())
            .await
            .expect("tool stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await;

        assert_eq!(chunks.len(), 2);
        assert!(matches!(
            &chunks[0],
            Ok(LlmStreamChunk::ToolCallDelta { index: 0, .. })
        ));
        assert!(matches!(
            &chunks[1],
            Err(LlmError::RequestFailed { reason, .. }) if reason.contains("turn budget")
        ));
    }

    /// Both delays fit inside the budget on their own, but together they
    /// overrun it, so a deadline shared across the whole stream must fire
    /// after the first delta. A provider that restarted the budget for every
    /// item would return `Done` instead and fail this assertion.
    #[tokio::test(start_paused = true)]
    async fn tool_stream_shares_budget_across_items_that_each_fit() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(12),
            Duration::from_millis(12),
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(20));

        let chunks = timeout
            .complete_with_tools_stream(make_tool_request())
            .await
            .expect("tool stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await;

        assert_eq!(chunks.len(), 2);
        assert!(matches!(
            &chunks[0],
            Ok(LlmStreamChunk::ToolCallDelta { index: 0, .. })
        ));
        assert!(matches!(
            &chunks[1],
            Err(LlmError::RequestFailed { reason, .. }) if reason.contains("turn budget")
        ));
        assert!(
            !chunks
                .iter()
                .any(|chunk| matches!(chunk, Ok(LlmStreamChunk::Done { .. })))
        );
    }

    /// Control for [`tool_stream_shares_budget_across_items_that_each_fit`]:
    /// the same 12 ms + 12 ms stream with a budget that covers the sum must
    /// finish with `Done`, so the assertion above cannot pass by accident.
    #[tokio::test(start_paused = true)]
    async fn tool_stream_finishes_when_sum_of_delays_fits_budget() {
        let provider = Arc::new(TimedStreamingProvider::new(
            Duration::from_millis(12),
            Duration::from_millis(12),
        ));
        let timeout = TimeoutProvider::new(provider, Duration::from_millis(50));

        let chunks = timeout
            .complete_with_tools_stream(make_tool_request())
            .await
            .expect("tool stream acquisition should succeed")
            .collect::<Vec<_>>()
            .await;

        assert_eq!(chunks.len(), 2);
        assert!(matches!(
            &chunks[0],
            Ok(LlmStreamChunk::ToolCallDelta { index: 0, .. })
        ));
        assert!(matches!(
            &chunks[1],
            Ok(LlmStreamChunk::Done { finish_reason, .. }) if finish_reason == "tool_calls"
        ));
    }

    /// Negative control: a provider that restarts the budget for every item
    /// returns `Done` on the 12 ms + 12 ms / 20 ms stream. This proves the
    /// shared-budget test distinguishes a per-item timer reset from a shared
    /// deadline; it never exercises production code.
    #[tokio::test(start_paused = true)]
    async fn per_item_budget_reset_control_would_pass_each_item() {
        const BUDGET: Duration = Duration::from_millis(20);

        let chunks = per_item_budget_stream(
            TimedStreamingProvider::new(Duration::from_millis(12), Duration::from_millis(12))
                .timed_stream(tool_call_delta(), "tool_calls"),
            BUDGET,
        )
        .collect::<Vec<_>>()
        .await;

        assert_eq!(chunks.len(), 2);
        assert!(matches!(
            &chunks[0],
            Ok(LlmStreamChunk::ToolCallDelta { index: 0, .. })
        ));
        assert!(matches!(&chunks[1], Ok(LlmStreamChunk::Done { .. })));
    }

    fn tool_call_delta() -> LlmStreamChunk {
        LlmStreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_1".to_string()),
            name: Some("search".to_string()),
            args_delta: "{}".to_string(),
        }
    }

    /// Stand-in for a broken `TimeoutProvider` that gives every item its own
    /// fresh `budget` instead of one absolute deadline.
    fn per_item_budget_stream(inner: LlmStream<'static>, budget: Duration) -> LlmStream<'static> {
        futures::stream::unfold(inner, move |mut inner| async move {
            match tokio::time::timeout(budget, inner.next()).await {
                Ok(Some(item)) => Some((item, inner)),
                Ok(None) => None,
                Err(_) => Some((
                    Err(LlmError::RequestFailed {
                        provider: "timed".to_string(),
                        reason: "per-item budget elapsed".to_string(),
                    }),
                    inner,
                )),
            }
        })
        .boxed()
    }

    /// A provider that hangs longer than the budget must be aborted with a
    /// graceful, retryable error rather than running to completion.
    #[tokio::test]
    async fn complete_times_out_when_provider_hangs() {
        let slow = Arc::new(StubLlm::new("ok").with_fault_injector(Arc::new(
            FaultInjector::sequence([FaultAction::Delay(Duration::from_secs(30))]),
        )));
        let tp = TimeoutProvider::new(slow, Duration::from_millis(50));

        let started = std::time::Instant::now();
        let err = tp.complete(make_request()).await.unwrap_err();

        // It must have aborted near the budget, not waited the full 30s.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout did not abort the hung call"
        );
        match err {
            LlmError::RequestFailed { ref reason, .. } => {
                assert!(
                    reason.contains("turn budget"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected RequestFailed, got: {other:?}"),
        }
        // The error must be retryable so upstream handling treats it as transient.
        assert!(is_retryable(&err));
    }

    #[tokio::test]
    async fn complete_with_tools_times_out_when_provider_hangs() {
        let slow = Arc::new(StubLlm::new("ok").with_fault_injector(Arc::new(
            FaultInjector::sequence([FaultAction::Delay(Duration::from_secs(30))]),
        )));
        let tp = TimeoutProvider::new(slow, Duration::from_millis(50));

        let err = tp
            .complete_with_tools(make_tool_request())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::RequestFailed { .. }));
    }

    /// A fast provider must pass straight through, well within the budget.
    #[tokio::test]
    async fn fast_call_passes_through() {
        let fast = Arc::new(StubLlm::new("hi"));
        let tp = TimeoutProvider::new(fast, Duration::from_secs(5));

        assert!(tp.complete(make_request()).await.is_ok());
        assert!(tp.complete_with_tools(make_tool_request()).await.is_ok());
    }

    /// Delegated metadata methods must pass through to the inner provider.
    #[tokio::test]
    async fn delegates_model_name() {
        let inner = Arc::new(StubLlm::new("ok").with_model_name("inner-model"));
        let tp = TimeoutProvider::new(inner, Duration::from_secs(1));
        assert_eq!(tp.model_name(), "inner-model");
    }
}
