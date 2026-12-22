//! Job worker execution via the shared `AgenticLoop`.
//!
//! Replaces `src/agent/worker.rs` with a `JobDelegate` that implements
//! `LoopDelegate`. The `Worker` struct and `WorkerDeps` remain as the
//! public API consumed by `scheduler.rs`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lunarwing_common::{DEFAULT_WORKER_ITERATIONS, MAX_WORKER_ITERATIONS};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::agent::agentic_loop::{
    AgenticLoopConfig, LoopDelegate, LoopOutcome, LoopSignal, TextAction, run_agentic_loop,
    truncate_for_preview,
};
use crate::agent::scheduler::WorkerMessage;
use crate::agent::task::TaskOutput;
use crate::channels::web::types::SseEvent;
use crate::context::{ContextManager, JobContext, JobState};
use crate::db::Database;
use crate::error::Error;
use crate::history::ActivityId;
use crate::hooks::HookRegistry;
use crate::llm::{
    ActionPlan, ChatMessage, LlmProvider, Reasoning, ReasoningContext, RespondResult, ToolCall,
    ToolSelection,
};
use crate::orchestrator::api::{job_result_status, job_result_success};
use crate::safety::SafetyLayer;
use crate::tools::execute::process_tool_result;
use crate::tools::rate_limiter::RateLimitResult;
use crate::tools::{
    ApprovalContext, ToolRegistry, autonomous_unavailable_error, prepare_tool_params, redact_params,
};

/// Whether a worker exit should record a terminal observation, and whether it
/// may train the duration model. `Stuck` and any still-active state record
/// nothing: self-repair can reschedule that job, and the recovered run must be
/// the one observation, not two.
fn terminal_run_outcome(state: JobState) -> Option<bool> {
    match state {
        JobState::Completed => Some(true),
        JobState::Failed | JobState::Cancelled => Some(false),
        _ => None,
    }
}

fn worker_iteration_limit(job_context: Option<&JobContext>) -> usize {
    job_context
        .and_then(|ctx| ctx.metadata.get("max_iterations").and_then(|v| v.as_u64()))
        .unwrap_or(u64::from(DEFAULT_WORKER_ITERATIONS))
        .clamp(1, u64::from(MAX_WORKER_ITERATIONS)) as usize
}

/// Shared dependencies for worker execution.
///
/// This bundles the dependencies that are shared across all workers,
/// reducing the number of arguments to `Worker::new`.
#[derive(Clone)]
pub struct WorkerDeps {
    pub context_manager: Arc<ContextManager>,
    pub llm: Arc<dyn LlmProvider>,
    pub safety: Arc<SafetyLayer>,
    pub tools: Arc<ToolRegistry>,
    pub store: Option<Arc<dyn Database>>,
    pub hooks: Arc<HookRegistry>,
    pub timeout: Duration,
    pub use_planning: bool,
    /// SSE manager for live job event streaming to the web gateway.
    pub sse_tx: Option<Arc<crate::channels::web::sse::SseManager>>,
    /// Approval context for tool execution. When `None`, all non-`Never` tools are
    /// blocked (legacy behavior). When `Some`, the context determines which tools
    /// are pre-approved for autonomous execution.
    pub approval_context: Option<ApprovalContext>,
    /// HTTP interceptor for trace recording/replay (propagated to JobContext).
    pub http_interceptor: Option<Arc<dyn crate::llm::recording::HttpInterceptor>>,
}

/// Worker that executes a single job.
pub struct Worker {
    job_id: Uuid,
    deps: WorkerDeps,
}

/// Map one stored job event (`event_type` + payload) onto its SSE variant.
///
/// `None` for event types the live stream does not carry. The `fallback_deliverable`
/// of a `result` event is never forwarded: it embeds the raw failure reason and the
/// last action's output preview, and the job owner reads it through the
/// ownership-checked `job_status` tool instead.
fn job_sse_event(job_id: &str, event_type: &str, data: &serde_json::Value) -> Option<SseEvent> {
    let event_id = ActivityId::from_stamped(data);
    let text = |key: &str, default: &str| {
        data.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or(default)
            .to_string()
    };
    match event_type {
        "message" => Some(SseEvent::JobMessage {
            event_id,
            job_id: job_id.to_string(),
            role: text("role", "assistant"),
            content: text("content", ""),
        }),
        "tool_use" => Some(SseEvent::JobToolUse {
            event_id,
            job_id: job_id.to_string(),
            tool_name: text("tool_name", "unknown"),
            input: data
                .get("input")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        }),
        "tool_result" => Some(SseEvent::JobToolResult {
            event_id,
            job_id: job_id.to_string(),
            tool_name: text("tool_name", "unknown"),
            output: text("output", ""),
            success: job_result_success(data),
        }),
        "status" => Some(SseEvent::JobStatus {
            event_id,
            job_id: job_id.to_string(),
            message: text("message", ""),
        }),
        "result" => Some(SseEvent::JobResult {
            event_id,
            job_id: job_id.to_string(),
            status: job_result_status(data),
            success: job_result_success(data),
            session_id: data
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            fallback_deliverable: None,
        }),
        _ => None,
    }
}

/// A preview of a failed tool call that is safe to stream and to store.
///
/// Upstream tool error bodies are private (WI#1203): they can carry credentials,
/// endpoints and request payloads. The preview therefore carries the failing tool's
/// identity and a coarse failure class only — never the rendered error.
fn safe_failure_preview(tool_name: &str, error: &Error) -> String {
    format!(
        "Tool '{}' failed ({}). Details are not included in this preview.",
        truncate_for_preview(tool_name, 100),
        tool_failure_class(error)
    )
}

/// Coarse failure class of a tool error, with no upstream text in it.
fn tool_failure_class(error: &Error) -> &'static str {
    let Error::Tool(tool_err) = error else {
        return "internal error";
    };
    match tool_err {
        crate::error::ToolError::NotFound { .. } => "tool not found",
        crate::error::ToolError::ExecutionFailed { .. } => "execution failed",
        crate::error::ToolError::Timeout { .. } => "timed out",
        crate::error::ToolError::InvalidParameters { .. } => "invalid parameters",
        crate::error::ToolError::Disabled { .. } => "tool disabled",
        crate::error::ToolError::Sandbox { .. } => "sandbox error",
        crate::error::ToolError::AuthRequired { .. } => "authentication required",
        crate::error::ToolError::AutonomousUnavailable { .. } => "not available for this run",
        crate::error::ToolError::RateLimited { .. } => "rate limited",
        crate::error::ToolError::BuilderFailed(_) => "tool build failed",
    }
}

/// Result of a tool execution with metadata for context building.
struct ToolExecResult {
    result: Result<String, Error>,
}

impl Worker {
    /// Create a new worker for a specific job.
    pub fn new(job_id: Uuid, deps: WorkerDeps) -> Self {
        Self { job_id, deps }
    }

    // Convenience accessors to avoid deps.field everywhere
    fn context_manager(&self) -> &Arc<ContextManager> {
        &self.deps.context_manager
    }

    fn llm(&self) -> &Arc<dyn LlmProvider> {
        &self.deps.llm
    }

    #[allow(dead_code)]
    fn safety(&self) -> &Arc<SafetyLayer> {
        &self.deps.safety
    }

    fn tools(&self) -> &Arc<ToolRegistry> {
        &self.deps.tools
    }

    /// The tool names this job may actually execute autonomously (WI#1266).
    ///
    /// Mirrors the execution gate in `execute_tool_inner`: a tool is refused
    /// when it opts out of autonomous execution, when the static denylist
    /// names it, or when this job's approval context does not allow it. The
    /// approval context already carries the owner-scoped allow-list resolved by
    /// `autonomous_allowed_tool_names` at schedule time.
    async fn permitted_tool_names(&self) -> std::collections::HashSet<String> {
        let mut permitted = std::collections::HashSet::new();
        for tool in self.tools().all().await {
            let name = tool.name();
            if !tool.allows_autonomous_execution() {
                continue;
            }
            let requirement = tool.requires_approval(&serde_json::json!({}));
            if ApprovalContext::is_blocked_or_default(
                &self.deps.approval_context,
                name,
                requirement,
            ) {
                continue;
            }
            permitted.insert(name.to_string());
        }
        permitted
    }

    /// The model-facing tool list for this job: the tools visible to the job's
    /// `user_id`, narrowed to what its autonomous permissions permit
    /// (WI#1266).
    ///
    /// Advertising anything outside the gate shows the model a tool that will
    /// be refused — burning a round and, before this fix, booking the refusal
    /// as a tool failure. Server instructions are re-attached after filtering.
    async fn autonomous_tool_definitions(&self) -> Vec<crate::llm::ToolDefinition> {
        let Ok(context) = self.context_manager().get_context(self.job_id).await else {
            return Vec::new();
        };
        let permitted = self.permitted_tool_names().await;
        crate::tools::autonomous_tool_definitions(self.tools(), &permitted, &context.user_id).await
    }

    fn store(&self) -> Option<&Arc<dyn Database>> {
        self.deps.store.as_ref()
    }

    fn timeout(&self) -> Duration {
        self.deps.timeout
    }

    fn use_planning(&self) -> bool {
        self.deps.use_planning
    }

    /// Fire-and-forget persistence of job status.
    fn persist_status(&self, status: JobState, reason: Option<String>) {
        if let Some(store) = self.store() {
            let store = store.clone();
            let job_id = self.job_id;
            tokio::spawn(async move {
                if let Err(e) = store
                    .update_job_status(job_id, status, reason.as_deref())
                    .await
                {
                    tracing::warn!("Failed to persist status for job {}: {}", job_id, e);
                }
            });
        }
    }

    /// Fire-and-forget persistence of a job event and SSE broadcast.
    ///
    /// Live delivery is owner-scoped: the job's own `user_id` is read from the
    /// context and the event is sent with [`SseManager::broadcast_owner_scoped`],
    /// which drops it when the owner is unknown rather than falling back to a
    /// global broadcast. Without this, every subscriber on the shared gateway
    /// manager — including an unscoped one — would receive another user's job
    /// messages, tool calls/results, status and final results.
    async fn log_event(&self, event_type: &str, data: serde_json::Value) {
        let owner = if self.deps.sse_tx.is_some() {
            self.job_owner().await
        } else {
            None
        };
        self.log_event_for(owner.as_deref(), event_type, data);
    }

    /// Stamp once for both paths, including batches of queued user messages.
    fn log_event_for(&self, owner: Option<&str>, event_type: &str, mut data: serde_json::Value) {
        ActivityId::stamp(&mut data);
        if let Some(ref sse) = self.deps.sse_tx
            && let Some(event) = job_sse_event(&self.job_id.to_string(), event_type, &data)
        {
            sse.broadcast_owner_scoped(owner, event);
        }
        self.persist_event(event_type, data);
    }

    /// Fire-and-forget persistence of one job event.
    fn persist_event(&self, event_type: &str, data: serde_json::Value) {
        if let Some(store) = self.store() {
            let store = store.clone();
            let job_id = self.job_id;
            let et = event_type.to_string();
            tokio::spawn(async move {
                if let Err(e) = store.save_job_event(job_id, &et, &data).await {
                    tracing::warn!("Failed to persist event for job {}: {}", job_id, e);
                }
            });
        }
    }

    /// The `user_id` that owns this job, when the context is still available.
    async fn job_owner(&self) -> Option<String> {
        let ctx = self.context_manager().get_context(self.job_id).await.ok()?;
        (!ctx.user_id.is_empty()).then_some(ctx.user_id)
    }

    /// Run the worker to a terminal (or Stuck) outcome.
    ///
    /// The terminal duration observation is recorded here, after exactly one
    /// execution loop, so completion paths that mark the job from multiple
    /// places cannot train the same run twice (WI#318 C1).
    pub async fn run(self, rx: mpsc::Receiver<WorkerMessage>) -> Result<(), Error> {
        let result = self.run_inner(rx).await;
        self.record_job_terminal_observation().await;
        result
    }

