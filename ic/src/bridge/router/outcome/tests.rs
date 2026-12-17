use std::sync::Mutex;

use async_trait::async_trait;
use lunarwing_engine::{
    CapabilityRegistry, ConversationManager, LeaseManager, LlmBackend, LlmOutput, LlmResponse,
    PolicyEngine, ThreadManager, TokenUsage,
};
use tokio::sync::{Notify, broadcast};

use super::*;
use crate::bridge::router::{
    PendingGateResolution, engine_conversation_key, matching_engine_approval_gate,
    matching_engine_auth_gate,
    tests::{
        LifecycleLog, LifecycleProbe, TestStore, make_expected_test_state, reported_finish,
        sample_pending_gate, save_waiting_thread,
    },
};
use crate::channels::OutgoingResponse;
use crate::hooks::{
    Hook, HookContext, HookError, HookEvent, HookFailureMode, HookOutcome, HookPoint, HookRegistry,
};
use crate::testing::StubChannel;

struct ControlledLlm {
    started: Notify,
    release: Notify,
    text: String,
}

#[async_trait]
impl LlmBackend for ControlledLlm {
    fn model_name(&self) -> &str {
        "late-result-test"
    }
    async fn complete(
        &self,
        _: &[lunarwing_engine::ThreadMessage],
        _: &[lunarwing_engine::ActionDef],
        _: &lunarwing_engine::LlmCallConfig,
    ) -> Result<LlmOutput, lunarwing_engine::EngineError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(LlmOutput {
            response: LlmResponse::Text(self.text.clone()),
            usage: TokenUsage::default(),
            finish_reason: "stop".into(),
        })
    }
}

enum Policy {
    Modify,
    Reject,
    Fail,
    OutboundReject,
    RemoveAuth,
}
struct TestPolicy(Policy);

#[async_trait]
impl Hook for TestPolicy {
    fn name(&self) -> &str {
        "late-response-policy"
    }
    fn hook_points(&self) -> &[HookPoint] {
        if matches!(self.0, Policy::OutboundReject) {
            &[HookPoint::BeforeOutbound]
        } else {
            &[HookPoint::TransformResponse]
        }
    }
    fn failure_mode(&self) -> HookFailureMode {
        HookFailureMode::FailClosed
    }
    async fn execute(&self, event: &HookEvent, _: &HookContext) -> Result<HookOutcome, HookError> {
        match self.0 {
            Policy::Modify => {
                let HookEvent::ResponseTransform { response, .. } = event else {
                    panic!("wrong hook")
                };
                Ok(HookOutcome::modify(format!("transformed: {response}")))
            }
            Policy::Reject | Policy::OutboundReject => Ok(HookOutcome::reject("test rejection")),
            Policy::RemoveAuth => Ok(HookOutcome::modify("Use another method.".into())),
            Policy::Fail => Err(HookError::ExecutionFailed {
                reason: "test failure".into(),
            }),
        }
    }
}

struct Rig {
    turn: TurnCompletion,
    llm: Arc<ControlledLlm>,
    events: broadcast::Receiver<lunarwing_engine::ThreadEvent>,
    replies: Arc<Mutex<Vec<(IncomingMessage, OutgoingResponse)>>>,
    statuses: Arc<Mutex<Vec<StatusUpdate>>>,
    _disk: tempfile::TempDir,
    #[cfg(feature = "libsql")]
    _db_disk: tempfile::TempDir,
}

// Keep the helper's test-only boundary explicit for per-file CI source checks.
#[cfg(test)]
impl Rig {
    async fn new(response: Option<&str>, policy: Option<Policy>) -> Self {
        let store = Arc::new(TestStore::new());
        let mut state = make_expected_test_state(Arc::clone(&store));
        let llm = Arc::new(ControlledLlm {
            started: Notify::new(),
            release: Notify::new(),
            text: response.unwrap_or_default().into(),
        });
        state.thread_manager = Arc::new(ThreadManager::new(
            llm.clone(),
            state.effect_adapter.clone(),
            store.clone(),
            Arc::new(CapabilityRegistry::new()),
            Arc::new(LeaseManager::new()),
            Arc::new(PolicyEngine::new()),
        ));
        state.conversation_manager = Arc::new(ConversationManager::new(
            state.thread_manager.clone(),
            store.clone(),
        ));
        let disk = tempfile::tempdir().unwrap();
        state.pending_gates = Arc::new(crate::gate::store::PendingGateStore::new(Some(Arc::new(
            crate::gate::persistence::FileGatePersistence::new(disk.path().join("gates.json")),
        ))));
        #[cfg(feature = "libsql")]
        let db_disk = {
            let (db, disk) = crate::testing::test_db().await;
            state.db = Some(db);
            disk
        };
        let thread = save_waiting_thread(&store, state.default_project_id, "alice").await;
        let message = IncomingMessage::new("xmpp", "alice", "original request")
            .with_thread("room-thread")
            .with_conversation_scope("dm:alice@example.test")
            .with_metadata(
                serde_json::json!({"sender": "alice@example.test", "route": "original-route"}),
            );
        let conversation_id = state
            .conversation_manager
            .get_or_create_conversation(&engine_conversation_key(&message), "alice")
            .await
            .unwrap();
        let channels = Arc::new(crate::channels::ChannelManager::new());
        let (channel, _sender) = StubChannel::new("xmpp");
        let replies = channel.captured_responses_handle();
        let statuses = channel.captured_statuses_handle();
        channels.add(Box::new(channel)).await;
        let hooks = Arc::new(HookRegistry::default());
        if let Some(policy) = policy {
            hooks.register(Arc::new(TestPolicy(policy))).await;
        }
        let events = state.thread_manager.subscribe_events();
        if response.is_some() {
            state
                .thread_manager
                .resume_thread(thread.id, "alice", None, None, None)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), llm.started.notified())
                .await
                .unwrap();
        }
        Self {
            turn: TurnCompletion {
                state,
                delivery: ResponseDelivery {
                    channels,
                    hooks,
                    owner_id: "alice".into(),
                    coalesce: None,
                },
                message,
                conversation_id,
                thread_id: thread.id,
                run_started_at: thread.created_at,
                history: None,
                tool_call_count: AtomicU32::new(0),
            },
            llm,
            events,
            replies,
            statuses,
            _disk: disk,
            #[cfg(feature = "libsql")]
            _db_disk: db_disk,
        }
    }

    async fn finish(mut self, expected: Option<&str>) {
        // Force the initial wait to expire while the real model call is blocked.
        assert!(
            !self
                .turn
                .wait(&mut self.events, Duration::from_millis(1))
                .await
        );
        assert!(
            self.turn
                .state
                .thread_manager
                .is_running(self.turn.thread_id)
                .await
        );
        let state = self.turn.state.clone();
        let cid = self.turn.conversation_id;
        let message = self.turn.message.clone();
        self.llm.release.notify_one();
        self.turn
            .deliver_late(
                &mut self.events,
                LateAllowance::flat(Duration::from_secs(5)),
                Duration::from_secs(1),
            )
            .await;
        let replies = self.replies.lock().unwrap().clone();
        assert_eq!(replies.len(), usize::from(expected.is_some()));
        if let Some(text) = expected {
            assert_eq!(replies[0].1.content, text);
            assert_eq!(replies[0].0.metadata, message.metadata);
            assert_eq!(replies[0].0.thread_id, message.thread_id);
        }
        let conversation = state
            .conversation_manager
            .get_conversation(cid)
            .await
            .unwrap();
        let entries: Vec<_> = conversation
            .entries
            .iter()
            .filter(|entry| matches!(entry.sender, lunarwing_engine::EntrySender::Agent { .. }))
            .map(|entry| entry.content.as_str())
            .collect();
        assert_eq!(entries, expected.into_iter().collect::<Vec<_>>());
        assert!(state.pending_gates.list_for_user("alice").await.is_empty());
        #[cfg(feature = "libsql")]
        {
            let db = state.db.as_ref().unwrap();
            let v1_id = resolve_v1_conversation_for_message(db.as_ref(), &message)
                .await
                .unwrap();
            let rows = db.list_conversation_messages(v1_id).await.unwrap();
            let assistant: Vec<_> = rows
                .iter()
                .filter(|row| row.role == "assistant")
                .map(|row| row.content.as_str())
                .collect();
            assert_eq!(assistant, expected.into_iter().collect::<Vec<_>>());
        }
    }
}

#[tokio::test]
async fn two_waiters_complete_one_run_and_record_one_response() {
    let rig = Rig::new(Some("raw answer"), None).await;
    rig.llm.release.notify_one();
    let first = rig.turn.join().await.unwrap().unwrap();
    let second = rig.turn.join().await.unwrap().unwrap();

    assert_eq!(
        rig.turn.complete_once(first).await.unwrap().as_deref(),
        Some("raw answer")
    );
    assert_eq!(
        rig.turn.complete_once(second).await.unwrap().as_deref(),
        Some("")
    );
    let conversation = rig
        .turn
        .state
        .conversation_manager
        .get_conversation(rig.turn.conversation_id)
        .await
        .unwrap();
    let responses: Vec<_> = conversation
        .entries
        .iter()
        .filter(|entry| matches!(entry.sender, lunarwing_engine::EntrySender::Agent { .. }))
        .map(|entry| entry.content.as_str())
        .collect();
    assert_eq!(responses, ["raw answer"]);
}

