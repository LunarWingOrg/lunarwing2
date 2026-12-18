//! WI#1215: follow a real fire through the outcome watcher and the retry wake.

use std::sync::atomic::AtomicUsize;

use super::tests::TestStore;
use super::*;
use crate::executor::loop_engine::thread_has_safe_checkpoint;
use crate::{
    ActionCall, ActionDef, ActionResult, CapabilityLease, CapabilityRegistry, EffectExecutor,
    EffectType, LlmBackend, LlmCallConfig, LlmOutput, LlmResponse, ModelFailureKind, PolicyEngine,
    ResumeKind, ThreadExecutionContext, ThreadMessage, TokenUsage,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pause {
    Authentication,
    External,
}

impl Pause {
    fn error(self) -> EngineError {
        let kind = match self {
            Self::Authentication => ResumeKind::Authentication {
                credential_name: "probe".into(),
                instructions: "Configure the probe.".into(),
                auth_url: None,
            },
            Self::External => ResumeKind::External {
                callback_id: "probe-confirmation".into(),
            },
        };
        EngineError::GatePaused {
            gate_name: kind.kind_name().into(),
            action_name: "probe".into(),
            call_id: "call-2".into(),
            parameters: Box::new(serde_json::json!({})),
            resume_kind: Box::new(kind),
            resume_output: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    DuringCall(usize),
    FailResultSaves(usize),
    FailTerminalSaves(usize),
    OrdinaryFinish(usize),
    Gate(Pause, usize),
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

impl Script {
    async fn fail_outcome_saves(&self, first: ThreadState, count: usize) {
        let threads = self.store.list_all_threads_global().await.unwrap();
        assert_eq!(threads.len(), 1);
        let states = [first, ThreadState::Failed].into_iter().take(count);
        self.store
            .fail_states
            .write()
            .await
            .extend(states.map(|state| (threads[0].id, state)));
    }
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
            (Scenario::OrdinaryFinish(n), 2) => {
                self.fail_outcome_saves(ThreadState::Completed, n).await;
                LlmResponse::Text("Finished.".into())
            }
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
        if let Scenario::Gate(pause, n) = self.scenario
            && context.current_call_id.as_deref() == Some("call-2")
        {
            // The first read ran. This dispatch stops at a prerequisite.
            self.fail_outcome_saves(ThreadState::Waiting, n).await;
            return Err(pause.error());
        }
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
        // Allow a real retry to spawn a second ID if the watcher requests it.
        Self::fire_with_limits(scenario, payload, 1, 2).await
    }

    async fn fire_with_limits(
        scenario: Scenario,
        payload: bool,
        retries: u32,
        daily_limit: u32,
    ) -> Self {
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
        let mut mission = run.manager.get_mission(id).await.unwrap().unwrap();
        mission.retry_policy.max_retries = retries;
        mission.max_threads_per_day = daily_limit;
        run.manager.store.save_mission(&mission).await.unwrap();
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
        self.reboot_with_fault(scenario, None).await
    }

    async fn reboot_with_fault(self, scenario: Scenario, fail: Option<ThreadState>) -> Self {
        // Only the two durable rows survive. Stopping the old tasks after
        // taking the snapshot cannot feed their teardown writes into boot.
        let snapshot = serde_json::to_vec(&self.rows().await).unwrap();
        self.manager.shutdown().await;
        let (mission, thread): (Mission, Thread) = serde_json::from_slice(&snapshot).unwrap();
        let store = Arc::new(TestStore::new());
        store.save_mission(&mission).await.unwrap();
        store.save_thread(&thread).await.unwrap();
        if let Some(state) = fail {
            store
                .fail_states
                .write()
                .await
                .push_back((thread.id, state));
        }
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
        assert!(self.script.store.fail_states.read().await.is_empty());
        self.rows().await
    }

    async fn interruption(&mut self) -> (Mission, Thread) {
        // Take the snapshot as soon as the watcher reports the interruption,
        // well before a wrongly scheduled retry could wake.
        let notice = tokio::time::timeout(Duration::from_secs(5), self.notices.recv())
            .await
            .unwrap()
            .unwrap();
        let (mission, thread) = self.rows().await;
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
        assert_eq!(notice.thread_id, thread.id);
        assert!(notice.is_error);
        assert!(notice.response.unwrap().contains("interrupted"));
        assert!(self.notices.is_empty());
        assert!(self.script.store.fail_states.read().await.is_empty());
        (mission, thread)
    }

    async fn check_interruption(mut self, expected: (usize, usize, usize)) {
        self.settle(expected).await;
        let (mission, thread) = self.interruption().await;
        self.check_idle_boots(&mission, thread.id, expected).await;
    }

    async fn check_idle_boots(
        mut self,
        mission: &Mission,
        thread_id: ThreadId,
        expected: (usize, usize, usize),
    ) {
        for _ in 0..2 {
            self = self.reboot(Scenario::Finish).await;
            let (after, saved) = self.settle(expected).await;
            assert_eq!(after.approach_history, mission.approach_history);
            assert!(after.pending_interrupted_threads.is_empty());
            assert_eq!(thread_id, saved.id);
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
async fn failed_running_save_on_resume_never_repeats_the_first_action() {
    for payload in [false, true] {
        let run = Run::fire(Scenario::DuringCall(2), payload).await;
        let first = run.paused_thread().await;
        assert!(thread_has_safe_checkpoint(&first.metadata));
        // Both Suspended saves succeed. Only the resumed Running write fails.
        let boot = run
            .reboot_with_fault(Scenario::DuringCall(2), Some(ThreadState::Running))
            .await;
        assert_eq!(boot.rows().await.1.id, first.id);
        boot.check_interruption((2, 0, 1)).await;

        let run = Run::fire(Scenario::DuringCall(2), payload).await;
        let first = run.paused_thread().await;
        let boot = run.reboot(Scenario::Finish).await;
        let (_, done) = boot.settle((3, 0, 1)).await;
        assert_eq!(done.id, first.id);
        assert_eq!(done.state, ThreadState::Done);
        boot.manager.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn reported_interruption_supersedes_an_ordinary_action_checkpoint() {
    for payload in [false, true] {
        for n in 0..=2 {
            let mut run = Run::fire_with_limits(Scenario::OrdinaryFinish(n), payload, 0, 2).await;
            let (mission, thread) = run.settle((2, 0, 1)).await;
            if n == 0 {
                assert_eq!(thread.state, ThreadState::Done);
                assert_eq!(mission.approach_history, ["Finished."]);
                assert!(!run.notices.try_recv().unwrap().is_error);
                assert!(run.notices.is_empty());
                run.manager.shutdown().await;
                continue;
            }
            if n == 2 {
                assert_eq!(thread.state, ThreadState::Running);
                assert!(thread_has_safe_checkpoint(&thread.metadata));
                assert!(mission.pending_interrupted_threads.contains(&thread.id));
            } else {
                assert_eq!(thread.state, ThreadState::Failed);
            }
            run.interruption().await;
            run.check_idle_boots(&mission, thread.id, (2, 0, 1)).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn interruption_survives_history_eviction_and_a_failed_boot_repair() {
    let mut run = Run::fire(Scenario::OrdinaryFinish(2), true).await;
    let (mut mission, thread) = run.interruption().await;
    for _ in 0..crate::types::mission::MAX_APPROACH_HISTORY {
        mission.record_approach("later outcome");
    }
    let entry = interrupted_progress_entry(thread.id);
    assert!(!mission.approach_history.contains(&entry));
    run.manager.store.save_mission(&mission).await.unwrap();
    let boot = run
        .reboot_with_fault(Scenario::Finish, Some(ThreadState::Failed))
        .await;
    let (pending, suspended) = boot.settle((2, 0, 1)).await;
    assert!(pending.pending_interrupted_threads.contains(&thread.id));
    assert_eq!(suspended.state, ThreadState::Suspended);
    assert!(boot.notices.is_empty());
    boot.check_idle_boots(&mission, thread.id, (2, 0, 1)).await;
}

#[tokio::test(start_paused = true)]
async fn legacy_interruption_entry_also_blocks_automatic_continuation() {
    let mut run = Run::fire(Scenario::OrdinaryFinish(2), false).await;
    let (mut mission, thread) = run.interruption().await;
    mission.pending_interrupted_threads.clear();
    run.manager.store.save_mission(&mission).await.unwrap();
    run.check_idle_boots(&mission, thread.id, (2, 0, 1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_stale_retry_marker_cannot_override_a_reported_interruption() {
    let mut run = Run::fire(Scenario::OrdinaryFinish(1), true).await;
    let (mission, mut thread) = run.interruption().await;
    let stale = RetryState {
        attempt: 1,
        payload: mission.last_trigger_payload.clone(),
        not_before: Utc::now(),
        lineage: Vec::new(),
        notified: false,
    };
    thread.metadata[RetryState::METADATA_KEY] = stale.to_value();
    run.manager.store.save_thread(&thread).await.unwrap();
    let scheduled = run.manager.recover_pending_mission_retries().await.unwrap();
    assert!(scheduled.is_empty());
    run.settle((2, 0, 1)).await;
    assert!(run.notices.is_empty());
    run.check_idle_boots(&mission, thread.id, (2, 0, 1)).await;
}

#[tokio::test(start_paused = true)]
async fn failed_waiting_save_never_repeats_work_before_a_gate() {
    for payload in [false, true] {
        for pause in [Pause::Authentication, Pause::External] {
            // Let the live retry timer run, then repeat with a boot before the wake.
            let run = Run::fire(Scenario::Gate(pause, 1), payload).await;
            run.check_interruption((2, 0, 1)).await;
            for n in 1..=2 {
                let mut run = Run::fire(Scenario::Gate(pause, n), payload).await;
                let (mission, thread) = run.interruption().await;
                if n == 1 {
                    assert_eq!(thread.state, ThreadState::Failed);
                } else {
                    assert_eq!(thread.state, ThreadState::Running);
                    let state = &thread.metadata["runtime_checkpoint"]["persisted_state"];
                    assert_eq!(state["_failure_recovery"]["gate_paused"], true);
                    assert!(!thread_has_safe_checkpoint(&thread.metadata));
                }
                run.check_idle_boots(&mission, thread.id, (2, 0, 1)).await;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_saved_gate_stays_waiting_for_resolution_across_boot() {
    for payload in [false, true] {
        let run = Run::fire(Scenario::Gate(Pause::Authentication, 0), payload).await;
        let (_, waiting) = run.settle((2, 0, 1)).await;
        assert_eq!(waiting.state, ThreadState::Waiting);
        let boot = run.reboot(Scenario::Finish).await;
        let (mission, saved) = boot.settle((2, 0, 1)).await;
        assert_eq!(saved.id, waiting.id);
        assert_eq!(saved.state, ThreadState::Waiting);
        assert_eq!(saved.metadata, waiting.metadata);
        assert!(mission.approach_history.is_empty());
        assert!(boot.notices.is_empty());
        boot.manager.shutdown().await;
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
    let run = Run::fire_with_limits(Scenario::DuringCall(2), true, 0, 1).await;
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