    async fn run_inner(&self, mut rx: mpsc::Receiver<WorkerMessage>) -> Result<(), Error> {
        tracing::info!("Worker starting for job {}", self.job_id);

        // Wait for start signal
        match rx.recv().await {
            Some(WorkerMessage::Start) => {}
            Some(WorkerMessage::Stop) | None => {
                tracing::debug!("Worker for job {} stopped before starting", self.job_id);
                self.mark_stopped().await?;
                return Ok(());
            }
            Some(WorkerMessage::Ping) | Some(WorkerMessage::UserMessage(_)) => {}
        }

        // Get job context
        let job_ctx = self.context_manager().get_context(self.job_id).await?;

        // Create reasoning engine
        let reasoning =
            Reasoning::new(self.llm().clone()).with_model_name(self.llm().active_model_name());

        // Build initial reasoning context (tool definitions refreshed each iteration in execution_loop)
        let mut reason_ctx = ReasoningContext::new().with_job(&job_ctx.description);

        // Add system message
        reason_ctx.messages.push(ChatMessage::system(format!(
            r#"You are an autonomous agent working on a job.

Job: {}
Description: {}

You have access to tools to complete this job. Plan your approach and execute tools as needed.
You may request multiple tools at once if they can be executed in parallel.
Report when the job is complete or if you encounter issues you cannot resolve."#,
            job_ctx.title, job_ctx.description
        )));

        // Main execution loop with timeout
        let result = tokio::time::timeout(self.timeout(), async {
            self.execution_loop(&mut rx, &reasoning, &mut reason_ctx)
                .await
        })
        .await;

        match result {
            Ok(Ok(loop_outcome)) => {
                tracing::info!("Worker for job {} execution loop ended", self.job_id);
                // Only mark completed if still in an active, non-stuck state.
                let current_state = self
                    .context_manager()
                    .get_context(self.job_id)
                    .await
                    .map(|ctx| ctx.state);
                match current_state {
                    Ok(state) if state.is_terminal() => {}
                    Ok(JobState::Completed) => {}
                    Ok(JobState::Stuck) => {
                        tracing::info!(
                            "Job {} returned Ok but is Stuck — leaving for self-repair",
                            self.job_id
                        );
                    }
                    Ok(_) if loop_ended_via_stop(loop_outcome.as_ref()) => {
                        if matches!(loop_outcome, Some(LoopOutcome::Stopped)) {
                            self.mark_stopped().await?;
                        }
                    }
                    Ok(_) => {
                        self.mark_completed().await?;
                    }
                    Err(e) => {
                        tracing::warn!(
                            job_id = %self.job_id,
                            "Failed to get job context, cannot mark as completed: {}", e
                        );
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::error!("Worker for job {} failed: {}", self.job_id, e);
                self.mark_failed(&e.to_string()).await?;
            }
            Err(_) => {
                tracing::warn!("Worker for job {} timed out", self.job_id);
                self.mark_stuck("Execution timeout").await?;
            }
        }

        Ok(())
    }

    /// One terminal observation for this job's local run. Failed and
    /// cancelled runs are counted but never train the duration model: their
    /// elapsed time is not a comparable completed run. Stuck or still-active
    /// states record nothing so self-repair can finish the job.
    async fn record_job_terminal_observation(&self) {
        let Ok(ctx) = self.context_manager().get_context(self.job_id).await else {
            return;
        };
        let Some(completed) = terminal_run_outcome(ctx.state) else {
            return;
        };
        let Some(started_at) = ctx.started_at else {
            return;
        };
        let end = ctx.completed_at.unwrap_or_else(chrono::Utc::now);
        let elapsed = (end - started_at).to_std().unwrap_or_default();
        let kind = crate::estimation::LocalJobKind::from_metadata(Some(&ctx.metadata));
        self.tools().estimates().record_job_terminal(
            &ctx.user_id,
            kind,
            elapsed,
            completed,
            ctx.estimated_duration,
        );
    }

    /// Run the plan phase and the shared agentic loop.
    ///
    /// Returns `Ok(None)` when the plan phase already resolved the job state
    /// (terminal/Stuck/Completed — the wrapper re-checks state anyway), and
    /// `Ok(Some(outcome))` carrying the agentic loop's outcome otherwise so
    /// the wrapper can tell a stop-signalled exit apart from real completion
    /// (WI#302).
    async fn execution_loop(
        &self,
        rx: &mut mpsc::Receiver<WorkerMessage>,
        reasoning: &Reasoning,
        reason_ctx: &mut ReasoningContext,
    ) -> Result<Option<LoopOutcome>, Error> {
        let job_context = self.context_manager().get_context(self.job_id).await.ok();
        let max_iterations = worker_iteration_limit(job_context.as_ref());

        // Initial tool definitions for planning (will be refreshed in loop).
        reason_ctx.available_tools = self.autonomous_tool_definitions().await;

        // Generate plan if planning is enabled
        let plan = if self.use_planning() {
            match reasoning.plan(reason_ctx).await {
                Ok(p) => {
                    tracing::info!(
                        "Created plan for job {}: {} actions, {:.0}% confidence",
                        self.job_id,
                        p.actions.len(),
                        p.confidence * 100.0
                    );

                    // Add plan to context as assistant message
                    reason_ctx.messages.push(ChatMessage::assistant(format!(
                        "I've created a plan to accomplish this goal: {}\n\nSteps:\n{}",
                        p.goal,
                        p.actions
                            .iter()
                            .enumerate()
                            .map(|(i, a)| format!("{}. {} - {}", i + 1, a.tool_name, a.reasoning))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )));

                    self.log_event("message", serde_json::json!({
                        "role": "assistant",
                        "content": format!("Plan: {}\n\n{}", p.goal,
                            p.actions.iter().enumerate()
                                .map(|(i, a)| format!("{}. {} - {}", i + 1, a.tool_name, a.reasoning))
                                .collect::<Vec<_>>().join("\n"))
                    })).await;

                    Some(p)
                }
                Err(e) => {
                    tracing::warn!(
                        "Planning failed for job {}, falling back to direct selection: {}",
                        self.job_id,
                        e
                    );
                    None
                }
            }
        } else {
            None
        };

        // If we have a plan, execute it.
        if let Some(ref plan) = plan {
            self.execute_plan(rx, reasoning, reason_ctx, plan).await?;

            if let Ok(ctx) = self.context_manager().get_context(self.job_id).await
                && (ctx.state.is_terminal()
                    || ctx.state == JobState::Stuck
                    || ctx.state == JobState::Completed)
            {
                return Ok(None);
            }
        }

        // Build the delegate and run the shared agentic loop
        let delegate = JobDelegate {
            worker: self,
            rx: tokio::sync::Mutex::new(rx),
            consecutive_rate_limits: std::sync::atomic::AtomicUsize::new(0),
            consecutive_text_only: std::sync::atomic::AtomicUsize::new(0),
        };

        let config = AgenticLoopConfig {
            max_iterations,
            enable_tool_intent_nudge: true,
            max_tool_intent_nudges: 2,
            // Worker jobs keep boundary-only cancellation: JobDelegate's
            // check_signals polls the stop/cancel channel each iteration.
            interrupt_token: None,
        };

        let outcome = run_agentic_loop(&delegate, reasoning, reason_ctx, &config).await?;

        match &outcome {
            LoopOutcome::Response(_) => {
                // Completion was already handled in handle_text_response via mark_completed
            }
            LoopOutcome::MaxIterations => {
                self.mark_failed(
                    "Maximum iterations exceeded after a final recovery turn. Retry with narrower scope or a higher max_iterations value.",
                )
                .await?;
            }
            LoopOutcome::Failed(message) => {
                self.mark_failed(message).await?;
            }
            LoopOutcome::Stopped => {
                // Stop signal handled — no transition here; the wrapper must
                // not treat this as a successful completion (WI#302).
            }
            LoopOutcome::NeedApproval(_) => {}
        }

        Ok(Some(outcome))
    }

    /// Execute multiple tools in parallel using a JoinSet.
    ///
    /// Each task is tagged with its original index so results are returned
    /// in the same order as `selections`, regardless of completion order.
    async fn execute_tools_parallel(&self, selections: &[ToolSelection]) -> Vec<ToolExecResult> {
        let count = selections.len();

        // Short-circuit for single tool: execute directly without JoinSet overhead
        if count <= 1 {
            let mut results = Vec::with_capacity(count);
            for selection in selections {
                let result = Self::execute_tool_inner(
                    &self.deps,
                    self.job_id,
                    &selection.tool_name,
                    &selection.parameters,
                )
                .await;
                results.push(ToolExecResult { result });
            }
            return results;
        }

        let mut join_set = JoinSet::new();

        for (idx, selection) in selections.iter().enumerate() {
            let deps = self.deps.clone();
            let job_id = self.job_id;
            let tool_name = selection.tool_name.clone();
            let params = selection.parameters.clone();
            join_set.spawn(async move {
                let result = Self::execute_tool_inner(&deps, job_id, &tool_name, &params).await;
                (idx, ToolExecResult { result })
            });
        }

        // Collect and reorder by original index
        let mut results: Vec<Option<ToolExecResult>> = (0..count).map(|_| None).collect();
        while let Some(join_result) = join_set.join_next().await {
            match join_result {
                Ok((idx, exec_result)) => results[idx] = Some(exec_result),
                Err(e) => {
                    if e.is_panic() {
                        tracing::error!("Tool execution task panicked: {}", e);
                    } else {
                        tracing::error!("Tool execution task cancelled: {}", e);
                    }
                }
            }
        }

        // Fill any panicked slots with error results
        results
            .into_iter()
            .enumerate()
            .map(|(i, opt)| {
                opt.unwrap_or_else(|| ToolExecResult {
                    result: Err(crate::error::ToolError::ExecutionFailed {
                        name: selections[i].tool_name.clone(),
                        reason: "Task failed during execution".to_string(),
                    }
                    .into()),
                })
            })
            .collect()
    }

    /// Inner tool execution logic that can be called from both single and parallel paths.
    async fn execute_tool_inner(
        deps: &WorkerDeps,
        job_id: Uuid,
        tool_name: &str,
        params: &serde_json::Value,
    ) -> Result<String, Error> {
        let tool =
            deps.tools
                .get(tool_name)
                .await
                .ok_or_else(|| crate::error::ToolError::NotFound {
                    name: tool_name.to_string(),
                })?;

        let normalized_params = prepare_tool_params(tool.as_ref(), params);

        // Fetch job context early so we have the real user_id for approval, hooks,
        // and rate limiting decisions.
        let mut job_ctx = deps.context_manager.get_context(job_id).await?;
        // Propagate http_interceptor for trace recording/replay
        if job_ctx.http_interceptor.is_none() {
            job_ctx.http_interceptor = deps.http_interceptor.clone();
        }

        // Check approval: use context-aware check if available, else block all non-Never tools
        let requirement = tool.requires_approval(&normalized_params);
        let blocked = !tool.allows_autonomous_execution()
            || ApprovalContext::is_blocked_or_default(
                &deps.approval_context,
                tool_name,
                requirement,
            );
        if blocked {
            return Err(autonomous_unavailable_error(tool_name, &job_ctx.user_id).into());
        }

        // Check per-tool rate limit before running hooks or executing (cheaper check first)
        if let Some(config) = tool.rate_limit_config()
            && let RateLimitResult::Limited { retry_after, .. } = deps
                .tools
                .rate_limiter()
                .check_and_record(&job_ctx.user_id, tool_name, &config)
                .await
        {
            return Err(crate::error::ToolError::RateLimited {
                name: tool_name.to_string(),
                retry_after: Some(retry_after),
            }
            .into());
        }

        // Run BeforeToolCall hook
        let effective_params = {
            use crate::hooks::{HookError, HookEvent, HookOutcome};
            let hook_params = redact_params(&normalized_params, tool.sensitive_params());
            let event = HookEvent::ToolCall {
                tool_name: tool_name.to_string(),
                parameters: hook_params,
                user_id: job_ctx.user_id.clone(),
                context: format!("job:{}", job_id),
            };
            match deps.hooks.run(&event).await {
                Err(HookError::Rejected { reason }) => {
                    return Err(crate::error::ToolError::ExecutionFailed {
                        name: tool_name.to_string(),
                        reason: format!(
                            "Blocked by hook: {reason}. This call cannot succeed unchanged; choose an allowed tool or parameters, or ask the user/operator to change policy."
                        ),
                    }
                    .into());
                }
                Err(err) => {
                    return Err(crate::error::ToolError::ExecutionFailed {
                        name: tool_name.to_string(),
                        reason: format!(
                            "Blocked by hook failure mode: {err}. This call cannot succeed unchanged; choose an allowed tool or parameters, or ask the user/operator to repair the hook policy."
                        ),
                    }
                    .into());
                }
                Ok(HookOutcome::Continue {
                    modified: Some(new_params),
                }) => match serde_json::from_str(&new_params) {
                    // Hook output is fresh JSON text and may reintroduce stringified scalars or
                    // containers, so we normalize it again. The fallback path reuses the already
                    // normalized input because no hook mutation was applied.
                    Ok(parsed) => prepare_tool_params(tool.as_ref(), &parsed),
                    Err(e) => {
                        tracing::warn!(
                            tool = %tool_name,
                            "Hook returned non-JSON modification for ToolCall, ignoring: {}",
                            e
                        );
                        normalized_params
                    }
                },
                _ => normalized_params,
            }
        };
        if job_ctx.state == JobState::Cancelled {
            return Err(crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: "Job is cancelled".to_string(),
            }
            .into());
        }

        // Validate tool parameters
        let validation = deps
            .safety
            .validator()
            .validate_tool_params(&effective_params);
        if !validation.is_valid {
            let details = validation
                .errors
                .iter()
                .map(|e| format!("{}: {}", e.field, e.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(crate::error::ToolError::InvalidParameters {
                name: tool_name.to_string(),
                reason: format!("Invalid tool parameters: {}", details),
            }
            .into());
        }

        // Redact sensitive parameter values before they touch any observability or audit path.
        let safe_params = redact_params(&effective_params, tool.sensitive_params());
        let risk = tool.risk_level_for(&effective_params);
        tracing::debug!(
            tool = %tool_name,
            params = %safe_params,
            job = %job_id,
            risk = %risk,
            "Tool call started"
        );

        // Execute with per-tool timeout and timing
        let tool_timeout = tool.execution_timeout();
        let (result, elapsed) = crate::tools::execute::execute_timed_tool(
            &deps.tools,
            tool.as_ref(),
            effective_params,
            &job_ctx,
            tool_timeout,
        )
        .await;
        // Jobs are text only: note any images the tool returned.
        let result = result.map(|inner| inner.map(crate::tools::execute::into_text_only));

        match &result {
            Ok(Ok(output)) => {
                let result_size = serde_json::to_string(&output.result)
                    .map(|s| s.len())
                    .unwrap_or(0);
                tracing::debug!(
                    tool = %tool_name,
                    elapsed_ms = elapsed.as_millis() as u64,
                    result_size_bytes = result_size,
                    "Tool call succeeded"
                );
            }
            Ok(Err(_)) => {
                // The unsanitized tool error can contain a credential response
                // (a WASM guest's own error string, an MCP server's isError
                // content). Keep the tool, duration and status, never the
                // upstream error body (WI#1203).
                tracing::debug!(
                    tool = %tool_name,
                    elapsed_ms = elapsed.as_millis() as u64,
                    status = "failed",
                    "Tool call failed"
                );
            }
            Err(_) => {
                tracing::debug!(
                    tool = %tool_name,
                    elapsed_ms = elapsed.as_millis() as u64,
                    timeout_secs = tool_timeout.as_secs(),
                    "Tool call timed out"
                );
            }
        }

        // Record action in memory and get the ActionRecord for persistence
        let action = match &result {
            Ok(Ok(output)) => {
                let output_str = serde_json::to_string_pretty(&output.result)
                    .ok()
                    .map(|s| deps.safety.sanitize_tool_output(tool_name, &s).content);
                match deps
                    .context_manager
                    .update_memory(job_id, |mem| {
                        let rec = mem.create_action(tool_name, safe_params.clone()).succeed(
                            output_str.clone(),
                            output.result.clone(),
                            elapsed,
                        );
                        mem.record_action(rec.clone());
                        rec
                    })
                    .await
                {
                    Ok(rec) => Some(rec),
                    Err(e) => {
                        tracing::warn!(job_id = %job_id, tool = tool_name, "Failed to record action in memory: {e}");
                        None
                    }
                }
            }
            Ok(Err(e)) => {
                match deps
                    .context_manager
                    .update_memory(job_id, |mem| {
                        let rec = mem
                            .create_action(tool_name, safe_params.clone())
                            .fail(e.to_string(), elapsed);
                        mem.record_action(rec.clone());
                        rec
                    })
                    .await
                {
                    Ok(rec) => Some(rec),
                    Err(e) => {
                        tracing::warn!(job_id = %job_id, tool = tool_name, "Failed to record action in memory: {e}");
                        None
                    }
                }
            }
            Err(_) => {
                match deps
                    .context_manager
                    .update_memory(job_id, |mem| {
                        let rec = mem
                            .create_action(tool_name, safe_params.clone())
                            .fail("Execution timeout", elapsed);
                        mem.record_action(rec.clone());
                        rec
                    })
                    .await
                {
                    Ok(rec) => Some(rec),
                    Err(e) => {
                        tracing::warn!(job_id = %job_id, tool = tool_name, "Failed to record action in memory: {e}");
                        None
                    }
                }
            }
        };

        // Persist action to database (fire-and-forget)
        if let (Some(action), Some(store)) = (action, deps.store.clone()) {
            tokio::spawn(async move {
                if let Err(e) = store.save_action(job_id, &action).await {
                    tracing::warn!("Failed to persist action for job {}: {}", job_id, e);
                }
            });
        }

        // Handle the result
        let output = result
            .map_err(|_| crate::error::ToolError::Timeout {
                name: tool_name.to_string(),
                timeout: tool_timeout,
            })?
            .map_err(|e| crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: e.to_string(),
            })?;

        // Return result as string
        serde_json::to_string_pretty(&output.result).map_err(|e| {
            crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: format!("Failed to serialize result: {}", e),
            }
            .into()
        })
    }

    /// Process a tool execution result and add it to the reasoning context.
    async fn process_tool_result_job(
        &self,
        reason_ctx: &mut ReasoningContext,
        selection: &ToolSelection,
        result: Result<String, Error>,
    ) -> Result<(), Error> {
        self.log_event(
            "tool_use",
            serde_json::json!({
                "tool_name": selection.tool_name,
                "input": truncate_for_preview(
                    &selection.parameters.to_string(), 500),
            }),
        )
        .await;

        // Use shared result processing for sanitize → wrap → ChatMessage.
        // The wrapped content (XML tags) goes into reason_ctx for the LLM.
        // The raw sanitized content goes into events/SSE for human-readable UI.
        let (_wrapped, message) = process_tool_result(
            &self.deps.safety,
            &selection.tool_name,
            &selection.tool_call_id,
            &result,
        );
        reason_ctx.messages.push(message);

        match result {
            Ok(raw_output) => {
                let sanitized = self
                    .deps
                    .safety
                    .sanitize_tool_output(&selection.tool_name, &raw_output);
                self.log_event(
                    "tool_result",
                    serde_json::json!({
                        "tool_name": selection.tool_name,
                        "success": true,
                        "output": truncate_for_preview(&sanitized.content, 500),
                    }),
                )
                .await;

                // Last-known-good gate for self-repair: a tool that just
                // succeeded is demonstrably not broken, so clear any
                // accumulated failure state instead of letting the watchdog
                // burn repair cycles on a functional tool (work item #73).
                if let Some(store) = self.store() {
                    let store = store.clone();
                    let tool_name = selection.tool_name.clone();
                    tokio::spawn(async move {
                        if let Err(db_err) = store.record_tool_success(&tool_name).await {
                            tracing::warn!("Failed to record tool success: {}", db_err);
                        }
                    });
                }

                Ok(())
            }
            Err(e) => {
                // Upstream error bodies are private at WARN as well as DEBUG (WI#1203).
                tracing::warn!(
                    tool = %selection.tool_name,
                    job = %self.job_id,
                    status = "failed",
                    "Job tool call failed"
                );

                // A policy refusal is raised before the tool runs, so it is not
                // evidence that the tool is broken: recording it drives a
                // healthy extension to "terminal repair required" (WI#1266).
                // Only the outer failure class counts — an execution error that
                // merely quotes a refusal is a real fault.
                let refusal = matches!(
                    &e,
                    Error::Tool(crate::error::ToolError::AutonomousUnavailable { .. })
                );

                // Record failure for self-repair tracking
                if !refusal && let Some(store) = self.store() {
                    let store = store.clone();
                    let tool_name = selection.tool_name.clone();
                    let error_msg = e.to_string();
                    tokio::spawn(async move {
                        if let Err(db_err) = store.record_tool_failure(&tool_name, &error_msg).await
                        {
                            tracing::warn!("Failed to record tool failure: {}", db_err);
                        }
                    });
                }

                let error_preview = safe_failure_preview(&selection.tool_name, &e);
                self.log_event(
                    "tool_result",
                    serde_json::json!({
                        "tool_name": selection.tool_name,
                        "success": false,
                        "output": error_preview,
                    }),
                )
                .await;

                if refusal {
                    self.log_event(
                        "status",
                        serde_json::json!({
                            "message": "Required capability is unavailable; asking the model to choose an allowed alternative.",
                        }),
                    ).await;
                }

                // The model-facing tool result already contains the failure and
                // unlock path. Continue the loop so the model can change approach.
                Ok(())
            }
        }
    }

    /// Execute a pre-generated plan.
    async fn execute_plan(
        &self,
        rx: &mut mpsc::Receiver<WorkerMessage>,
        reasoning: &Reasoning,
        reason_ctx: &mut ReasoningContext,
        plan: &ActionPlan,
    ) -> Result<(), Error> {
        for (i, action) in plan.actions.iter().enumerate() {
            // Check for stop signal and injected user messages
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMessage::Stop => {
                        tracing::debug!(
                            "Worker for job {} received stop signal during plan execution",
                            self.job_id
                        );
                        self.mark_stopped().await?;
                        return Ok(());
                    }
                    WorkerMessage::Ping => {
                        tracing::trace!("Worker for job {} received ping", self.job_id);
                    }
                    WorkerMessage::Start => {}
                    WorkerMessage::UserMessage(content) => {
                        tracing::info!(
                            job_id = %self.job_id,
                            "User message received during plan execution, abandoning plan"
                        );
                        reason_ctx.messages.push(ChatMessage::user(&content));
                        self.log_event(
                            "message",
                            serde_json::json!({
                                "role": "user",
                                "content": content,
                            }),
                        )
                        .await;
                        self.log_event(
                            "status",
                            serde_json::json!({
                                "message": "Plan interrupted by user message, re-evaluating...",
                            }),
                        )
                        .await;
                        return Ok(());
                    }
                }
            }

            tracing::debug!(
                "Job {} executing planned action {}/{}: {} - {}",
                self.job_id,
                i + 1,
                plan.actions.len(),
                action.tool_name,
                action.reasoning
            );

            let selection = ToolSelection {
                tool_name: action.tool_name.clone(),
                parameters: action.parameters.clone(),
                reasoning: action.reasoning.clone(),
                alternatives: vec![],
                tool_call_id: format!("plan_{}_{}", self.job_id, i),
            };

            reason_ctx
                .messages
                .push(ChatMessage::assistant_with_tool_calls(
                    None,
                    vec![ToolCall {
                        id: selection.tool_call_id.clone(),
                        name: selection.tool_name.clone(),
                        arguments: selection.parameters.clone(),
                        reasoning: None,
                    }],
                ));

            let result = self
                .execute_tool(&action.tool_name, &action.parameters)
                .await;

            self.process_tool_result_job(reason_ctx, &selection, result)
                .await?;

            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Plan completed, check with LLM if job is done
        reason_ctx.messages.push(ChatMessage::user(
            "All planned actions have been executed. Is the job complete? If not, what else needs to be done?",
        ));

        let response = reasoning.respond(reason_ctx).await?;
        reason_ctx.messages.push(ChatMessage::assistant(&response));

        if crate::util::llm_signals_completion(&response) {
            self.mark_completed().await?;
        } else {
            tracing::info!(
                "Job {} plan completed but work remains, falling back to direct selection",
                self.job_id
            );
            self.log_event(
                "status",
                serde_json::json!({
                    "message": "Plan completed but job needs more work, continuing...",
                }),
            )
            .await;
        }

        Ok(())
    }