#[tokio::test]
async fn two_waiters_persist_only_one_gate_for_one_run() {
    let rig = Rig::new(Some("unused"), None).await;
    rig.llm.release.notify_one();
    rig.turn.join().await.unwrap().unwrap();
    rig.turn.join().await.unwrap().unwrap();
    let paused = ThreadOutcome::GatePaused {
        gate_name: "approval".into(),
        action_name: "shell".into(),
        call_id: "shared-call".into(),
        parameters: serde_json::json!({"command":"ls"}),
        resume_kind: lunarwing_engine::ResumeKind::Approval {
            allow_always: false,
        },
        resume_output: None,
    };

    rig.turn.complete_once(paused.clone()).await.unwrap();
    rig.turn.complete_once(paused).await.unwrap();
    assert_eq!(
        rig.turn
            .state
            .pending_gates
            .list_for_user("alice")
            .await
            .len(),
        1
    );
    assert_eq!(
        rig.statuses
            .lock()
            .unwrap()
            .iter()
            .filter(|status| matches!(status, StatusUpdate::ApprovalNeeded { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn foreground_gate_waiting_join_is_silent() {
    let rig = Rig::new(None, None).await;
    assert!(rig.turn.join().await.unwrap().is_none());
    assert_eq!(
        rig.turn
            .state
            .store
            .load_thread(rig.turn.thread_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        lunarwing_engine::ThreadState::Waiting
    );
}

#[tokio::test]
async fn gate_waiting_join_is_silent_and_preserves_the_thread() {
    let mut rig = Rig::new(None, None).await;
    let result = rig
        .turn
        .late_result(
            &mut rig.events,
            LateAllowance::flat(Duration::from_millis(1)),
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(result.text.is_none());
    assert!(!result.exhausted);
    assert!(rig.replies.lock().unwrap().is_empty());
    let saved = rig
        .turn
        .state
        .store
        .load_thread(rig.turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, lunarwing_engine::ThreadState::Waiting);
}

/// WI#627: the late budget can run out just as the run ends or pauses at a
/// gate. The stop request then finds nothing to stop. That is a miss, not a
/// failure: the turn is joined and gives the same result as on the path where
/// the wait won the race. The budget cannot force this from outside (the wait
/// returns at its first tick for a run that is not registered), so the test
/// enters the branch directly.
#[tokio::test]
async fn late_budget_expiry_on_a_run_that_is_no_longer_running_is_a_stop_miss() {
    let mut rig = Rig::new(None, None).await;
    assert!(
        !rig.turn
            .state
            .thread_manager
            .is_run_running(rig.turn.thread_id, rig.turn.run_started_at)
            .await
    );
    let stopped = rig
        .turn
        .stop_late_thread(
            &mut rig.events,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("a stop request that finds no running thread is not an error");
    assert!(!stopped);

    let result = rig
        .turn
        .late_result_after_budget(
            &mut rig.events,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(result.is_none());
    assert!(rig.replies.lock().unwrap().is_empty());
    let saved = rig
        .turn
        .state
        .store
        .load_thread(rig.turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, lunarwing_engine::ThreadState::Waiting);
}

async fn wait_for_run_end(rig: &Rig) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig
            .turn
            .state
            .thread_manager
            .is_run_running(rig.turn.thread_id, rig.turn.run_started_at)
            .await
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("run must finish within five seconds");
}

async fn agent_history(rig: &Rig) -> Vec<String> {
    rig.turn
        .state
        .conversation_manager
        .get_conversation(rig.turn.conversation_id)
        .await
        .unwrap()
        .entries
        .iter()
        .filter(|entry| matches!(entry.sender, lunarwing_engine::EntrySender::Agent { .. }))
        .map(|entry| entry.content.clone())
        .collect()
}

/// The same agent entries as [`agent_history`], for a rig whose turn was
/// consumed by `deliver_late`.
async fn agent_history_of(
    state: &EngineState,
    cid: lunarwing_engine::ConversationId,
) -> Vec<String> {
    state
        .conversation_manager
        .get_conversation(cid)
        .await
        .unwrap()
        .entries
        .iter()
        .filter(|entry| matches!(entry.sender, lunarwing_engine::EntrySender::Agent { .. }))
        .map(|entry| entry.content.clone())
        .collect()
}

/// WI#673: this is the completed-run counterpart of the no-run miss test above.
/// Returning `Ok(None)` without joining cannot satisfy the text or history assertions.
#[tokio::test]
async fn late_stop_miss_joins_a_real_completed_result() {
    let mut rig = Rig::new(Some("finished after detach"), None).await;
    rig.llm.release.notify_one();
    wait_for_run_end(&rig).await;

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        rig.turn.late_result_after_budget(
            &mut rig.events,
            Duration::from_secs(2),
            Duration::from_secs(2),
        ),
    )
    .await
    .expect("stop miss must join the finished run")
    .unwrap();

    assert_eq!(result.as_deref(), Some("finished after detach"));
    assert_eq!(
        agent_history(&rig).await,
        vec!["finished after detach".to_string()]
    );
}

/// `stop_late_thread` drains before it returns, so its caller cannot join the
/// run before the final pending tool status has reached the channel.
#[tokio::test]
async fn late_stop_miss_forwards_pending_events_before_join() {
    let rig = Rig::new(Some("finished"), None).await;
    rig.llm.release.notify_one();
    wait_for_run_end(&rig).await;
    let (event_tx, mut events) = broadcast::channel(8);
    event_tx
        .send(lunarwing_engine::ThreadEvent::new(
            rig.turn.thread_id,
            lunarwing_engine::EventKind::ActionExecuted {
                step_id: lunarwing_engine::StepId::new(),
                action_name: "shell".into(),
                call_id: "last-call".into(),
                duration_ms: 1,
                params_summary: None,
                result_preview: Some("done".into()),
            },
        ))
        .unwrap();

    let stopped = rig
        .turn
        .stop_late_thread(&mut events, Duration::from_secs(2), Duration::from_secs(2))
        .await
        .unwrap();

    assert!(!stopped);
    assert!(rig.statuses.lock().unwrap().iter().any(|status| {
        matches!(
            status,
            StatusUpdate::ToolCompleted { name, success: true, .. } if name == "shell"
        )
    }));
}

/// WI#673: once a user's interrupt has unregistered the run, the watchdog stop
/// is a miss and the join keeps `Stopped` silent instead of rewriting it as a
/// time-limit failure. An accepted watchdog stop before unregistration remains
/// a landed stop with the time-limit outcome; this test pins only the miss case.
#[tokio::test]
async fn late_stop_miss_after_user_interrupt_keeps_stopped_outcome() {
    let mut rig = Rig::new(Some("never released"), None).await;
    rig.turn
        .state
        .thread_manager
        .stop_thread(rig.turn.thread_id, "alice")
        .await
        .unwrap();
    wait_for_run_end(&rig).await;

    let result = rig
        .turn
        .late_result_after_budget(
            &mut rig.events,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    assert_eq!(result.as_deref(), Some(""));
    assert!(agent_history(&rig).await.is_empty());
    assert!(rig.replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_stop_request_timeout_has_its_own_error() {
    let stop = std::future::pending::<Result<(), lunarwing_engine::EngineError>>();

    let error = TurnCompletion::await_late_stop_request(Duration::ZERO, stop)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("stop request did not complete"));
}

#[tokio::test]
async fn late_post_stop_wait_timeout_has_its_own_error() {
    // `wait` returns false only when its post-stop grace expires.
    let error = TurnCompletion::require_late_stop_settled(std::future::ready(false))
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("stop succeeded but the post-stop wait did not complete")
    );
}

/// Only "nothing to stop" is a miss. Any other refusal of the stop request
/// still fails the late turn.
#[tokio::test]
async fn late_stop_refused_for_another_reason_still_fails() {
    let mut rig = Rig::new(None, None).await;
    rig.turn.message.user_id = "mallory".into();
    let error = rig
        .turn
        .stop_late_thread(
            &mut rig.events,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("stop late thread"), "{text}");
    assert!(!text.contains("not found"), "{text}");
}

#[tokio::test]
async fn late_response_transforms_history_and_preserves_reply_route() {
    Rig::new(Some("raw answer"), Some(Policy::Modify))
        .await
        .finish(Some("transformed: raw answer"))
        .await;
}

#[tokio::test]
async fn late_response_rejection_and_failure_suppress_both_histories_and_delivery() {
    for policy in [Policy::Reject, Policy::Fail] {
        Rig::new(Some("secret authentication_required text"), Some(policy))
            .await
            .finish(None)
            .await;
    }
    Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        Some(Policy::Reject),
    )
    .await
    .finish(None)
    .await;
}

#[tokio::test]
async fn late_response_transform_can_replace_an_authentication_request() {
    Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        Some(Policy::RemoveAuth),
    )
    .await
    .finish(Some("Use another method."))
    .await;
}

#[tokio::test]
async fn late_response_obeys_before_outbound_hook() {
    let mut rig = Rig::new(Some("raw answer"), Some(Policy::OutboundReject)).await;
    rig.llm.release.notify_one();
    rig.turn
        .deliver_late(
            &mut rig.events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;
    assert!(rig.replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_authentication_fallback_persists_a_resolvable_gate() {
    let mut rig = Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        None,
    )
    .await;
    let state = rig.turn.state.clone();
    let message = rig.turn.message.clone();
    let cid = rig.turn.conversation_id;
    rig.llm.release.notify_one();
    rig.turn
        .deliver_late(
            &mut rig.events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;
    assert!(rig.replies.lock().unwrap().is_empty());
    assert!(rig.statuses.lock().unwrap().iter().any(|s| matches!(s, StatusUpdate::AuthRequired { extension_name, .. } if extension_name == "gitlab")));
    let PendingGateResolution::Resolved(gate) = matching_engine_auth_gate(&state, &message).await
    else {
        panic!("auth fallback must be resolvable")
    };
    assert_eq!(gate.original_message.as_deref(), Some("original request"));
    let restored = crate::gate::store::PendingGateStore::new(Some(Arc::new(
        crate::gate::persistence::FileGatePersistence::new(rig._disk.path().join("gates.json")),
    )));
    assert_eq!(restored.restore_from_persistence().await.unwrap(), 1);
    restored
        .take_verified(&gate.key(), gate.request_id, "xmpp")
        .await
        .unwrap();
    let conversation = state
        .conversation_manager
        .get_conversation(cid)
        .await
        .unwrap();
    assert!(
        !conversation
            .entries
            .iter()
            .any(|entry| matches!(entry.sender, lunarwing_engine::EntrySender::Agent { .. }))
    );
}

async fn insert_shell_gate(rig: &Rig) -> PendingGate {
    let mut gate = sample_pending_gate(
        "alice",
        rig.turn.thread_id,
        lunarwing_engine::ResumeKind::Approval {
            allow_always: false,
        },
    );
    gate.conversation_id = rig.turn.conversation_id;
    gate.source_channel = "xmpp".into();
    rig.turn
        .state
        .pending_gates
        .insert(gate.clone())
        .await
        .unwrap(); // safety: test-only gate fixture
    gate
}

#[tokio::test]
async fn terminal_turns_reap_shell_gates_from_memory_and_persistence() {
    let outcomes = [
        ThreadOutcome::Completed {
            response: Some("done".into()),
        },
        ThreadOutcome::Failed {
            kind: lunarwing_engine::ThreadFailureKind::Orchestrator,
            error: "failed".into(),
        },
        ThreadOutcome::Stopped,
        ThreadOutcome::MaxIterations,
    ];
    for outcome in outcomes {
        let rig = Rig::new(None, None).await;
        let gate = insert_shell_gate(&rig).await;
        rig.turn.complete(outcome).await.unwrap();

        assert!(rig.turn.state.pending_gates.list_all().await.is_empty());
        let restored = crate::gate::store::PendingGateStore::new(Some(Arc::new(
            crate::gate::persistence::FileGatePersistence::new(rig._disk.path().join("gates.json")),
        )));
        assert_eq!(restored.restore_from_persistence().await.unwrap(), 0);
        assert!(
            rig.turn
                .state
                .pending_gates
                .peek(&gate.key())
                .await
                .is_none()
        );
    }
}

#[tokio::test]
async fn gate_paused_turn_keeps_existing_and_new_shell_gates_pending() {
    let rig = Rig::new(None, None).await;
    // A separate user key lets the new paused gate coexist with this sentinel,
    // which detects an accidental drain of every gate for the thread.
    let mut sentinel = sample_pending_gate(
        "bob",
        rig.turn.thread_id,
        lunarwing_engine::ResumeKind::Approval {
            allow_always: false,
        },
    );
    sentinel.conversation_id = rig.turn.conversation_id;
    sentinel.source_channel = "xmpp".into();
    rig.turn
        .state
        .pending_gates
        .insert(sentinel.clone())
        .await
        .unwrap();

    rig.turn
        .complete(ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "shell".into(),
            call_id: "paused-call".into(),
            parameters: serde_json::json!({"command":"ls"}),
            resume_kind: lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
            resume_output: None,
        })
        .await
        .unwrap();

    assert_eq!(
        rig.turn
            .state
            .pending_gates
            .peek(&sentinel.key())
            .await
            .map(|gate| gate.request_id),
        Some(sentinel.request_id.to_string())
    );
    let sentinel_list = rig.turn.state.pending_gates.list_for_user("bob").await;
    assert_eq!(sentinel_list.len(), 1);
    assert_eq!(sentinel_list[0].request_id, sentinel.request_id);

    let parked = matching_engine_approval_gate(&rig.turn.state, &rig.turn.message, None)
        .await
        .unwrap();
    assert_eq!(
        rig.turn
            .state
            .pending_gates
            .peek(&parked.key())
            .await
            .map(|gate| gate.request_id),
        Some(parked.request_id.to_string())
    );
    assert!(
        rig.turn
            .state
            .pending_gates
            .list_for_user("alice")
            .await
            .iter()
            .any(|gate| gate.request_id == parked.request_id)
    );
}

#[tokio::test]
async fn terminal_turn_broadcasts_thread_terminated_gate_resolution() {
    use crate::channels::web::{GatewayChannel, types::SseEvent};
    use futures::{FutureExt, StreamExt};

    let mut rig = Rig::new(None, None).await;
    let gateway = GatewayChannel::new(
        crate::config::GatewayConfig {
            host: "127.0.0.1".into(),
            port: 0,
            auth_token: Some("test-token".into()),
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        },
        "alice".into(),
    );
    let sse = Arc::clone(&gateway.state().sse);
    let mut events = sse.subscribe_raw(Some("alice".into())).unwrap();
    rig.turn.state.sse = Some(sse);
    let gate = insert_shell_gate(&rig).await;

    rig.turn.complete(ThreadOutcome::Stopped).await.unwrap();

    let mut resolutions = Vec::new();
    while let Some(Some(event)) = events.next().now_or_never() {
        if let SseEvent::GateResolved {
            request_id,
            resolution,
            thread_id,
            ..
        } = event
        {
            resolutions.push((request_id, resolution, thread_id));
        }
    }
    assert_eq!(
        resolutions,
        vec![(
            gate.request_id.to_string(),
            "thread_terminated".into(),
            Some(gate.thread_id.to_string()),
        )]
    );
}

#[tokio::test]
async fn late_approval_uses_durable_normal_gate_path() {
    let rig = Rig::new(None, None).await;
    let result = rig
        .turn
        .complete(ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "shell".into(),
            call_id: "late-call".into(),
            parameters: serde_json::json!({"command":"ls"}),
            resume_kind: lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
            resume_output: None,
        })
        .await
        .unwrap();
    assert_eq!(result.as_deref(), Some(""));
    let gate = matching_engine_approval_gate(&rig.turn.state, &rig.turn.message, None)
        .await
        .unwrap();
    assert_eq!(gate.call_id, "late-call");
    assert!(
        rig.statuses
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, StatusUpdate::ApprovalNeeded { .. }))
    );
    rig.turn
        .state
        .pending_gates
        .take_verified(&gate.key(), gate.request_id, "xmpp")
        .await
        .unwrap();
}

#[tokio::test]
async fn late_second_deadline_stops_a_real_blocked_model_call() {
    let mut rig = Rig::new(Some("never released"), None).await;
    let manager = Arc::clone(&rig.turn.state.thread_manager);
    let tid = rig.turn.thread_id;
    tokio::time::timeout(
        Duration::from_secs(5),
        rig.turn.deliver_late(
            &mut rig.events,
            LateAllowance::flat(Duration::from_millis(1)),
            Duration::from_secs(2),
        ),
    )
    .await
    .expect("watcher must be bounded");
    assert!(!manager.is_running(tid).await);
    let replies = rig.replies.lock().unwrap();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].1.content.contains("extended time limit"));
}

#[tokio::test]
async fn late_gateway_response_uses_real_channel_once_with_original_thread() {
    use crate::channels::web::{GatewayChannel, types::SseEvent};
    use futures::{FutureExt, StreamExt};
    let mut rig = Rig::new(Some("late gateway answer"), None).await;
    let gateway = GatewayChannel::new(
        crate::config::GatewayConfig {
            host: "127.0.0.1".into(),
            port: 0,
            auth_token: Some("test-token".into()),
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        },
        "alice".into(),
    );
    let sse = Arc::clone(&gateway.state().sse);
    let mut events = sse.subscribe_raw(Some("alice".into())).unwrap();
    let channels = Arc::new(crate::channels::ChannelManager::new());
    channels.add(Box::new(gateway)).await;
    rig.turn.delivery.channels = channels;
    rig.turn.state.sse = Some(sse);
    rig.turn.message = IncomingMessage::new("gateway", "alice", "original request")
        .with_thread("client-conversation")
        .with_metadata(serde_json::json!({"user_id":"alice","thread_id":"client-conversation"}));
    rig.llm.release.notify_one();
    rig.turn
        .deliver_late(
            &mut rig.events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;
    let mut replies = Vec::new();
    while let Some(Some(event)) = events.next().now_or_never() {
        if let SseEvent::Response {
            content, thread_id, ..
        } = event
        {
            replies.push((content, thread_id));
        }
    }
    assert_eq!(
        replies,
        vec![("late gateway answer".into(), "client-conversation".into())]
    );
}

// Keep the helper's test-only boundary explicit for per-file CI source checks.
#[cfg(test)]
impl Rig {
    /// Replaces the channels with a lifecycle probe named like the message's channel.
    async fn probe_lifecycle(&mut self) -> LifecycleLog {
        let channels = Arc::new(crate::channels::ChannelManager::new());
        let (probe, log) = LifecycleProbe::new(&self.turn.message.channel);
        channels.add(Box::new(probe)).await;
        self.turn.delivery.channels = channels;
        log
    }

    /// The outcome reported when the agent loop finishes the message with `computed`.
    async fn reported(&self, log: &LifecycleLog, computed: TurnOutcome) -> Option<TurnOutcome> {
        reported_finish(
            &self.turn.delivery.channels,
            log,
            &self.turn.message,
            computed,
        )
        .await
    }
}

#[cfg(test)]
fn test_gateway() -> crate::channels::web::GatewayChannel {
    crate::channels::web::GatewayChannel::new(
        crate::config::GatewayConfig {
            host: "127.0.0.1".into(),
            port: 0,
            auth_token: Some("test-token".into()),
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        },
        "alice".into(),
    )
}

#[tokio::test]
async fn stopped_turn_reports_interrupted_hint() {
    let mut rig = Rig::new(None, None).await;
    let log = rig.probe_lifecycle().await;

    let result = rig.turn.complete(ThreadOutcome::Stopped).await;

    // The stopped sentinel reads as `no_reply`; the hint reports the interrupt.
    assert_eq!(result.ok().flatten().as_deref(), Some("")); // safety: test-only assertion
    let reported = rig.reported(&log, TurnOutcome::NoReply).await;
    assert_eq!(reported, Some(TurnOutcome::Interrupted)); // safety: test-only assertion
}

#[tokio::test]
async fn failed_turn_reports_failed_hint() {
    let failures = [
        ThreadOutcome::Failed {
            kind: lunarwing_engine::ThreadFailureKind::Orchestrator,
            error: "the model call failed".into(),
        },
        ThreadOutcome::MaxIterations,
    ];
    for outcome in failures {
        let mut rig = Rig::new(None, None).await;
        let log = rig.probe_lifecycle().await;

        let result = rig.turn.complete(outcome).await.ok().flatten();

        // The error text reads as a reply; the hint reports the failure.
        assert!(result.is_some_and(|text| !text.is_empty())); // safety: test-only assertion
        let reported = rig.reported(&log, TurnOutcome::Replied).await;
        assert_eq!(reported, Some(TurnOutcome::Failed)); // safety: test-only assertion
    }

    // A completed turn leaves no hint: its reply stays `replied`.
    let mut rig = Rig::new(None, None).await;
    let log = rig.probe_lifecycle().await;
    let completed = ThreadOutcome::Completed {
        response: Some("done".into()),
    };
    let result = rig.turn.complete(completed).await.ok().flatten();
    assert_eq!(result.as_deref(), Some("done")); // safety: test-only assertion
    let reported = rig.reported(&log, TurnOutcome::Replied).await;
    assert_eq!(reported, Some(TurnOutcome::Replied)); // safety: test-only assertion
}

#[tokio::test]
async fn detached_turn_reports_detached_then_late_finish() {
    use crate::channels::web::sse::{CorrelatedEvent, Correlation};
    use crate::channels::web::types::SseEvent;
    use futures::StreamExt;

    let mut rig = Rig::new(Some("late gateway answer"), None).await;
    let gateway = test_gateway();
    let sse = Arc::clone(&gateway.state().sse);
    let mut events = sse
        .subscribe_raw_correlated(Some("alice".into()))
        .expect("SSE subscription"); // safety: test-only fixture
    let channels = Arc::new(crate::channels::ChannelManager::new());
    channels.add(Box::new(gateway)).await;
    rig.turn.delivery.channels = Arc::clone(&channels);
    rig.turn.state.sse = Some(sse);
    let mut message = IncomingMessage::new("gateway", "alice", "original request")
        .with_thread("client-conversation");
    message.metadata = serde_json::json!({
        "user_id": "alice",
        "thread_id": "client-conversation",
        "message_id": message.id.to_string(),
        "client_turn_id": "c-0001",
    });
    rig.turn.message = message.clone();
    let turn = rig.turn;
    let thread_events = rig.events;

    // The model call is still blocked, so a 1 ms budget detaches the turn.
    let detached = turn
        .await_outcome(thread_events, Duration::from_millis(1))
        .await
        .ok()
        .flatten();
    assert_eq!(detached.as_deref(), Some("")); // safety: test-only assertion
    // The agent loop reads the empty sentinel as `no_reply`; the hint makes it
    // `detached`. Then the model answers and the late watcher finishes the turn.
    channels
        .message_lifecycle(&message, MessageLifecycle::Finished(TurnOutcome::NoReply))
        .await;
    rig.llm.release.notify_one();

    let mut seen: Vec<CorrelatedEvent> = Vec::new();
    let finished = tokio::time::timeout(Duration::from_secs(10), async {
        let finishes = |seen: &[CorrelatedEvent]| {
            seen.iter()
                .filter(|item| matches!(item.event, SseEvent::TurnFinished { .. }))
                .count()
        };
        while finishes(&seen) < 2 {
            match events.next().await {
                Some(item) => seen.push(item),
                None => break,
            }
        }
    })
    .await;
    assert!(finished.is_ok(), "late finish missing: {seen:?}"); // safety: test-only assertion

    let finishes: Vec<(usize, &str, TurnOutcome)> = seen
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match &item.event {
            SseEvent::TurnFinished { thread_id, outcome } => {
                Some((index, thread_id.as_str(), *outcome))
            }
            _ => None,
        })
        .collect();
    let outcomes: Vec<_> = finishes
        .iter()
        .map(|(_, thread, outcome)| (*thread, *outcome))
        .collect();
    let expected_outcomes = [
        ("client-conversation", TurnOutcome::Detached),
        ("client-conversation", TurnOutcome::Replied),
    ];
    assert_eq!(outcomes, expected_outcomes); // safety: test-only assertion
    let is_late_reply = |item: &CorrelatedEvent| match &item.event {
        SseEvent::Response { content, .. } => content == "late gateway answer",
        _ => false,
    };
    let replies: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, item)| is_late_reply(item))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(replies.len(), 1, "{seen:?}"); // safety: test-only assertion
    let (detach, late, reply) = (finishes[0].0, finishes[1].0, replies[0]);
    // The late reply is delivered before the late finish, never before the detach.
    assert!(detach < reply && reply < late, "{seen:?}"); // safety: test-only assertion
    // Both finishes and the reply belong to the original turn.
    let expected = Correlation::from_metadata(&message.metadata);
    assert!(expected.is_some()); // safety: test-only assertion
    for index in [detach, reply, late] {
        assert_eq!(seen[index].correlation, expected, "{:?}", seen[index].event); // safety: test-only assertion
    }
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn recovery_history_reference_survives_gate_resume_and_is_user_scoped() {
    use lunarwing_engine::types::event::ModelRecoveryState;
    use lunarwing_engine::{EventKind, ModelFailureKind, ThreadEvent};

    let mut rig = Rig::new(None, None).await;
    let db = rig.turn.state.db.as_ref().unwrap().clone();
    let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
        .await
        .unwrap();
    let user_message_id = db
        .add_conversation_message(cid, "user", "delegate once")
        .await
        .unwrap();
    let started_at = rig.turn.message.received_at;
    db.update_conversation_metadata_field(
        cid,
        &turn_history_metadata_key(rig.turn.thread_id),
        &serde_json::json!({
            "thread_id": rig.turn.thread_id.to_string(), "user_message_id": user_message_id,
            "started_at": started_at,
        }),
    )
    .await
    .unwrap();
    let mut callback = rig.turn.message.clone();
    callback.id = uuid::Uuid::new_v4();
    callback.received_at = started_at + chrono::TimeDelta::minutes(1);
    let reference = history_reference(&rig.turn.state, &callback, rig.turn.thread_id)
        .await
        .unwrap();
    assert_eq!(reference.user_message_id, user_message_id);
    assert_eq!(reference.started_at, started_at);
    assert!(
        history_reference(
            &rig.turn.state,
            &callback,
            lunarwing_engine::ThreadId::new()
        )
        .await
        .is_none()
    );
    let mut foreign = callback.clone();
    foreign.user_id = "bob".into();
    assert!(
        history_reference(&rig.turn.state, &foreign, rig.turn.thread_id)
            .await
            .is_none()
    );

    let mut thread = rig
        .turn
        .state
        .store
        .load_thread(rig.turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    let mut event = ThreadEvent::new(
        thread.id,
        EventKind::ModelRecovery {
            failure_kind: ModelFailureKind::ReplArgumentCorruption,
            recovery_state: ModelRecoveryState::Recovered,
            attempt: 1,
        },
    );
    event.timestamp = started_at + chrono::TimeDelta::seconds(1);
    thread.events.push(event);
    rig.turn.state.store.save_thread(&thread).await.unwrap();
    rig.turn.message = callback;
    rig.turn.history = Some(reference);
    rig.turn
        .write_recovery_outcome(&ThreadOutcome::Completed {
            response: Some("job id".into()),
        })
        .await;
    let messages = db.list_conversation_messages(cid).await.unwrap();
    let turns = crate::channels::web::util::build_turns_from_db_messages(&messages);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, "Completed");
    assert_eq!(
        turns[0].recovery.as_ref().unwrap().failure_kind,
        "repl_argument_corruption"
    );
    assert_eq!(
        turns[0].recovery.as_ref().unwrap().recovery_state,
        "recovered"
    );
}

/// WI#517: two overlapping turns on one conversation write distinct metadata
/// keys, so the later turn cannot overwrite the earlier turn's reference.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn overlapping_turns_keep_separate_history_references() {
    let rig = Rig::new(None, None).await;
    let db = rig.turn.state.db.as_ref().unwrap().clone();
    let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
        .await
        .unwrap();
    let first_id = db
        .add_conversation_message(cid, "user", "first turn")
        .await
        .unwrap();
    let second_id = db
        .add_conversation_message(cid, "user", "second turn")
        .await
        .unwrap();
    let thread_a = lunarwing_engine::ThreadId::new();
    let thread_b = lunarwing_engine::ThreadId::new();
    let started_a = rig.turn.message.received_at;
    let started_b = started_a + chrono::TimeDelta::seconds(3);
    for (thread_id, user_message_id, started_at) in [
        (thread_a, first_id, started_a),
        (thread_b, second_id, started_b),
    ] {
        db.update_conversation_metadata_field(
            cid,
            &turn_history_metadata_key(thread_id),
            &serde_json::json!({
                "thread_id": thread_id.to_string(), "user_message_id": user_message_id,
                "started_at": started_at,
            }),
        )
        .await
        .unwrap();
    }

    let reference_a = history_reference(&rig.turn.state, &rig.turn.message, thread_a)
        .await
        .unwrap();
    assert_eq!(reference_a.user_message_id, first_id);
    assert_eq!(reference_a.started_at, started_a);
    let reference_b = history_reference(&rig.turn.state, &rig.turn.message, thread_b)
        .await
        .unwrap();
    assert_eq!(reference_b.user_message_id, second_id);
    assert_eq!(reference_b.started_at, started_b);

    let metadata = db.get_conversation_metadata(cid).await.unwrap().unwrap();
    assert!(
        metadata.get("engine_turn_history").is_none(),
        "overlapping turns must not share the legacy single slot"
    );
}

/// A turn that started before the per-thread key existed still resolves its
/// reference from the legacy single slot, guarded by the thread match.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn legacy_history_slot_resolves_only_for_its_thread() {
    let rig = Rig::new(None, None).await;
    let db = rig.turn.state.db.as_ref().unwrap().clone();
    let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
        .await
        .unwrap();
    let user_message_id = db
        .add_conversation_message(cid, "user", "pre-upgrade turn")
        .await
        .unwrap();
    db.update_conversation_metadata_field(
        cid,
        "engine_turn_history",
        &serde_json::json!({
            "thread_id": rig.turn.thread_id.to_string(), "user_message_id": user_message_id,
            "started_at": rig.turn.message.received_at,
        }),
    )
    .await
    .unwrap();

    let reference = history_reference(&rig.turn.state, &rig.turn.message, rig.turn.thread_id)
        .await
        .unwrap();
    assert_eq!(reference.user_message_id, user_message_id);
    assert!(
        history_reference(
            &rig.turn.state,
            &rig.turn.message,
            lunarwing_engine::ThreadId::new()
        )
        .await
        .is_none(),
        "the legacy slot must not serve a different thread"
    );
}

