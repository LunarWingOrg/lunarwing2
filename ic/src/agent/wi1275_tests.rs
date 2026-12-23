//! WI#1275 acceptance tests: the interactive lane must classify a tool call
//! before it touches `tool_failures`.
//!
//! Two-name regression (crucible #note_36512, kumo #note_36515): seed an
//! incident for X and for Y, run X successfully, deny Y. X must be cleared,
//! Y must keep both counters, and a refusal must never write a row.

#[cfg(feature = "libsql")]
mod wi1275 {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use rust_decimal::Decimal;
    use tokio::sync::Mutex;

    use crate::agent::agent_loop::{Agent, AgentDeps};
    use crate::agent::cost_guard::{CostGuard, CostGuardConfig};
    use crate::agent::dispatcher::{ToolFailureVerdict, classify_tool_result};
    use crate::agent::session::Session;
    use crate::agent::submission::SubmissionResult;
    use crate::channels::{ChannelManager, IncomingMessage};
    use crate::config::{AgentConfig, SafetyConfig, SkillsConfig};
    use crate::context::{ContextManager, JobContext};
    use crate::db::Database;
    use crate::error::Error;
    use crate::error::ToolError as PipelineToolError;
    use crate::hooks::HookRegistry;
    use crate::llm::{
        ChatMessage, CompletionRequest, CompletionResponse, FinishReason, LlmProvider, ToolCall,
        ToolCompletionRequest, ToolCompletionResponse,
    };
    use crate::safety::SafetyLayer;
    use crate::tools::{ApprovalRequirement, Tool, ToolError, ToolOutput, ToolRegistry};