    async fn execute_tool(
        &self,
        tool_name: &str,
        params: &serde_json::Value,
    ) -> Result<String, Error> {
        Self::execute_tool_inner(&self.deps, self.job_id, tool_name, params).await
    }

    /// Stop is a terminal non-success, including stops observed during planning.
    async fn mark_stopped(&self) -> Result<(), Error> {
        let changed = self
            .context_manager()
            .update_context(self.job_id, |ctx| {
                if ctx.state.is_terminal() || ctx.state == JobState::Completed {
                    return Ok(false);
                }
                ctx.transition_to(
                    JobState::Cancelled,
                    Some("Execution stopped before completion".into()),
                )?;
                Ok::<_, String>(true)
            })
            .await?
            .map_err(|reason| crate::error::JobError::ContextError {
                id: self.job_id,
                reason,
            })?;
        if changed {
            self.log_event(
                "result",
                serde_json::json!({
                    "status": "cancelled", "success": false,
                    "message": "Execution stopped before completion",
                }),
            )
            .await;
            self.persist_status(
                JobState::Cancelled,
                Some("Execution stopped before completion".into()),
            );
        }
        Ok(())
    }

    async fn mark_completed(&self) -> Result<(), Error> {
        self.context_manager()
            .update_context(self.job_id, |ctx| {
                ctx.transition_to(
                    JobState::Completed,
                    Some("Job completed successfully".to_string()),
                )
            })
            .await?
            .map_err(|s| crate::error::JobError::ContextError {
                id: self.job_id,
                reason: s,
            })?;

        self.log_event(
            "result",
            serde_json::json!({
                "status": "completed",
                "success": true,
                "message": "Job completed successfully",
            }),
        )
        .await;
        self.persist_status(
            JobState::Completed,
            Some("Job completed successfully".to_string()),
        );
        Ok(())
    }