/// A gateway message carrying the ids the chat handlers stamp, so the gateway emits its
/// lifecycle events.
#[cfg(test)]
fn stamped_gateway_message(client_turn_id: &str) -> IncomingMessage {
    let mut message = IncomingMessage::new("gateway", "alice", "original request")
        .with_thread("client-conversation");
    message.metadata = serde_json::json!({
        "user_id": "alice",
        "thread_id": "client-conversation",
        "message_id": message.id.to_string(),
        "client_turn_id": client_turn_id,
    });
    message
}

/// TUI design 8.2.3: when the agent loop's soft timeout finished the message before the
/// V2 wait budget ran out, `timed_out` stays its last finish. The late watcher still
/// delivers the reply but reports no second `turn_finished` (the stale `detached` hint
/// used to become one).
#[tokio::test]
async fn timed_out_message_gets_no_late_finish() {
    use crate::channels::web::types::SseEvent;
    use futures::StreamExt;

    let mut rig = Rig::new(Some("late gateway answer"), None).await;
    let gateway = test_gateway();
    let sse = Arc::clone(&gateway.state().sse);
    let mut events = sse
        .subscribe_raw(Some("alice".into()))
        .expect("SSE subscription"); // safety: test-only fixture
    let channels = Arc::new(crate::channels::ChannelManager::new());
    channels.add(Box::new(gateway)).await;
    rig.turn.delivery.channels = Arc::clone(&channels);
    rig.turn.state.sse = Some(sse);
    let message = stamped_gateway_message("c-0002");
    rig.turn.message = message.clone();
    let turn = rig.turn;
    let thread_events = rig.events;

    // The soft timeout fired first: the loop sent its notice and finished the message.
    channels
        .message_lifecycle(&message, MessageLifecycle::Finished(TurnOutcome::TimedOut))
        .await;
    // The model call is still blocked, so a 1 ms budget detaches the turn afterwards.
    let detached = turn
        .await_outcome(thread_events, Duration::from_millis(1))
        .await
        .ok()
        .flatten();
    assert_eq!(detached.as_deref(), Some("")); // safety: test-only assertion
    rig.llm.release.notify_one();

    let mut seen: Vec<SseEvent> = Vec::new();
    let is_late_reply = |event: &SseEvent| matches!(event, SseEvent::Response { content, .. } if content == "late gateway answer");
    let delivered = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.next().await {
            let done = is_late_reply(&event);
            seen.push(event);
            if done {
                break;
            }
        }
    })
    .await;
    assert!(delivered.is_ok(), "late reply missing: {seen:?}"); // safety: test-only assertion
    // A late finish would follow the reply at once, on the watcher's task.
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(300), events.next()).await
    {
        seen.push(event);
    }

    let finishes: Vec<TurnOutcome> = seen
        .iter()
        .filter_map(|event| match event {
            SseEvent::TurnFinished { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(finishes, [TurnOutcome::TimedOut], "{seen:?}"); // safety: test-only assertion
    let replies = seen.iter().filter(|event| is_late_reply(event)).count();
    assert_eq!(replies, 1); // safety: test-only assertion
}

/// TUI design 8.2.2: a late reply that a `BeforeOutbound` hook suppresses never reached
/// the channel, so the late finish is `no_reply`, not `replied`.
#[tokio::test]
async fn late_reply_suppressed_by_outbound_hook_finishes_no_reply() {
    let mut rig = Rig::new(Some("raw answer"), Some(Policy::OutboundReject)).await;
    let log = rig.probe_lifecycle().await;
    let message_id = rig.turn.message.id;
    rig.llm.release.notify_one();

    rig.turn
        .deliver_late(
            &mut rig.events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;

    let finishes: Vec<MessageLifecycle> = log
        .lock()
        .expect("poisoned") // safety: test-only lock
        .iter()
        .filter(|(id, _)| *id == message_id)
        .map(|(_, event)| *event)
        .collect();
    let expected = [MessageLifecycle::Finished(TurnOutcome::NoReply)];
    assert_eq!(finishes, expected); // safety: test-only assertion
}

/// WI#807: the turn record names every thread outcome with a stable string, so
/// an operator comparing runs never reads a `Debug` spelling. Every variant is
/// covered so a new one cannot slip in unnamed.
#[test]
fn thread_outcome_kind_names_every_outcome() {
    assert_eq!(
        thread_outcome_kind(&ThreadOutcome::Completed { response: None }),
        "completed"
    );
    assert_eq!(thread_outcome_kind(&ThreadOutcome::Stopped), "stopped");
    assert_eq!(
        thread_outcome_kind(&ThreadOutcome::MaxIterations),
        "max_iterations"
    );
    assert_eq!(
        thread_outcome_kind(&ThreadOutcome::Failed {
            kind: lunarwing_engine::ThreadFailureKind::Orchestrator,
            error: "boom".into(),
        }),
        "failed"
    );
    assert_eq!(
        thread_outcome_kind(&ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "shell".into(),
            call_id: "call-1".into(),
            parameters: serde_json::json!({}),
            resume_kind: lunarwing_engine::ResumeKind::Authentication {
                credential_name: "github".into(),
                instructions: "Provide a token.".into(),
                auth_url: None,
            },
            resume_output: None,
        }),
        "gate_paused"
    );
}

/// WI#807: the late-turn budget scales with the discrete tool calls a turn
/// actually completed. The 8-step case is the known-step-count data point the
/// WI asks for: 8 calls earn 8 × 90s on top of the flat 600s budget.
#[test]
fn late_budget_scales_with_completed_tool_calls() {
    assert_eq!(late_budget_for_steps(0), LATE_TIMEOUT);
    assert_eq!(late_budget_for_steps(1), LATE_TIMEOUT + LATE_STEP_ALLOWANCE);
    assert_eq!(
        late_budget_for_steps(8),
        LATE_TIMEOUT + LATE_STEP_ALLOWANCE * 8
    );
    assert_eq!(
        late_budget_for_steps(8),
        Duration::from_secs(1_320),
        "an eight-call chain must fit a 22-minute late budget"
    );
}

/// The scaled budget is bounded, so a runaway loop still stops at the ceiling.
#[test]
fn late_budget_is_capped_and_cannot_overflow() {
    let headroom = (LATE_MAX_TIMEOUT - LATE_TIMEOUT).as_secs();
    let steps_to_cap = (headroom / LATE_STEP_ALLOWANCE.as_secs()) as u32;
    // The ceiling is not an exact multiple of the allowance, so the step that
    // reaches it clamps the remainder: prove both sides of that step.
    assert!(late_budget_for_steps(steps_to_cap) < LATE_MAX_TIMEOUT);
    assert_eq!(late_budget_for_steps(steps_to_cap + 1), LATE_MAX_TIMEOUT);
    assert_eq!(late_budget_for_steps(u32::MAX), LATE_MAX_TIMEOUT);
}

/// WI#820: the window the channel manager's finished-message memory must cover,
/// spelled out so a change to any part of the late budget is reviewed against it.
/// The memory derives its TTL from [`LONGEST_LATE_WINDOW`], so growing a part
/// grows the TTL too; this test makes the new number visible in the diff.
#[test]
fn longest_late_window_spells_out_the_worst_case() {
    assert_eq!(OUTCOME_TIMEOUT, Duration::from_secs(610));
    assert_eq!(
        LONGEST_LATE_WINDOW,
        OUTCOME_TIMEOUT + LATE_MAX_TIMEOUT + STOP_GRACE * 2
    );
    assert_eq!(LONGEST_LATE_WINDOW, Duration::from_secs(2_530));
}

/// Only completed tool actions extend the late budget. LLM steps, state
/// changes and gates are thinking/waiting, and a failed action includes
/// refusals, so none of them is demonstrated task progress.
#[test]
fn only_tool_action_events_count_as_steps() {
    use lunarwing_engine::StepId;

    let step = StepId::new();
    assert!(is_tool_step(&EventKind::ActionExecuted {
        step_id: step,
        action_name: "shell".into(),
        call_id: "call-1".into(),
        duration_ms: 1,
        params_summary: None,
        result_preview: None,
    }));
    // WI#807 review AIP-1: a refusal such as the per-step tool-call limit is
    // reported as ActionFailed and must not earn time.
    assert!(!is_tool_step(&EventKind::ActionFailed {
        step_id: step,
        action_name: "shell".into(),
        call_id: "call-2".into(),
        error: "Tool call limit reached (50 per code step). Break your task into multiple steps."
            .into(),
        params_summary: None,
    }));
    assert!(!is_tool_step(&EventKind::StepStarted { step_id: step }));
    assert!(!is_tool_step(&EventKind::StepCompleted {
        step_id: step,
        tokens: TokenUsage::default(),
    }));
}

/// The counter the late budget reads is fed by forwarded engine events, so a
/// turn that completes eight tool calls is measured as eight steps.
#[tokio::test]
async fn forwarded_tool_events_increment_the_turn_step_count() {
    use lunarwing_engine::StepId;

    let rig = Rig::new(None, None).await;
    assert_eq!(rig.turn.tool_calls(), 0);
    for call in 0..8 {
        let event = lunarwing_engine::ThreadEvent::new(
            rig.turn.thread_id,
            EventKind::ActionExecuted {
                step_id: StepId::new(),
                action_name: "shell".into(),
                call_id: format!("call-{call}"),
                duration_ms: 1,
                params_summary: None,
                result_preview: None,
            },
        );
        rig.turn.forward(&event).await;
    }
    assert_eq!(rig.turn.tool_calls(), 8);
}

/// WI#807: the allowance is re-read as the turn completes tool actions, so a
/// chain that earns its steps during the late wait is not held to the count it
/// had at detach. At 700 s a zero-step turn has spent its 600 s base budget;
/// two calls completed in the meantime earn 180 s back and leave 80 s.
#[test]
fn late_allowance_extends_with_steps_completed_during_the_late_wait() {
    let started = tokio::time::Instant::now() - Duration::from_secs(700);
    let allowance = LateAllowance::step_aware(started);
    assert!(allowance.remaining(0).is_none());
    let remaining = allowance
        .remaining(2)
        .expect("two completed calls restore headroom");
    assert!(
        remaining > Duration::from_secs(79) && remaining <= Duration::from_secs(80),
        "{remaining:?}"
    );
}

/// The ceiling is measured from the allowance's start, so re-reading the budget
/// cannot extend a runaway loop past [`LATE_MAX_TIMEOUT`].
#[test]
fn late_allowance_cap_is_measured_from_its_start() {
    let started = tokio::time::Instant::now() - LATE_MAX_TIMEOUT + Duration::from_secs(5);
    let allowance = LateAllowance::step_aware(started);
    let remaining = allowance
        .remaining(1_000)
        .expect("still inside the ceiling");
    assert!(
        remaining <= Duration::from_secs(5) && remaining > Duration::from_secs(4),
        "{remaining:?}"
    );
}

/// A flat allowance stays what the caller asked for, however many steps the
/// turn completes: it is the exact wait the late-result tests rely on.
#[test]
fn flat_late_allowance_never_grows() {
    let allowance = LateAllowance::flat(Duration::from_millis(1));
    assert_eq!(allowance.budget(1_000), Duration::from_millis(1));
    assert!(allowance.remaining(1_000) <= Some(Duration::from_millis(1)));
}

/// The bounded, known-step data point the WI asks for: a late turn that
/// completes a tool call after its base budget expired keeps running, and ends
/// with the earned allowance recorded.
#[tokio::test(start_paused = true)]
async fn a_step_during_the_late_wait_extends_the_deadline() {
    let mut rig = Rig::new(Some("late answer"), None).await;
    let started = tokio::time::Instant::now();
    let llm = Arc::clone(&rig.llm);
    let turn = &rig.turn;
    // The step arrives at 500 s and the model is released at 650 s: past the
    // flat 600 s budget, inside the 690 s one-call budget.
    let driver = async move {
        tokio::time::sleep(Duration::from_secs(500)).await;
        turn.tool_call_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(150)).await;
        llm.release.notify_one();
    };
    let waiter = turn.late_result(
        &mut rig.events,
        LateAllowance::step_aware(started),
        Duration::from_secs(2),
        Duration::from_secs(2),
    );
    let (result, ()) = tokio::join!(waiter, driver);
    let completed = result.expect("the late result must not fail");
    assert!(
        !completed.exhausted,
        "a healthy step must extend the deadline"
    );
    assert_eq!(completed.text.as_deref(), Some("late answer"));
    assert_eq!(completed.budget, LATE_TIMEOUT + LATE_STEP_ALLOWANCE);
}

/// WI#1202: only a complete standalone failure object is an authentication
/// request. A marker plus a credential label inside prose, a fenced example or
/// an unrelated diagnostic is ordinary assistant text.
#[test]
fn only_a_standalone_auth_failure_object_is_a_credential_request() {
    for text in [
        "Ordinary answer.",
        "The marker authentication_required on its own means nothing.",
        r#"An authentication error looks like {"error":"authentication_required","credential_name":"gitlab"}."#,
        "```json\n{\"error\":\"authentication_required\",\"credential_name\":\"gitlab\"}\n```",
        r#"{"error":"timeout","message":"authentication_required","credential_name":"gitlab"}"#,
        r#"{"error":"authentication_required","metadata":{"credential_name":"gitlab"}}"#,
        r#"{"error":"authentication_required","credential_name":"gitlab"} trailing"#,
        r#"{"error":"authentication_required","credential_name":"bad name"}"#,
        r#"{"error":"authentication_required","credential_name":""}"#,
        r#"{"error":"authentication_required","credential_name":"gitlab","credential_name":"other"}"#,
        r#"{"error":"timeout","error":"authentication_required","credential_name":"gitlab"}"#,
        r#"{"error":"authentication_required","credential_name":"gitlab"} and more prose"#,
        r#"["authentication_required","gitlab"]"#,
    ] {
        assert_eq!(auth_fallback_credential(text), None, "{text}");
    }
    assert_eq!(
        auth_fallback_credential(
            r#"{"error":"authentication_required","credential_name":"gitlab"}"#
        ),
        Some("gitlab".to_string())
    );
    assert_eq!(
        auth_fallback_credential(
            "\n  {\"credential_name\" : \"gitlab_token\", \"error\":\"authentication_required\"}  \n"
        ),
        Some("gitlab_token".to_string())
    );
}

const AUTH_EXAMPLES: [&str; 3] = [
    r#"{"example":true,"error":"authentication_required","credential_name":"gitlab"}"#,
    r#"{"kind":"documentation","error":"authentication_required","credential_name":"gitlab","message":"Example only."}"#,
    r#"{"error":"authentication_required","credential_name":"gitlab","message":"Use auth_setup"}"#,
];

/// A whole JSON example must survive the foreground path as an ordinary reply.
#[tokio::test]
async fn standalone_auth_examples_preserve_foreground_replies() {
    for example in AUTH_EXAMPLES {
        let rig = Rig::new(Some(example), None).await;
        let state = rig.turn.state.clone();
        let cid = rig.turn.conversation_id;
        rig.llm.release.notify_one();
        let reply = rig
            .turn
            .await_outcome(rig.events, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(reply.as_deref(), Some(example));
        assert_eq!(agent_history_of(&state, cid).await, vec![example]);
        assert!(
            !rig.statuses
                .lock()
                .unwrap()
                .iter()
                .any(|status| matches!(status, StatusUpdate::AuthRequired { .. }))
        );
        assert!(state.pending_gates.list_all().await.is_empty());
        let restored = crate::gate::store::PendingGateStore::new(Some(Arc::new(
            crate::gate::persistence::FileGatePersistence::new(rig._disk.path().join("gates.json")),
        )));
        assert_eq!(restored.restore_from_persistence().await.unwrap(), 0);
    }
}

/// WI#1202: a completed explanation must stay ordinary text through late
/// delivery — one reply, one assistant history entry, no prompt, no pending
/// entry and nothing restorable from persistence.
#[tokio::test]
async fn a_completed_explanation_never_becomes_an_authentication_request() {
    for explanation in [
        r#"The error format is {"error":"authentication_required","credential_name":"gitlab"}."#,
        "```json\n{\"error\":\"authentication_required\",\"credential_name\":\"gitlab\"}\n```",
        r#"{"error":"timeout","message":"authentication_required","credential_name":"gitlab"}"#,
        "A mention of authentication_required alone.",
    ]
    .into_iter()
    .chain(AUTH_EXAMPLES)
    {
        let rig = Rig::new(Some(explanation), None).await;
        let state = rig.turn.state.clone();
        let cid = rig.turn.conversation_id;
        let mut events = rig.events;
        rig.llm.release.notify_one();
        rig.turn
            .deliver_late(
                &mut events,
                LateAllowance::flat(Duration::from_secs(5)),
                Duration::from_secs(1),
            )
            .await;

        let replies = rig.replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 1, "{explanation}");
        assert_eq!(replies[0].1.content, explanation);
        assert_eq!(
            agent_history_of(&state, cid).await,
            vec![explanation.to_string()]
        );
        assert!(
            !rig.statuses
                .lock()
                .unwrap()
                .iter()
                .any(|status| matches!(status, StatusUpdate::AuthRequired { .. })),
            "{explanation}"
        );
        assert!(state.pending_gates.list_for_user("alice").await.is_empty());
        let restored = crate::gate::store::PendingGateStore::new(Some(Arc::new(
            crate::gate::persistence::FileGatePersistence::new(rig._disk.path().join("gates.json")),
        )));
        assert_eq!(restored.restore_from_persistence().await.unwrap(), 0);
    }
}

/// WI#1202: the response transform runs before the recognizer, so a hook that
/// rewrites a genuine request into prose leaves the reply and its history alone.
#[tokio::test]
async fn a_transformed_authentication_request_stays_ordinary_text() {
    Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        Some(Policy::Modify),
    )
    .await
    .finish(Some(
        r#"transformed: {"error":"authentication_required","credential_name":"gitlab"}"#,
    ))
    .await;
}

