//! WI#1275: interactive success accounting follows execution, independent
//! of returned data and approval gates on other calls.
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
    use crate::agent::session::Session;
    use crate::agent::submission::SubmissionResult;
    use crate::channels::{ChannelManager, IncomingMessage};
    use crate::config::{AgentConfig, SafetyConfig, SkillsConfig};
    use crate::context::{ContextManager, JobContext};
    use crate::db::Database;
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
        agent_for_batch(db, tools, batch_calls(names))
    }

    fn agent_for_batch(
        db: &Arc<dyn Database>,
        tools: Arc<ToolRegistry>,
        calls: Vec<ToolCall>,
    ) -> (Agent, Arc<OneBatchProvider>) {
        let provider = Arc::new(OneBatchProvider {
            calls,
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

    #[tokio::test]
    async fn successful_queries_clear_incidents_even_when_data_describes_denial() {
        use crate::tools::builtin::{EchoTool, JsonTool};
        use serde_json::json;

        for (record, parallel) in [
            (json!({"denied": true}), false),
            (json!({"code": 403}), false),
            (json!({"message": "connection refused"}), false),
            (json!({"status": "denied"}), true),
        ] {
            let (db, _tmp) = crate::testing::test_db().await;
            let tools = Arc::new(ToolRegistry::new());
            tools.register_sync(Arc::new(JsonTool));
            tools.register_sync(Arc::new(EchoTool));
            let mut calls = batch_calls(if parallel {
                &["json", "echo"]
            } else {
                &["json"]
            });
            calls[0].arguments = json!({
                "operation": "query", "data": {"record": record}, "path": "record"
            });
            if parallel {
                calls[1].arguments = json!({"message": record.to_string()});
            }
            for call in &calls {
                seed_incident(&db, &call.name).await;
            }
            let (agent, provider) = agent_for_batch(&db, tools, calls);
            let (session, thread_id) = new_session();
            agent
                .run_agentic_loop(
                    &IncomingMessage::new("test", "wi1275-user", "hello"),
                    session,
                    thread_id,
                    vec![ChatMessage::user("hello")],
                )
                .await
                .expect("query batch runs"); // safety: test
            for call in &provider.calls {
                await_cleared(&db, &call.name).await;
                assert_eq!(
                    counters(&db, &call.name).await,
                    Some((0, 0)),
                    "{}: {record}",
                    call.name
                );
            }
        }
    }
}