    async fn mark_failed(&self, reason: &str) -> Result<(), Error> {
        // Build fallback deliverable from memory before transitioning.
        let fallback = self.build_fallback(reason).await;

        self.context_manager()
            .update_context(self.job_id, |ctx| {
                ctx.transition_to(JobState::Failed, Some(reason.to_string()))?;
                store_fallback_in_metadata(ctx, fallback.as_ref());
                Ok(())
            })
            .await?
            .map_err(|s| crate::error::JobError::ContextError {
                id: self.job_id,
                reason: s,
            })?;

        self.log_event(
            "result",
            serde_json::json!({
                "status": "failed",
                "success": false,
                "message": format!("Execution failed: {}", reason),
            }),
        )
        .await;
        self.persist_status(JobState::Failed, Some(reason.to_string()));
        Ok(())
    }

    async fn mark_stuck(&self, reason: &str) -> Result<(), Error> {
        // Build fallback deliverable from memory before transitioning.
        let fallback = self.build_fallback(reason).await;

        self.context_manager()
            .update_context(self.job_id, |ctx| {
                ctx.mark_stuck(reason)?;
                store_fallback_in_metadata(ctx, fallback.as_ref());
                Ok(())
            })
            .await?
            .map_err(|s| crate::error::JobError::ContextError {
                id: self.job_id,
                reason: s,
            })?;

        self.log_event(
            "result",
            serde_json::json!({
                "status": "stuck",
                "success": false,
                "message": format!("Job stuck: {}", reason),
            }),
        )
        .await;
        self.persist_status(JobState::Stuck, Some(reason.to_string()));
        Ok(())
    }

    /// Build a [`FallbackDeliverable`] from the current job context and memory.
    async fn build_fallback(&self, reason: &str) -> Option<crate::context::FallbackDeliverable> {
        let memory = match self.context_manager().get_memory(self.job_id).await {
            Ok(memory) => memory,
            Err(e) => {
                tracing::warn!(
                    job_id = %self.job_id,
                    "Failed to load memory while building fallback deliverable: {e}"
                );
                return None;
            }
        };
        let ctx = match self.context_manager().get_context(self.job_id).await {
            Ok(ctx) => ctx,
            Err(e) => {
                tracing::warn!(
                    job_id = %self.job_id,
                    "Failed to load context while building fallback deliverable: {e}"
                );
                return None;
            }
        };
        Some(crate::context::FallbackDeliverable::build(
            &ctx, &memory, reason,
        ))
    }
}

/// Store a fallback deliverable in the job context's metadata.
fn store_fallback_in_metadata(
    ctx: &mut crate::context::JobContext,
    fallback: Option<&crate::context::FallbackDeliverable>,
) {
    let Some(fb) = fallback else {
        return;
    };
    match serde_json::to_value(fb) {
        Ok(val) => {
            if !ctx.metadata.is_object() {
                ctx.metadata = serde_json::json!({});
            }
            ctx.metadata["fallback_deliverable"] = val;
        }
        Err(e) => {
            tracing::warn!(
                "Failed to serialize fallback deliverable for job {}: {e}",
                ctx.job_id
            );
        }
    }
}

/// WI#302: an agentic loop that ended via a stop signal (session teardown,
/// daemon shutdown, channel removal) — or the defensive `NeedApproval` arm —
/// never transitioned the job to a terminal state. Recording it as a
/// successful completion would fabricate success; the container lane already
/// reports `LoopOutcome::Stopped` as `success: false` (worker/container.rs).
fn loop_ended_via_stop(outcome: Option<&LoopOutcome>) -> bool {
    matches!(
        outcome,
        Some(LoopOutcome::Stopped) | Some(LoopOutcome::NeedApproval(_))
    )
}

/// Job delegate: implements `LoopDelegate` for the background job context.
///
/// Handles: signal channel (stop/ping/user messages), cancellation checks,
/// rate-limit retry, parallel tool execution, DB persistence, SSE broadcasting.
struct JobDelegate<'a> {
    worker: &'a Worker,
    rx: tokio::sync::Mutex<&'a mut mpsc::Receiver<WorkerMessage>>,
    /// Tracks consecutive rate-limit errors to fail fast instead of burning iterations.
    consecutive_rate_limits: std::sync::atomic::AtomicUsize,
    consecutive_text_only: std::sync::atomic::AtomicUsize,
}

impl<'a> JobDelegate<'a> {
    const MAX_CONSECUTIVE_RATE_LIMITS: usize = 10;

    /// Handle a rate-limit error: back off, increment counter, and fail fast
    /// if the provider remains rate-limited for too many consecutive attempts.
    async fn handle_rate_limit(
        &self,
        retry_after: Option<Duration>,
        context: &str,
    ) -> Result<crate::llm::RespondOutput, crate::error::Error> {
        use std::sync::atomic::Ordering::Relaxed;

        let count = self.consecutive_rate_limits.fetch_add(1, Relaxed) + 1;
        let wait = retry_after.unwrap_or(Duration::from_secs(5));
        tracing::warn!(
            job_id = %self.worker.job_id,
            wait_secs = wait.as_secs(),
            attempt = count,
            "LLM rate limited during {}, backing off",
            context,
        );

        if count >= Self::MAX_CONSECUTIVE_RATE_LIMITS {
            // Let the shared loop produce a single typed failure with concrete
            // wait/fallback guidance; it owns terminal state transitions.
            return Err(crate::error::LlmError::RateLimited {
                provider: "rate-limit-exhausted".to_string(),
                retry_after: None,
            }
            .into());
        }

        self.worker
            .log_event(
                "status",
                serde_json::json!({
                    "message": format!(
                        "Rate limited, retrying in {}s... ({}/{})",
                        wait.as_secs(), count, Self::MAX_CONSECUTIVE_RATE_LIMITS
                    ),
                }),
            )
            .await;
        tokio::time::sleep(wait).await;

        Ok(crate::llm::RespondOutput {
            result: RespondResult::Text(String::new()),
            usage: crate::llm::TokenUsage::default(),
        })
    }
}