/// WI#1202: a genuine standalone request still yields exactly one gate, scoped
/// to its user, channel and thread, and never leaks a credential value into
/// the reply, the history or the recorded outcome.
#[tokio::test]
async fn a_genuine_standalone_request_prompts_once_without_leaking_a_value() {
    let request = r#"{"error":"authentication_required","credential_name":"gitlab"}"#;
    let rig = Rig::new(Some(request), None).await;
    let state = rig.turn.state.clone();
    let message = rig.turn.message.clone();
    let thread_id = rig.turn.thread_id;
    let cid = rig.turn.conversation_id;
    let mut events = rig.events;
    rig.llm.release.notify_one();
    rig.turn
        .deliver_late(
            &mut events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;

    assert!(rig.replies.lock().unwrap().is_empty());
    assert!(agent_history_of(&state, cid).await.is_empty());
    let prompts = rig
        .statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|status| matches!(status, StatusUpdate::AuthRequired { .. }))
        .count();
    assert_eq!(prompts, 1);
    let gates = state.pending_gates.list_for_user("alice").await;
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].user_id, "alice");
    assert_eq!(gates[0].source_channel, "xmpp");
    assert_eq!(gates[0].thread_id, thread_id);
    assert_eq!(gates[0].action_name, "authentication_fallback");
    assert!(
        state
            .pending_gates
            .list_for_user("mallory")
            .await
            .is_empty()
    );
    let PendingGateResolution::Resolved(gate) = matching_engine_auth_gate(&state, &message).await
    else {
        panic!("auth fallback must be resolvable")
    };
    assert_eq!(gate.parameters["credential_name"], "gitlab");
    assert_eq!(gate.display_parameters, None);
    assert!(gate.resume_output.is_none());
    assert!(gate.outlives_thread());
}