    /// A tool whose name decides whether it needs approval and what it does.
    struct IncidentFixture {
        name: &'static str,
        seen: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Tool for IncidentFixture {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "WI#1275 incident fixture"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
            if self.name == "y" {
                ApprovalRequirement::Always
            } else {
                ApprovalRequirement::Never
            }
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.name);
            Ok(ToolOutput::text("fixture ran", Duration::ZERO))
        }
    }

    /// Answers the first request with `calls`, then with plain text.
    struct OneBatchProvider {
        calls: Vec<ToolCall>,
        requests: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
    }

    #[async_trait]
    impl LlmProvider for OneBatchProvider {
        fn model_name(&self) -> &str {
            "wi1275-batch"
        }

        fn cost_per_token(&self) -> (Decimal, Decimal) {
            (Decimal::ZERO, Decimal::ZERO)
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, crate::error::LlmError> {
            Ok(CompletionResponse {
                content: "done".to_string(),
                reasoning: None,
                input_tokens: 0,
                output_tokens: 1,
                reasoning_tokens: 0,
                finish_reason: FinishReason::Stop,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            })
        }

        async fn complete_with_tools(
            &self,
            request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, crate::error::LlmError> {
            let index = {
                let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
                requests.push(request.messages.clone());
                requests.len() - 1
            };
            let tool_calls = if index == 0 {
                self.calls.clone()
            } else {
                Vec::new()
            };
            Ok(ToolCompletionResponse {
                content: tool_calls.is_empty().then(|| "done".to_string()),
                finish_reason: if tool_calls.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolUse
                },
                tool_calls,
                reasoning: None,
                input_tokens: 0,
                output_tokens: 1,
                reasoning_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            })
        }
    }

    fn batch_calls(names: &[&'static str]) -> Vec<ToolCall> {
        names
            .iter()
            .enumerate()
            .map(|(index, name)| ToolCall {
                id: crate::llm::generate_tool_call_id(0, index),
                name: (*name).to_string(),
                arguments: serde_json::json!({}),
                reasoning: None,
            })
            .collect()
    }

    /// Seed an open incident: five failures and one repair attempt, so
    /// `get_broken_tools(5)` selects the tool.
    async fn seed_incident(db: &Arc<dyn Database>, name: &str) {
        for _ in 0..5 {
            db.record_tool_failure(name, "seed")
                .await
                .expect("seed failure"); // safety: test
        }
        db.increment_repair_attempts(name)
            .await
            .expect("seed repair attempt"); // safety: test
        let broken = db.get_broken_tools(5).await.expect("broken tools"); // safety: test
        let selected = broken.iter().any(|row| row.name == name);
        assert!(selected, "{name} must be selected before the turn"); // safety: test
    }

    async fn counters(db: &Arc<dyn Database>, name: &str) -> Option<(u32, u32)> {
        db.get_broken_tools(0)
            .await
            .expect("rows") // safety: test
            .into_iter()
            .find(|row| row.name == name)
            .map(|row| (row.failure_count, row.repair_attempts))
    }

    /// Wait for the detached `note_tool_success` write to land.
    async fn await_cleared(db: &Arc<dyn Database>, name: &str) {
        for _ in 0..200 {
            if counters(db, name).await == Some((0, 0)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn agent_with(
        db: &Arc<dyn Database>,
        names: &[&'static str],
        seen: Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> (Agent, Arc<OneBatchProvider>) {
        let tools = Arc::new(ToolRegistry::new());
        for name in names {
            tools.register_sync(Arc::new(IncidentFixture {
                name,
                seen: Arc::clone(&seen),
            }));
        }
        let provider = Arc::new(OneBatchProvider {
            calls: batch_calls(names),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let deps = AgentDeps {
            owner_id: "default".to_string(),
            vision_service_url: None,
            store: Some(Arc::clone(db)),
            container_job_manager: None,
            external_worker_manager: None,
            llm: provider.clone(),
            cheap_llm: None,
            safety: Arc::new(SafetyLayer::new(&SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            })),
            tools,
            workspace: None,
            extension_manager: None,
            skill_registry: None,
            skill_catalog: None,
            skills_config: SkillsConfig::default(),
            hooks: Arc::new(HookRegistry::new()),
            cost_guard: Arc::new(CostGuard::new(CostGuardConfig::default())),
            sse_tx: None,
            http_interceptor: None,
            transcription: None,
            document_extraction: None,
            vision_enrichment: None,
            sandbox_readiness: Arc::new(
                crate::agent::routine_engine::SandboxReadinessProbe::fixed(
                    crate::agent::routine_engine::SandboxReadiness::DisabledByConfig,
                ),
            ),
            builder: None,
            llm_backend: "lunarwing_cloud".to_string(),
            coordination_gate: None,
            coordination_prompt_policy: None,
            coordination_coalesce: None,
        };
        let agent = Agent::new(
            AgentConfig::for_testing(),
            deps,
            Arc::new(ChannelManager::new()),
            None,
            None,
            None,
            Some(Arc::new(ContextManager::new(1))),
            None,
        );
        (agent, provider)
    }

    fn new_session() -> (Arc<Mutex<Session>>, uuid::Uuid) {
        let mut session = Session::new("wi1275-user");
        let thread = session.create_thread();
        thread.start_turn("hello");
        let id = thread.id;
        (Arc::new(Mutex::new(session)), id)
    }

    /// Run one interactive batch that stops at the approval gate for `y`.
    /// Returns the pending request id so the caller can deny or approve it.
    async fn run_to_gate(
        agent: &Agent,
        session: &Arc<Mutex<Session>>,
        thread_id: uuid::Uuid,
        message: &IncomingMessage,
    ) -> uuid::Uuid {
        let outcome = agent
            .run_agentic_loop(
                message,
                Arc::clone(session),
                thread_id,
                vec![ChatMessage::user("hello")],
            )
            .await
            .expect("loop runs"); // safety: test
        match outcome {
            crate::agent::dispatcher::AgenticLoopResult::NeedApproval { pending } => {
                let request_id = pending.request_id;
                session
                    .lock()
                    .await
                    .threads
                    .get_mut(&thread_id)
                    .expect("thread") // safety: test
                    .await_approval(*pending);
                request_id
            }
            crate::agent::dispatcher::AgenticLoopResult::Response(_) => {
                panic!("expected an approval gate") // safety: test assertion
            }
        }
    }

    /// The acceptance test: X executes and clears; Y is denied and keeps both
    /// counters; the refusal writes nothing.
    #[tokio::test]
    async fn executed_tool_clears_and_denied_tool_is_untouched() {
        let (db, _tmp) = crate::testing::test_db().await;
        seed_incident(&db, "x").await;
        seed_incident(&db, "y").await;

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (agent, _provider) = agent_with(&db, &["x", "y"], Arc::clone(&seen)).await;
        let message = IncomingMessage::new("test", "wi1275-user", "hello");
        let (session, thread_id) = new_session();

        let request_id = run_to_gate(&agent, &session, thread_id, &message).await;
        await_cleared(&db, "x").await;

        assert_eq!(
            counters(&db, "x").await,
            Some((0, 0)),
            "an executed success still clears its own incident"
        );
        assert_eq!(
            counters(&db, "y").await,
            Some((5, 1)),
            "the gated call must keep both counters"
        );

        let denied = agent
            .process_approval(
                &message,
                Arc::clone(&session),
                thread_id,
                Some(request_id),
                false,
                false,
            )
            .await
            .expect("denial processed"); // safety: test
        assert!(
            matches!(denied, SubmissionResult::Response { .. }),
            "a denial finishes the turn with a response"
        );

        assert_eq!(
            counters(&db, "y").await,
            Some((5, 1)),
            "a denial must neither clear nor count"
        );
        assert_eq!(
            counters(&db, "x").await,
            Some((0, 0)),
            "the denial must not disturb the executed tool"
        );
        let ran = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(ran, vec!["x"], "only x may execute");
    }

    /// Same shape with two runnable tools and a gated third.
    #[tokio::test]
    async fn two_runnable_tools_clear_and_the_gated_third_is_untouched() {
        let (db, _tmp) = crate::testing::test_db().await;
        for name in ["x", "z", "y"] {
            seed_incident(&db, name).await;
        }

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (agent, _provider) = agent_with(&db, &["x", "z", "y"], Arc::clone(&seen)).await;
        let message = IncomingMessage::new("test", "wi1275-user", "hello");
        let (session, thread_id) = new_session();

        let request_id = run_to_gate(&agent, &session, thread_id, &message).await;
        await_cleared(&db, "x").await;
        await_cleared(&db, "z").await;

        assert_eq!(counters(&db, "x").await, Some((0, 0)));
        assert_eq!(counters(&db, "z").await, Some((0, 0)));
        assert_eq!(
            counters(&db, "y").await,
            Some((5, 1)),
            "the gated third tool keeps its incident"
        );

        agent
            .process_approval(
                &message,
                Arc::clone(&session),
                thread_id,
                Some(request_id),
                false,
                false,
            )
            .await
            .expect("denial processed"); // safety: test

        assert_eq!(counters(&db, "y").await, Some((5, 1)));
        let mut ran = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ran.sort_unstable();
        assert_eq!(ran, vec!["x", "z"], "the gated call never executes");
    }

    /// Denial-only control: a denied call writes no row at all.
    #[tokio::test]
    async fn denial_only_control_writes_no_row() {
        let (db, _tmp) = crate::testing::test_db().await;

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (agent, _provider) = agent_with(&db, &["y"], Arc::clone(&seen)).await;
        let message = IncomingMessage::new("test", "wi1275-user", "hello");
        let (session, thread_id) = new_session();

        let request_id = run_to_gate(&agent, &session, thread_id, &message).await;
        agent
            .process_approval(
                &message,
                Arc::clone(&session),
                thread_id,
                Some(request_id),
                false,
                false,
            )
            .await
            .expect("denial processed"); // safety: test

        assert_eq!(
            counters(&db, "y").await,
            None,
            "a denial must not create a tool_failures row"
        );
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "the denied tool never runs"
        );
    }

    #[test]
    fn quoted_refusals_do_not_override_the_execution_outcome() {
        for payload in [
            r#"{"message":"connection refused"}"#,
            r#"{"detail":"not allowed by policy"}"#,
            r#"{"reason":"the user denied the request"}"#,
            r#"{"status":"previous attempt required approval and was not run"}"#,
        ] {
            for output in [payload.to_string(), serde_json::json!(payload).to_string()] {
                assert_eq!(classify_tool_result(&Ok(output)), ToolFailureVerdict::Clear);
            }
        }
        let fault = Err(Error::Tool(PipelineToolError::ExecutionFailed {
            name: "x".to_string(),
            reason: "lunarwing:refusal: quoted output".to_string(),
        }));
        assert_eq!(classify_tool_result(&fault), ToolFailureVerdict::Keep);
    }

    /// The classifier is the gate: a refusal must never read as a success.
    #[test]
    fn refusals_are_never_classified_as_clearing() {
        let refusal = Err(Error::Tool(PipelineToolError::AutonomousUnavailable {
            name: "y".to_string(),
            reason: "not permitted for this run".to_string(),
        }));
        assert_eq!(
            classify_tool_result(&refusal),
            ToolFailureVerdict::Untouched
        );

        let disabled = Err(Error::Tool(PipelineToolError::Disabled {
            name: "y".to_string(),
            reason: "policy".to_string(),
        }));
        assert_eq!(
            classify_tool_result(&disabled),
            ToolFailureVerdict::Untouched
        );

        let auth = Err(Error::Tool(PipelineToolError::AuthRequired {
            name: "y".to_string(),
        }));
        assert_eq!(classify_tool_result(&auth), ToolFailureVerdict::Untouched);

        // An Ok payload that reports its own refusal is still not a success.
        let refused_ok =
            Ok(serde_json::json!({"refused": true, "reason": "needs approval"}).to_string());
        assert_eq!(
            classify_tool_result(&refused_ok),
            ToolFailureVerdict::Untouched
        );

        // A real fault keeps the incident, and a real success clears it.
        let fault = Err(Error::Tool(PipelineToolError::ExecutionFailed {
            name: "x".to_string(),
            reason: "connection refused".to_string(),
        }));
        assert_eq!(classify_tool_result(&fault), ToolFailureVerdict::Keep);

        let success = Ok(serde_json::json!({"result": "ok"}).to_string());
        assert_eq!(classify_tool_result(&success), ToolFailureVerdict::Clear);
    }
}
