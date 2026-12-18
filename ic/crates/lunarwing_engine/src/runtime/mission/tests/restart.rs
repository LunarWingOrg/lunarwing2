//! WI#1215: follow a real fire through the outcome watcher and the retry wake.

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::{ActionCall, EffectType, LlmBackend, ThreadExecutionContext, ThreadMessage};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    DuringCall(usize),
    FailResultSaves(usize),
    FailTerminalSaves(usize),
    TransientThenSuccess,
    Finish,
}

#[derive(Default)]
struct Totals {
    calls: AtomicUsize,
    forced: AtomicUsize,
    actions: AtomicUsize,
}

struct Script {
    store: Arc<TestStore>,
    totals: Arc<Totals>,
    scenario: Scenario,
    paused: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl LlmBackend for Script {
    async fn complete(
        &self,
        _: &[ThreadMessage],
        actions: &[ActionDef],
        config: &LlmCallConfig,
    ) -> Result<LlmOutput, EngineError> {
        let call = self.totals.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if config.force_text {
            assert!(actions.is_empty());
            self.totals.forced.fetch_add(1, Ordering::SeqCst);
        }
        if self.scenario == Scenario::DuringCall(call) {
            // Freeze inside the provider, before the engine sees a result.
            self.paused.notify_one();
            return futures::future::pending().await;
        }
        let response = match (self.scenario, call) {
            (Scenario::Finish, _) => LlmResponse::Text("Finished.".into()),
            (_, 1..=4) => LlmResponse::ActionCalls {
                calls: vec![ActionCall {
                    id: format!("call-{call}"),
                    action_name: "probe".into(),
                    parameters: serde_json::json!({}),
                }],
                content: None,
            },
            (_, 5) => LlmResponse::Text("Let me check the workspace path first.".into()),
            (Scenario::DuringCall(7) | Scenario::TransientThenSuccess, 6) => {
                return Err(EngineError::Llm {
                    kind: ModelFailureKind::Transient,
                    reason: "temporary outage".into(),
                });
            }
            _ => {
                if let Scenario::FailTerminalSaves(n) = self.scenario {
                    let id = self.store.list_all_threads_global().await.unwrap()[0].id;
                    self.store
                        .failing_thread_saves
                        .write()
                        .await
                        .extend(vec![id; n]);
                }
                LlmResponse::Text("The first probe succeeded.".into())
            }
        };
        Ok(LlmOutput {
            response,
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 10,
                ..Default::default()
            },
            finish_reason: "stop".into(),
        })
    }

    fn model_name(&self) -> &str {
        "mission-restart"
    }
}

#[async_trait::async_trait]
impl EffectExecutor for Script {
    async fn available_actions(
        &self,
        _: &[CapabilityLease],
    ) -> Result<Vec<ActionDef>, EngineError> {
        Ok(vec![ActionDef {
            name: "probe".into(),
            description: "Read a test value".into(),
            parameters_schema: serde_json::json!({"type": "object"}),
            effects: vec![EffectType::ReadLocal],
            requires_approval: false,
        }])
    }

    async fn execute_action(
        &self,
        _: &str,
        _: serde_json::Value,
        _: &CapabilityLease,
        context: &ThreadExecutionContext,
    ) -> Result<ActionResult, EngineError> {
        let index = self.totals.actions.fetch_add(1, Ordering::SeqCst) + 1;
        if index == 1
            && let Scenario::FailResultSaves(n) = self.scenario
        {
            // The in-flight stamp already landed. Fail the result checkpoint
            // and, optionally, the terminal writes immediately following it.
            self.store
                .failing_thread_saves
                .write()
                .await
                .extend(vec![context.thread_id; n]);
        }
        Ok(ActionResult {
            call_id: format!("call-{index}"),
            action_name: "probe".into(),
            output: serde_json::json!({"ok": index == 1}),
            is_error: index != 1,
            duration: Duration::from_millis(1),
        })
    }
}

struct Run {
    script: Arc<Script>,
    manager: Arc<MissionManager>,
    notices: tokio::sync::broadcast::Receiver<MissionNotification>,
}