/// WI#1202: claiming completion twice must not prompt twice. The first claim
/// owns the gate; the second sees the completion already claimed, and with no
/// hooks registered the transform is the identity.
#[tokio::test]
async fn a_duplicate_completion_prompts_only_once() {
    let rig = Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        None,
    )
    .await;
    let state = rig.turn.state.clone();
    let statuses = rig.statuses.clone();
    rig.llm.release.notify_one();
    wait_for_run_end(&rig).await;
    let request = ThreadOutcome::Completed {
        response: Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#.into()),
    };

    // The gate sentinel is the empty string; the second claim returns it
    // without recording a second outcome, history entry or prompt.
    assert_eq!(
        rig.turn.complete_once(request.clone()).await.unwrap(),
        Some(String::new())
    );
    assert_eq!(
        rig.turn.complete_once(request).await.unwrap(),
        Some(String::new())
    );
    assert!(agent_history(&rig).await.is_empty());

    assert_eq!(state.pending_gates.list_for_user("alice").await.len(), 1);
    let prompts = statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|status| matches!(status, StatusUpdate::AuthRequired { .. }))
        .count();
    assert_eq!(prompts, 1);
}

/// WI#1202: a rejected response is never delivered and never prompts, even when
/// its text is a genuine standalone authentication request.
#[tokio::test]
async fn a_rejected_standalone_request_prompts_nothing() {
    let rig = Rig::new(
        Some(r#"{"error":"authentication_required","credential_name":"gitlab"}"#),
        Some(Policy::Reject),
    )
    .await;
    let state = rig.turn.state.clone();
    let cid = rig.turn.conversation_id;
    let mut events = rig.events;
    rig.llm.release.notify_one();
    rig.turn
        .deliver_late(
            &mut events,
            LateAllowance::flat(Duration::from_secs(5)),
            Duration::from_secs(1),
        )
        .await;

    assert!(rig.replies.lock().unwrap().is_empty());
    assert!(agent_history_of(&state, cid).await.is_empty());
    assert!(
        !rig.statuses
            .lock()
            .unwrap()
            .iter()
            .any(|status| matches!(status, StatusUpdate::AuthRequired { .. }))
    );
    assert!(state.pending_gates.list_for_user("alice").await.is_empty());
}

/// WI#1202: the gate of a genuine request outlives its terminated thread, while
/// an explanation leaves nothing behind to reap or restore.
#[tokio::test]
async fn an_explanation_leaves_no_gate_for_termination_cleanup() {
    let rig = Rig::new(None, None).await;
    let explanation =
        r#"For example: {"error":"authentication_required","credential_name":"gitlab"}"#;
    rig.turn
        .complete(ThreadOutcome::Completed {
            response: Some(explanation.into()),
        })
        .await
        .unwrap();

    assert_eq!(agent_history(&rig).await, vec![explanation.to_string()]);
    assert!(rig.turn.state.pending_gates.list_all().await.is_empty());
    let restored = crate::gate::store::PendingGateStore::new(Some(Arc::new(
        crate::gate::persistence::FileGatePersistence::new(rig._disk.path().join("gates.json")),
    )));
    assert_eq!(restored.restore_from_persistence().await.unwrap(), 0);
}

/// WI#1208: the engine's normal warning sequence — a transient provider error
/// on the iteration warning, a successful retry, then the limit — must leave a
/// terminal history entry, not the live marker the last recovery event wrote.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn max_iterations_ends_the_recovery_status_of_its_own_turn() {
    use lunarwing_engine::types::event::ModelRecoveryState;
    use lunarwing_engine::{EventKind, ModelFailureKind, ThreadEvent};

    for last_live in [ModelRecoveryState::Retrying, ModelRecoveryState::Recovered] {
        let mut rig = Rig::new(None, None).await;
        let db = rig.turn.state.db.as_ref().unwrap().clone();
        let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
            .await
            .unwrap();
        let user_message_id = db
            .add_conversation_message(cid, "user", "delegate once")
            .await
            .unwrap();
        let started_at = rig.turn.message.received_at;
        db.update_conversation_metadata_field(
            cid,
            &turn_history_metadata_key(rig.turn.thread_id),
            &serde_json::json!({
                "thread_id": rig.turn.thread_id.to_string(), "user_message_id": user_message_id,
                "started_at": started_at,
            }),
        )
        .await
        .unwrap();
        let reference = history_reference(&rig.turn.state, &rig.turn.message, rig.turn.thread_id)
            .await
            .unwrap();
        rig.turn.history = Some(reference);

        // The live warning sequence the bridge forwards per recovery event.
        let mut thread = rig
            .turn
            .state
            .store
            .load_thread(rig.turn.thread_id)
            .await
            .unwrap()
            .unwrap();
        let mut events = Vec::new();
        for (offset, recovery_state) in [
            (1, ModelRecoveryState::Retrying),
            (2, ModelRecoveryState::Retrying),
            (3, last_live),
        ] {
            let mut event = ThreadEvent::new(
                thread.id,
                EventKind::ModelRecovery {
                    failure_kind: ModelFailureKind::Transient,
                    recovery_state,
                    attempt: 1,
                },
            );
            event.timestamp = started_at + chrono::TimeDelta::seconds(offset);
            events.push(event.clone());
            thread.events.push(event);
        }
        rig.turn.state.store.save_thread(&thread).await.unwrap();
        for event in &events {
            rig.turn.forward(event).await;
        }

        // Before the limit is reached the turn is legitimately still running.
        let mid = crate::channels::web::util::build_turns_from_db_messages(
            &db.list_conversation_messages(cid).await.unwrap(),
        );
        assert_eq!(mid.len(), 1);
        assert!(mid[0].response.is_none());
        assert!(
            matches!(mid[0].state.as_str(), "Retrying" | "Processing"),
            "live marker expected, got {}",
            mid[0].state
        );

        rig.turn
            .write_recovery_outcome(&ThreadOutcome::MaxIterations)
            .await;
        let response = thread_outcome_response(&ThreadOutcome::MaxIterations).unwrap();
        rig.turn.write_history(&response).await;
        let turns = crate::channels::web::util::build_turns_from_db_messages(
            &db.list_conversation_messages(cid).await.unwrap(),
        );
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.response.as_deref(), Some(response.as_str()));
        assert_eq!(turn.state, "Failed", "last live {last_live:?}");
        let recovery = turn.recovery.as_ref().unwrap();
        assert_eq!(recovery.recovery_state, "failed", "last live {last_live:?}");
        assert_eq!(recovery.failure_kind, "transient");
        assert_eq!(recovery.recovery_attempt, 1);
        assert!(
            turn.completed_at.is_some(),
            "a terminal marker needs a time"
        );
        let error = recovery.error.to_lowercase();
        assert!(!error.contains("still running"), "{error}");
        assert!(!error.contains("is still running"), "{error}");
        assert!(error.contains("no retry is running"), "{error}");
    }
}