#[async_trait]
impl<'a> LoopDelegate for JobDelegate<'a> {
    async fn check_signals(&self) -> LoopSignal {
        // Drain the entire message channel, prioritizing Stop over user messages.
        // Scope the lock so it's dropped before any .await below.
        let mut stop_requested = false;
        let mut first_user_message: Option<String> = None;
        let mut queued_events: Vec<(&str, serde_json::Value)> = Vec::new();
        {
            let mut rx = self.rx.lock().await;
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMessage::Stop => {
                        tracing::debug!(
                            "Worker for job {} received stop signal",
                            self.worker.job_id
                        );
                        stop_requested = true;
                    }
                    WorkerMessage::Ping => {
                        tracing::trace!("Worker for job {} received ping", self.worker.job_id);
                    }
                    WorkerMessage::Start => {}
                    WorkerMessage::UserMessage(content) => {
                        tracing::info!(
                            job_id = %self.worker.job_id,
                            "Worker received follow-up user message"
                        );
                        // Emitted after the lock is released: the event lookup is async.
                        queued_events.push((
                            "message",
                            serde_json::json!({
                                "role": "user",
                                "content": content,
                            }),
                        ));
                        // Keep only the first user message; subsequent ones will be
                        // picked up on the next iteration's drain.
                        if first_user_message.is_none() {
                            first_user_message = Some(content);
                        }
                    }
                }
            }
        } // MutexGuard dropped here, before the cancellation .await

        if !queued_events.is_empty() {
            let owner = self.worker.job_owner().await;
            for (event_type, data) in queued_events {
                self.worker
                    .log_event_for(owner.as_deref(), event_type, data);
            }
        }

        // Stop takes priority over user messages
        if stop_requested {
            return LoopSignal::Stop;
        }

        if let Some(content) = first_user_message {
            return LoopSignal::InjectMessage(content);
        }

        // Check for terminal or post-completion state. The loop should stop when the
        // job has been cancelled, failed, or already completed — but NOT when Stuck,
        // because Stuck is recoverable (Stuck -> InProgress via self-repair).
        // Stopping on Stuck would prevent recovery from resuming the worker (issue #892).
        if let Ok(ctx) = self
            .worker
            .context_manager()
            .get_context(self.worker.job_id)
            .await
            && matches!(
                ctx.state,
                JobState::Cancelled
                    | JobState::Failed
                    | JobState::Completed
                    | JobState::Submitted
                    | JobState::Accepted
            )
        {
            tracing::info!(
                "Worker for job {} detected terminal state {:?}",
                self.worker.job_id,
                ctx.state,
            );
            return LoopSignal::Stop;
        }

        LoopSignal::Continue
    }

    async fn before_llm_call(
        &self,
        reason_ctx: &mut ReasoningContext,
        _iteration: usize,
    ) -> Option<LoopOutcome> {
        // Refresh tool definitions so newly built tools become visible, still
        // narrowed to what this job's autonomous permissions permit.
        reason_ctx.available_tools = self.worker.autonomous_tool_definitions().await;
        None
    }

    async fn call_llm(
        &self,
        reasoning: &Reasoning,
        reason_ctx: &mut ReasoningContext,
        _iteration: usize,
    ) -> Result<crate::llm::RespondOutput, crate::error::Error> {
        // The final recovery turn is text-only; skip the selection request so
        // a provider cannot spend it proposing another unavailable tool call.
        if !reason_ctx.force_text {
            match reasoning.select_tools(reason_ctx).await {
                Ok(s) if !s.is_empty() => {
                    // Reset counter after a successful LLM call
                    self.consecutive_rate_limits
                        .store(0, std::sync::atomic::Ordering::Relaxed);
                    // Preserve the LLM's reasoning text so it appears in the
                    // assistant_with_tool_calls message pushed by execute_tool_calls.
                    let reasoning_text = s.iter().find_map(|sel| {
                        (!sel.reasoning.is_empty()).then_some(sel.reasoning.clone())
                    });
                    let tool_calls: Vec<ToolCall> = selections_to_tool_calls(&s);
                    return Ok(crate::llm::RespondOutput {
                        result: RespondResult::ToolCalls {
                            tool_calls,
                            content: reasoning_text,
                        },
                        usage: crate::llm::TokenUsage::default(),
                    });
                }
                Ok(_) => {} // empty selections, fall through
                Err(crate::error::LlmError::RateLimited { retry_after, .. }) => {
                    return self.handle_rate_limit(retry_after, "tool selection").await;
                }
                Err(e) => return Err(e.into()),
            };
        }

        // Fall back to respond_with_tools
        match reasoning.respond_with_tools(reason_ctx).await {
            Ok(output) => {
                // Reset counter after a successful LLM call
                self.consecutive_rate_limits
                    .store(0, std::sync::atomic::Ordering::Relaxed);

                // Track token usage against the job budget.
                // NOTE: select_tools() also makes LLM calls but doesn't expose
                // TokenUsage; only respond_with_tools() usage is tracked here.
                let total_tokens = output.usage.total() as u64;
                if total_tokens > 0
                    && let Err(err) = self
                        .worker
                        .context_manager()
                        .update_context(self.worker.job_id, |ctx| ctx.add_tokens(total_tokens))
                        .await?
                {
                    self.worker.mark_failed(&err.to_string()).await?;
                }

                Ok(output)
            }
            Err(crate::error::LlmError::RateLimited { retry_after, .. }) => {
                self.handle_rate_limit(retry_after, "respond_with_tools")
                    .await
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn handle_text_response(
        &self,
        text: &str,
        reason_ctx: &mut ReasoningContext,
    ) -> TextAction {
        // Empty text from rate-limit backoff retry — skip processing and let the
        // loop proceed to the next iteration which will re-call the LLM.
        if text.is_empty() {
            return TextAction::Continue;
        }

        // Check for explicit completion
        if crate::util::llm_signals_completion(text) {
            if let Err(e) = self.worker.mark_completed().await {
                tracing::warn!(
                    "Failed to mark job {} as completed: {}",
                    self.worker.job_id,
                    e
                );
            }
            return TextAction::Return(LoopOutcome::Response(text.to_string()));
        }

        // A conservative completion matcher must not cost hundreds of extra
        // calls. Stop bounded chatter as a failure, never as evidence of success.
        if self
            .consecutive_text_only
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= 2
        {
            return TextAction::Return(LoopOutcome::Failed(
                "No completion signal after three text-only responses; job not confirmed complete"
                    .into(),
            ));
        }

        // Add assistant response to context
        reason_ctx.messages.push(ChatMessage::assistant(text));

        self.worker
            .log_event(
                "message",
                serde_json::json!({
                    "role": "assistant",
                    "content": text,
                }),
            )
            .await;

        TextAction::Continue
    }

    async fn execute_tool_calls(
        &self,
        tool_calls: Vec<crate::llm::ToolCall>,
        content: Option<String>,
        reason_ctx: &mut ReasoningContext,
    ) -> Result<Option<LoopOutcome>, crate::error::Error> {
        self.consecutive_text_only
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if let Some(ref text) = content {
            self.worker
                .log_event(
                    "message",
                    serde_json::json!({
                        "role": "assistant",
                        "content": text,
                    }),
                )
                .await;
        }

        // Add assistant message with tool_calls (OpenAI protocol)
        reason_ctx
            .messages
            .push(ChatMessage::assistant_with_tool_calls(
                content,
                tool_calls.clone(),
            ));

        // Convert to ToolSelections
        let selections: Vec<ToolSelection> = tool_calls
            .iter()
            .map(|tc| ToolSelection {
                tool_name: tc.name.clone(),
                parameters: tc.arguments.clone(),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: tc.id.clone(),
            })
            .collect();

        // Execute tools (parallel for multiple, direct for single)
        if selections.len() == 1 {
            let selection = &selections[0];
            let result = self
                .worker
                .execute_tool(&selection.tool_name, &selection.parameters)
                .await;
            self.worker
                .process_tool_result_job(reason_ctx, selection, result)
                .await?;
        } else {
            let results = self.worker.execute_tools_parallel(&selections).await;
            for (selection, result) in selections.iter().zip(results) {
                self.worker
                    .process_tool_result_job(reason_ctx, selection, result.result)
                    .await?;
            }
        }

        Ok(None)
    }

    async fn on_tool_intent_nudge(&self, text: &str, _reason_ctx: &mut ReasoningContext) {
        self.worker
            .log_event(
                "message",
                serde_json::json!({
                    "role": "assistant",
                    "content": truncate_for_preview(text, 2000),
                    "nudge": true,
                }),
            )
            .await;
    }

    async fn after_iteration(&self, _iteration: usize) {
        // Small delay between iterations
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Convert `ToolSelection`s to `ToolCall`s.
fn selections_to_tool_calls(selections: &[ToolSelection]) -> Vec<ToolCall> {
    selections
        .iter()
        .map(|s| ToolCall {
            id: s.tool_call_id.clone(),
            name: s.tool_name.clone(),
            arguments: s.parameters.clone(),
            reasoning: None,
        })
        .collect()
}

/// Convert a TaskOutput to a string result for tool execution.
impl From<TaskOutput> for Result<String, Error> {
    fn from(output: TaskOutput) -> Self {
        serde_json::to_string_pretty(&output.result).map_err(|e| {
            crate::error::ToolError::ExecutionFailed {
                name: "task".to_string(),
                reason: format!("Failed to serialize result: {}", e),
            }
            .into()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::channels::ChannelManager;
    use crate::llm::ToolSelection;

    use super::*;
    use crate::config::SafetyConfig;
    use crate::llm::{
        CompletionRequest, CompletionResponse, LlmProvider, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use crate::safety::SafetyLayer;
    use crate::testing::{BroadcastCapture, RecordingBroadcastChannel};
    use crate::tools::builtin::MessageTool;
    use crate::tools::{Tool, ToolError as ToolExecError, ToolOutput};

    // -- WI#1214: the in-process mapper must keep the producer's outcome --

    #[test]
    fn job_sse_event_carries_tool_result_outcome() {
        for (data, expected) in [
            (serde_json::json!({"status": "failed"}), Some(false)),
            (
                serde_json::json!({"status": "failed", "success": true}),
                Some(true),
            ),
            (serde_json::json!({"output": "done"}), None),
        ] {
            let Some(SseEvent::JobToolResult { success, .. }) =
                job_sse_event("job", "tool_result", &data)
            else {
                panic!("expected JobToolResult");
            };
            assert_eq!(success, expected, "{data}");
        }

        let failed = serde_json::json!({
            "tool_name": "shell",
            "success": false,
            "output": "Tool 'shell' failed (execution failed). Details are not included in this preview.",
        });
        let Some(SseEvent::JobToolResult { success, .. }) =
            job_sse_event("job", "tool_result", &failed)
        else {
            panic!("expected JobToolResult"); // safety: test
        };
        assert_eq!(
            success,
            Some(false),
            "a failed tool must stay a failure live"
        );

        let succeeded = serde_json::json!({"tool_name": "shell", "success": true, "output": "ok"});
        let Some(SseEvent::JobToolResult { success, .. }) =
            job_sse_event("job", "tool_result", &succeeded)
        else {
            panic!("expected JobToolResult"); // safety: test
        };
        assert_eq!(success, Some(true));
    }

    #[test]
    fn job_sse_event_carries_result_outcome_and_keeps_unknown() {
        for (data, expected) in [
            (
                serde_json::json!({"status": "completed", "success": true}),
                Some(true),
            ),
            (
                serde_json::json!({"status": "failed", "success": false}),
                Some(false),
            ),
            (
                serde_json::json!({"status": "stuck", "success": false}),
                Some(false),
            ),
            (
                serde_json::json!({"status": "cancelled", "success": false}),
                Some(false),
            ),
            (serde_json::json!({"status": "completed"}), Some(true)),
            (serde_json::json!({}), None),
            (serde_json::json!({"message": "Finished"}), None),
        ] {
            let Some(SseEvent::JobResult {
                success, status, ..
            }) = job_sse_event("job", "result", &data)
            else {
                panic!("expected JobResult"); // safety: test
            };
            assert_eq!(success, expected, "outcome mismatch for {data}");
            if expected.is_none() {
                assert_eq!(status, "unknown", "{data}");
            }
        }
    }

    #[test]
    fn activity_identity_round_trips_for_all_job_frames() {
        for kind in ["message", "tool_use", "tool_result", "status", "result"] {
            let mut data = serde_json::json!({"message": "repeat"});
            let event_id = ActivityId::stamp(&mut data);
            let frame = job_sse_event("job", kind, &data).expect("known activity frame"); // safety: test
            let wire = serde_json::to_value(frame).expect("activity JSON"); // safety: test
            assert_eq!(wire["job_id"], "job");
            assert_eq!(wire["type"], format!("job_{kind}"));
            assert_eq!(wire["event_id"], serde_json::json!(event_id));
            assert_eq!(ActivityId::take(&mut data), Some(event_id));
            assert_eq!(data, serde_json::json!({"message": "repeat"}));
        }
    }

    #[test]
    fn terminal_run_outcome_records_once_and_never_from_stuck() {
        assert_eq!(terminal_run_outcome(JobState::Completed), Some(true));
        assert_eq!(terminal_run_outcome(JobState::Failed), Some(false));
        assert_eq!(terminal_run_outcome(JobState::Cancelled), Some(false));
        // Stuck and still-active states defer to a possible recovered run.
        for state in [
            JobState::Stuck,
            JobState::Pending,
            JobState::InProgress,
            JobState::Submitted,
            JobState::Accepted,
        ] {
            assert_eq!(terminal_run_outcome(state), None);
        }
    }

    #[test]
    fn worker_iteration_limit_defaults_and_clamps() {
        assert_eq!(
            worker_iteration_limit(None),
            DEFAULT_WORKER_ITERATIONS as usize
        );

        let context = JobContext {
            metadata: serde_json::json!({"max_iterations": 300}),
            ..Default::default()
        };
        assert_eq!(worker_iteration_limit(Some(&context)), 300);

        let context = JobContext {
            metadata: serde_json::json!({"max_iterations": u64::MAX}),
            ..Default::default()
        };
        assert_eq!(
            worker_iteration_limit(Some(&context)),
            MAX_WORKER_ITERATIONS as usize
        );
    }

    /// A test tool that sleeps for a configurable duration before returning.
    struct SlowTool {
        tool_name: String,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &str {
            &self.tool_name
        }
        fn description(&self) -> &str {
            "Test tool with configurable delay"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolExecError> {
            let start = std::time::Instant::now();
            tokio::time::sleep(self.delay).await;
            Ok(ToolOutput::text(
                format!("done_{}", self.tool_name),
                start.elapsed(),
            ))
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    /// Stub LLM provider (never called in these tests).
    struct StubLlm;

    #[async_trait::async_trait]
    impl LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (rust_decimal::Decimal, rust_decimal::Decimal) {
            (rust_decimal::Decimal::ZERO, rust_decimal::Decimal::ZERO)
        }
        async fn complete(
            &self,
            _req: CompletionRequest,
        ) -> Result<CompletionResponse, crate::error::LlmError> {
            unimplemented!("stub")
        }
        async fn complete_with_tools(
            &self,
            _req: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, crate::error::LlmError> {
            unimplemented!("stub")
        }
    }

    /// Build a Worker wired to a ToolRegistry containing the given tools.
    async fn make_worker(tools: Vec<Arc<dyn Tool>>) -> Worker {
        let registry = ToolRegistry::new()
            .with_estimation_mode(crate::estimation::ToolEstimationMode::Observe);
        for t in tools {
            registry.register(t).await;
        }

        let cm = Arc::new(crate::context::ContextManager::new(5));
        let job_id = cm.create_job("test", "test job").await.unwrap(); // safety: test

        let deps = WorkerDeps {
            context_manager: cm,
            llm: Arc::new(StubLlm),
            safety: Arc::new(SafetyLayer::new(&SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            })),
            tools: Arc::new(registry),
            store: None,
            hooks: Arc::new(crate::hooks::HookRegistry::new()),
            timeout: Duration::from_secs(30),
            use_planning: false,
            sse_tx: None,
            approval_context: None,
            http_interceptor: None,
        };

        Worker::new(job_id, deps)
    }

    /// Build a worker wired to a real migrated test database (WI#1266).
    #[cfg(feature = "libsql")]
    async fn make_worker_with_store(tools: Vec<Arc<dyn Tool>>, db: Arc<dyn Database>) -> Worker {
        let registry = ToolRegistry::new();
        for t in tools {
            registry.register(t).await;
        }

        let cm = Arc::new(crate::context::ContextManager::new(5));
        let job_id = cm.create_job("test", "test job").await.unwrap(); // safety: test

        let deps = WorkerDeps {
            context_manager: cm,
            llm: Arc::new(StubLlm),
            safety: Arc::new(SafetyLayer::new(&SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            })),
            tools: Arc::new(registry),
            store: Some(db),
            hooks: Arc::new(crate::hooks::HookRegistry::new()),
            timeout: Duration::from_secs(30),
            use_planning: false,
            sse_tx: None,
            approval_context: None,
            http_interceptor: None,
        };

        Worker::new(job_id, deps)
    }

    /// WI#1266: a policy refusal must neither count towards nor clear a tool's
    /// failure history, and must stay visible to the model. Four real
    /// failures, one refusal, then a fifth real failure must reach the broken
    /// threshold only on the last call.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn policy_refusal_neither_counts_nor_clears_tool_failures() {
        let (db, _tmp_dir) = crate::testing::test_db().await;
        let db = db as Arc<dyn Database>;
        let worker = make_worker_with_store(vec![], Arc::clone(&db)).await;
        let mut reason_ctx = ReasoningContext::new();
        let selection = ToolSelection {
            tool_name: "wi1266_refused_tool".to_string(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call-wi1266".to_string(),
        };

        let refusal = || {
            Error::Tool(crate::error::ToolError::AutonomousUnavailable {
                name: selection.tool_name.clone(),
                reason: "not permitted for this run".to_string(),
            })
        };
        let real_failure = || {
            Error::Tool(crate::error::ToolError::ExecutionFailed {
                name: selection.tool_name.clone(),
                reason: "connection refused".to_string(),
            })
        };

        for _ in 0..4 {
            worker
                .process_tool_result_job(&mut reason_ctx, &selection, Err(real_failure()))
                .await
                .expect("process result"); // safety: test
        }
        worker
            .process_tool_result_job(&mut reason_ctx, &selection, Err(refusal()))
            .await
            .expect("process result"); // safety: test
        assert_eq!(
            reason_ctx.messages.len(),
            5,
            "the refusal must stay visible to the model"
        );

        // Let the spawned failure writes land before reading the row back.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rows = db.get_broken_tools(5).await.expect("broken tools"); // safety: test
        assert!(
            rows.is_empty(),
            "four real failures plus one refusal stay below the threshold"
        );

        worker
            .process_tool_result_job(&mut reason_ctx, &selection, Err(real_failure()))
            .await
            .expect("process result"); // safety: test
        tokio::time::sleep(Duration::from_millis(200)).await;

        let rows = db.get_broken_tools(5).await.expect("broken tools"); // safety: test
        assert_eq!(rows.len(), 1, "only the fifth real failure breaks the tool");
        assert_eq!(rows[0].failure_count, 5, "the refusal was never counted");
    }

    /// WI#1266: an execution error whose detail quotes another tool's refusal
    /// is a real fault and must be recorded — only the outer refusal class is
    /// excluded.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn execution_error_quoting_a_refusal_is_still_recorded() {
        let (db, _tmp_dir) = crate::testing::test_db().await;
        let db = db as Arc<dyn Database>;
        let worker = make_worker_with_store(vec![], Arc::clone(&db)).await;
        let mut reason_ctx = ReasoningContext::new();
        let selection = ToolSelection {
            tool_name: "wi1266_quoting_tool".to_string(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call-wi1266-quote".to_string(),
        };

        let quoted_refusal =
            crate::tools::autonomous_unavailable_error("other_tool", "room@conf.example")
                .to_string();
        let failure = || {
            Error::Tool(crate::error::ToolError::ExecutionFailed {
                name: selection.tool_name.clone(),
                reason: format!("upstream said: {quoted_refusal}"),
            })
        };

        for _ in 0..5 {
            worker
                .process_tool_result_job(&mut reason_ctx, &selection, Err(failure()))
                .await
                .expect("process result"); // safety: test
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        let rows = db.get_broken_tools(5).await.expect("broken tools"); // safety: test
        assert_eq!(rows.len(), 1, "five real failures must break the tool");
        assert_eq!(rows[0].failure_count, 5);
    }

    async fn make_worker_with_message_tool()
    -> (Worker, Arc<MessageTool>, BroadcastCapture, BroadcastCapture) {
        let channel_manager = ChannelManager::new();
        let (gateway, gateway_captures) = RecordingBroadcastChannel::new("gateway");
        let (xmpp, xmpp_captures) = RecordingBroadcastChannel::new("xmpp");
        channel_manager.add(Box::new(gateway)).await;
        channel_manager.add(Box::new(xmpp)).await;

        let message_tool = Arc::new(MessageTool::new(Arc::new(channel_manager)));
        let worker = make_worker(vec![message_tool.clone()]).await;

        (worker, message_tool, gateway_captures, xmpp_captures)
    }

    #[test]
    fn test_tool_selection_preserves_call_id() {
        let selection = ToolSelection {
            tool_name: "memory_search".to_string(),
            parameters: serde_json::json!({"query": "test"}),
            reasoning: "Need to search memory".to_string(),
            alternatives: vec![],
            tool_call_id: "call_abc123".to_string(),
        };

        assert_eq!(selection.tool_call_id, "call_abc123"); // safety: test
        assert_ne!(
            /* safety: test */
            selection.tool_call_id, "tool_call_id",
            "tool_call_id must not be the hardcoded placeholder string"
        );
    }

    // Completion detection tests live in src/util.rs (the canonical location).
    // See: test_completion_signals, test_completion_negative, etc.

    #[tokio::test(start_paused = true)]
    async fn job_execution_trains_registry_estimates_once_per_completion() {
        let tool: Arc<dyn Tool> = Arc::new(SlowTool {
            tool_name: "calibrated_job_tool".into(),
            delay: Duration::from_secs(2),
        });
        let worker = make_worker(vec![tool.clone()]).await;
        let params = serde_json::json!({});
        let ctx = worker
            .deps
            .context_manager
            .get_context(worker.job_id)
            .await
            .unwrap();
        for _ in 0..5 {
            Worker::execute_tool_inner(&worker.deps, worker.job_id, tool.name(), &params)
                .await
                .unwrap();
        }
        let estimate = worker
            .deps
            .tools
            .estimates()
            .estimate(&ctx.user_id, tool.as_ref(), &params)
            .unwrap();
        assert_eq!(estimate.samples, 5);
        assert_eq!(estimate.duration, Duration::from_secs(2));
        assert_eq!(estimate.cost, None);
    }

    #[tokio::test]
    async fn test_parallel_speedup() {
        let tools: Vec<Arc<dyn Tool>> = (0..3)
            .map(|i| {
                Arc::new(SlowTool {
                    tool_name: format!("slow_{}", i),
                    delay: Duration::from_millis(200),
                }) as Arc<dyn Tool>
            })
            .collect();

        let worker = make_worker(tools).await;

        let selections: Vec<ToolSelection> = (0..3)
            .map(|i| ToolSelection {
                tool_name: format!("slow_{}", i),
                parameters: serde_json::json!({}),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: format!("call_{}", i),
            })
            .collect();

        let start = std::time::Instant::now();
        let results = worker.execute_tools_parallel(&selections).await;
        let elapsed = start.elapsed();

        assert_eq!(results.len(), 3); // safety: test
        for r in &results {
            assert!(r.result.is_ok(), "Tool should succeed"); // safety: test
        }
        assert!(
            /* safety: test */
            elapsed < Duration::from_millis(800),
            "Parallel execution took {:?}, expected < 800ms (sequential would be ~600ms)",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_result_ordering_preserved() {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(SlowTool {
                tool_name: "tool_a".into(),
                delay: Duration::from_millis(300),
            }),
            Arc::new(SlowTool {
                tool_name: "tool_b".into(),
                delay: Duration::from_millis(100),
            }),
            Arc::new(SlowTool {
                tool_name: "tool_c".into(),
                delay: Duration::from_millis(200),
            }),
        ];

        let worker = make_worker(tools).await;

        let selections = vec![
            ToolSelection {
                tool_name: "tool_a".into(),
                parameters: serde_json::json!({}),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: "call_a".into(),
            },
            ToolSelection {
                tool_name: "tool_b".into(),
                parameters: serde_json::json!({}),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: "call_b".into(),
            },
            ToolSelection {
                tool_name: "tool_c".into(),
                parameters: serde_json::json!({}),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: "call_c".into(),
            },
        ];

        let results = worker.execute_tools_parallel(&selections).await;

        assert!(results[0].result.as_ref().unwrap().contains("done_tool_a")); // safety: test
        assert!(results[1].result.as_ref().unwrap().contains("done_tool_b")); // safety: test
        assert!(results[2].result.as_ref().unwrap().contains("done_tool_c")); // safety: test
    }

    #[tokio::test]
    async fn test_missing_tool_produces_error_not_panic() {
        let worker = make_worker(vec![]).await;

        let selections = vec![ToolSelection {
            tool_name: "nonexistent_tool".into(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call_x".into(),
        }];

        let results = worker.execute_tools_parallel(&selections).await;
        assert_eq!(results.len(), 1); // safety: test
        assert!(
            /* safety: test */
            results[0].result.is_err(),
            "Missing tool should produce an error, not a panic"
        );
    }

    #[tokio::test]
    async fn test_mark_completed_twice_is_idempotent() {
        let worker = make_worker(vec![]).await;

        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        worker.mark_completed().await.unwrap(); // safety: test

        let ctx = worker
            .context_manager()
            .get_context(worker.job_id)
            .await
            .unwrap(); // safety: test
        assert_eq!(ctx.state, JobState::Completed); // safety: test

        // Second mark_completed should succeed (idempotent) rather than
        // erroring, matching the fix for the execution_loop / worker wrapper
        // race condition.
        let result = worker.mark_completed().await;
        assert!(
            /* safety: test */
            result.is_ok(),
            "Completed -> Completed transition should be idempotent"
        );

        // State should still be Completed
        let ctx = worker
            .context_manager()
            .get_context(worker.job_id)
            .await
            .unwrap();
        assert_eq!(ctx.state, JobState::Completed);
    }

    #[tokio::test]
    async fn stop_during_plan_cancels_job_without_calling_llm_or_tools() {
        let worker = make_worker(vec![]).await;
        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)
            })
            .await
            .unwrap()
            .unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        tx.send(WorkerMessage::Stop).await.unwrap();
        let reasoning = Reasoning::new(worker.deps.llm.clone());
        let mut ctx = ReasoningContext::new();
        let plan: ActionPlan = serde_json::from_value(serde_json::json!({
            "goal": "goal", "confidence": 1.0,
            "actions": [{"tool_name": "must_not_run", "parameters": {},
                "reasoning": "test", "expected_outcome": "must not execute"}]
        }))
        .unwrap();
        worker
            .execute_plan(&mut rx, &reasoning, &mut ctx, &plan)
            .await
            .unwrap();
        assert_eq!(
            worker
                .context_manager()
                .get_context(worker.job_id)
                .await
                .unwrap()
                .state,
            JobState::Cancelled
        );
        worker.mark_stopped().await.unwrap();
        assert!(ctx.messages.is_empty());
    }

    #[tokio::test]
    async fn text_only_progress_is_bounded_without_fabricating_success() {
        let worker = make_worker(vec![]).await;
        let (_tx, mut rx) = mpsc::channel(2);
        let delegate = JobDelegate {
            worker: &worker,
            rx: tokio::sync::Mutex::new(&mut rx),
            consecutive_rate_limits: std::sync::atomic::AtomicUsize::new(0),
            consecutive_text_only: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut ctx = ReasoningContext::new();
        for _ in 0..2 {
            assert!(matches!(
                delegate
                    .handle_text_response("I have completed step 1 of 10, moving on.", &mut ctx)
                    .await,
                TextAction::Continue
            ));
        }
        assert!(matches!(
            delegate
                .handle_text_response("I have completed step 1 of 10, moving on.", &mut ctx)
                .await,
            TextAction::Return(LoopOutcome::Failed(_))
        ));
        assert_ne!(
            worker
                .context_manager()
                .get_context(worker.job_id)
                .await
                .unwrap()
                .state,
            JobState::Completed
        );
    }

    #[tokio::test]
    async fn stop_signalled_worker_finishes_cancelled_not_completed() {
        let worker = make_worker(vec![]).await;
        let contexts = worker.deps.context_manager.clone();
        let id = worker.job_id;
        contexts
            .update_context(id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        let (tx, rx) = mpsc::channel(2);
        tx.send(WorkerMessage::Start).await.unwrap();
        tx.send(WorkerMessage::Stop).await.unwrap();
        worker.run(rx).await.unwrap();
        assert_eq!(
            contexts.get_context(id).await.unwrap().state,
            JobState::Cancelled
        );
    }

    /// Build a Worker with the given approval context.
    async fn make_worker_with_approval(
        tools: Vec<Arc<dyn Tool>>,
        approval_context: Option<crate::tools::ApprovalContext>,
    ) -> Worker {
        let registry = ToolRegistry::new();
        for t in tools {
            registry.register(t).await;
        }

        let cm = Arc::new(crate::context::ContextManager::new(5));
        let job_id = cm.create_job("test", "test job").await.unwrap(); // safety: test

        let deps = WorkerDeps {
            context_manager: cm,
            llm: Arc::new(StubLlm),
            safety: Arc::new(SafetyLayer::new(&SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            })),
            tools: Arc::new(registry),
            store: None,
            hooks: Arc::new(crate::hooks::HookRegistry::new()),
            timeout: Duration::from_secs(30),
            use_planning: false,
            sse_tx: None,
            approval_context,
            http_interceptor: None,
        };

        Worker::new(job_id, deps)
    }

    /// A tool that requires approval (UnlessAutoApproved).
    struct ApprovalTool;

    #[async_trait::async_trait]
    impl Tool for ApprovalTool {
        fn name(&self) -> &str {
            "needs_approval"
        }
        fn description(&self) -> &str {
            "Tool requiring approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<ToolOutput, crate::tools::ToolError> {
            Ok(ToolOutput::text(
                "approved",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(
            &self,
            _params: &serde_json::Value,
        ) -> crate::tools::ApprovalRequirement {
            crate::tools::ApprovalRequirement::UnlessAutoApproved
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    /// A tool that always requires approval.
    struct AlwaysApprovalTool;

    #[async_trait::async_trait]
    impl Tool for AlwaysApprovalTool {
        fn name(&self) -> &str {
            "always_approval"
        }
        fn description(&self) -> &str {
            "Tool always requiring approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<ToolOutput, crate::tools::ToolError> {
            Ok(ToolOutput::text(
                "always",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(
            &self,
            _params: &serde_json::Value,
        ) -> crate::tools::ApprovalRequirement {
            crate::tools::ApprovalRequirement::Always
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn test_approval_context_requires_explicit_allowed_tool_names() {
        let worker_blocked = make_worker_with_approval(vec![Arc::new(ApprovalTool)], None).await;
        let result = worker_blocked
            .execute_tool("needs_approval", &serde_json::json!({}))
            .await;
        assert!(
            /* safety: test */
            result.is_err(),
            "Should be blocked without approval context"
        );

        let worker_allowed = make_worker_with_approval(
            vec![Arc::new(ApprovalTool)],
            Some(crate::tools::ApprovalContext::autonomous_with_tools([
                "needs_approval".to_string(),
            ])),
        )
        .await;
        let result = worker_allowed
            .execute_tool("needs_approval", &serde_json::json!({}))
            .await;
        assert!(
            result.is_ok(),
            "Should be allowed when the tool is in the autonomous scope"
        ); // safety: test
    }

    #[tokio::test]
    async fn test_approval_context_blocks_always_unless_permitted() {
        let worker_blocked = make_worker_with_approval(
            vec![Arc::new(AlwaysApprovalTool)],
            Some(crate::tools::ApprovalContext::autonomous()),
        )
        .await;
        let result = worker_blocked
            .execute_tool("always_approval", &serde_json::json!({}))
            .await;
        assert!(
            /* safety: test */
            result.is_err(),
            "Always tool should be blocked without permission"
        );

        let worker_allowed = make_worker_with_approval(
            vec![Arc::new(AlwaysApprovalTool)],
            Some(crate::tools::ApprovalContext::autonomous_with_tools([
                "always_approval".to_string(),
            ])),
        )
        .await;
        let result = worker_allowed
            .execute_tool("always_approval", &serde_json::json!({}))
            .await;
        assert!(
            /* safety: test */
            result.is_ok(),
            "Always tool should be allowed with permission"
        );
    }

    #[tokio::test]
    async fn test_approval_context_returns_structured_autonomous_unavailable_error() {
        let worker = make_worker_with_approval(
            vec![Arc::new(AlwaysApprovalTool)],
            Some(crate::tools::ApprovalContext::autonomous()),
        )
        .await;

        let result = worker
            .execute_tool("always_approval", &serde_json::json!({}))
            .await;

        assert!(matches!(
            result,
            Err(Error::Tool(crate::error::ToolError::AutonomousUnavailable { name, .. }))
                if name == "always_approval"
        ));
    }

    #[tokio::test]
    async fn test_autonomous_unavailable_result_returns_to_model_for_recovery() {
        let worker = make_worker(vec![]).await;
        let mut reason_ctx = ReasoningContext::new();
        let selection = ToolSelection {
            tool_name: "always_approval".to_string(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call-disabled".to_string(),
        };
        let error = crate::error::ToolError::AutonomousUnavailable {
            name: selection.tool_name.clone(),
            reason: "Choose an allowed alternative or ask the user to run this interactively."
                .to_string(),
        }
        .into();

        worker
            .process_tool_result_job(&mut reason_ctx, &selection, Err(error))
            .await
            .unwrap();

        assert_eq!(reason_ctx.messages.len(), 1);
        assert_eq!(reason_ctx.messages[0].role, crate::llm::Role::Tool);
        assert!(
            reason_ctx.messages[0]
                .content
                .contains("Choose an allowed alternative")
        );
    }

    #[tokio::test]
    async fn test_token_budget_exceeded_fails_job() {
        let worker = make_worker(vec![]).await;

        // Transition to InProgress (required for mark_failed)
        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        // Set a token budget
        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.max_tokens = 100;
            })
            .await
            .unwrap(); // safety: test

        // Simulate adding tokens that exceed the budget
        let budget_result = worker
            .context_manager()
            .update_context(worker.job_id, |ctx| ctx.add_tokens(200))
            .await
            .unwrap(); // safety: test

        assert!(
            /* safety: test */
            budget_result.is_err(),
            "Should return error when token budget exceeded"
        );

        // Verify that mark_failed transitions job to Failed
        worker
            .mark_failed(&budget_result.unwrap_err().to_string())
            .await
            .unwrap(); // safety: test
        let ctx = worker
            .context_manager()
            .get_context(worker.job_id)
            .await
            .unwrap(); // safety: test
        assert_eq!(ctx.state, JobState::Failed); // safety: test
    }

    #[tokio::test]
    async fn test_iteration_cap_marks_failed_not_stuck() {
        let worker = make_worker(vec![]).await;

        // Transition to InProgress (required for mark_failed)
        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        // Simulate what the execution loop does when max_iterations is exceeded
        worker
            .mark_failed("Maximum iterations exceeded: job hit the iteration cap")
            .await
            .unwrap(); // safety: test

        let ctx = worker
            .context_manager()
            .get_context(worker.job_id)
            .await
            .unwrap(); // safety: test
        assert_eq!(
            /* safety: test */
            ctx.state,
            JobState::Failed,
            "Iteration cap should transition to Failed, not Stuck"
        );
    }

    /// Regression test: selections_to_tool_calls must preserve tool_call_id
    /// so that tool_result messages match the assistant_with_tool_calls message
    /// and are not treated as orphaned by sanitize_tool_messages.
    #[test]
    fn test_selections_to_tool_calls_preserves_ids() {
        let selections = vec![
            ToolSelection {
                tool_name: "search".into(),
                parameters: serde_json::json!({"q": "test"}),
                reasoning: "Need to search".into(),
                alternatives: vec![],
                tool_call_id: "call_abc".into(),
            },
            ToolSelection {
                tool_name: "fetch".into(),
                parameters: serde_json::json!({"url": "https://example.com"}),
                reasoning: "Need to fetch".into(),
                alternatives: vec![],
                tool_call_id: "call_def".into(),
            },
        ];

        let tool_calls = selections_to_tool_calls(&selections);

        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0].id, "call_abc");
        assert_eq!(tool_calls[0].name, "search");
        assert_eq!(tool_calls[1].id, "call_def");
        assert_eq!(tool_calls[1].name, "fetch");
    }

    /// Regression test: when select_tools returns selections with reasoning,
    /// the reasoning text should be preserved as content in the RespondResult
    /// so it appears in the assistant_with_tool_calls message. Without this,
    /// the LLM's reasoning context is lost and subsequent turns lack context.
    #[test]
    fn test_reasoning_text_extraction_from_selections() {
        // Simulate what call_llm does: extract first non-empty reasoning
        let selections = [
            ToolSelection {
                tool_name: "search".into(),
                parameters: serde_json::json!({}),
                reasoning: "I need to search for relevant information".into(),
                alternatives: vec![],
                tool_call_id: "call_1".into(),
            },
            ToolSelection {
                tool_name: "fetch".into(),
                parameters: serde_json::json!({}),
                reasoning: "I need to search for relevant information".into(),
                alternatives: vec![],
                tool_call_id: "call_2".into(),
            },
        ];

        let reasoning_text = selections
            .iter()
            .find_map(|sel| (!sel.reasoning.is_empty()).then_some(sel.reasoning.clone()));

        assert_eq!(
            reasoning_text.as_deref(),
            Some("I need to search for relevant information"),
            "Reasoning text should be extracted from first non-empty selection"
        );

        // Empty reasoning should result in None
        let empty_selections = [ToolSelection {
            tool_name: "echo".into(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call_3".into(),
        }];

        let empty_reasoning = empty_selections
            .iter()
            .find_map(|sel| (!sel.reasoning.is_empty()).then_some(sel.reasoning.clone()));

        assert!(
            empty_reasoning.is_none(),
            "Empty reasoning should not be included as content"
        );
    }

    /// When the first selection has empty reasoning but a subsequent one has
    /// non-empty reasoning, find_map should skip the empty one and return the
    /// first non-empty reasoning.
    #[test]
    fn test_reasoning_text_skips_empty_first_selection() {
        let selections = [
            ToolSelection {
                tool_name: "echo".into(),
                parameters: serde_json::json!({}),
                reasoning: String::new(),
                alternatives: vec![],
                tool_call_id: "call_1".into(),
            },
            ToolSelection {
                tool_name: "search".into(),
                parameters: serde_json::json!({}),
                reasoning: "Found the answer in the second selection".into(),
                alternatives: vec![],
                tool_call_id: "call_2".into(),
            },
            ToolSelection {
                tool_name: "fetch".into(),
                parameters: serde_json::json!({}),
                reasoning: "Third selection reasoning".into(),
                alternatives: vec![],
                tool_call_id: "call_3".into(),
            },
        ];

        let reasoning_text = selections
            .iter()
            .find_map(|sel| (!sel.reasoning.is_empty()).then_some(sel.reasoning.clone()));

        assert_eq!(
            reasoning_text.as_deref(),
            Some("Found the answer in the second selection"),
            "Should skip empty first reasoning and return the first non-empty one"
        );
    }

    #[test]
    fn test_store_fallback_in_metadata_roundtrip() {
        use crate::context::FallbackDeliverable;

        let mut ctx = JobContext::new("Test", "fallback roundtrip");
        let memory = crate::context::Memory::new(ctx.job_id);
        let fb = FallbackDeliverable::build(&ctx, &memory, "test failure");

        // Store into metadata
        store_fallback_in_metadata(&mut ctx, Some(&fb));

        // Verify it's stored and can be deserialized back
        let stored = ctx.metadata.get("fallback_deliverable");
        assert!(stored.is_some(), "fallback missing from metadata"); // safety: test

        let recovered: FallbackDeliverable =
            serde_json::from_value(stored.unwrap().clone()).expect("deserialize fallback"); // safety: test
        assert_eq!(recovered.failure_reason, "test failure"); // safety: test
        assert!(!recovered.partial); // safety: test
    }

    #[test]
    fn test_store_fallback_handles_non_object_metadata() {
        use crate::context::FallbackDeliverable;

        let mut ctx = JobContext::new("Test", "non-object metadata");
        ctx.metadata = serde_json::json!("not an object");

        let memory = crate::context::Memory::new(ctx.job_id);
        let fb = FallbackDeliverable::build(&ctx, &memory, "failed");

        store_fallback_in_metadata(&mut ctx, Some(&fb));

        // Must normalize to object and store
        assert!(ctx.metadata.is_object()); // safety: test
        assert!(ctx.metadata.get("fallback_deliverable").is_some()); // safety: test
    }

    #[test]
    fn test_store_fallback_none_is_noop() {
        let mut ctx = JobContext::new("Test", "noop");
        let original = ctx.metadata.clone();

        store_fallback_in_metadata(&mut ctx, None);

        assert_eq!(ctx.metadata, original); // safety: test
    }

    /// WI#302: stop-signalled loops must not fall through to mark_completed.
    #[test]
    fn test_loop_ended_via_stop_detects_stop_outcomes() {
        let pending = crate::agent::session::PendingApproval {
            request_id: Uuid::new_v4(),
            tool_name: "tool".to_string(),
            parameters: serde_json::json!({}),
            display_parameters: serde_json::json!({}),
            description: "desc".to_string(),
            tool_call_id: "call-1".to_string(),
            context_messages: Vec::new(),
            deferred_tool_calls: Vec::new(),
            user_timezone: None,
            allow_always: false,
        };
        assert!(loop_ended_via_stop(Some(&LoopOutcome::Stopped)));
        assert!(loop_ended_via_stop(Some(&LoopOutcome::NeedApproval(
            Box::new(pending)
        ))));
        assert!(!loop_ended_via_stop(Some(&LoopOutcome::Response(
            "done".to_string()
        ))));
        assert!(!loop_ended_via_stop(Some(&LoopOutcome::MaxIterations)));
        assert!(!loop_ended_via_stop(Some(&LoopOutcome::Failed(
            "boom".to_string()
        ))));
        // Plan-phase early return (state already resolved) is not a stop.
        assert!(!loop_ended_via_stop(None));
    }

    #[tokio::test]
    async fn autonomous_message_tool_ignores_stale_gateway_context_when_routine_metadata_targets_xmpp()
     {
        let (worker, message_tool, gateway_captures, xmpp_captures) =
            make_worker_with_message_tool().await;

        message_tool
            .set_context(
                Some("gateway".to_string()),
                Some("stale-gateway-target".to_string()),
            )
            .await;

        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| {
                ctx.user_id = "xmpp".to_string();
                ctx.metadata = serde_json::json!({
                    "notify_channel": "xmpp",
                    "owner_id": "owner-scope",
                });
                Ok::<(), String>(())
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let result = worker
            .execute_tool(
                "message",
                &serde_json::json!({"content": "hello from routine"}),
            )
            .await
            .unwrap(); // safety: test
        assert!(
            result.contains("xmpp:owner-scope"),
            "expected xmpp owner-scope routing, got: {result}"
        );

        assert!(gateway_captures.lock().await.is_empty());
        let xmpp = xmpp_captures.lock().await.clone();
        assert_eq!(xmpp.len(), 1);
        assert_eq!(xmpp[0].0, "owner-scope");
        assert_eq!(xmpp[0].1.content, "hello from routine");
    }

    /// WI#1203: a tool error whose body echoes a credential must never reach
    /// a daemon log sink, while the tool name and duration still do. The
    /// marker is an unregistered synthetic value, so only dropping the error
    /// field can keep it out — a disabled log level cannot pass.
    #[tokio::test]
    async fn job_tool_failure_logs_no_error_body() {
        use crate::testing::pairing_diagnostics::{self, DiagnosticCapture};

        const MARKER: &str = "wi1203-job-marker";
        const TOOL_NAME: &str = "wi1203_failing_job_tool";

        struct FailingJobTool;

        #[async_trait::async_trait]
        impl Tool for FailingJobTool {
            fn name(&self) -> &str {
                TOOL_NAME
            }
            fn description(&self) -> &str {
                "Returns an error body carrying a private marker"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }
            async fn execute(
                &self,
                _params: serde_json::Value,
                _ctx: &JobContext,
            ) -> Result<ToolOutput, ToolExecError> {
                Err(ToolExecError::ExecutionFailed(format!(
                    "401 invalid token {MARKER}"
                )))
            }
            fn requires_sanitization(&self) -> bool {
                false
            }
        }

        let worker = make_worker(vec![Arc::new(FailingJobTool)]).await;
        let selection = ToolSelection {
            tool_name: TOOL_NAME.to_string(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call-failed".to_string(),
        };
        let mut reason_ctx = ReasoningContext::new();

        let mut capture = DiagnosticCapture::new();
        let guard = capture.install_debug();
        let outcome = worker
            .execute_tool(&selection.tool_name, &selection.parameters)
            .await;
        assert!(
            outcome
                .as_ref()
                .is_err_and(|e| e.to_string().contains(MARKER))
        );
        // The normal result handler also emits a warning at the default log level.
        worker
            .process_tool_result_job(&mut reason_ctx, &selection, outcome)
            .await
            .unwrap();
        capture.emit_scrubber_control();
        drop(guard);

        assert_eq!(reason_ctx.messages.len(), 1);
        for (sink, text) in capture.sink_texts() {
            pairing_diagnostics::assert_present(sink, &text, TOOL_NAME, "tool name");
            pairing_diagnostics::assert_present(sink, &text, "elapsed_ms", "elapsed time");
            pairing_diagnostics::assert_present(sink, &text, "Job tool call failed", "job warning");
            pairing_diagnostics::assert_present_field(
                sink,
                &text,
                "job",
                &worker.job_id.to_string(),
                "job id",
            );
            pairing_diagnostics::assert_present_field(
                sink,
                &text,
                "status",
                "failed",
                "failure status",
            );
            pairing_diagnostics::assert_absent(sink, &text, MARKER, "tool error body");
        }
        pairing_diagnostics::assert_positive_control(&mut capture);
    }
}

/// WI#1209: job updates belong to the job owner, and a failed tool's upstream
/// error must not reach subscribers or the stored job timeline.
#[cfg(all(test, feature = "libsql"))]
mod owner_scope_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio_stream::StreamExt;

    use crate::channels::web::sse::SseManager;
    use crate::channels::web::types::SseEvent;
    use crate::config::SafetyConfig;
    use crate::context::{ContextManager, JobContext};
    use crate::db::recording::RecordingDb;
    use crate::db::{Database, JobStore, SandboxStore};
    use crate::llm::{ReasoningContext, ToolSelection};
    use crate::safety::SafetyLayer;
    use crate::tools::{Tool, ToolError as ToolExecError, ToolOutput, ToolRegistry};

    use super::{Worker, WorkerDeps};

    const OWNER: &str = "wi1209-owner";
    const OTHER: &str = "wi1209-other";
    const TOOL_NAME: &str = "wi1209_failing_job_tool";
    /// An ordinary private marker: no credential shape for any scrubber to match.
    const PRIVATE_MARKER: &str = "wi1209-private-upstream-detail";
    /// A second, token-shaped control, asserted independently of the plain marker.
    const TOKEN_MARKER: &str = "sk-wi1209-abcdef0123456789abcdef0123456789";

    struct StubLlm;

    #[async_trait]
    impl crate::llm::LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (rust_decimal::Decimal, rust_decimal::Decimal) {
            (rust_decimal::Decimal::ZERO, rust_decimal::Decimal::ZERO)
        }
        async fn complete(
            &self,
            _req: crate::llm::CompletionRequest,
        ) -> Result<crate::llm::CompletionResponse, crate::error::LlmError> {
            unimplemented!("stub")
        }
        async fn complete_with_tools(
            &self,
            _req: crate::llm::ToolCompletionRequest,
        ) -> Result<crate::llm::ToolCompletionResponse, crate::error::LlmError> {
            unimplemented!("stub")
        }
    }

    /// A tool whose failure body carries both markers.
    struct LeakyTool;

    #[async_trait]
    impl Tool for LeakyTool {
        fn name(&self) -> &str {
            TOOL_NAME
        }
        fn description(&self) -> &str {
            "Fails with a private upstream error body"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolExecError> {
            Err(ToolExecError::ExecutionFailed(format!(
                "upstream rejected request: {PRIVATE_MARKER} {TOKEN_MARKER}"
            )))
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    fn selection() -> ToolSelection {
        ToolSelection {
            tool_name: TOOL_NAME.to_string(),
            parameters: serde_json::json!({}),
            reasoning: String::new(),
            alternatives: vec![],
            tool_call_id: "call-wi1209".to_string(),
        }
    }

    /// A worker whose job is owned by `owner`, wired to `sse` and a recording store.
    async fn scoped_worker(
        owner: Option<&str>,
        sse: Arc<SseManager>,
        db: Arc<dyn Database>,
    ) -> (Worker, Arc<RecordingDb>) {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(LeakyTool)).await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = match owner {
            Some(owner) => cm.create_job_for_user(owner, "test", "test job").await,
            None => cm.create_job("test", "test job").await,
        }
        .expect("create job"); // safety: test

        let recording = Arc::new(RecordingDb::new(db));
        // `job_events.job_id` has a foreign key to `agent_jobs`, so the job row
        // must exist before any event can land.
        let ctx = cm.get_context(job_id).await.expect("job context"); // safety: test
        recording.save_job(&ctx).await.expect("save job"); // safety: test
        let deps = WorkerDeps {
            context_manager: cm,
            llm: Arc::new(StubLlm),
            safety: Arc::new(SafetyLayer::new(&SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            })),
            tools: Arc::new(registry),
            store: Some(recording.clone() as Arc<dyn Database>),
            hooks: Arc::new(crate::hooks::HookRegistry::new()),
            timeout: std::time::Duration::from_secs(30),
            use_planning: false,
            sse_tx: Some(sse),
            approval_context: None,
            http_interceptor: None,
        };
        (Worker::new(job_id, deps), recording)
    }

    /// Drive one failing tool call through the real result handler.
    async fn run_failed_tool(worker: &Worker) {
        let mut reason_ctx = ReasoningContext::new();
        let outcome = worker.execute_tool(TOOL_NAME, &serde_json::json!({})).await;
        assert!(
            outcome.is_err(),
            "the tool must fail for this test to mean anything"
        );
        worker
            .process_tool_result_job(&mut reason_ctx, &selection(), outcome)
            .await
            .expect("process result"); // safety: test
    }

    fn is_job_event(event: &SseEvent) -> bool {
        matches!(
            event,
            SseEvent::JobMessage { .. }
                | SseEvent::JobToolUse { .. }
                | SseEvent::JobToolResult { .. }
                | SseEvent::JobStatus { .. }
                | SseEvent::JobResult { .. }
        )
    }

    fn events_mention(events: &[SseEvent], needle: &str) -> bool {
        events
            .iter()
            .any(|e| serde_json::to_string(e).is_ok_and(|json| json.contains(needle)))
    }

    /// The live stream of one subscriber, drained without blocking.
    async fn drain(stream: &mut (impl StreamExt<Item = SseEvent> + Unpin)) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await
        {
            events.push(event);
        }
        events
    }

    /// Wait for the fire-and-forget `save_job_event` tasks to land.
    async fn stored_events(
        recording: &RecordingDb,
        job_id: uuid::Uuid,
    ) -> Vec<crate::history::JobEventRecord> {
        for _ in 0..50 {
            if let Ok(events) = recording.list_job_events(job_id, Some(50)).await
                && events.len() >= 2
            {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Vec::new()
    }

    #[tokio::test]
    async fn owner_keeps_job_events_and_other_users_get_none() {
        let (db, _dir) = crate::testing::test_db().await;
        let sse = Arc::new(SseManager::new());
        let mut owner_stream = Box::pin(
            sse.subscribe_raw(Some(OWNER.to_string()))
                .expect("owner subscribe"), // safety: test
        );
        let mut other_stream = Box::pin(
            sse.subscribe_raw(Some(OTHER.to_string()))
                .expect("other subscribe"), // safety: test
        );
        let mut unscoped_stream = Box::pin(sse.subscribe_raw(None).expect("unscoped subscribe")); // safety: test

        let (worker, recording) = scoped_worker(Some(OWNER), sse.clone(), db).await;
        let job_id = worker.job_id;
        run_failed_tool(&worker).await;
        // An ordinary global heartbeat must still reach everybody.
        sse.broadcast(SseEvent::Heartbeat);

        let owner_events = drain(&mut owner_stream).await;
        let other_events = drain(&mut other_stream).await;
        let unscoped_events = drain(&mut unscoped_stream).await;

        // Positive owner control: the owner keeps both job events.
        let owner_job_events: Vec<_> = owner_events.iter().filter(|e| is_job_event(e)).collect();
        assert_eq!(
            owner_job_events.len(),
            2,
            "owner must receive tool_use and tool_result: {owner_events:?}"
        );
        assert!(
            owner_events
                .iter()
                .any(|e| matches!(e, SseEvent::Heartbeat))
        );

        // The other user and an unscoped subscriber get no job data at all.
        assert!(
            other_events.iter().all(|e| !is_job_event(e)),
            "other user received job data: {other_events:?}"
        );
        assert!(
            unscoped_events.iter().all(|e| !is_job_event(e)),
            "unscoped subscriber received job data: {unscoped_events:?}"
        );
        assert!(
            other_events
                .iter()
                .any(|e| matches!(e, SseEvent::Heartbeat))
        );
        assert!(
            unscoped_events
                .iter()
                .any(|e| matches!(e, SseEvent::Heartbeat))
        );

        // Neither marker reaches the owner through the live stream.
        for marker in [PRIVATE_MARKER, TOKEN_MARKER] {
            assert!(
                !events_mention(&owner_events, marker),
                "live stream leaked {marker}"
            );
        }

        // ...nor through what is handed to storage.
        let stored = stored_events(&recording, job_id).await;
        assert_eq!(stored.len(), 2, "both job events must be persisted");
        for frame in owner_job_events {
            let wire = serde_json::to_value(frame).expect("owner frame"); // safety: test
            assert!(wire["event_id"].is_string());
            assert!(stored.iter().any(|row| {
                let id = crate::history::ActivityId::from_stamped(&row.data);
                serde_json::json!(id) == wire["event_id"]
                    && frame.event_name() == format!("job_{}", row.event_type)
            }));
        }
        for record in &stored {
            let json = record.data.to_string();
            for marker in [PRIVATE_MARKER, TOKEN_MARKER] {
                assert!(
                    !json.contains(marker),
                    "stored event leaked {marker}: {json}"
                );
            }
        }
        // The stored failure preview keeps the tool identity.
        assert!(
            stored
                .iter()
                .any(|r| r.event_type == "tool_result" && r.data.to_string().contains(TOOL_NAME)),
            "stored failure preview must keep the tool identity"
        );
    }

    #[tokio::test]
    async fn job_without_owner_broadcasts_nothing() {
        let (db, _dir) = crate::testing::test_db().await;
        let sse = Arc::new(SseManager::new());
        let mut unscoped_stream = Box::pin(sse.subscribe_raw(None).expect("subscribe")); // safety: test
        let mut owner_stream = Box::pin(
            sse.subscribe_raw(Some(OWNER.to_string()))
                .expect("subscribe"), // safety: test
        );

        // A job created through the default-owner path, then emptied so the
        // owner cannot be resolved at event time.
        let (worker, _recording) = scoped_worker(None, sse.clone(), db).await;
        worker
            .context_manager()
            .update_context(worker.job_id, |ctx| ctx.user_id.clear())
            .await
            .expect("update context"); // safety: test
        run_failed_tool(&worker).await;
        sse.broadcast(SseEvent::Heartbeat);

        for (label, events) in [
            ("unscoped", drain(&mut unscoped_stream).await),
            ("owner", drain(&mut owner_stream).await),
        ] {
            assert!(
                events.iter().all(|e| !is_job_event(e)),
                "{label} subscriber received job data without a known owner: {events:?}"
            );
            assert!(events.iter().any(|e| matches!(e, SseEvent::Heartbeat)));
        }
    }
}