impl Run {
    async fn new(store: Arc<TestStore>, totals: Arc<Totals>, scenario: Scenario) -> Self {
        let script = Arc::new(Script {
            store: store.clone(),
            totals,
            scenario,
            paused: Default::default(),
        });
        let threads = Arc::new(ThreadManager::new(
            script.clone(),
            script.clone(),
            store.clone(),
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        ));
        let manager = Arc::new(MissionManager::new(store, threads));
        manager.arm_retry_wake().await;
        let notices = manager.subscribe_notifications();
        Self {
            script,
            manager,
            notices,
        }
    }

    async fn fire(scenario: Scenario, payload: bool) -> Self {
        let run = Self::new(Arc::new(TestStore::new()), Arc::default(), scenario).await;
        let id = run
            .manager
            .create_mission(
                ProjectId::new(),
                "alice",
                "probe",
                "Inspect the workspace.",
                MissionCadence::OnEvent {
                    event_pattern: "deploy".into(),
                },
                vec!["test".into()],
            )
            .await
            .unwrap();
        if scenario == Scenario::DuringCall(2) {
            let mut mission = run.manager.get_mission(id).await.unwrap().unwrap();
            mission.retry_policy.max_retries = 0;
            mission.max_threads_per_day = 1;
            run.manager.store.save_mission(&mission).await.unwrap();
        }
        let payload = payload.then(|| serde_json::json!({"source_thread_id":"src-1"}));
        run.manager
            .fire_mission(id, "alice", payload)
            .await
            .unwrap()
            .unwrap();
        run
    }

    async fn rows(&self) -> (Mission, Thread) {
        let missions = self.manager.store.list_all_missions_global().await.unwrap();
        let threads = self.manager.store.list_all_threads_global().await.unwrap();
        assert_eq!(missions.len(), 1);
        assert_eq!(threads.len(), 1, "a retry spawned another thread");
        assert_eq!(missions[0].thread_history, [threads[0].id]);
        assert_eq!(missions[0].threads_today, 1);
        assert!(RetryState::from_metadata(&threads[0].metadata).is_none());
        (
            missions.into_iter().next().unwrap(),
            threads.into_iter().next().unwrap(),
        )
    }

    async fn reboot(self, scenario: Scenario) -> Self {
        // Only the two durable rows survive. Stopping the old tasks after
        // taking the snapshot cannot feed their teardown writes into boot.
        let snapshot = serde_json::to_vec(&self.rows().await).unwrap();
        self.manager.shutdown().await;
        let (mission, thread): (Mission, Thread) = serde_json::from_slice(&snapshot).unwrap();
        let store = Arc::new(TestStore::new());
        store.save_mission(&mission).await.unwrap();
        store.save_thread(&thread).await.unwrap();
        let boot = Self::new(store, self.script.totals.clone(), scenario).await;
        let mgr = &boot.manager;
        mgr.thread_manager
            .recover_all_threads_global()
            .await
            .unwrap();
        mgr.bootstrap_project(mission.project_id).await.unwrap();
        mgr.bootstrap_all_projects().await.unwrap();
        mgr.resume_recoverable_threads().await.unwrap();
        mgr.recover_pending_mission_retries().await.unwrap();
        mgr.record_restart_interrupted_missions().await.unwrap();
        mgr.resolve_pending_shutdown_interruptions().await.unwrap();
        boot
    }

    async fn paused_thread(&self) -> Thread {
        tokio::time::timeout(Duration::from_secs(5), self.script.paused.notified())
            .await
            .unwrap();
        let (_, thread) = self.rows().await;
        assert_eq!(thread.state, ThreadState::Running);
        assert_eq!(thread.metadata["runtime_checkpoint"]["origin"], "in_run");
        thread
    }

    async fn settle(&self, expected: (usize, usize, usize)) -> (Mission, Thread) {
        // With time paused, let all runnable watchers arm their real sleeps
        // before the clock advances past the default 60-second retry delay.
        tokio::time::sleep(Duration::from_secs(61)).await;
        let totals = &self.script.totals;
        assert_eq!(
            (
                totals.calls.load(Ordering::SeqCst),
                totals.forced.load(Ordering::SeqCst),
                totals.actions.load(Ordering::SeqCst)
            ),
            expected,
            "model calls, forced calls and actions over all boots and thread IDs"
        );
        assert!(
            self.script
                .store
                .failing_thread_saves
                .read()
                .await
                .is_empty()
        );
        self.rows().await
    }