/// WI#1208: the terminal marker and response must leave an overlapping retry live.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn max_iterations_marker_stays_on_its_own_turn() {
    use lunarwing_engine::types::event::ModelRecoveryState;
    use lunarwing_engine::{EventKind, ModelFailureKind, ThreadEvent};

    let mut rig = Rig::new(None, None).await;
    let db = rig.turn.state.db.as_ref().unwrap().clone();
    let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
        .await
        .unwrap();
    let own = db
        .add_conversation_message(cid, "user", "own turn")
        .await
        .unwrap();
    let other = db
        .add_conversation_message(cid, "user", "other turn")
        .await
        .unwrap();
    let started_at = rig.turn.message.received_at;
    db.update_conversation_metadata_field(
        cid,
        &turn_history_metadata_key(rig.turn.thread_id),
        &serde_json::json!({
            "thread_id": rig.turn.thread_id.to_string(), "user_message_id": own,
            "started_at": started_at,
        }),
    )
    .await
    .unwrap();
    rig.turn.history = Some(
        history_reference(&rig.turn.state, &rig.turn.message, rig.turn.thread_id)
            .await
            .unwrap(),
    );

    let mut thread = rig
        .turn
        .state
        .store
        .load_thread(rig.turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    let mut event = ThreadEvent::new(
        thread.id,
        EventKind::ModelRecovery {
            failure_kind: ModelFailureKind::Transient,
            recovery_state: ModelRecoveryState::Retrying,
            attempt: 2,
        },
    );
    event.timestamp = started_at + chrono::TimeDelta::seconds(1);
    thread.events.push(event.clone());
    rig.turn.state.store.save_thread(&thread).await.unwrap();
    rig.turn.forward(&event).await;
    // A foreign turn's live marker must survive this turn's terminal write.
    db.add_conversation_message(
        cid,
        crate::history::roles::TURN_RECOVERY_ROLE,
        &serde_json::json!({
            "user_message_id": other, "state": "Retrying", "completed_at": null,
            "recovery": {"failure_kind": "transient", "recovery_state": "retrying",
                "recovery_attempt": 9, "error": "foreign live marker"},
        })
        .to_string(),
    )
    .await
    .unwrap();

    rig.turn
        .write_recovery_outcome(&ThreadOutcome::MaxIterations)
        .await;
    let response = thread_outcome_response(&ThreadOutcome::MaxIterations).unwrap();
    rig.turn.write_history(&response).await;

    let messages = db.list_conversation_messages(cid).await.unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m.role == "assistant" && m.content == response)
    );
    let turns = crate::channels::web::util::build_turns_from_db_messages(&messages);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].state, "Failed");
    assert_eq!(turns[0].recovery.as_ref().unwrap().recovery_attempt, 2);
    assert_eq!(turns[1].state, "Retrying");
    assert!(turns[1].completed_at.is_none());
    let live = turns[1].recovery.as_ref().unwrap();
    assert_eq!(live.recovery_state, "retrying");
    assert_eq!(live.recovery_attempt, 9);
    assert_eq!(live.error, "foreign live marker");
}

/// WI#1208: a resumable pause must keep its live marker, and the terminal
/// outcomes that already worked still do.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn gate_pause_keeps_the_recovery_marker_live() {
    use lunarwing_engine::types::event::ModelRecoveryState;
    use lunarwing_engine::{EventKind, ModelFailureKind, ThreadEvent};

    let mut rig = Rig::new(None, None).await;
    let db = rig.turn.state.db.as_ref().unwrap().clone();
    let cid = resolve_v1_conversation_for_message(db.as_ref(), &rig.turn.message)
        .await
        .unwrap();
    let user_message_id = db
        .add_conversation_message(cid, "user", "delegate once")
        .await
        .unwrap();
    let started_at = rig.turn.message.received_at;
    db.update_conversation_metadata_field(
        cid,
        &turn_history_metadata_key(rig.turn.thread_id),
        &serde_json::json!({
            "thread_id": rig.turn.thread_id.to_string(), "user_message_id": user_message_id,
            "started_at": started_at,
        }),
    )
    .await
    .unwrap();
    rig.turn.history = Some(
        history_reference(&rig.turn.state, &rig.turn.message, rig.turn.thread_id)
            .await
            .unwrap(),
    );
    let mut thread = rig
        .turn
        .state
        .store
        .load_thread(rig.turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    let mut event = ThreadEvent::new(
        thread.id,
        EventKind::ModelRecovery {
            failure_kind: ModelFailureKind::Transient,
            recovery_state: ModelRecoveryState::Retrying,
            attempt: 1,
        },
    );
    event.timestamp = started_at + chrono::TimeDelta::seconds(1);
    thread.events.push(event.clone());
    rig.turn.state.store.save_thread(&thread).await.unwrap();
    rig.turn.forward(&event).await;

    rig.turn
        .write_recovery_outcome(&ThreadOutcome::GatePaused {
            gate_name: "approval".into(),
            action_name: "shell".into(),
            call_id: "call-1".into(),
            parameters: serde_json::json!({}),
            resume_kind: lunarwing_engine::ResumeKind::Approval {
                allow_always: false,
            },
            resume_output: None,
        })
        .await;

    db.add_conversation_message(cid, "assistant", "Unrelated mission completed.")
        .await
        .unwrap();
    let turns = crate::channels::web::util::build_turns_from_db_messages(
        &db.list_conversation_messages(cid).await.unwrap(),
    );
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, "Retrying", "a pause must stay resumable");
    assert!(turns[0].completed_at.is_none());
    assert_eq!(
        turns[0].recovery.as_ref().unwrap().recovery_state,
        "retrying"
    );
}