    async fn check_interruption(mut self, expected: (usize, usize, usize)) {
        let (mission, thread) = self.settle(expected).await;
        assert_eq!(mission.approach_history.len(), 1);
        assert!(mission.approach_history[0].contains(&thread.id.to_string()));
        if thread.is_failed_by_restart() {
            assert!(thread.is_restart_failure_recorded());
        } else {
            let outcome = self
                .manager
                .thread_manager
                .join_thread(thread.id)
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                ThreadOutcome::Failed {
                    kind: ThreadFailureKind::Interrupted,
                    ..
                }
            ));
        }
        let notice = self.notices.try_recv().unwrap();
        assert!(notice.is_error);
        assert!(notice.response.unwrap().contains("interrupted"));
        assert!(self.notices.is_empty());
        for _ in 0..2 {
            self = self.reboot(Scenario::Finish).await;
            let (after, saved) = self.settle(expected).await;
            assert_eq!(after.approach_history, mission.approach_history);
            assert_eq!(thread.id, saved.id);
            assert_eq!(saved.state, ThreadState::Failed);
            assert!(self.notices.is_empty());
        }
        self.manager.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn spent_forced_requests_never_restart_the_mission() {
    for payload in [false, true] {
        for call in [6, 7] {
            let run = Run::fire(Scenario::DuringCall(call), payload).await;
            let thread = run.paused_thread().await;
            let state = &thread.metadata["runtime_checkpoint"]["persisted_state"];
            assert_eq!(state.get("trigger_payload").is_some(), payload);
            assert!(
                !serde_json::to_string(&thread)
                    .unwrap()
                    .contains("temporary outage")
            );
            assert!(thread.messages.iter().all(|m| m.action_call_id.is_none()));
            let recovery = &state["_failure_recovery"];
            assert_eq!(recovery["active_terminal"], "no_progress");
            assert_eq!(recovery["final_text_used"], true);
            assert_eq!(recovery["pending_model_error"].is_object(), call == 7);
            assert_eq!(recovery["model_recovery_total_attempts"], call - 6);
            let boot = run.reboot(Scenario::Finish).await;
            boot.check_interruption((call, call - 5, 4)).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn failed_result_and_terminal_writes_do_not_earn_retries() {
    for payload in [false, true] {
        for n in 1..=3 {
            let run = Run::fire(Scenario::FailResultSaves(n), payload).await;
            run.check_interruption((1, 0, 1)).await;
        }
        for n in 1..=2 {
            let run = Run::fire(Scenario::FailTerminalSaves(n), payload).await;
            run.check_interruption((6, 1, 4)).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn known_transient_retries_only_the_forced_request() {
    let run = Run::fire(Scenario::TransientThenSuccess, true).await;
    let (mission, thread) = run.settle((7, 2, 4)).await;
    assert_eq!(thread.state, ThreadState::Done);
    assert!(thread.metadata.get("runtime_checkpoint").is_none());
    assert_eq!(mission.approach_history, ["The first probe succeeded."]);
    let boot = run.reboot(Scenario::Finish).await;
    assert_eq!(boot.settle((7, 2, 4)).await.1.id, thread.id);
    boot.manager.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn repeated_recovery_keeps_the_first_action_with_retries_disabled() {
    let run = Run::fire(Scenario::DuringCall(2), true).await;
    let first = run.paused_thread().await;
    assert_eq!((first.step_count, first.total_tokens_used), (1, 20));
    let boot = run.reboot(Scenario::DuringCall(3)).await;
    let resumed = boot.paused_thread().await;
    assert_eq!(resumed.id, first.id);
    assert_eq!((resumed.step_count, resumed.total_tokens_used), (1, 20));
    let boot = boot.reboot(Scenario::Finish).await;
    let (_, done) = boot.settle((4, 0, 1)).await;
    assert_eq!(done.id, first.id);
    assert_eq!(done.state, ThreadState::Done);
    boot.manager.shutdown().await;
}
