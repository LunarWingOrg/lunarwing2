//! Integration tests for the external-worker (EWE) WebSocket path.
//!
//! These tests stand up a mock worker speaking the `lunarwing-agent-v1`
//! protocol on an ephemeral loopback port
//! and drive the real
//! [`ExternalWorkerManager::execute_task`] against it. They close the largest
//! pre-existing test gap (T1 in SESSION-AUDIT-MT-DARKIRC-EWE-2026-06-23.md):
//! `connect_and_handshake`, `run_external_task`, and `execute_task` were
//! previously never exercised end-to-end.
//!
//! Coverage:
//! - happy path (task_progress + task_result success), with output accumulation
//! - failed result
//! - task timeout (worker hangs) -> `ExternalWorkerTimeout`
//! - cancel an in-flight task -> `ExternalTaskStatus::Cancelled`
//! - heartbeat-only timeout -> no `partial_output` evidence (WI#267: synthetic
//!   keep-alives must not be presented as a recovered investigation)
//! - timeout with genuine streamed evidence -> still preserved, with
//!   heartbeats stripped from a worker-supplied result output (WI#267)
//! - timed-out result with empty/heartbeat-only output -> falls back to the
//!   genuine-progress buffer in `res.output` and the persisted result
//!   message (!1237 finding 2)
//! - whitespace separator frames -> preserved verbatim in recovered timeout
//!   evidence (!1239 finding 1: opencode2 streams raw, untrimmed deltas)
//! - connection failure (unreachable endpoint) -> `ExternalWorkerConnectionFailed`
//! - protocol error (connection closed before `ready`) -> `ExternalWorkerProtocolError`
//! - connection-pool reuse across two sequential successful tasks
//! - subprotocol negotiation: a worker that still only accepts the removed
//!   legacy `ironclaw-agent-v1` name must be rejected at the upgrade
//!
//! No PostgreSQL / Docker / external services required; pure loopback WS.

#[cfg(feature = "libsql")]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use lunarwing_common::PromptContextRole;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use uuid::Uuid;

use lunarwing::channels::web::types::SseEvent;
use lunarwing::config::{
    CronWorkerConfig, ExternalWorkerConfig, ExternalWorkerMode, WorkerEndpoint,
};
use lunarwing::context::{ContextManager, JobContext, JobState};
#[cfg(feature = "libsql")]
use lunarwing::db::Database;
#[cfg(feature = "libsql")]
use lunarwing::db::libsql::LibSqlBackend;
use lunarwing::error::OrchestratorError;
use lunarwing::hooks::HookRegistry;
use lunarwing::orchestrator::ExternalWorkerManager;
use lunarwing::orchestrator::external_worker::{
    ControlCapability, ConversationMessage, CronCommandOrigin, CronTick, ExternalTaskStatus,
    SUBPROTOCOL, TaskContext, ToolProxy,
};
use lunarwing::tools::Tool;
use lunarwing::tools::builtin::CreateJobTool;
#[cfg(feature = "libsql")]
use lunarwing::tools::builtin::{MemoryReadTool, MemoryWriteTool};
#[cfg(feature = "libsql")]
use lunarwing::workspace::Workspace;

/// How long we wait for any single test assertion before declaring the test
/// hung. Must comfortably exceed [`MOCK_TASK_TIMEOUT_MS`] so a slow runner's
/// task timeout fires (and is asserted) before this outer bound does.
const TEST_BOUND: Duration = Duration::from_secs(90);

/// Per-task timeout handed to `execute_task` for tests that expect the task to
/// complete. 10s proved too tight on low-end CI runners (the libsql lane
/// serializes rustc and test threads): the 103-frame flood in
/// `tool_call_cap_bounds_frames_and_marker_rows` exceeded it and failed
/// `ExternalWorkerTimeout` in pipeline 5636. Tests that exercise timeout
/// *behavior* use their own short deadlines instead of this constant.
const MOCK_TASK_TIMEOUT_MS: u64 = 60_000;

/// Only after the supervisor has recorded an abandoned tick in `after_tick`.
const TERMINAL_NEGATIVE_BOUND: Duration = Duration::from_secs(1);

// ── Mock worker ─────────────────────────────────────────────────────

/// Scripted behaviour for a mock worker connection.
#[derive(Clone)]
enum MockBehavior {
    /// Send `ready`, then on each `task_request`: stream the given progress
    /// chunks, then a success result. Loops so the connection can be pooled and
    /// reused for subsequent tasks.
    Success {
        progress: Vec<String>,
        output: String,
    },
    /// Return one successful result, then drop the socket without a close
    /// frame. A pooled client must detect this before dispatching another task.
    SuccessThenDisconnect { output: String },
    /// Capture task-request envelope, then return success.
    Capture {
        requests: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// Send `ready`, then on `task_request`: a single failed result.
    Failed { error: String },
    /// Send `ready`, read `task_request`, then never reply (drives a timeout).
    Hang,
    /// WI#325: capture each `task_request` envelope, then wedge (never
    /// reply). The supervisor's heartbeat watchdog must cancel and
    /// re-dispatch on a fresh connection; every dispatch is captured.
    CaptureHang {
        requests: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// WI#325: capture each `task_request` envelope, then fail the task.
    /// Exercises the supervisor's re-entry on the Failed path (not just the
    /// heartbeat-lapse path).
    CaptureFail {
        requests: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        error: String,
    },
    /// WI#325: enforce a per-workspace lock like the real kimi/pebble
    /// bridges (`workspacePathsOverlap`): a task that arrives while another
    /// holds the workspace is rejected with the "already being modified"
    /// error the bridges emit; the holder wedges for `hold` before
    /// releasing. Used to prove the cron supervisor's re-entry does not race
    /// its own cancel into the workspace lock, and that a busy rejection
    /// retries without consuming the re-entry budget.
    LockAwareHang {
        requests: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        active: std::sync::Arc<AtomicUsize>,
        busy_rejections: std::sync::Arc<AtomicUsize>,
        hold: Duration,
    },
    /// Wait for and capture the daemon's cancel envelope.
    WaitForCancel {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// WI#101-style worker with a live read loop: on `task_request` hold the
    /// task open; when the daemon's cancel envelope arrives, wait `ack_delay_ms`
    /// then ack with a `task_result` echoing the real task_id (WI#149 path).
    /// Every inbound envelope is forwarded to `messages` so tests can observe
    /// what the worker saw and in what order.
    CancelAck {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        ack_status: String,
        ack_delay_ms: u64,
    },
    /// Pre-WI#101 worker: receives the cancel envelope but never acks and
    /// never closes the socket (read loop parked inside the task). Drives the
    /// daemon's bounded-deadline fallback (WI#149).
    CancelNoAck,
    /// WI#324 proxied tool path: on `task_request`, send the scripted
    /// `tool_call` frames in order, forwarding every `tool_result` reply to
    /// `replies`, then finish with a success `task_result`. Loops so the
    /// connection stays poolable.
    ToolProxy {
        calls: Vec<(String, serde_json::Value)>,
        replies: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// Like `ToolProxy`, but the caller scripts raw frame payloads as
    /// `(type, payload)` pairs — for frames the typed builder cannot express
    /// (missing/mismatched `task_id`, `tool_list`). The literal string
    /// `@task_id@` inside a payload is replaced with the real task id.
    /// Every `tool_result`/`tool_catalog` reply is forwarded to `replies`.
    ToolProxyRaw {
        frames: Vec<(String, serde_json::Value)>,
        replies: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// Like `ToolProxyRaw`, but each frame is a verbatim pre-serialized JSON
    /// text — for frames no builder can express: escaped `"type"` spellings,
    /// oversized payloads (MR !1533 DP-1/DP-5). `@task_id@` inside the text
    /// is replaced with the real task id.
    ToolProxyVerbatim {
        frames: Vec<String>,
        replies: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// Send one text message in individually bounded continuation frames.
    FragmentedText(String),
    /// WI#267: a kimi-executor-shaped worker whose CLI wedged. Streams the
    /// given progress frames (typically synthetic `[worker] ` heartbeats,
    /// optionally interleaved with genuine deltas), then reports `timed_out`
    /// with the given result output. Never pooled (terminal failure).
    HeartbeatTimeout {
        progress: Vec<String>,
        result_output: String,
    },
    /// WI#328: worker that advertises the `task_prompt` capability. Captures
    /// the `task_request`, then holds the task open until a `task_prompt`
    /// arrives, acks it (`task_prompt_ack`), and finishes successfully. Every
    /// inbound envelope is forwarded to `messages` so the test can observe
    /// what the worker saw and in what order.
    ControlChannel {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// WI#328 (MR !1537 DW-6): like `ControlChannel`, but the worker never
    /// acks the prompt — it answers the follow-up with a bare `task_result`.
    /// The daemon must record the delivered seq as unacked at task end.
    /// Constructed only by libsql-gated tests (WI#387).
    #[cfg(feature = "libsql")]
    ControlChannelNoAck {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    },
    /// Ack the same delivered seq repeatedly, including refusal/legacy shapes.
    /// Constructed only by libsql-gated tests (WI#387).
    #[cfg(feature = "libsql")]
    ControlChannelAcks {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        accepted: Vec<Option<bool>>,
    },
    /// WI#328 (MR !1525 DI-9): worker that advertises `task_prompt`, then
    /// holds the task open forever — reading and forwarding envelopes (so the
    /// daemon's cancel reaches a live read loop) but never sending a
    /// `task_result`. When `forged_ack_seq` is set it immediately acks that
    /// never-delivered seq, exercising the daemon's delivered-seqs filter.
    ControlChannelHold {
        messages: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        forged_ack_seq: Option<u64>,
    },
    /// Complete the WebSocket upgrade but close without sending `ready`
    /// (drives a protocol error).
    CloseBeforeReady,
}

impl MockBehavior {
    /// Capabilities advertised in the mock's `ready` payload (WI#328).
    fn capabilities(&self) -> Vec<&'static str> {
        match self {
            MockBehavior::ControlChannel { .. } | MockBehavior::ControlChannelHold { .. } => {
                vec!["task_prompt"]
            }
            #[cfg(feature = "libsql")]
            MockBehavior::ControlChannelNoAck { .. } | MockBehavior::ControlChannelAcks { .. } => {
                vec!["task_prompt"]
            }
            _ => vec![],
        }
    }
}

/// Which subprotocol names the mock worker accepts, simulating current and
/// outdated worker generations.
#[derive(Clone, Copy)]
enum SubprotocolPolicy {
    /// Current worker: accepts `lunarwing-agent-v1`.
    NewOnly,
    /// Outdated worker that still only knows the removed legacy name.
    LegacyOnly,
}

impl SubprotocolPolicy {
    /// Accepted names in preference order.
    fn accepted(self) -> &'static [&'static str] {
        match self {
            Self::NewOnly => &[SUBPROTOCOL],
            Self::LegacyOnly => &["ironclaw-agent-v1"],
        }
    }
}

/// Build a protocol envelope as a JSON string. The id/timestamp are opaque to
/// the client; hardcoded values are fine.
fn envelope(msg_type: &str, payload: serde_json::Value) -> String {
    serde_json::json!({
        "id": "mock-msg-id",
        "type": msg_type,
        "timestamp": "2026-01-01T00:00:00Z",
        "payload": payload,
    })
    .to_string()
}

/// Spawn a mock worker with no auth check. See [`spawn_mock_worker_full`].
async fn spawn_mock_worker_async(behavior: MockBehavior) -> (String, Arc<AtomicUsize>) {
    spawn_mock_worker_full(behavior, None, SubprotocolPolicy::NewOnly).await
}

/// Spawn a mock worker that requires a matching Bearer token on the WS upgrade.
async fn spawn_mock_worker_with_auth(
    behavior: MockBehavior,
    expected_token: Option<String>,
) -> (String, Arc<AtomicUsize>) {
    spawn_mock_worker_full(behavior, expected_token, SubprotocolPolicy::NewOnly).await
}

/// Spawn a mock worker with a specific subprotocol acceptance policy.
async fn spawn_mock_worker_with_subprotocol(
    behavior: MockBehavior,
    subprotocols: SubprotocolPolicy,
) -> (String, Arc<AtomicUsize>) {
    spawn_mock_worker_full(behavior, None, subprotocols).await
}

/// Spawn a mock worker bound to an ephemeral loopback port that optionally
/// requires a Bearer token matching `expected_token` on the WS upgrade and
/// negotiates subprotocols per `subprotocols`.
async fn spawn_mock_worker_full(
    behavior: MockBehavior,
    expected_token: Option<String>,
    subprotocols: SubprotocolPolicy,
) -> (String, Arc<AtomicUsize>) {
    spawn_mock_worker_on_host("127.0.0.1", behavior, expected_token, subprotocols).await
}

/// Like [`spawn_mock_worker_full`] but binds a specific host. `127.0.0.2` is
/// loopback-routed by the OS while the manager's strict host check classifies
/// it non-loopback (MR !1549 EF-3), letting tests exercise the cleartext
/// non-loopback strip against a real connection.
async fn spawn_mock_worker_on_host(
    host: &str,
    behavior: MockBehavior,
    expected_token: Option<String>,
    subprotocols: SubprotocolPolicy,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((host, 0))
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("local_addr");
    let url = format!("ws://{addr}");
    let conn_count = Arc::new(AtomicUsize::new(0));

    tokio::spawn(run_accept_loop(
        listener,
        behavior,
        conn_count.clone(),
        expected_token,
        subprotocols,
    ));

    (url, conn_count)
}

/// Accept loop: each accepted connection is handed to a per-connection handler.
async fn run_accept_loop(
    listener: TcpListener,
    behavior: MockBehavior,
    conn_count: Arc<AtomicUsize>,
    expected_token: Option<String>,
    subprotocols: SubprotocolPolicy,
) {
    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => break,
        };
        conn_count.fetch_add(1, Ordering::SeqCst);
        let b = behavior.clone();
        let tok = expected_token.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, b, tok, subprotocols).await;
        });
    }
}

/// 401 response used to reject an unauthenticated WS upgrade.
fn unauthorized_response() -> ErrorResponse {
    tokio_tungstenite::tungstenite::http::Response::builder()
        .status(tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED)
        .body(Some("unauthorized".to_string()))
        .expect("valid error response")
}

/// 400 response used to reject a WS upgrade with no acceptable subprotocol.
fn bad_subprotocol_response() -> ErrorResponse {
    tokio_tungstenite::tungstenite::http::Response::builder()
        .status(tokio_tungstenite::tungstenite::http::StatusCode::BAD_REQUEST)
        .body(Some("no acceptable subprotocol".to_string()))
        .expect("valid error response")
}

/// WI#328: forward inbound envelopes; on `task_prompt`, send the scripted
/// ack sequence (None omits `accepted`), then finish the task successfully.
async fn handle_control_channel(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    messages: &tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    accepted: &[Option<bool>],
) {
    while let Some(Ok(message)) = ws.next().await {
        let Ok(text) = message.to_text() else {
            continue;
        };
        let Ok(msg_env) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        let msg_type = msg_env.get("type").and_then(|value| value.as_str());
        if msg_type == Some("ping") {
            let pong = envelope("pong", serde_json::json!({}));
            if ws.send(Message::Text(pong.into())).await.is_err() {
                return;
            }
            continue;
        }
        let _ = messages.send(msg_env.clone());
        if msg_type != Some("task_prompt") {
            continue;
        }
        let task_id = msg_env["payload"]["task_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let seq = msg_env["payload"]["seq"].as_u64().unwrap_or(0);
        for flag in accepted {
            let mut payload = serde_json::json!({ "task_id": task_id, "seq": seq });
            if let Some(flag) = flag {
                payload["accepted"] = serde_json::json!(flag);
            }
            let ack = envelope("task_prompt_ack", payload);
            if ws.send(Message::Text(ack.into())).await.is_err() {
                return;
            }
        }
        let r = envelope(
            "task_result",
            serde_json::json!({
                "task_id": task_id,
                "status": "success",
                "output": "done after follow-up prompt",
                "error": null,
                "duration_ms": 5,
            }),
        );
        let _ = ws.send(Message::Text(r.into())).await;
        break;
    }
}

/// Per-connection protocol handler. Implements the server side of
/// `lunarwing-agent-v1` for the scripted behavior. When `expected_token` is
/// set, the WS upgrade is rejected unless the client sends a matching
/// `Authorization: Bearer <token>` header.
#[allow(clippy::result_large_err)] // Err type is fixed by tungstenite's Callback trait
async fn handle_connection(
    stream: tokio::net::TcpStream,
    behavior: MockBehavior,
    expected_token: Option<String>,
    subprotocols: SubprotocolPolicy,
) {
    let handshake = move |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        // Validate Bearer auth when a token is configured.
        if let Some(expected) = expected_token.as_deref() {
            let bearer = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .unwrap_or("");
            if bearer != expected {
                return Err(unauthorized_response());
            }
        }
        // Echo the matched OFFERED subprotocol, never a static constant:
        // tungstenite rejects both "no subprotocol" (when one was offered)
        // and an echo that was not in the client's offer list. This mirrors
        // what real worker containers must do to stay compatible with the
        // daemon's offer.
        if let Some(offer) = req.headers().get("sec-websocket-protocol") {
            let offered: Vec<&str> = offer
                .to_str()
                .ok()
                .map(|v| v.split(',').map(str::trim).collect())
                .unwrap_or_default();
            let matched = subprotocols
                .accepted()
                .iter()
                .copied()
                .find(|name| offered.contains(name));
            match matched {
                Some(name) => {
                    resp.headers_mut().insert(
                        "sec-websocket-protocol",
                        name.parse().expect("valid header value"),
                    );
                }
                None => return Err(bad_subprotocol_response()),
            }
        }
        Ok(resp)
    };

    // For CloseBeforeReady we want the upgrade to complete (so the client treats
    // it as a protocol problem, not a connection problem) then close.
    let mut ws = match tokio_tungstenite::accept_hdr_async(stream, handshake).await {
        Ok(ws) => ws,
        Err(_) => return,
    };

    if matches!(behavior, MockBehavior::CloseBeforeReady) {
        let _ = ws.close(None).await;
        return;
    }

    // Send `ready`, advertising any scripted capabilities (WI#328).
    let ready = envelope(
        "ready",
        serde_json::json!({
            "worker_id": "mock-1",
            "version": "test",
            "mode": "job",
            "capabilities": behavior.capabilities(),
        }),
    );
    if ws.send(Message::Text(ready.into())).await.is_err() {
        return;
    }

    loop {
        // Wait for a `task_request` from the client.
        let req = match ws.next().await {
            Some(Ok(m)) if !m.is_close() => m,
            _ => break, // client closed / errored
        };
        let Ok(req_text) = req.to_text() else {
            break;
        };
        let Ok(req_envelope) = serde_json::from_str::<serde_json::Value>(req_text) else {
            break;
        };
        if req_envelope.get("type").and_then(|value| value.as_str()) == Some("ping") {
            let pong = envelope("pong", serde_json::json!({}));
            if ws.send(Message::Text(pong.into())).await.is_err() {
                return;
            }
            continue;
        }

        match behavior {
            MockBehavior::FragmentedText(ref text) => {
                use tokio_tungstenite::tungstenite::protocol::frame::{
                    Frame,
                    coding::{Data, OpCode},
                };
                let chunks = text.as_bytes().chunks(512 * 1024);
                let count = chunks.len();
                for (index, chunk) in chunks.enumerate() {
                    let opcode = if index == 0 {
                        Data::Text
                    } else {
                        Data::Continue
                    };
                    let frame =
                        Frame::message(chunk.to_vec(), OpCode::Data(opcode), index + 1 == count);
                    if ws.send(Message::Frame(frame)).await.is_err() {
                        return;
                    }
                }
                return;
            }
            MockBehavior::Success {
                ref progress,
                ref output,
            } => {
                for delta in progress {
                    let p = envelope(
                        "task_progress",
                        serde_json::json!({ "task_id": "t", "delta": delta, "done": false }),
                    );
                    if ws.send(Message::Text(p.into())).await.is_err() {
                        return;
                    }
                }
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": "t",
                        "status": "success",
                        "output": output,
                        "error": null,
                        "duration_ms": 5,
                    }),
                );
                if ws.send(Message::Text(r.into())).await.is_err() {
                    return;
                }
                // Loop: the connection may be returned to the pool and reused.
            }
            MockBehavior::Failed { ref error } => {
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": "t",
                        "status": "failed",
                        "output": "",
                        "error": error,
                        "duration_ms": 3,
                    }),
                );
                let _ = ws.send(Message::Text(r.into())).await;
                return; // failed tasks are not pooled
            }
            MockBehavior::SuccessThenDisconnect { ref output } => {
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": "t",
                        "status": "success",
                        "output": output,
                        "error": null,
                        "duration_ms": 5,
                    }),
                );
                let _ = ws.send(Message::Text(r.into())).await;
                return;
            }
            MockBehavior::Capture { ref requests } => {
                let _ = requests.send(req_envelope);
                let result = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": "t",
                        "status": "success",
                        "output": "captured",
                        "error": null,
                        "duration_ms": 1,
                    }),
                );
                if ws.send(Message::Text(result.into())).await.is_err() {
                    return;
                }
            }
            MockBehavior::Hang => {
                // Never reply; the client will time out or be cancelled. Hold
                // the connection open (bounded) so the read side stays pending.
                tokio::time::sleep(Duration::from_secs(30)).await;
                return;
            }
            MockBehavior::CaptureHang { ref requests } => {
                // Capture, then wedge: the daemon's watchdog must notice the
                // silence and (for cron missions) re-dispatch on a fresh
                // connection, which the accept loop hands to another
                // CaptureHang instance sharing the same capture channel.
                let _ = requests.send(req_envelope);
                tokio::time::sleep(Duration::from_secs(30)).await;
                return;
            }
            MockBehavior::CaptureFail {
                ref requests,
                ref error,
            } => {
                let _ = requests.send(req_envelope.clone());
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let result = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": task_id,
                        "status": "failed",
                        "output": "",
                        "error": error,
                        "duration_ms": 1,
                    }),
                );
                let _ = ws.send(Message::Text(result.into())).await;
                return;
            }
            MockBehavior::LockAwareHang {
                ref requests,
                ref active,
                ref busy_rejections,
                hold,
            } => {
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if active.fetch_add(1, Ordering::SeqCst) > 0 {
                    active.fetch_sub(1, Ordering::SeqCst);
                    busy_rejections.fetch_add(1, Ordering::SeqCst);
                    let busy = envelope(
                        "task_result",
                        serde_json::json!({
                            "task_id": task_id,
                            "status": "error",
                            "output": "",
                            "error": format!(
                                "Workspace /workspace is already being modified by task another-task. \
                                 Cancel or finish that task before dispatching another task to this workspace."
                            ),
                            "duration_ms": 0,
                        }),
                    );
                    let _ = ws.send(Message::Text(busy.into())).await;
                    return;
                }
                let _ = requests.send(req_envelope);
                // The real worker's lock outlives the connection: a cancelled
                // task's subprocess dies on its own schedule (SIGTERM→SIGKILL
                // grace), so the workspace stays busy after the socket is
                // gone. Model that with a detached release timer that holds
                // the lock for `hold` AND until at least one busy rejection
                // has occurred (bounded), so the test is timing-safe.
                let active_release = active.clone();
                let rejections_release = busy_rejections.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(hold).await;
                    for _ in 0..300 {
                        if rejections_release.load(Ordering::SeqCst) > 0 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    active_release.fetch_sub(1, Ordering::SeqCst);
                });
                // Wedge: read (rejecting concurrent requests busy) until the
                // daemon tears the connection down.
                loop {
                    match ws.next().await {
                        Some(Ok(m)) if !m.is_close() => {
                            let Ok(text) = m.to_text() else {
                                continue;
                            };
                            let Ok(env) = serde_json::from_str::<serde_json::Value>(text) else {
                                continue;
                            };
                            if env.get("type").and_then(|v| v.as_str()) == Some("ping") {
                                let pong = envelope("pong", serde_json::json!({}));
                                if ws.send(Message::Text(pong.into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if env.get("type").and_then(|v| v.as_str()) == Some("cancel") {
                                continue; // wedge: cancel never resolves the task
                            }
                            let other_id = env["payload"]["task_id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                            busy_rejections.fetch_add(1, Ordering::SeqCst);
                            let busy = envelope(
                                "task_result",
                                serde_json::json!({
                                    "task_id": other_id,
                                    "status": "error",
                                    "output": "",
                                    "error": format!(
                                        "Workspace /workspace is already being modified by task {task_id}. \
                                         Cancel or finish that task before dispatching another task to this workspace."
                                    ),
                                    "duration_ms": 0,
                                }),
                            );
                            if ws.send(Message::Text(busy.into())).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                return;
            }
            MockBehavior::WaitForCancel { ref messages } => {
                while let Some(Ok(message)) = ws.next().await {
                    let Ok(text) = message.to_text() else {
                        continue;
                    };
                    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(text) else {
                        continue;
                    };
                    let _ = messages.send(envelope.clone());
                    if envelope.get("type").and_then(|value| value.as_str()) == Some("cancel") {
                        return;
                    }
                }
                return;
            }
            MockBehavior::CancelAck {
                ref messages,
                ref ack_status,
                ack_delay_ms,
            } => {
                // WI#101 shape: the read loop stays live while the task is
                // parked, so the cancel envelope arrives mid-task and the
                // worker acks with a real task_result. The task_request was
                // already consumed by the outer loop and is handed in here.
                let _ = messages.send(req_envelope.clone());
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                while let Some(Ok(message)) = ws.next().await {
                    let Ok(text) = message.to_text() else {
                        continue;
                    };
                    let Ok(msg_env) = serde_json::from_str::<serde_json::Value>(text) else {
                        continue;
                    };
                    if msg_env.get("type").and_then(|value| value.as_str()) != Some("cancel") {
                        continue;
                    }
                    let _ = messages.send(msg_env);
                    tokio::time::sleep(Duration::from_millis(ack_delay_ms)).await;
                    let ack = envelope(
                        "task_result",
                        serde_json::json!({
                            "task_id": task_id,
                            "status": ack_status,
                            "output": "",
                            "error": null,
                            "duration_ms": 0,
                        }),
                    );
                    let _ = ws.send(Message::Text(ack.into())).await;
                    return;
                }
            }
            MockBehavior::CancelNoAck => {
                // Pre-WI#101 shape: the cancel envelope queues unread (read
                // loop parked inside the task); never ack, never close.
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            MockBehavior::ToolProxy {
                ref calls,
                ref replies,
            } => {
                // WI#324 shape: mid-task the worker issues proxied tool calls
                // over the control channel and blocks on each reply.
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let mut failed = false;
                for (index, (name, args)) in calls.iter().enumerate() {
                    let call = envelope(
                        "tool_call",
                        serde_json::json!({
                            "task_id": task_id,
                            "call_id": format!("call-{index}"),
                            "name": name,
                            "arguments": args,
                        }),
                    );
                    if ws.send(Message::Text(call.into())).await.is_err() {
                        return;
                    }
                    // Read until the daemon's tool_result for this call arrives.
                    loop {
                        match ws.next().await {
                            Some(Ok(m)) if !m.is_close() => {
                                let Ok(text) = m.to_text() else { continue };
                                let Ok(env) = serde_json::from_str::<serde_json::Value>(text)
                                else {
                                    continue;
                                };
                                if env.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                                    let _ = replies.send(env);
                                    break;
                                }
                            }
                            _ => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        return;
                    }
                }
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": task_id,
                        "status": "success",
                        "output": "tool calls done",
                        "error": null,
                        "duration_ms": 1,
                    }),
                );
                if ws.send(Message::Text(r.into())).await.is_err() {
                    return;
                }
                // Loop: success leaves the connection poolable.
            }
            MockBehavior::ToolProxyRaw {
                ref frames,
                ref replies,
            } => {
                // Raw scripted frames (WI#324 negative paths): each frame is
                // sent verbatim after @task_id@ substitution; the worker
                // blocks on each reply like the typed ToolProxy behavior.
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let mut failed = false;
                for (msg_type, payload) in frames {
                    let substituted = payload.to_string().replace("@task_id@", &task_id);
                    let Ok(payload_json) = serde_json::from_str::<serde_json::Value>(&substituted)
                    else {
                        return;
                    };
                    let frame = envelope(msg_type, payload_json);
                    if ws.send(Message::Text(frame.into())).await.is_err() {
                        return;
                    }
                    loop {
                        match ws.next().await {
                            Some(Ok(m)) if !m.is_close() => {
                                let Ok(text) = m.to_text() else { continue };
                                let Ok(env) = serde_json::from_str::<serde_json::Value>(text)
                                else {
                                    continue;
                                };
                                let reply_type = env.get("type").and_then(|v| v.as_str());
                                if matches!(reply_type, Some("tool_result") | Some("tool_catalog"))
                                {
                                    let _ = replies.send(env);
                                    break;
                                }
                            }
                            _ => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        return;
                    }
                }
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": task_id,
                        "status": "success",
                        "output": "raw frames done",
                        "error": null,
                        "duration_ms": 1,
                    }),
                );
                if ws.send(Message::Text(r.into())).await.is_err() {
                    return;
                }
                // Loop: success leaves the connection poolable.
            }
            MockBehavior::ToolProxyVerbatim {
                ref frames,
                ref replies,
            } => {
                // Verbatim pre-serialized frames (MR !1533 DP-1/DP-5): each
                // text is sent exactly as given after @task_id@ substitution,
                // so escaped `"type"` spellings and oversized payloads reach
                // the daemon byte-for-byte. The worker blocks on each reply
                // like the typed ToolProxy behavior.
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let mut failed = false;
                for frame_text in frames {
                    let substituted = frame_text.replace("@task_id@", &task_id);
                    if ws.send(Message::Text(substituted.into())).await.is_err() {
                        return;
                    }
                    loop {
                        match ws.next().await {
                            Some(Ok(m)) if !m.is_close() => {
                                let Ok(text) = m.to_text() else { continue };
                                let Ok(env) = serde_json::from_str::<serde_json::Value>(text)
                                else {
                                    continue;
                                };
                                let reply_type = env.get("type").and_then(|v| v.as_str());
                                if matches!(reply_type, Some("tool_result") | Some("tool_catalog"))
                                {
                                    let _ = replies.send(env);
                                    break;
                                }
                            }
                            _ => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        return;
                    }
                }
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": task_id,
                        "status": "success",
                        "output": "verbatim frames done",
                        "error": null,
                        "duration_ms": 1,
                    }),
                );
                if ws.send(Message::Text(r.into())).await.is_err() {
                    return;
                }
                // Loop: success leaves the connection poolable.
            }
            MockBehavior::HeartbeatTimeout {
                ref progress,
                ref result_output,
            } => {
                // WI#267 shape: the executor keeps its socket alive with
                // synthetic heartbeats while the wedged CLI streams nothing,
                // then its silence watchdog resolves `timed_out`. The result
                // output mirrors the executor's accumulator (genuine CLI
                // stdout only) — the test decides whether to fold heartbeats
                // in to exercise the daemon-side stripping.
                for delta in progress {
                    let p = envelope(
                        "task_progress",
                        serde_json::json!({ "task_id": "t", "delta": delta, "done": false }),
                    );
                    if ws.send(Message::Text(p.into())).await.is_err() {
                        return;
                    }
                }
                let r = envelope(
                    "task_result",
                    serde_json::json!({
                        "task_id": "t",
                        "status": "timed_out",
                        "output": result_output,
                        "error": "kimi produced no stream output for 900000ms",
                        "duration_ms": 900_000,
                    }),
                );
                let _ = ws.send(Message::Text(r.into())).await;
                return; // timed-out tasks are not pooled
            }
            MockBehavior::CloseBeforeReady => unreachable!("handled above"),
            MockBehavior::ControlChannel { ref messages } => {
                // WI#328 shape: capture the task_request, then hold the task
                // open until the daemon's control frame arrives; ack it and
                // finish. The read loop stays live, so `task_prompt` arrives
                // mid-task exactly as it would for a real capable worker.
                let _ = messages.send(req_envelope.clone());
                handle_control_channel(&mut ws, messages, &[Some(true)]).await;
                // Loop: the connection may be pooled and reused.
            }
            #[cfg(feature = "libsql")]
            MockBehavior::ControlChannelNoAck { ref messages } => {
                // DW-6 shape: same control channel, but the worker answers the
                // follow-up with a bare task_result — no task_prompt_ack.
                let _ = messages.send(req_envelope.clone());
                handle_control_channel(&mut ws, messages, &[]).await;
                // Loop: the connection may be pooled and reused.
            }
            #[cfg(feature = "libsql")]
            MockBehavior::ControlChannelAcks {
                ref messages,
                ref accepted,
            } => {
                let _ = messages.send(req_envelope.clone());
                handle_control_channel(&mut ws, messages, accepted).await;
            }
            MockBehavior::ControlChannelHold {
                ref messages,
                forged_ack_seq,
            } => {
                // MR !1525 DI-9 shape: capture the task_request, optionally
                // fire a FORGED ack (a seq the daemon never delivered), then
                // hold the task open — forwarding every inbound envelope
                // (task_prompt, cancel) but never answering with a
                // task_result. Drives the forged-ack rejection test and the
                // cancel-arm queue-close test (no ack → the daemon's bounded
                // CANCEL_ACK_TIMEOUT fallback ends the task).
                let _ = messages.send(req_envelope.clone());
                let task_id = req_envelope["payload"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if let Some(seq) = forged_ack_seq {
                    let forged = envelope(
                        "task_prompt_ack",
                        serde_json::json!({
                            "task_id": task_id,
                            "seq": seq,
                            "accepted": true,
                        }),
                    );
                    if ws.send(Message::Text(forged.into())).await.is_err() {
                        return;
                    }
                    // An in-order progress barrier lets the test prove the
                    // forged ack was read before it starts the cancel handoff.
                    let barrier = envelope(
                        "task_progress",
                        serde_json::json!({
                            "task_id": task_id,
                            "delta": "forged ack barrier",
                            "done": false,
                        }),
                    );
                    if ws.send(Message::Text(barrier.into())).await.is_err() {
                        return;
                    }
                }
                while let Some(Ok(message)) = ws.next().await {
                    let Ok(text) = message.to_text() else {
                        continue;
                    };
                    let Ok(msg_env) = serde_json::from_str::<serde_json::Value>(text) else {
                        continue;
                    };
                    if msg_env.get("type").and_then(|value| value.as_str()) == Some("ping") {
                        let pong = envelope("pong", serde_json::json!({}));
                        if ws.send(Message::Text(pong.into())).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    let _ = messages.send(msg_env);
                }
                return; // never pooled: the task never completed
            }
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────

/// Build the mock worker config through the real settings resolver (TOML
/// round-trip) rather than a struct literal: sibling branches that add
/// `ExternalWorkerConfig` fields would otherwise textually auto-merge and
/// break this target with E0063 (MR !1525 DI-2 — the same hazard the
/// in-crate `ExternalWorkerConfig::test_config` covers; as a separate crate
/// this target cannot use that cfg(test) helper).
fn config_for(url: &str) -> ExternalWorkerConfig {
    config_from_toml(&format!(
        "[[sandbox.external_workers]]\nname = \"mock\"\nurl = {url:?}\ntimeout_ms = 30000\n"
    ))
}

/// Like [`config_for`] but sets a Bearer auth token on the worker config,
/// exercising the `SecretString` -> `expose_secret()` path.
fn config_for_with_auth(url: &str, token: &str) -> ExternalWorkerConfig {
    config_from_toml(&format!(
        "[[sandbox.external_workers]]\nname = \"mock\"\nurl = {url:?}\ntimeout_ms = 30000\nauth_token = {token:?}\n"
    ))
}

fn config_from_toml(toml_src: &str) -> ExternalWorkerConfig {
    let settings: lunarwing::settings::Settings =
        toml::from_str(toml_src).expect("test worker config must parse");
    ExternalWorkerConfig::resolve_from_settings(&settings)
        .into_iter()
        .next()
        .expect("exactly one test worker")
}

/// Bind and immediately drop a listener to obtain a guaranteed-closed port.
async fn closed_port_url() -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    drop(l);
    format!("ws://{addr}")
}

// ── Tests ────────────────────────────────────────────────────────────

#[tokio::test]
async fn cancel_ack_is_awaited_before_socket_teardown() {
    // WI#149 regression: after sending a cancel envelope mid-task, the daemon
    // must wait (bounded) for the worker's terminal frame before returning.
    // The worker delays its ack by 400ms; the pre-WI#149 fire-and-forget
    // daemon would return immediately, so the caller would receive the
    // daemon-side fallback result ("Cancelled by user" error) instead of the
    // worker's own ack (error null).
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CancelAck {
        messages: message_tx,
        ack_status: "cancelled".to_string(),
        ack_delay_ms: 400,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();

    let mgr_c = mgr.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        mgr_c.cancel_task(job_id).await;
    });

    let start = std::time::Instant::now();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    let elapsed = start.elapsed();

    assert_eq!(res.status, ExternalTaskStatus::Cancelled);
    // The fallback result carries error "Cancelled by user"; the worker ack
    // carries error null. Distinguishing them proves the terminal frame was
    // consumed rather than raced past.
    assert!(
        res.error.is_none(),
        "expected the worker's ack result, got the daemon fallback: {res:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(400),
        "daemon returned before the worker's ack: {elapsed:?}"
    );

    // Ordering sanity: the worker saw the task_request, then the cancel.
    let first = message_rx.recv().await.expect("task_request captured");
    assert_eq!(first["type"], "task_request");
    let second = message_rx.recv().await.expect("cancel captured");
    assert_eq!(second["type"], "cancel");
    assert_eq!(second["payload"]["task_id"], job_id.to_string());
}

#[tokio::test]
async fn cancel_ack_timeout_falls_back_to_daemon_result() {
    // WI#149 fallback: a pre-WI#101 worker that never acks must not hang the
    // cancel path — the bounded deadline (3s) expires and the daemon-side
    // Cancelled result is returned.
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CancelNoAck).await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();

    let mgr_c = mgr.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        mgr_c.cancel_task(job_id).await;
    });

    let start = std::time::Instant::now();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    let elapsed = start.elapsed();

    assert_eq!(res.status, ExternalTaskStatus::Cancelled);
    assert_eq!(res.error.as_deref(), Some("Cancelled by user"));
    // The wait happened (>= 2.5s of the 3s deadline) and is bounded (well
    // under the 15s test bound; the no-ack worker parks for 30s).
    assert!(
        elapsed >= Duration::from_millis(2_500),
        "ack deadline wait did not happen: {elapsed:?}"
    );
    assert!(
        elapsed < TEST_BOUND,
        "ack deadline wait is not bounded: {elapsed:?}"
    );
}

#[tokio::test]
async fn timeout_path_awaits_cancel_ack_before_return() {
    // WI#149: the timeout branch must also give the worker the bounded ack
    // window after sending its cancel envelope. The task deadline (300ms)
    // fires first, then the worker acks 300ms after receiving the cancel; the
    // daemon still returns ExternalWorkerTimeout, but only after consuming the
    // worker's ack — never immediately at the deadline.
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CancelAck {
        messages: message_tx,
        ack_status: "cancelled".to_string(),
        ack_delay_ms: 300,
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);
    let job_id = Uuid::new_v4();

    let start = std::time::Instant::now();
    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(300),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected ExternalWorkerTimeout");
    let elapsed = start.elapsed();

    assert!(
        matches!(err, OrchestratorError::ExternalWorkerTimeout { .. }),
        "got {err:?}"
    );
    // Cancel sent at the 300ms deadline, worker acks 300ms later; returning
    // only at ~600ms proves the daemon waited for the ack instead of tearing
    // down at the deadline.
    assert!(
        elapsed >= Duration::from_millis(500),
        "timeout path returned before the worker's ack: {elapsed:?}"
    );

    // The worker saw the task_request first, then the cancel.
    let first = message_rx.recv().await.expect("task_request captured");
    assert_eq!(first["type"], "task_request");
    let second = message_rx.recv().await.expect("cancel captured");
    assert_eq!(second["type"], "cancel");
    assert_eq!(second["payload"]["task_id"], job_id.to_string());
}

#[tokio::test]
async fn drain_pool_awaits_inflight_cancel_handoff() {
    // WI#149 shutdown handoff: drain_pool must signal cancel on every in-flight
    // task and wait for the runner's handoff before closing idle pool
    // connections. The worker delays its ack 500ms after the cancel; by the
    // time drain_pool returns, the cancel must have been received and the ack
    // consumed. The pre-WI#149 drain never signalled in-flight tasks at all,
    // so no cancel would ever reach the worker.
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CancelAck {
        messages: message_tx,
        ack_status: "cancelled".to_string(),
        ack_delay_ms: 500,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();

    // Dispatch a hanging task fire-and-forget (in-flight).
    let dispatched = mgr
        .execute_task(
            job_id,
            "mock",
            "task",
            Some(30_000),
            false,
            TaskContext::default(),
        )
        .await
        .expect("dispatch async task");
    assert!(dispatched.is_none(), "fire-and-forget returns no result");

    // Let the runner connect, dispatch, and park on the task.
    tokio::time::sleep(Duration::from_millis(300)).await;

    timeout(TEST_BOUND, mgr.drain_pool())
        .await
        .expect("drain timed out");

    // The worker must have received the task_request AND the cancel (forwarded
    // before its 500ms-delayed ack, which itself preceded the runner's return,
    // which drain waited for). Under the old drain the cancel was never sent.
    let first = message_rx
        .try_recv()
        .expect("task_request must have reached the worker before drain returned");
    assert_eq!(first["type"], "task_request");
    let second = message_rx
        .try_recv()
        .expect("cancel must have reached the worker before drain returned");
    assert_eq!(second["type"], "cancel");
    assert_eq!(second["payload"]["task_id"], job_id.to_string());
}

#[tokio::test]
async fn cancel_racing_task_deadline_still_resolves_cancelled() {
    // WI#149 edge: a user cancel arriving in the last seconds of the task
    // window must still resolve as Cancelled. The ack wait runs inside the
    // outer task-timeout future, so without capping the wait to the remaining
    // task budget the outer deadline would drop the future mid-handoff and
    // misreport TimedOut. The worker never acks (worst case: the full
    // remaining budget is consumed by the fallback).
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CancelNoAck).await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();

    let mgr_c = mgr.clone();
    tokio::spawn(async move {
        // Task window is 2s; cancel at 1.5s leaves 500ms of budget — under
        // the 3s ack deadline, so the fallback must engage, bounded by the
        // remaining task budget rather than the full ack deadline.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        mgr_c.cancel_task(job_id).await;
    });

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(2_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(
        res.status,
        ExternalTaskStatus::Cancelled,
        "cancel must win over the expiring task deadline"
    );
    assert_eq!(res.error.as_deref(), Some("Cancelled by user"));
}

#[tokio::test]
async fn happy_path_success_with_progress() {
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec!["Hello ".to_string(), "world".to_string()],
        output: "Hello world".to_string(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "do the thing",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::Success);
    // `task_result.output` is non-empty, so it takes precedence over the
    // accumulated progress deltas.
    assert_eq!(res.output, "Hello world");
    assert!(res.error.is_none());
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn deferred_wait_replies_on_the_originating_thread_after_an_intervening_turn() {
    use lunarwing::channels::IncomingMessage;
    use support::test_channel::CapturedDelivery;
    use support::test_rig::TestRigBuilder;

    let rig = TestRigBuilder::new()
        .with_channel_name("gateway")
        .build()
        .await;
    let (messages, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (url, _) = spawn_mock_worker_async(MockBehavior::ControlChannel { messages }).await;
    let contexts = Arc::new(ContextManager::new(5));
    let (events, _) = tokio::sync::broadcast::channel(1);
    let workers = Arc::new(
        ExternalWorkerManager::new(vec![config_for(&url)])
            .with_event_deps(events.clone(), contexts.clone()),
    );
    let tool = CreateJobTool::new(contexts)
        .with_external_workers(workers.clone(), None)
        .with_monitor_deps(events, &rig.channels);
    let thread = rig
        .database()
        .create_conversation("gateway", "test-user", None)
        .await
        .unwrap()
        .to_string();
    let mut ctx = JobContext::with_user("test-user", "chat", "test");
    ctx.metadata = serde_json::json!({
        "notify_channel": "gateway", "notify_user": "test-user", "notify_thread_id": thread,
    });
    let params = serde_json::json!({
        "title": "Deferred result",
        "description": "Wait for a prompt",
        "mode": "mock",
        "wait": true,
    });
    let started = timeout(TEST_BOUND, tool.execute(params, &ctx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.result["status"], "started");
    let job_id = Uuid::parse_str(started.result["job_id"].as_str().unwrap()).unwrap();
    let request = timeout(TEST_BOUND, requests.recv()).await.unwrap().unwrap();
    assert_eq!(request["payload"]["task_id"], job_id.to_string());

    // The mock cannot finish before send_prompt. A normal same-thread turn
    // must get its own answer while the worker is waiting.
    rig.send_incoming(
        IncomingMessage::new("gateway", "test-user", "Can we keep talking?").with_thread(&thread),
    )
    .await;
    let responses = rig.wait_for_responses(1, TEST_BOUND).await;
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].content, "Hello from test rig!");
    let model_calls = rig.llm_call_count();
    assert!(model_calls > 0);
    workers
        .send_prompt(job_id, "test-user", "finish now", true)
        .await
        .unwrap();
    let responses = rig.wait_for_responses(2, TEST_BOUND).await;
    assert_eq!(responses.len(), 2);
    assert_eq!(
        responses[1].content,
        format!(
            "[Job {}] completed\ndone after follow-up prompt",
            &job_id.to_string()[..8]
        )
    );
    assert_eq!(rig.llm_call_count(), model_calls);
    let replies = rig.captured_deliveries();
    let message = replies
        .iter()
        .rev()
        .find_map(|delivery| match delivery {
            CapturedDelivery::Response { message, .. } => Some(message),
            _ => None,
        })
        .unwrap();
    assert_eq!(message.channel, "gateway");
    assert_eq!(message.user_id, "test-user");
    assert_eq!(message.thread_id.as_deref(), Some(thread.as_str()));
    rig.shutdown_and_wait().await;
}

#[tokio::test]
async fn task_request_serializes_typed_conversation_context() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);
    let context = TaskContext {
        conversation_history: vec![
            ConversationMessage {
                role: PromptContextRole::User,
                content: "question".to_string(),
            },
            ConversationMessage {
                role: PromptContextRole::Assistant,
                content: "answer".to_string(),
            },
        ],
        ..Default::default()
    };

    timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "authoritative task",
            Some(5_000),
            true,
            context,
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored");

    let request = request_rx.recv().await.expect("captured request");
    assert_eq!(request["payload"]["prompt"], "authoritative task");
    assert_eq!(
        request["payload"]["context"]["conversation_history"],
        serde_json::json!([
            {"role": "user", "content": "question"},
            {"role": "assistant", "content": "answer"}
        ])
    );
}

#[tokio::test]
async fn create_job_context_scope_is_opt_in_and_metadata_isolated() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let worker_manager = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let channels = lunarwing::channels::ChannelManager::new();
    let (events, _) = tokio::sync::broadcast::channel(1);
    let tool = CreateJobTool::new(Arc::new(ContextManager::new(5)))
        .with_external_workers(worker_manager, None)
        .with_monitor_deps(events, &channels);
    let mut context = JobContext::with_user("user-1", "chat", "test");
    context.metadata = serde_json::json!({
        "conv_secret": "must-not-cross",
        "notify_user": "routing-id"
    });
    context.prompt_context = Arc::from([
        ConversationMessage {
            role: PromptContextRole::User,
            content: "prior question".to_string(),
        },
        ConversationMessage {
            role: PromptContextRole::Assistant,
            content: "prior answer".to_string(),
        },
    ]);

    // Without a channel route the caller still gets the final output inline.
    let completed = timeout(
        TEST_BOUND,
        tool.execute(
            serde_json::json!({
                "title": "Context job",
                "description": "Do work",
                "mode": "mock",
                "context_scope": "recent",
                "wait": true
            }),
            &context,
        ),
    )
    .await
    .expect("test timed out")
    .expect("create_job failed");
    assert_eq!(completed.result["status"], "completed");
    assert_eq!(completed.result["output"], "captured");
    let with_context = request_rx
        .recv()
        .await
        .expect("captured contextual request");
    assert_eq!(
        with_context["payload"]["context"]["conversation_history"],
        serde_json::json!([
            {"role": "user", "content": "prior question"},
            {"role": "assistant", "content": "prior answer"}
        ])
    );
    assert_eq!(
        with_context["payload"]["context"]["metadata"],
        serde_json::json!({})
    );
    assert!(!with_context.to_string().contains("must-not-cross"));
    assert!(!with_context.to_string().contains("routing-id"));

    timeout(
        TEST_BOUND,
        tool.execute(
            serde_json::json!({
                "title": "No context job",
                "description": "Do other work",
                "mode": "mock",
                "wait": true
            }),
            &context,
        ),
    )
    .await
    .expect("test timed out")
    .expect("create_job failed");
    let without_context = request_rx.recv().await.expect("captured plain request");
    assert_eq!(
        without_context["payload"]["context"]["conversation_history"],
        serde_json::json!([])
    );
}

#[tokio::test]
async fn happy_path_uses_accumulated_progress_when_output_empty() {
    // When the result's `output` is empty, the client falls back to the
    // concatenated progress deltas.
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec!["alpha ".to_string(), "beta".to_string()],
        output: String::new(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Success);
    assert_eq!(res.output, "alpha beta");
}

/// WI#267 / !1235 finding 2 regression: heartbeat stripping is scoped to
/// timeout evidence. A *successful* worker result must come back verbatim —
/// no whitespace trimming and no deletion of lines that merely start with the
/// `[worker] ` prefix — and that exact value is what the job record persists
/// as `Completed: …`.
#[tokio::test]
async fn successful_result_output_is_returned_verbatim() {
    // Leading/trailing whitespace plus a genuine `[worker] `-prefixed log
    // line: both must survive a success where the old fix reworded the
    // buffer to "result\n[worker] initialized".
    let output = "  result\n[worker] initialized session\n";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec![
            "[worker] Still waiting for Kimi Code response; task remains active.".to_string(),
        ],
        output: output.to_string(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Success);
    assert_eq!(res.output, output);
}

#[tokio::test]
async fn failed_result_status() {
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Failed {
        error: "boom".to_string(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Failed);
    assert_eq!(res.error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn task_timeout_when_worker_hangs() {
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::WaitForCancel {
        messages: message_tx,
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);
    let job_id = Uuid::new_v4();

    // Short task timeout (covers only the response-read phase, which starts
    // after connect+handshake+send, all local and fast).
    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(300),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected ExternalWorkerTimeout");

    assert!(
        matches!(err, OrchestratorError::ExternalWorkerTimeout { .. }),
        "got {err:?}"
    );
    let cancel = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("cancel envelope timed out")
        .expect("cancel envelope channel closed");
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["payload"]["task_id"], job_id.to_string());
}

#[tokio::test]
async fn async_timeout_finalizes_job_and_emits_result() {
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Hang).await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let result = mgr
        .execute_task(
            job_id,
            "mock",
            "task",
            Some(100),
            false,
            TaskContext::default(),
        )
        .await
        .expect("dispatch async task");
    assert!(result.is_none());

    let status = timeout(TEST_BOUND, async {
        loop {
            let (event_job_id, _, event) = event_rx.recv().await.expect("job event");
            if event_job_id == job_id
                && let SseEvent::JobResult { status, .. } = event
            {
                break status;
            }
        }
    })
    .await
    .expect("result event timed out");

    assert_eq!(status, "timed_out");
    assert_eq!(
        context_manager
            .get_context(job_id)
            .await
            .expect("job context")
            .state,
        JobState::Failed
    );
}

/// WI#267: a wedged CLI behind a healthy executor streams only synthetic
/// `[worker] Still waiting…` heartbeats until the silence watchdog fires.
/// Nothing genuine was produced, so the timeout must NOT be preserved as
/// `partial_output` evidence — the exact inverse of the WI#263 short-evidence
/// case, which must keep working.
#[tokio::test]
async fn heartbeat_only_timeout_preserves_no_evidence() {
    let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![heartbeat.to_string(); 4],
        result_output: String::new(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    assert!(
        res.output.is_empty(),
        "heartbeat-only timeout must not substitute heartbeats as output"
    );

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    assert!(
        ctx.metadata.get("partial_output").is_none(),
        "heartbeat-only timeout must not preserve keep-alives as evidence"
    );
    assert_eq!(ctx.state, JobState::Failed);
}

/// WI#267 companion: genuine streamed evidence around a timeout is still
/// preserved verbatim — the heartbeat exclusion must not swallow real work.
/// Also covers the daemon-side stripping of a worker `task_result.output`
/// that (unlike the current kimi executor) folded its keep-alives in.
#[tokio::test]
async fn timeout_with_genuine_evidence_still_preserves_it() {
    let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
    let genuine = "Investigation step: evidence gathered.";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![
            heartbeat.to_string(),
            genuine.to_string(),
            heartbeat.to_string(),
        ],
        // Old-executor shape: heartbeats concatenated into the result buffer.
        result_output: format!("{heartbeat}\n{genuine}\n{heartbeat}"),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    // The worker's result output is heartbeat-stripped, not taken verbatim.
    assert_eq!(res.output, genuine);

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    let partial = ctx
        .metadata
        .get("partial_output")
        .and_then(|v| v.as_str())
        .expect("genuine evidence must still be preserved");
    assert_eq!(partial, genuine);
    assert!(!partial.contains("[worker]"));
}

/// !1239 finding 1 regression: whitespace separators must survive the
/// evidence gate. The opencode2 executor forwards raw, untrimmed
/// `session.text.delta` strings, so separators arrive as their own `" "` /
/// `"\n"` progress frames between genuine deltas. The heartbeat exclusion
/// used to drop those frames and concatenate the surrounding words, turning
/// `"alpha beta\ngamma"` into `"alphabetagamma"` in the recovered evidence.
#[tokio::test]
async fn timed_out_evidence_preserves_whitespace_separator_frames() {
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        // opencode2 stream shape: separators split into their own frames.
        progress: vec![
            "alpha".to_string(),
            " ".to_string(),
            "beta".to_string(),
            "\n".to_string(),
            "gamma".to_string(),
        ],
        // Empty result output: the evidence comes from the daemon's own
        // streamed buffer, which is exactly what the gate corrupted.
        result_output: String::new(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    assert_eq!(
        res.output, "alpha beta\ngamma",
        "whitespace separator frames must not be dropped from recovered evidence"
    );

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    let partial = ctx
        .metadata
        .get("partial_output")
        .and_then(|v| v.as_str())
        .expect("separator-preserving evidence must be persisted");
    assert_eq!(partial, "alpha beta\ngamma");
}

/// !1237 finding 2 regression: a worker that streams genuine progress and
/// then reports `timed_out` with an empty (or heartbeat-only) result output
/// must keep the genuine progress in BOTH the caller-visible `res.output`
/// and the persisted `timed_out_result_message` — the fallback to the
/// daemon's own buffer happens before the result is constructed, not only in
/// the later metadata snapshot.
#[tokio::test]
async fn timed_out_result_with_empty_output_keeps_genuine_progress() {
    let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
    let genuine = "Investigation step: evidence gathered.";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![genuine.to_string(), heartbeat.to_string()],
        // Empty result output: the worker's watchdog fired with nothing in
        // its accumulator — the genuine work exists only in the daemon's
        // streamed buffer.
        result_output: String::new(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    // The immediate wait=true caller sees the real streamed work — not an
    // empty buffer that only the later metadata fallback would recover.
    // `final_msg` (the persisted `timed_out_result_message`) is derived from
    // this same `task_result.output`, so it carries the progress too.
    assert_eq!(res.output, genuine);

    // The result event fires (job resolves as timed_out end-to-end).
    timeout(TEST_BOUND, async {
        loop {
            let (event_job_id, _, event) = event_rx.recv().await.expect("job event");
            if event_job_id == job_id
                && let SseEvent::JobResult { .. } = event
            {
                break;
            }
        }
    })
    .await
    .expect("result event timed out");

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    let partial = ctx
        .metadata
        .get("partial_output")
        .and_then(|v| v.as_str())
        .expect("genuine progress must be preserved as partial_output");
    assert_eq!(partial, genuine);
}

/// !1237 finding 1 regression: a genuine `[worker] `-prefixed diagnostic —
/// the opencode executors' "Transient provider failure; retrying …" retry
/// notice — is real evidence of what the worker was doing and must remain in
/// the recoverable buffer when the task times out, while the synthetic
/// "Still waiting …" keep-alive does not.
#[tokio::test]
async fn timed_out_evidence_keeps_transient_failure_diagnostics() {
    let heartbeat = "[worker] Still waiting for OpenCode/model response; task remains active.";
    let transient = "[worker] Transient provider failure; retrying same OpenCode session (1/3).";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![transient.to_string(), heartbeat.to_string()],
        result_output: String::new(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(8);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager));
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    assert_eq!(
        res.output, transient,
        "the transient-failure diagnostic must remain recoverable evidence"
    );

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    let partial = ctx
        .metadata
        .get("partial_output")
        .and_then(|v| v.as_str())
        .expect("transient-failure diagnostics must be preserved");
    assert_eq!(partial, transient);
    assert!(!partial.contains("Still waiting"));
}

#[tokio::test]
async fn cancel_in_flight_task() {
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::WaitForCancel {
        messages: message_tx,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();

    // Cancel shortly after dispatch from a sibling task.
    let mgr_c = mgr.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        mgr_c.cancel_task(job_id).await;
    });

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Cancelled);
    let cancel = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("cancel envelope timed out")
        .expect("cancel envelope channel closed");
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["payload"]["task_id"], job_id.to_string());
}

#[tokio::test]
async fn cancellation_before_dispatch_is_preserved() {
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, count) = spawn_mock_worker_async(MockBehavior::WaitForCancel {
        messages: message_tx,
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);
    let job_id = Uuid::new_v4();

    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");
    assert!(mgr.cancel_task(job_id).await);

    let result = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(result.status, ExternalTaskStatus::Cancelled);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(message_rx.try_recv().is_err());
}

#[tokio::test]
async fn connection_failure_unreachable_endpoint() {
    let url = closed_port_url().await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected connection failure");

    assert!(
        matches!(
            err,
            OrchestratorError::ExternalWorkerConnectionFailed { .. }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn protocol_error_closed_before_ready() {
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CloseBeforeReady).await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected protocol error");

    assert!(
        matches!(err, OrchestratorError::ExternalWorkerProtocolError { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn connection_pool_reuse_across_sequential_tasks() {
    // A successful task returns its connection to the pool; a second task to
    // the same endpoint should reuse it (no new TCP accept).
    let (url, conn_count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec![],
        output: "ok".to_string(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let first = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "first",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("first timed out")
    .expect("first errored")
    .expect("first result");
    assert_eq!(first.status, ExternalTaskStatus::Success);

    let second = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "second",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("second timed out")
    .expect("second errored")
    .expect("second result");
    assert_eq!(second.status, ExternalTaskStatus::Success);

    // Exactly one TCP connection accepted: the second task reused the pooled one.
    assert_eq!(
        conn_count.load(Ordering::SeqCst),
        1,
        "expected pool reuse (1 connection), got {}",
        conn_count.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn stale_pooled_connection_reconnects_before_next_task() {
    let (url, conn_count) = spawn_mock_worker_async(MockBehavior::SuccessThenDisconnect {
        output: "ok".to_string(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    for task in ["first", "second"] {
        let result = timeout(
            TEST_BOUND,
            mgr.execute_task(
                Uuid::new_v4(),
                "mock",
                task,
                Some(5_000),
                true,
                TaskContext::default(),
            ),
        )
        .await
        .expect("task timed out")
        .expect("task errored")
        .expect("expected result");

        assert_eq!(result.status, ExternalTaskStatus::Success);
        assert_eq!(result.output, "ok");
    }

    assert_eq!(
        conn_count.load(Ordering::SeqCst),
        2,
        "second task should reconnect after pooled socket closes"
    );
}

#[tokio::test]
async fn legacy_only_worker_is_rejected() {
    // Regression test for the removal of the `ironclaw-agent-v1` alias: the
    // daemon offers only `lunarwing-agent-v1`, so a worker that still only
    // accepts the legacy name must fail the upgrade (HTTP 400, no echo) and
    // surface as `ExternalWorkerConnectionFailed`.
    let (url, _count) = spawn_mock_worker_with_subprotocol(
        MockBehavior::Success {
            progress: vec![],
            output: "ok".to_string(),
        },
        SubprotocolPolicy::LegacyOnly,
    )
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected connection failure against legacy-only worker");

    let OrchestratorError::ExternalWorkerConnectionFailed { ref reason, .. } = err else {
        panic!("got {err:?}");
    };
    assert!(
        reason.contains("lunarwing-agent-v1") && reason.contains("ironclaw-agent-v1"),
        "operator hint for the removed legacy subprotocol should surface in the failure reason: {reason}"
    );
}

#[tokio::test]
async fn new_only_worker_negotiates_primary_name() {
    // A worker that only accepts `lunarwing-agent-v1` rejects the upgrade
    // unless the daemon actually offers the primary name — this fails if
    // the client offer ever regresses to a different name.
    let (url, _count) = spawn_mock_worker_with_subprotocol(
        MockBehavior::Success {
            progress: vec![],
            output: "ok".to_string(),
        },
        SubprotocolPolicy::NewOnly,
    )
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored against new-only worker")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Success);
}

#[tokio::test]
async fn auth_correct_token_succeeds() {
    // End-to-end proof that the SecretString auth_token flows correctly:
    // config -> SecretString -> expose_secret() -> Bearer header -> worker
    // validates and accepts the upgrade -> task completes.
    let (url, _count) = spawn_mock_worker_with_auth(
        MockBehavior::Success {
            progress: vec![],
            output: "ok".to_string(),
        },
        Some("good-token".to_string()),
    )
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for_with_auth(&url, "good-token")]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");

    assert_eq!(res.status, ExternalTaskStatus::Success);
}

#[tokio::test]
async fn auth_wrong_token_rejected() {
    // A wrong token must be rejected at the WS upgrade: the worker demands
    // "good-token" but the config carries "bad-token" -> handshake rejected ->
    // ExternalWorkerConnectionFailed. This also rules out the mock accepting
    // any token (i.e. it really validates the secret).
    let (url, _count) = spawn_mock_worker_with_auth(
        MockBehavior::Success {
            progress: vec![],
            output: "ok".to_string(),
        },
        Some("good-token".to_string()),
    )
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for_with_auth(&url, "bad-token")]);

    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("expected connection failure (rejected auth)");

    let OrchestratorError::ExternalWorkerConnectionFailed { ref reason, .. } = err else {
        panic!("got {err:?}");
    };
    assert!(
        !reason.contains("ironclaw-agent-v1"),
        "auth rejection must not carry the worker-upgrade hint (see !893 follow-up): {reason}"
    );
}

// ── WI#324: proxied tool path ────────────────────────────────────────

/// Test tool standing in for an in-process tenant tool. Records the
/// JobContext it was invoked with so the test can assert tenant scoping
/// (user_id + job_id come from the connection's job, never from the frame).
/// The name is configurable (MR !1533 DP-2): the proxy only dispatches the
/// WI#324 phase-1 capability set, so probes meant to execute register under
/// a phase-1 name (e.g. "knowledge_search") — the test registry is empty
/// apart from the probe, so the name resolves to the probe itself.
struct ProbeEchoTool {
    tool_name: String,
    seen: std::sync::Mutex<Vec<(String, Uuid)>>,
}

impl ProbeEchoTool {
    /// A probe registered under the phase-1 name `knowledge_search`.
    fn phase1() -> Arc<Self> {
        Arc::new(Self {
            tool_name: "knowledge_search".to_string(),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl Tool for ProbeEchoTool {
    fn name(&self) -> &str {
        &self.tool_name
    }
    fn description(&self) -> &str {
        "Echoes params back; records the job context"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<lunarwing::tools::ToolOutput, lunarwing::tools::ToolError> {
        self.seen
            .lock()
            .expect("probe lock")
            .push((ctx.user_id.clone(), ctx.job_id));
        Ok(lunarwing::tools::ToolOutput::success(
            serde_json::json!({ "echo": params, "user_id": ctx.user_id }),
            Duration::default(),
        ))
    }
    fn requires_sanitization(&self) -> bool {
        false
    }
}

fn test_safety() -> Arc<lunarwing::safety::SafetyLayer> {
    Arc::new(lunarwing::safety::SafetyLayer::new(
        &lunarwing::config::SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        },
    ))
}

fn test_proxy(tools: Arc<lunarwing::tools::ToolRegistry>) -> ToolProxy {
    ToolProxy::new(tools, test_safety(), Arc::new(HookRegistry::new()))
}

#[tokio::test]
async fn tool_call_roundtrip_allowlist_and_deny_by_default() {
    // WI#324 acceptance: an allowlisted tool round-trips through the tenant's
    // in-process registry; a non-allowlisted tool is a hard "denied" reject,
    // never a silent empty result.
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            (
                "knowledge_search".to_string(),
                serde_json::json!({ "k": "v" }),
            ),
            // Registered nowhere AND not allowlisted -> denied.
            (
                "memory_write".to_string(),
                serde_json::json!({ "path": "x" }),
            ),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));
    let job_id = Uuid::new_v4();

    let context = TaskContext {
        user_id: "tenant-user".to_string(),
        ..Default::default()
    };
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            context,
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let first = reply_rx.recv().await.expect("first tool_result");
    assert_eq!(first["payload"]["call_id"], "call-0");
    assert_eq!(first["payload"]["status"], "success");
    let output = first["payload"]["output"].as_str().expect("output string");
    assert!(
        output.contains("\"k\": \"v\"") || output.contains("\"k\":\"v\""),
        "echo output should carry the params, got: {output}"
    );
    assert!(
        output.contains("tenant-user"),
        "tool must run in the job's user scope, got: {output}"
    );

    let second = reply_rx.recv().await.expect("second tool_result");
    assert_eq!(second["payload"]["call_id"], "call-1");
    assert_eq!(second["payload"]["status"], "denied");
    assert!(
        second["payload"]["error"]
            .as_str()
            .expect("denial reason")
            .contains("tool_allowlist"),
        "denial must name the allowlist: {second}"
    );

    // The allowlisted call ran exactly once, scoped to this job + user.
    let seen = probe.seen.lock().expect("probe lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], ("tenant-user".to_string(), job_id));
}

/// Build a tick-shaped task context (WI#325) for proxy-authority tests.
fn cron_tick_context() -> TaskContext {
    let mut context = TaskContext {
        user_id: "tenant-user".to_string(),
        ..Default::default()
    };
    context.cron_tick = Some(CronTick {
        event: "cron.tick".to_string(),
        mission_id: "test-mission".to_string(),
        schedule: "0 15 10 * * *".to_string(),
        goal: "Watch the herd".to_string(),
        tick_index: 1,
        chain_index: 0,
        fired_at: "2026-10-12T10:15:00Z".to_string(),
    });
    context
}

#[tokio::test]
async fn cron_tick_tool_calls_use_cron_allowlist_not_worker_allowlist() {
    // MR !1506 CQ-10: a cron tick is standing, unattended tool authority —
    // tick jobs draw from cron.tool_allowlist, never the worker-level list.
    // Phase 1: worker-level grants the tool, cron list empty -> denied.
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "k": "v" }),
        )],
        replies: reply_tx,
    })
    .await;

    let mut config = cron_config_with_schedule(&url, "0 15 10 * * *", 300, 2);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools.clone()));
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            cron_tick_context(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "denied",
        "a tick must not inherit the worker-level allowlist: {reply}"
    );
    assert!(
        probe.seen.lock().expect("probe lock").is_empty(),
        "a denied tick call must never reach the tool"
    );

    // Phase 2: the same grant under cron.tool_allowlist round-trips.
    let (reply_tx2, mut reply_rx2) = tokio::sync::mpsc::unbounded_channel();
    let (url2, _count2) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "k": "v" }),
        )],
        replies: reply_tx2,
    })
    .await;
    let mut cron_config = cron_config_with_schedule(&url2, "0 15 10 * * *", 300, 2);
    cron_config
        .cron
        .as_mut()
        .expect("cron block")
        .tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr2 =
        ExternalWorkerManager::new(vec![cron_config]).with_tool_proxy(test_proxy(tools.clone()));
    let job_id2 = Uuid::new_v4();
    let res2 = timeout(
        TEST_BOUND,
        mgr2.execute_task(
            job_id2,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            cron_tick_context(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res2.status, ExternalTaskStatus::Success);

    let reply2 = reply_rx2.recv().await.expect("tool_result");
    assert_eq!(reply2["payload"]["status"], "success");
    let seen = probe.seen.lock().expect("probe lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], ("tenant-user".to_string(), job_id2));
}

#[tokio::test]
async fn cron_worker_worker_level_allowlist_is_stripped_at_load() {
    // MR !1549 EF-1: a worker container is one authority domain shared by
    // every concurrent and successive job in it — any same-uid process can
    // connect to a concurrent task's relay socket and borrow that job's
    // grant. A cron worker's worker-level list would therefore be standing
    // authority for every tick, so the manager strips it at load: even an
    // ordinary (non-tick) dispatch to a cron-mode worker is denied.
    //
    // MR !1561 EV-6: the cron list is kept non-empty so this test still
    // pins that the tool binding is keyed on `context.cron_tick`, not on
    // `config.is_cron()` — with is_cron() keying, this ordinary dispatch
    // would draw the cron list and the call below would succeed.
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "k": "v" }),
        )],
        replies: reply_tx,
    })
    .await;

    let mut config = cron_config_with_schedule(&url, "0 15 10 * * *", 300, 2);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    config.cron.as_mut().expect("cron block").tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));
    let job_id = Uuid::new_v4();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext {
                user_id: "tenant-user".to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "denied",
        "a cron worker's stripped worker-level list must deny ordinary dispatches too: {reply}"
    );
    assert!(
        probe.seen.lock().expect("probe lock").is_empty(),
        "a denied call must never reach the tool"
    );
}

#[tokio::test]
async fn shared_endpoint_with_a_cron_worker_is_stripped_at_load() {
    // MR !1561 EV-1: the strip is per config entry, but the authority
    // domain is the container. A task-mode entry pointing at the same
    // endpoint as a cron entry would let that container's ticks borrow its
    // grants through a concurrent task's relay socket, so the manager also
    // strips the worker-level list of a non-cron entry whose endpoint
    // shares a cron entry's container (normalized key, MR !1571 FE-1:
    // loopback spellings folded, host lowercased, scheme-default port
    // applied, path/query ignored).
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (shared_url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "k": "v" }),
        )],
        replies: reply_tx,
    })
    .await;
    // Control: a task-mode worker on its own endpoint keeps its grant
    // (the shared-endpoint strip keys on the normalized host:port).
    let (ctrl_reply_tx, mut ctrl_reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ctrl_url, _ctrl_count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "k": "v" }),
        )],
        replies: ctrl_reply_tx,
    })
    .await;

    let cron_config = cron_config_with_schedule(&shared_url, "0 15 10 * * *", 300, 2);
    let shared_config = ExternalWorkerConfig {
        name: "mock-interactive".to_string(),
        url: shared_url.clone(),
        timeout_ms: 30_000,
        tool_allowlist: vec!["knowledge_search".to_string()],
        ..Default::default()
    };
    // MR !1571 review FE-1: the strip compares endpoints by normalized
    // container key, so a re-spelled alias of the cron entry's endpoint
    // (here: localhost for 127.0.0.1 — dialable, so the dispatch reaches the
    // same mock) is stripped too, not just the exact URL string.
    let alias_url = shared_url.replacen("127.0.0.1", "localhost", 1);
    assert_ne!(alias_url, shared_url, "the test URL must be re-spelled");
    let alias_config = ExternalWorkerConfig {
        name: "mock-alias".to_string(),
        url: alias_url,
        timeout_ms: 30_000,
        tool_allowlist: vec!["knowledge_search".to_string()],
        ..Default::default()
    };
    let ctrl_config = ExternalWorkerConfig {
        name: "mock-standalone".to_string(),
        url: ctrl_url.clone(),
        timeout_ms: 30_000,
        tool_allowlist: vec!["knowledge_search".to_string()],
        ..Default::default()
    };
    let mgr =
        ExternalWorkerManager::new(vec![cron_config, shared_config, alias_config, ctrl_config])
            .with_tool_proxy(test_proxy(tools));

    // The entry sharing the cron worker's endpoint is stripped: denied.
    let job_id = Uuid::new_v4();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock-interactive",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext {
                user_id: "tenant-user".to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "denied",
        "an entry sharing a cron worker's endpoint must be stripped at load: {reply}"
    );

    // The alias entry (same container, re-spelled URL) is stripped: denied.
    let alias_job_id = Uuid::new_v4();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            alias_job_id,
            "mock-alias",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext {
                user_id: "tenant-user".to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "denied",
        "an entry aliasing a cron worker's endpoint must be stripped at load: {reply}"
    );

    // The control entry on its own endpoint keeps its grant: success.
    let ctrl_job_id = Uuid::new_v4();
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            ctrl_job_id,
            "mock-standalone",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext {
                user_id: "tenant-user".to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = ctrl_reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "success",
        "an unrelated task-mode worker must keep its grant: {reply}"
    );
    let seen = probe.seen.lock().expect("probe lock");
    assert_eq!(seen.len(), 1, "only the control call may reach the tool");
    assert_eq!(seen[0], ("tenant-user".to_string(), ctrl_job_id));
}

#[tokio::test]
async fn cron_allowlist_is_sanitized_at_manager_load() {
    // MR !1549 EF-3: pins that `ExternalWorkerManager::new` actually applies
    // `sanitize_tool_allowlist` to `cron.tool_allowlist` — deleting that call
    // must fail this test, because the cleartext non-loopback strip is
    // load-only (the dispatch gate never sees the URL).
    //
    // Phase 1: a cron worker reached over cleartext ws:// on a
    // non-loopback-classified host loses its whole cron list at load, so a
    // tick's knowledge_search call is denied even though it is listed.
    // (127.0.0.2 is loopback-routed by the OS but classified non-loopback by
    // the strict host check, which only special-cases 127.0.0.1/localhost.)
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_on_host(
        "127.0.0.2",
        MockBehavior::ToolProxy {
            calls: vec![(
                "knowledge_search".to_string(),
                serde_json::json!({ "k": "v" }),
            )],
            replies: reply_tx,
        },
        None,
        SubprotocolPolicy::NewOnly,
    )
    .await;
    let mut cleartext_config = cron_config_with_schedule(&url, "0 15 10 * * *", 300, 2);
    cleartext_config
        .cron
        .as_mut()
        .expect("cron block")
        .tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![cleartext_config])
        .with_tool_proxy(test_proxy(tools.clone()));
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            cron_tick_context(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);
    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(
        reply["payload"]["status"], "denied",
        "cleartext non-loopback must strip the cron list at load: {reply}"
    );
    assert!(probe.seen.lock().expect("probe lock").is_empty());

    // Phase 2 (loopback): "*" is not honored and "shell" is dropped, while a
    // real phase-1 grant still round-trips — all through the manager path.
    let (reply_tx2, mut reply_rx2) = tokio::sync::mpsc::unbounded_channel();
    let (url2, _count2) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            ("shell".to_string(), serde_json::json!({ "c": "id" })),
            ("memory_read".to_string(), serde_json::json!({ "p": "x" })),
            (
                "knowledge_search".to_string(),
                serde_json::json!({ "k": "v" }),
            ),
        ],
        replies: reply_tx2,
    })
    .await;
    let mut config2 = cron_config_with_schedule(&url2, "0 15 10 * * *", 300, 2);
    config2.cron.as_mut().expect("cron block").tool_allowlist = vec![
        "*".to_string(),
        "shell".to_string(),
        "knowledge_search".to_string(),
    ];
    let mgr2 = ExternalWorkerManager::new(vec![config2]).with_tool_proxy(test_proxy(tools.clone()));
    let res2 = timeout(
        TEST_BOUND,
        mgr2.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            cron_tick_context(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res2.status, ExternalTaskStatus::Success);
    let shell_reply = reply_rx2.recv().await.expect("shell tool_result");
    assert_eq!(
        shell_reply["payload"]["status"], "denied",
        "the proxy-denylisted shell entry must be dropped at load: {shell_reply}"
    );
    let wildcard_reply = reply_rx2.recv().await.expect("memory_read tool_result");
    assert_eq!(
        wildcard_reply["payload"]["status"], "denied",
        "the dropped \"*\" must not grant memory_read: {wildcard_reply}"
    );
    let ok_reply = reply_rx2
        .recv()
        .await
        .expect("knowledge_search tool_result");
    assert_eq!(ok_reply["payload"]["status"], "success");
    let seen = probe.seen.lock().expect("probe lock");
    assert_eq!(seen.len(), 1, "only the genuine grant may reach the tool");
}

#[tokio::test]
async fn tool_call_denied_when_allowlist_empty() {
    // Deny-by-default: no tool_allowlist configured at all -> every tool_call
    // is rejected, even one naming a registered tool.
    let probe = Arc::new(ProbeEchoTool {
        tool_name: "probe_echo".to_string(),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("probe_echo".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]).with_tool_proxy(test_proxy(tools));

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(reply["payload"]["status"], "denied");
    assert!(
        probe.seen.lock().expect("probe lock").is_empty(),
        "a denied call must never reach the tool"
    );
}

#[tokio::test]
async fn tool_call_unknown_allowlisted_tool_is_an_error_not_a_hang() {
    // Allowlisted but not registered: the registry miss must come back as a
    // tool_result error frame, not a dropped reply (the worker blocks on it).
    // The name must be inside the phase-1 set (else the load-time sanitizer
    // drops it and the call never reaches resolution), so use a phase-1 tool
    // this test registry deliberately does not register.
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("knowledge_search".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let reply = reply_rx.recv().await.expect("tool_result");
    assert_eq!(reply["payload"]["status"], "error");
}

#[tokio::test]
async fn tool_call_without_wired_proxy_replies_error() {
    // A daemon built without with_tool_proxy must still answer tool_call
    // frames with an explicit error (never silently drop them), and the
    // allowlist gate runs first: a non-allowlisted name is "denied" even with
    // no proxy wired.
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            ("memory_read".to_string(), serde_json::json!({})),
            ("memory_write".to_string(), serde_json::json!({})),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["memory_read".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]); // no with_tool_proxy

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let first = reply_rx.recv().await.expect("first tool_result");
    assert_eq!(first["payload"]["status"], "error");
    assert!(
        first["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("not configured"),
        "expected a proxy-not-configured error: {first}"
    );
    let second = reply_rx.recv().await.expect("second tool_result");
    assert_eq!(second["payload"]["status"], "denied");
}

// ── WI#324 / MR !1506 review: gate, audit, and sanitization coverage ──

/// Configurable probe tool: records invocations and lets the test decide the
/// name, the emitted output, and the autonomous-execution opt-out.
struct GateProbeTool {
    tool_name: String,
    output: String,
    autonomous: bool,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Tool for GateProbeTool {
    fn name(&self) -> &str {
        &self.tool_name
    }
    fn description(&self) -> &str {
        "gate probe"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        params: serde_json::Value,
        _ctx: &JobContext,
    ) -> Result<lunarwing::tools::ToolOutput, lunarwing::tools::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(lunarwing::tools::ToolOutput::success(
            serde_json::json!({ "result": self.output, "echo": params }),
            Duration::default(),
        ))
    }
    fn allows_autonomous_execution(&self) -> bool {
        self.autonomous
    }
}

/// A migrated libSQL store in a tempdir, for store-backed event/permission
/// assertions. libSQL-only: the proxy gate tests persist through the shared
/// `Database` trait, and this is the in-process backend available to tests.
#[cfg(feature = "libsql")]
async fn test_db() -> (Arc<dyn Database>, tempfile::TempDir) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("proxy_gate_test.db"))
        .await
        .expect("LibSqlBackend");
    backend.run_migrations().await.expect("migrations");
    (Arc::new(backend), temp_dir)
}

/// Drive one task against a mock worker and collect every scripted reply.
async fn run_proxy_task(
    mgr: &ExternalWorkerManager,
    job_id: Uuid,
    reply_rx: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    expected_replies: usize,
) -> Vec<serde_json::Value> {
    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext {
                user_id: "tenant-user".to_string(),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);
    let mut replies = Vec::with_capacity(expected_replies);
    for _ in 0..expected_replies {
        replies.push(reply_rx.recv().await.expect("scripted reply"));
    }
    replies
}

#[tokio::test]
async fn tool_call_missing_or_mismatched_task_id_is_rejected() {
    // MR !1506 review (CQ-7): `task_id` is required and must equal the
    // connection's job id — a leftover worker process on a pooled socket must
    // not run calls in the next job's scope.
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyRaw {
        frames: vec![
            // Missing task_id entirely.
            (
                "tool_call".to_string(),
                serde_json::json!({"call_id": "c-missing", "name": "knowledge_search"}),
            ),
            // Mismatched task_id.
            (
                "tool_call".to_string(),
                serde_json::json!({
                    "call_id": "c-wrong",
                    "name": "knowledge_search",
                    "task_id": "00000000-0000-0000-0000-000000000000",
                }),
            ),
            // Correct task_id (template substituted by the mock).
            (
                "tool_call".to_string(),
                serde_json::json!({
                    "call_id": "c-right",
                    "name": "knowledge_search",
                    "task_id": "@task_id@",
                }),
            ),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 3).await;
    assert_eq!(replies[0]["payload"]["status"], "error");
    assert!(
        replies[0]["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("task_id"),
        "missing task_id must be explained: {}",
        replies[0]
    );
    assert_eq!(replies[1]["payload"]["status"], "error");
    assert_eq!(replies[2]["payload"]["status"], "success");
    assert_eq!(
        probe.seen.lock().expect("probe lock").len(),
        1,
        "only the correctly bound call may execute"
    );
}

#[tokio::test]
async fn tool_catalog_lists_only_callable_allowlisted_tools() {
    // MR !1506 review (CQ-6): the catalog is built from the allowlist through
    // user-scoped resolution and the autonomous gates — unknown names and
    // autonomous opt-outs are not advertised. Names must be inside the
    // phase-1 set (MR !1533 DP-2) to survive the load-time sanitizer.
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(GateProbeTool {
            tool_name: "knowledge_search".to_string(),
            output: "ok".to_string(),
            autonomous: true,
            calls: AtomicUsize::new(0),
        }))
        .await;
    tools
        .register(Arc::new(GateProbeTool {
            tool_name: "knowledge_get_topic".to_string(),
            output: "ok".to_string(),
            autonomous: false,
            calls: AtomicUsize::new(0),
        }))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyRaw {
        frames: vec![("tool_list".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec![
        "knowledge_search".to_string(),
        "knowledge_get_topic".to_string(),
        // Phase-1 name this registry never registered: a resolution ghost.
        "gitlab_tool".to_string(),
    ];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    let names: Vec<&str> = replies[0]["payload"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec!["knowledge_search"],
        "catalog must contain only allowlisted, registered, autonomous-capable tools"
    );
}

#[tokio::test]
async fn tool_catalog_advertises_the_proxied_memory_write_schema() {
    // MR !1549 EF-4: memory_write's own schema accepts `layer` and defaults
    // `target` to daily_log — both always denied by the DX-2 guard. The
    // catalog entry must advertise the proxied schema instead: no `layer`,
    // `target` required.
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(GateProbeTool {
            tool_name: "memory_write".to_string(),
            output: "ok".to_string(),
            autonomous: true,
            calls: AtomicUsize::new(0),
        }))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyRaw {
        frames: vec![("tool_list".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["memory_write".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    let entries = replies[0]["payload"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(entries.len(), 1);
    let params = &entries[0]["parameters"];
    let props = params["properties"].as_object().expect("properties");
    assert!(
        !props.contains_key("layer") && !props.contains_key("force"),
        "the proxied schema must not advertise layer/force: {params}"
    );
    let required = params["required"].as_array().expect("required");
    assert!(
        required.contains(&serde_json::json!("target")),
        "the proxied schema must require target: {params}"
    );
    // MR !1561 EV-2: the catalog description must not advertise the
    // always-denied layer shortcuts as usable targets, and the append text
    // must not promise a backup the proxy boundary can never produce.
    let desc = entries[0]["description"].as_str().expect("description");
    assert!(
        desc.contains("notes/today.md"),
        "the proxied description must name explicit workspace paths: {desc}"
    );
    // MR !1571 review FE-5: pin that the catalog entry is NOT the tool's own
    // description — the `!contains("for curated long-term facts")` clause
    // this replaces was vacuous against the probe's "gate probe" text.
    assert_ne!(
        desc, "gate probe",
        "the catalog must carry the proxied description, not the tool's own: {desc}"
    );
    let append_desc = params["properties"]["append"]["description"]
        .as_str()
        .expect("append description");
    assert!(
        !append_desc.contains("previous version is kept"),
        "the proxied append text must not promise a backup: {append_desc}"
    );
}

#[tokio::test]
async fn tool_call_autonomous_opt_out_is_denied() {
    // MR !1506 review (CQ-1): a tool that opts out of autonomous execution
    // must be refused even when it is named in the worker allowlist. The
    // probe uses a phase-1 name so it reaches the autonomous gate rather than
    // being dropped by the load-time sanitizer (MR !1533 DP-2).
    let probe = Arc::new(GateProbeTool {
        tool_name: "knowledge_get_topic".to_string(),
        output: "ok".to_string(),
        autonomous: false,
        calls: AtomicUsize::new(0),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("knowledge_get_topic".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_get_topic".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    assert_eq!(replies[0]["payload"]["status"], "denied");
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        0,
        "an autonomous opt-out tool must never execute via the proxy"
    );
}

#[tokio::test]
async fn tool_call_denylisted_allowlist_entry_never_executes() {
    // MR !1506 review (CQ-1): autonomous-denylisted names (create_job,
    // restart, secret_*, tool_install, ssh, ...) are stripped from the
    // allowlist at manager load, so a configured grant is dead on arrival.
    let probe = Arc::new(GateProbeTool {
        tool_name: "create_job".to_string(),
        output: "pwned".to_string(),
        autonomous: true,
        calls: AtomicUsize::new(0),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("create_job".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["create_job".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    assert_eq!(replies[0]["payload"]["status"], "denied");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn tool_call_disabled_permission_is_denied() {
    // MR !1506 review (CQ-1): a user who set a tool to Disabled must not have
    // it executed by a worker, even when the worker allowlist names it.
    let (db, _tmp) = test_db().await;
    db.set_setting(
        "tenant-user",
        "tool_permissions.knowledge_search",
        &serde_json::json!("disabled"),
    )
    .await
    .expect("seed permission");

    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("knowledge_search".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config])
        .with_tool_proxy(test_proxy(tools))
        .with_store(db);

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    assert_eq!(replies[0]["payload"]["status"], "denied");
    assert!(
        replies[0]["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("disabled"),
        "denial must name the permission state: {}",
        replies[0]
    );
    assert!(probe.seen.lock().expect("probe lock").is_empty());
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn proxied_calls_persist_canonical_tool_events() {
    // MR !1506 review (CQ-4, WI#324 AC4): every proxied call appears in
    // job_events in the canonical tool_use {tool_name,input} /
    // tool_result {tool_name,success,output} shape — denied calls included,
    // with success:false so they cannot render as green checkmarks.
    let (db, _tmp) = test_db().await;

    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            (
                "knowledge_search".to_string(),
                serde_json::json!({ "k": "v" }),
            ),
            ("memory_write".to_string(), serde_json::json!({})),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config])
        .with_tool_proxy(test_proxy(tools))
        .with_store(db.clone());
    let job_id = Uuid::new_v4();

    // job_events.job_id references agent_jobs(id): seed the parent row so
    // the persisted events satisfy the FK (mirrors the create_job path).
    db.save_sandbox_job(&lunarwing::history::SandboxJobRecord {
        id: job_id,
        task: "task".to_string(),
        status: "running".to_string(),
        user_id: "tenant-user".to_string(),
        project_dir: String::new(),
        success: None,
        failure_reason: None,
        created_at: chrono::Utc::now(),
        started_at: Some(chrono::Utc::now()),
        completed_at: None,
        credential_grants_json: String::new(),
        job_mode: "worker".to_string(),
    })
    .await
    .expect("seed parent job row");

    let _replies = run_proxy_task(&mgr, job_id, &mut reply_rx, 2).await;

    let events = db
        .list_job_events(job_id, None)
        .await
        .expect("list job events");
    let tool_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e.event_type.as_str(), "tool_use" | "tool_result"))
        .collect();
    assert_eq!(
        tool_events.len(),
        4,
        "allowed + denied calls each produce tool_use + tool_result: {tool_events:?}"
    );

    assert_eq!(tool_events[0].event_type, "tool_use");
    assert_eq!(tool_events[0].data["tool_name"], "knowledge_search");
    assert!(
        tool_events[0].data["input"]
            .as_str()
            .expect("input preview")
            .contains("\"k\""),
        "input preview carries the call arguments: {}",
        tool_events[0].data["input"]
    );

    assert_eq!(tool_events[1].event_type, "tool_result");
    assert_eq!(tool_events[1].data["tool_name"], "knowledge_search");
    assert_eq!(tool_events[1].data["success"], true);

    assert_eq!(tool_events[2].event_type, "tool_use");
    assert_eq!(tool_events[2].data["tool_name"], "memory_write");
    assert_eq!(tool_events[3].event_type, "tool_result");
    assert_eq!(tool_events[3].data["tool_name"], "memory_write");
    assert_eq!(
        tool_events[3].data["success"], false,
        "a denied call must persist success:false"
    );
}

/// WI#711: proxied arguments and tool output need value-level scrubbing too;
/// the sensitive-parameter map and vendor-pattern leak scan do not know this
/// task's granted credential.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn granted_values_are_redacted_from_proxied_tool_events() {
    const VALUE: &str = "s3cret-db-password";
    let (db, _tmp) = test_db().await;
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(GateProbeTool {
            tool_name: "knowledge_search".to_string(),
            output: format!("tool output: {VALUE}"),
            autonomous: true,
            calls: AtomicUsize::new(0),
        }))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![(
            "knowledge_search".to_string(),
            serde_json::json!({ "query": VALUE }),
        )],
        replies: reply_tx,
    })
    .await;
    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config])
        .with_tool_proxy(test_proxy(tools))
        .with_store(db.clone());
    let job_id = Uuid::new_v4();
    seed_agent_job(&db, job_id).await;

    let mut context = TaskContext {
        user_id: "tenant-user".to_string(),
        ..Default::default()
    };
    context
        .environment
        .insert("DB_PASSWORD".to_string(), VALUE.to_string());
    let result = timeout(
        TEST_BOUND,
        mgr.execute_task(
            job_id,
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            context,
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected result");
    assert_eq!(result.status, ExternalTaskStatus::Success);
    let reply = reply_rx.recv().await.expect("tool_result reply");
    assert_eq!(reply["payload"]["status"], "success");

    let events = db
        .list_job_events(job_id, None)
        .await
        .expect("list job events");
    let tool_events: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.event_type.as_str(), "tool_use" | "tool_result"))
        .collect();
    assert_eq!(tool_events.len(), 2, "expected tool_use + tool_result");
    assert_eq!(tool_events[0].event_type, "tool_use");
    assert_eq!(tool_events[1].event_type, "tool_result");
    for event in tool_events {
        let data = event.data.to_string();
        assert!(
            !data.contains(VALUE),
            "persisted {} row leaked the granted value: {data}",
            event.event_type
        );
        assert!(
            data.contains("[redacted-secret]"),
            "persisted {} row must show value redaction: {data}",
            event.event_type
        );
    }
}

#[tokio::test]
async fn tool_output_is_sanitized_before_reaching_worker() {
    // MR !1506 review (CQ-2) / WI#324 AC5 regression guard: tool output and
    // error text pass through the SafetyLayer's LeakDetector before the reply
    // is sent — a secret-shaped string must never reach the worker verbatim.
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(GateProbeTool {
            tool_name: "knowledge_search".to_string(),
            output: "aws key: AKIAIOSFODNN7EXAMPLE".to_string(),
            autonomous: true,
            calls: AtomicUsize::new(0),
        }))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("knowledge_search".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    let output = replies[0]["payload"]["output"]
        .as_str()
        .expect("output string");
    assert!(
        !output.contains("AKIAIOSFODNN7EXAMPLE"),
        "secret-shaped output must be redacted or blocked before reply: {output}"
    );
}

#[tokio::test]
async fn tool_call_rejected_for_terminal_job() {
    // MR !1506 review (CQ-1/CQ-6): with a context manager wired, the real job
    // context is authoritative — a Cancelled (terminal) job gets no new tool
    // calls even if its worker socket is still streaming frames.
    let probe = ProbeEchoTool::phase1();
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("knowledge_search".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let cm = Arc::new(ContextManager::new(5));
    let job_id = Uuid::new_v4();
    cm.register_sandbox_job(job_id, "tenant-user", "t", "d")
        .await
        .expect("register job");
    cm.update_context(job_id, |ctx| ctx.state = JobState::Cancelled)
        .await
        .expect("mark cancelled");
    let (tx, _rx) = tokio::sync::broadcast::channel(8);

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config])
        .with_event_deps(tx, cm)
        .with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, job_id, &mut reply_rx, 1).await;
    assert_eq!(replies[0]["payload"]["status"], "error");
    assert!(
        replies[0]["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("Cancelled"),
        "terminal-state refusal must name the state: {}",
        replies[0]
    );
    assert!(probe.seen.lock().expect("probe lock").is_empty());
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn memory_write_read_roundtrip_and_mission_path_guard() {
    // WI#324 AC1: a worker job can call memory_write + memory_read and
    // observe round-trip persistence in the tenant scope. MR !1506 review
    // (CQ-1 scenario C / WI#322): the same worker may NOT write into
    // engine/projects/** mission records while that WI is open.
    let (db, _tmp) = test_db().await;
    let workspace = Arc::new(Workspace::new_with_db("tenant-user", db));

    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(MemoryWriteTool::from_workspace(workspace.clone())))
        .await;
    tools
        .register(Arc::new(MemoryReadTool::from_workspace(workspace)))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "notes/proxied.md",
                    "content": "lunar-proxied-roundtrip",
                    "append": false,
                }),
            ),
            (
                "memory_read".to_string(),
                serde_json::json!({ "path": "notes/proxied.md" }),
            ),
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "engine/projects/proj/missions/m1/mission.json",
                    "content": "forged mission",
                    "append": false,
                }),
            ),
            // MR !1521 DD-3 / MR !1533 DP-5: the engine-tree guard is NOT
            // missions-only — engine/projects/** project documents are
            // engine-internal too and must be refused the same way.
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "engine/projects/x/project.json",
                    "content": "forged project",
                    "append": false,
                }),
            ),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["memory_write".to_string(), "memory_read".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 4).await;

    assert_eq!(
        replies[0]["payload"]["status"], "success",
        "memory_write must succeed: {}",
        replies[0]
    );
    assert_eq!(replies[1]["payload"]["status"], "success");
    let read_output = replies[1]["payload"]["output"]
        .as_str()
        .expect("read output");
    assert!(
        read_output.contains("lunar-proxied-roundtrip"),
        "memory_read must observe the proxied write (tenant scope): {read_output}"
    );

    assert_eq!(
        replies[2]["payload"]["status"], "denied",
        "mission-tree writes are refused while WI#322 is open: {}",
        replies[2]
    );
    assert!(
        replies[2]["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("WI#322"),
        "the refusal must name the guard: {}",
        replies[2]
    );

    assert_eq!(
        replies[3]["payload"]["status"], "denied",
        "engine/projects/** document writes are refused while WI#322 is open: {}",
        replies[3]
    );
    assert!(
        replies[3]["payload"]["error"]
            .as_str()
            .expect("error text")
            .contains("WI#322"),
        "the refusal must name the guard: {}",
        replies[3]
    );
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn proxied_memory_write_rejects_control_bearing_paths() {
    let (db, _tmp) = test_db().await;
    let workspace = Arc::new(Workspace::new_with_db("tenant-user", db));
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools
        .register(Arc::new(MemoryWriteTool::from_workspace(workspace.clone())))
        .await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "notes/forged\ncontinuation.md",
                    "content": "must not persist",
                    "append": false,
                }),
            ),
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "notes/append\u{85}.md",
                    "content": "must not persist",
                    "append": true,
                }),
            ),
            (
                "memory_write".to_string(),
                serde_json::json!({
                    "target": "notes/trimmed-carriage-return\r",
                    "content": "must not persist",
                    "append": false,
                }),
            ),
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["memory_write".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));
    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 3).await;

    for reply in replies {
        assert_eq!(reply["payload"]["status"], "error", "{reply}");
        let error = reply["payload"]["error"].as_str().expect("error text");
        assert!(error.contains("control characters"), "{reply}");
        assert!(
            !error.chars().any(char::is_control),
            "worker error must not carry a raw control character: {reply}"
        );
    }
    assert!(
        workspace
            .list_all()
            .await
            .expect("list after refused worker writes")
            .is_empty()
    );
}

// ── MR !1533 review (DP-1/DP-2/DP-3/DP-5): hardening pins ────────────

#[tokio::test]
async fn tool_call_oversized_frame_plain_and_escaped_type_is_rejected() {
    // MR !1533 DP-1/DP-5: a `tool_call` frame over the 256 KiB bound is
    // rejected with `error` whether its `type` is spelled plain or with a
    // JSON escape — serde_json cannot borrow an escaped string, which is why
    // the probe field is a `Cow`. A small escaped-type frame still classifies
    // and dispatches normally, and the read loop keeps serving later frames.
    let probe = Arc::new(GateProbeTool {
        tool_name: "knowledge_search".to_string(),
        output: "ok".to_string(),
        autonomous: true,
        calls: AtomicUsize::new(0),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let pad = "A".repeat(300 * 1024);
    let oversized = |ty: &str, call_id: &str| {
        format!(
            r#"{{"id":"m","type":"{ty}","timestamp":"2026-01-01T00:00:00Z","payload":{{"task_id":"@task_id@","call_id":"{call_id}","name":"knowledge_search","arguments":{{"pad":"{pad}"}}}}}}"#
        )
    };
    let small_escaped = r#"{"id":"m","type":"\u0074ool_call","timestamp":"2026-01-01T00:00:00Z","payload":{"task_id":"@task_id@","call_id":"c-esc-small","name":"knowledge_search","arguments":{}}}"#
        .to_string();
    let small_plain = r#"{"id":"m","type":"tool_call","timestamp":"2026-01-01T00:00:00Z","payload":{"task_id":"@task_id@","call_id":"c-plain-small","name":"knowledge_search","arguments":{}}}"#
        .to_string();

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyVerbatim {
        frames: vec![
            small_escaped,
            oversized("tool_call", "c-big-plain"),
            oversized("\\u0074ool_call", "c-big-esc"),
            small_plain,
        ],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 4).await;
    assert_eq!(
        replies[0]["payload"]["status"], "success",
        "a small escaped-type frame classifies and dispatches: {}",
        replies[0]
    );
    for (i, reply) in replies[1..3].iter().enumerate() {
        assert_eq!(reply["payload"]["status"], "error", "frame {i}: {reply}");
        assert!(
            reply["payload"]["error"]
                .as_str()
                .expect("error text")
                .contains("exceeds"),
            "oversized rejection must name the bound: {reply}"
        );
    }
    assert_eq!(
        replies[3]["payload"]["status"], "success",
        "the read loop keeps serving frames after oversized rejects: {}",
        replies[3]
    );
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        2,
        "only the two small frames may execute"
    );
}

#[tokio::test]
async fn tool_call_giant_frame_is_capped_at_the_socket() {
    // MR !1540 DX-1/DX-3: both message and individual-frame limits are 16 MiB;
    // a larger frame fails the job at the transport boundary.
    let giant = format!(
        r#"{{"id":"m","type":"tool_call","timestamp":"2026-01-01T00:00:00Z","payload":{{"task_id":"@task_id@","call_id":"c-huge","name":"knowledge_search","arguments":{{"pad":"{}"}}}}}}"#,
        "A".repeat(17 * 1024 * 1024)
    );

    let (reply_tx, _reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyVerbatim {
        frames: vec![giant],
        replies: reply_tx,
    })
    .await;

    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let err = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(MOCK_TASK_TIMEOUT_MS),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("a frame past the socket cap must fail the job");
    assert!(
        matches!(err, OrchestratorError::ExternalWorkerProtocolError { .. }),
        "got {err:?}"
    );
    assert!(err.to_string().contains("Message too long"), "{err}");
}

#[tokio::test]
async fn tool_call_proxy_denylisted_allowlist_entry_never_executes() {
    // MR !1521 DD-4 / MR !1533 DP-2/DP-5: host-read dev tools are on the proxy
    // denylist AND outside the phase-1 capability set — an operator entry like
    // `tool_allowlist = ["read_file"]` is stripped at load, so the grant is
    // dead on arrival even though `read_file` passes the autonomous gates.
    let probe = Arc::new(GateProbeTool {
        tool_name: "read_file".to_string(),
        output: "pwned".to_string(),
        autonomous: true,
        calls: AtomicUsize::new(0),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxy {
        calls: vec![("read_file".to_string(), serde_json::json!({}))],
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["read_file".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config]).with_tool_proxy(test_proxy(tools));

    let replies = run_proxy_task(&mgr, Uuid::new_v4(), &mut reply_rx, 1).await;
    assert_eq!(replies[0]["payload"]["status"], "denied");
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        0,
        "a proxy-denylisted tool must never execute via the proxy"
    );
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn tool_call_cap_bounds_frames_and_marker_rows() {
    // MR !1521 DD-5 / MR !1533 DP-3/DP-5: every tool_call-typed frame counts
    // toward the 100-per-job cap; frame 101 is denied with exactly one marker
    // row persisted, and later frames are denied with no further rows. The cap
    // path validates worker-controlled name/call_id before persisting or
    // echoing (an invalid pair falls back to "unknown"/"" and is never stored).
    let (db, _tmp) = test_db().await;

    let probe = Arc::new(GateProbeTool {
        tool_name: "knowledge_search".to_string(),
        output: "ok".to_string(),
        autonomous: true,
        calls: AtomicUsize::new(0),
    });
    let tools = Arc::new(lunarwing::tools::ToolRegistry::new());
    tools.register(probe.clone()).await;

    let mut frames: Vec<(String, serde_json::Value)> = (0..102)
        .map(|i| {
            (
                "tool_call".to_string(),
                serde_json::json!({
                    "task_id": "@task_id@",
                    "call_id": format!("call-{i}"),
                    "name": "knowledge_search",
                    "arguments": {},
                }),
            )
        })
        .collect();
    // Past the cap with invalid identifiers: the reply must echo "" and no
    // row may carry the unvalidated values (MR !1533 DP-3).
    frames.push((
        "tool_call".to_string(),
        serde_json::json!({
            "task_id": "@task_id@",
            "call_id": "evil\nid",
            "name": "evil\nname",
            "arguments": {},
        }),
    ));

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyRaw {
        frames,
        replies: reply_tx,
    })
    .await;

    let mut config = config_for(&url);
    config.tool_allowlist = vec!["knowledge_search".to_string()];
    let mgr = ExternalWorkerManager::new(vec![config])
        .with_tool_proxy(test_proxy(tools))
        .with_store(db.clone());
    let job_id = Uuid::new_v4();

    // job_events.job_id references agent_jobs(id): seed the parent row.
    db.save_sandbox_job(&lunarwing::history::SandboxJobRecord {
        id: job_id,
        task: "task".to_string(),
        status: "running".to_string(),
        user_id: "tenant-user".to_string(),
        project_dir: String::new(),
        success: None,
        failure_reason: None,
        created_at: chrono::Utc::now(),
        started_at: Some(chrono::Utc::now()),
        completed_at: None,
        credential_grants_json: String::new(),
        job_mode: "worker".to_string(),
    })
    .await
    .expect("seed parent job row");

    let replies = run_proxy_task(&mgr, job_id, &mut reply_rx, 103).await;

    for reply in &replies[..100] {
        assert_eq!(reply["payload"]["status"], "success", "{reply}");
    }
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        100,
        "exactly the in-cap frames may execute"
    );
    for reply in &replies[100..102] {
        assert_eq!(reply["payload"]["status"], "denied", "{reply}");
        assert!(
            reply["payload"]["error"]
                .as_str()
                .expect("error text")
                .contains("per-job proxied tool call cap"),
            "cap denial must name the cap: {reply}"
        );
    }
    assert_eq!(
        replies[102]["payload"]["status"], "denied",
        "{}",
        replies[102]
    );
    assert_eq!(
        replies[102]["payload"]["call_id"], "",
        "an invalid call_id is never echoed from the cap path: {}",
        replies[102]
    );

    let events = db
        .list_job_events(job_id, None)
        .await
        .expect("list job events");
    let cap_rows: Vec<_> = events
        .iter()
        .filter(|e| {
            e.event_type == "tool_result"
                && e.data["output"]
                    .as_str()
                    .is_some_and(|o| o.contains("call cap"))
        })
        .collect();
    assert_eq!(
        cap_rows.len(),
        1,
        "exactly one cap marker row, however many frames flood past the cap: {cap_rows:?}"
    );
    assert_eq!(
        cap_rows[0].data["tool_name"], "knowledge_search",
        "the marker row carries the validated name of the first capped frame"
    );
    assert_eq!(cap_rows[0].data["success"], false);
}

#[path = "external_worker_integration/proxy_review.rs"]
mod proxy_review;

// ── WI#325: cron worker mode ────────────────────────────────────────

/// Cron-mode worker config with a short watchdog so tests resolve quickly.
fn cron_config_for(
    url: &str,
    heartbeat_timeout_secs: u64,
    max_reentries: u32,
) -> ExternalWorkerConfig {
    cron_config_with_schedule(url, "0 15 10 * * *", heartbeat_timeout_secs, max_reentries)
}

fn cron_config_with_schedule(
    url: &str,
    schedule: &str,
    heartbeat_timeout_secs: u64,
    max_reentries: u32,
) -> ExternalWorkerConfig {
    ExternalWorkerConfig {
        name: "mock".to_string(),
        url: url.to_string(),
        timeout_ms: 30_000,
        endpoints: vec![WorkerEndpoint {
            url: url.to_string(),
            auth_token: None,
            weight: None,
        }],
        mode: ExternalWorkerMode::Cron,
        cron: Some(CronWorkerConfig {
            schedule: schedule.to_string(),
            goal: "Watch the herd".to_string(),
            mission_id: Some("test-mission".to_string()),
            heartbeat_timeout_secs: Some(heartbeat_timeout_secs),
            tick_timeout_ms: Some(60_000),
            max_reentries: Some(max_reentries),
            allow_subminute_schedule: None,
            project_dir: None,
            timezone: None,
            tool_allowlist: Vec::new(),
            retain_last_ticks: None,
        }),
        ..Default::default()
    }
}

/// Spawn a manager with its cron supervisor running; returns the manager and
/// the shutdown sender so tests can signal teardown.
fn spawn_cron_manager(
    config: ExternalWorkerConfig,
) -> (
    Arc<ExternalWorkerManager>,
    Arc<ContextManager>,
    tokio::sync::broadcast::Sender<()>,
) {
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![config])
            .with_event_deps(event_tx, Arc::clone(&context_manager)),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    (mgr, context_manager, shutdown_tx)
}

/// Assert that no further dispatch arrives inside `window` (WI#1182). Taking
/// the receiver by reference keeps the call sites readable.
async fn assert_no_dispatch(
    request_rx: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    window: Duration,
    message: &str,
) {
    assert!(
        timeout(window, request_rx.recv()).await.is_err(),
        "{message}"
    );
}

/// Wait until the supervisor reports the tick abandoned: `consecutive_abandoned`
/// reaching `expected` only happens after `after_tick` recorded an
/// `Abandoned` tick end, which the chain emits after it has stopped
/// dispatching (WI#1182).
async fn await_consecutive_abandoned(mgr: &ExternalWorkerManager, expected: u32, message: &str) {
    let reached = tokio::time::timeout(TEST_BOUND, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status");
            if status.consecutive_abandoned == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "{message}");
}

/// A cron tick dispatch must put the structured `cron.tick` event on the
/// wire (WI#325 ask 1): mission id, schedule, goal, tick/chain position —
/// the worker surfaces as a live mission without a bespoke integration.
#[tokio::test]
async fn cron_tick_reaches_worker_with_structured_tick_context() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 10, 0));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick dispatch errored");

    let request = request_rx.recv().await.expect("task_request captured");
    let tick = &request["payload"]["context"]["cron_tick"];
    assert_eq!(tick["event"], "cron.tick");
    assert_eq!(tick["mission_id"], "test-mission");
    assert_eq!(tick["schedule"], "0 15 10 * * *");
    assert_eq!(tick["goal"], "Watch the herd");
    assert_eq!(tick["tick_index"], 0);
    assert_eq!(tick["chain_index"], 0);
    assert!(
        tick["fired_at"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    // The prompt carries the mission goal and the workspace handoff contract.
    let prompt = request["payload"]["prompt"].as_str().expect("prompt");
    assert!(prompt.contains("Watch the herd"));
    // No explicit project_dir → the default missions/<mission_id> is sent.
    assert_eq!(
        request["payload"]["context"]["project_dir"].as_str(),
        Some("missions/test-mission")
    );
    assert!(prompt.contains("missions/test-mission"));
}

/// The re-entry supervisor (WI#325 ask 3): when a tick job wedges (no
/// heartbeat within the window), the supervisor cancels it and dispatches a
/// fresh bounded job for the same tick, advancing chain_index under the same
/// mission id with a fresh job id per link.
#[tokio::test]
async fn cron_supervisor_redispatches_wedged_tick_job() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 2, 1));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");

    let first = request_rx.recv().await.expect("first dispatch captured");
    let second = timeout(TEST_BOUND * 3, request_rx.recv())
        .await
        .expect("re-dispatch after heartbeat lapse timed out")
        .expect("re-dispatch captured");
    let first_tick = &first["payload"]["context"]["cron_tick"];
    let second_tick = &second["payload"]["context"]["cron_tick"];
    assert_eq!(first_tick["chain_index"], 0);
    assert_eq!(second_tick["chain_index"], 1);
    // Same mission across the chain…
    assert_eq!(first_tick["mission_id"], "test-mission");
    assert_eq!(second_tick["mission_id"], "test-mission");
    // …but each chain link is its own observable job.
    assert_ne!(first["payload"]["task_id"], second["payload"]["task_id"]);
}

/// Task-mode workers must reject the manual cron fire path: cron ticks are a
/// mission-supervisor concept, not a per-dispatch flag (WI#325 ask 2 — the
/// mode comes from worker config).
#[tokio::test]
async fn cron_manual_fire_rejects_task_mode_worker() {
    let (request_tx, _request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));

    let err = mgr
        .fire_cron_tick_now("mock", "owner-1")
        .await
        .expect_err("task-mode worker must reject cron fire");
    assert!(matches!(
        err,
        OrchestratorError::ExternalWorkerNotCron { .. }
    ));
}

/// A cron-mode worker whose supervisor never started (e.g. invalid config)
/// reports that distinctly from a task-mode worker.
#[tokio::test]
async fn cron_manual_fire_without_supervisor_reports_not_running() {
    let (request_tx, _request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    // Cron-mode config but spawn_cron_supervisors never called.
    let mgr = Arc::new(ExternalWorkerManager::new(vec![cron_config_for(
        &url, 10, 0,
    )]));

    let err = mgr
        .fire_cron_tick_now("mock", "owner-1")
        .await
        .expect_err("missing supervisor must error");
    assert!(matches!(
        err,
        OrchestratorError::CronSupervisorNotRunning { .. }
    ));
}

/// The scheduled loop itself (not just the manual fire path) dispatches a
/// tick when the cron schedule fires, with a monotonic tick_index.
#[tokio::test]
async fn cron_scheduled_loop_fires_on_schedule() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    // Per-second schedule; spawn-time validation only checks parseability
    // (the runaway floor is enforced at config resolution, tested in
    // config::sandbox tests).
    let (_mgr, _cm, _shutdown) =
        spawn_cron_manager(cron_config_with_schedule(&url, "* * * * * *", 10, 0));

    let first = timeout(TEST_BOUND, request_rx.recv())
        .await
        .expect("first scheduled tick timed out")
        .expect("first scheduled tick captured");
    let second = timeout(TEST_BOUND, request_rx.recv())
        .await
        .expect("second scheduled tick timed out")
        .expect("second scheduled tick captured");
    let first_index = first["payload"]["context"]["cron_tick"]["tick_index"]
        .as_u64()
        .expect("tick_index");
    let second_index = second["payload"]["context"]["cron_tick"]["tick_index"]
        .as_u64()
        .expect("tick_index");
    assert!(
        second_index > first_index,
        "scheduled ticks must be monotonic: {first_index} then {second_index}"
    );
}

/// Shutdown mid-tick: the watch loop observes the shutdown signal, cancels
/// the in-flight link with the shutdown reason, and the mission loop exits.
#[tokio::test]
async fn cron_shutdown_mid_tick_cancels_running_job() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    let (mgr, cm, shutdown) = spawn_cron_manager(cron_config_for(&url, 60, 3));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let request = request_rx.recv().await.expect("dispatch captured");
    let job_id = Uuid::parse_str(
        request["payload"]["task_id"]
            .as_str()
            .expect("task_id string"),
    )
    .expect("task_id uuid");

    let _ = shutdown.send(());

    // The job must reach Cancelled with the shutdown reason, and no further
    // dispatch may follow.
    timeout(TEST_BOUND * 2, async {
        loop {
            if let Ok(ctx) = cm.get_context(job_id).await
                && ctx.state == JobState::Cancelled
            {
                return ctx;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("job never reached Cancelled after shutdown");
    let ctx = cm.get_context(job_id).await.expect("job context");
    let reason = ctx
        .transitions
        .iter()
        .rev()
        .find(|t| t.to == JobState::Cancelled)
        .and_then(|t| t.reason.clone())
        .unwrap_or_default();
    assert!(
        reason.contains("daemon shutdown"),
        "cancel reason must name the shutdown, got: {reason}"
    );
    assert!(
        timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .is_err(),
        "no further dispatch may follow a shutdown"
    );
}

/// A failed link (worker returns an error result) is re-dispatched on the
/// Failed path, not just the heartbeat-lapse path.
#[tokio::test]
async fn cron_reentry_on_failed_link() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "boom".to_string(),
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 30, 1));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");

    let first = request_rx.recv().await.expect("first dispatch captured");
    let second = timeout(TEST_BOUND, request_rx.recv())
        .await
        .expect("re-dispatch after failure timed out")
        .expect("re-dispatch captured");
    assert_eq!(first["payload"]["context"]["cron_tick"]["chain_index"], 0);
    assert_eq!(second["payload"]["context"]["cron_tick"]["chain_index"], 1);
}

/// An owner cancel of the tick job ends the tick with NO re-entry: a user
/// cancel is a deliberate stop, not a wedge.
#[tokio::test]
async fn cron_user_cancel_ends_tick_without_reentry() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    // Long heartbeat so the lapse watchdog cannot fire before the cancel.
    let config = cron_config_for(&url, 300, 3);
    #[cfg(feature = "libsql")]
    let (mgr, db, _dir, _shutdown) = spawn_recorded_cron_manager(config).await;
    #[cfg(not(feature = "libsql"))]
    let (mgr, _cm, _shutdown) = spawn_cron_manager(config);

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let request = request_rx.recv().await.expect("dispatch captured");
    let job_id = Uuid::parse_str(
        request["payload"]["task_id"]
            .as_str()
            .expect("task_id string"),
    )
    .expect("task_id uuid");

    assert!(mgr.cancel_task(job_id).await, "cancel must find the job");

    #[cfg(feature = "libsql")]
    assert_single_link_end(&db, job_id, "cancelled", &mut request_rx).await;
    #[cfg(not(feature = "libsql"))]
    assert_no_dispatch(
        &mut request_rx,
        Duration::from_secs(15),
        "a user-cancelled tick must not be re-dispatched",
    )
    .await;
}

/// The re-entry budget is honored: with max_reentries = 2 a deterministically
/// failing worker gets exactly 3 dispatches (initial + 2 re-entries), then
/// the tick is abandoned.
#[tokio::test]
async fn cron_tick_abandoned_after_max_reentries() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "boom".to_string(),
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 30, 2));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");

    for expected_chain in 0..=2u64 {
        let request = timeout(TEST_BOUND, request_rx.recv())
            .await
            .expect("dispatch timed out")
            .expect("dispatch captured");
        assert_eq!(
            request["payload"]["context"]["cron_tick"]["chain_index"],
            expected_chain
        );
    }
    // Wait for the abandonment to be recorded before asserting the negative:
    // `consecutive_abandoned == 1` only happens after `after_tick` saw an
    // `Abandoned` tick end, so the chain is provably over and no illegal
    // fourth link can still be waiting behind a backoff (WI#1182).
    await_consecutive_abandoned(
        &mgr,
        1,
        "the tick must be abandoned, not waiting to dispatch an illegal fourth link",
    )
    .await;
    assert_no_dispatch(
        &mut request_rx,
        TERMINAL_NEGATIVE_BOUND,
        "a tick past its re-entry budget must not dispatch again",
    )
    .await;
    assert_eq!(
        mgr.cron_mission_status("mock", "owner-1")
            .await
            .unwrap()
            .consecutive_abandoned,
        1,
        "the tick must be abandoned, not waiting to dispatch an illegal fourth link"
    );
}

/// CU-1 with a lock-enforcing mock: the supervisor cancels the wedged link,
/// waits for it to release the workspace, and a busy rejection retries the
/// same chain link instead of spending re-entry budget.
#[tokio::test]
async fn cron_busy_rejection_retries_without_spending_reentry_budget() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let active = std::sync::Arc::new(AtomicUsize::new(0));
    let busy_rejections = std::sync::Arc::new(AtomicUsize::new(0));
    let (url, _count) = spawn_mock_worker_async(MockBehavior::LockAwareHang {
        requests: request_tx,
        active: active.clone(),
        busy_rejections: busy_rejections.clone(),
        hold: Duration::from_secs(2),
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 2, 1));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");

    // Only lock-holding links are captured (busy rejections are not): link 1
    // (chain 0) wedges holding the lock; lapse → supervisor cancel → bounded
    // terminal wait → backoff; link 2 (chain 1) arrives while the mock still
    // holds the lock and is rejected busy (not captured); the busy retry —
    // still chain 1, a fresh job id — lands after the lock frees and is
    // captured. The retry happening at all, with chain 1 == max_reentries,
    // proves the busy rejection did not consume the re-entry budget.
    let first = request_rx.recv().await.expect("link 1 captured");
    let second = timeout(TEST_BOUND * 4, request_rx.recv())
        .await
        .expect("busy retry timed out")
        .expect("busy retry captured");

    assert_eq!(first["payload"]["context"]["cron_tick"]["chain_index"], 0);
    assert_eq!(second["payload"]["context"]["cron_tick"]["chain_index"], 1);
    assert_ne!(first["payload"]["task_id"], second["payload"]["task_id"]);
    assert_eq!(
        busy_rejections.load(Ordering::SeqCst),
        1,
        "exactly one dispatch should have hit the held workspace lock"
    );
    // The retry wedges too, lapses, and the tick is then abandoned at the
    // re-entry cap: no third link is dispatched. Wait for the abandonment to be
    // recorded first — that proves the chain ended, so no illegal third link
    // can still be waiting behind a backoff (WI#1182).
    await_consecutive_abandoned(&mgr, 1, "a tick at its re-entry cap must be abandoned").await;
    assert_no_dispatch(
        &mut request_rx,
        TERMINAL_NEGATIVE_BOUND,
        "a tick at its re-entry cap must not dispatch again",
    )
    .await;
    assert_eq!(
        mgr.cron_mission_status("mock", "owner-1")
            .await
            .unwrap()
            .consecutive_abandoned,
        1
    );
}

/// Owner-gated mission control: pause/resume/status flow through the
/// supervisor command channel, and a different owner is rejected.
#[tokio::test]
async fn cron_mission_pause_resume_status_owner_gated() {
    let (request_tx, _request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 30, 0));

    // Status of a running mission.
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert_eq!(status.mission_id, "test-mission");
    assert!(!status.paused);

    // Pause persists in live state.
    mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("pause");
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status after pause");
    assert!(status.paused);

    // A different owner may not drive the mission.
    let err = mgr
        .pause_cron_mission("mock", "someone-else", CronCommandOrigin::OwnerTool)
        .await
        .expect_err("owner gate");
    assert!(matches!(err, OrchestratorError::CronMissionNotOwned { .. }));
    let err = mgr
        .fire_cron_tick_now("mock", "someone-else")
        .await
        .expect_err("owner gate on fire");
    assert!(matches!(err, OrchestratorError::CronMissionNotOwned { .. }));

    // Resume clears the pause.
    mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("resume");
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status after resume");
    assert!(!status.paused);
}

/// WI#325 logging (ask 4): every tick transition lands in the persisted
/// `job_events` store — structured `cron_tick` on dispatch and
/// `cron_tick_end` on resolution.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_tick_events_persist_to_job_events() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    // A temp-file db: `:memory:` libsql databases are per-connection, and the
    // backend opens a fresh connection per call.
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron.db"))
        .await
        .expect("test db");
    backend.run_migrations().await.expect("migrations");
    let db: Arc<dyn Database> = Arc::new(backend);

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 30, 0)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let request = request_rx.recv().await.expect("dispatch captured");
    let job_id = Uuid::parse_str(
        request["payload"]["task_id"]
            .as_str()
            .expect("task_id string"),
    )
    .expect("task_id uuid");

    // The tick resolves asynchronously after the dispatch frame; poll the
    // store until both supervisor rows are present.
    timeout(TEST_BOUND, async {
        loop {
            let events = db
                .list_job_events(job_id, None)
                .await
                .expect("list job events");
            let has_tick = events.iter().any(|e| e.event_type == "cron_tick");
            let has_end = events.iter().any(|e| e.event_type == "cron_tick_end");
            if has_tick && has_end {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("cron events never persisted");

    let events = db.list_job_events(job_id, None).await.expect("events");
    let tick_row = events
        .iter()
        .find(|e| e.event_type == "cron_tick")
        .expect("cron_tick row");
    assert_eq!(tick_row.data["mission_id"], "test-mission");
    let end_row = events
        .iter()
        .find(|e| e.event_type == "cron_tick_end")
        .expect("cron_tick_end row");
    assert_eq!(end_row.data["outcome"], "completed");
}

// ── WI#370: outcome-matrix event persistence + retention ────────────

/// Temp-file libsql store (per-connection backends cannot share `:memory:`).
#[cfg(feature = "libsql")]
async fn cron_event_db(name: &str) -> (Arc<dyn Database>, tempfile::TempDir) {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join(name))
        .await
        .expect("test db");
    backend.run_migrations().await.expect("migrations");
    (Arc::new(backend), temp_dir)
}

#[cfg(feature = "libsql")]
async fn spawn_recorded_cron_manager(
    config: ExternalWorkerConfig,
) -> (
    Arc<ExternalWorkerManager>,
    Arc<dyn Database>,
    tempfile::TempDir,
    tokio::sync::broadcast::Sender<()>,
) {
    let (db, dir) = cron_event_db("single-link.db").await;
    let (events, _) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![config])
            .with_event_deps(events, Arc::new(ContextManager::new(16)))
            .with_store(db.clone()),
    );
    let (shutdown, rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", rx);
    (mgr, db, dir, shutdown)
}

/// Eviction also happens *before* a retry. Watch the first job through its
/// terminal outcome, including any intervening backoff, and reject extra links.
#[cfg(feature = "libsql")]
async fn assert_single_link_end(
    db: &Arc<dyn Database>,
    first: Uuid,
    expected: &str,
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
) {
    use lunarwing::orchestrator::cron_worker::cron_tick_title_prefix;

    tokio::select! {
        _ = requests.recv() => panic!("unexpected re-dispatch before {expected}"),
        end = await_cron_event(db, first, "cron_tick_end") => {
            assert_eq!(end["outcome"], expected);
            assert_eq!(end["tick_index"], 0);
        }
    }
    let prefix = cron_tick_title_prefix("test-mission");
    let ticks = db
        .list_cron_mission_ticks("owner-1", "external:mock", &prefix)
        .await
        .expect("mission ticks");
    assert_eq!(ticks.len(), 1, "only the first link may dispatch");
    assert_eq!(ticks[0].id, first);
    assert!(requests.is_empty(), "extra dispatch at {expected}");
}

/// Poll the store until `job_id` has a persisted event of `event_type`,
/// returning its data (WI#370 assertions are DB-backed, not log-backed).
#[cfg(feature = "libsql")]
async fn await_cron_event(
    db: &Arc<dyn Database>,
    job_id: Uuid,
    event_type: &str,
) -> serde_json::Value {
    tokio::time::timeout(TEST_BOUND, async {
        loop {
            let events = db
                .list_job_events(job_id, None)
                .await
                .expect("list job events");
            if let Some(row) = events.iter().find(|e| e.event_type == event_type) {
                return row.data.clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{event_type} never persisted for job {job_id}"))
}

/// Used only by the libsql-gated WI#370 tests below; hard-gated so a
/// postgres-only compile of this target sees no dead-code warning (WI#387
/// idiom).
#[cfg(feature = "libsql")]
fn captured_task_id(request: &serde_json::Value) -> Uuid {
    Uuid::parse_str(
        request["payload"]["task_id"]
            .as_str()
            .expect("task_id string"),
    )
    .expect("task_id uuid")
}

/// WI#370 outcome matrix: a retryable failed link persists a `cron_reentry`
/// event (kind=reentry) on the failed link, and the exhausted chain persists
/// `cron_tick_end` outcome=abandoned on its final link.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_reentry_and_abandoned_tick_end_events_persist() {
    let (db, _guard) = cron_event_db("cron-reentry-events.db").await;
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "transient boom".to_string(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 30, 1)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let first = request_rx.recv().await.expect("link 1 captured");
    let first_id = captured_task_id(&first);
    let second = timeout(TEST_BOUND * 3, request_rx.recv())
        .await
        .expect("re-dispatch timed out")
        .expect("link 2 captured");
    let second_id = captured_task_id(&second);
    assert_ne!(first_id, second_id);

    let reentry = await_cron_event(&db, first_id, "cron_reentry").await;
    assert_eq!(reentry["kind"], "reentry");
    assert_eq!(reentry["mission_id"], "test-mission");
    let end = await_cron_event(&db, second_id, "cron_tick_end").await;
    assert_eq!(end["outcome"], "abandoned");
}

/// WI#370 outcome matrix: three consecutive abandons trip the circuit
/// breaker, and the trip itself is a persisted `cron_paused` event with
/// origin=circuit_breaker on the third tick's job (owner-origin pauses are
/// covered by the restart/recovery tests).
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_breaker_pause_event_persists_with_circuit_breaker_origin() {
    let (db, _guard) = cron_event_db("cron-breaker-events.db").await;
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "timeout_ms must be an integer between 1 and 14400000".to_string(),
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 30, 5)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    let mut last_job = None;
    for tick in 1..=3u32 {
        timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
            .await
            .expect("tick timed out")
            .expect("tick errored");
        let request = request_rx.recv().await.expect("dispatch captured");
        let job_id = captured_task_id(&request);
        // Waiting for each tick's end keeps the fires serialized on real
        // resolutions (the command channel serializes them anyway).
        let end = await_cron_event(&db, job_id, "cron_tick_end").await;
        assert_eq!(end["outcome"], "abandoned", "tick {tick}");
        last_job = Some(job_id);
    }

    let paused = await_cron_event(&db, last_job.expect("third tick job"), "cron_paused").await;
    assert_eq!(paused["origin"], "circuit_breaker");
    assert_eq!(paused["consecutive_abandoned"], 3);
    assert_eq!(paused["mission_id"], "test-mission");
    assert_eq!(
        paused["durable"].as_bool(),
        Some(true),
        "libsql writes must succeed in this fixture"
    );
}

/// WI#370 outcome matrix: an owner pause observed at a chain-link boundary
/// persists `cron_tick_end` outcome=paused on the stopped link so the tick
/// does not look lost.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_paused_tick_end_event_persists() {
    let (db, _guard) = cron_event_db("cron-paused-end.db").await;
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 2, 3)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let first = request_rx.recv().await.expect("link 1 captured");
    let first_id = captured_task_id(&first);

    mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("pause");

    // Link 1 lapses (~2s), is cancelled, and the chain stops at the boundary
    // instead of re-dispatching: the end event records outcome=paused.
    let end = await_cron_event(&db, first_id, "cron_tick_end").await;
    assert_eq!(end["outcome"], "paused");
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert!(status.paused);
    assert_eq!(
        status.consecutive_abandoned, 0,
        "a paused tick is resolved, not abandoned"
    );
}

/// WI#370 outcome matrix: exhausting the busy-retry budget persists
/// `cron_tick_end` outcome=skipped_busy on the last busy-rejected link, and
/// the skip must not feed the circuit breaker (contention is not mission
/// failure). Advance only this test runtime's clock during retry backoffs.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_skipped_busy_tick_end_event_persists() {
    use lunarwing::orchestrator::cron_worker::cron_tick_title_prefix;

    let (db, _guard) = cron_event_db("cron-skipped-busy.db").await;
    let (request_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let active = std::sync::Arc::new(AtomicUsize::new(0));
    let busy_rejections = std::sync::Arc::new(AtomicUsize::new(0));
    let (url, _count) = spawn_mock_worker_async(MockBehavior::LockAwareHang {
        requests: request_tx,
        active: active.clone(),
        busy_rejections: busy_rejections.clone(),
        // Outlast the full busy-retry backoff chain so every re-dispatch is
        // rejected until MAX_BUSY_RETRIES (5) is exhausted.
        hold: TEST_BOUND * 3,
    })
    .await;
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 2, 8)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");

    // Busy-rejected links are not captured on the request channel; scan the
    // mission's tick rows for the persisted skipped_busy end.
    let prefix = cron_tick_title_prefix("test-mission");
    let skipped = tokio::time::timeout(TEST_BOUND * 6, async {
        let mut advanced = std::collections::HashSet::new();
        loop {
            let ticks = db
                .list_cron_mission_ticks("owner-1", "external:mock", &prefix)
                .await
                .expect("mission ticks");
            for tick in &ticks {
                let events = db
                    .list_job_events(tick.id, None)
                    .await
                    .expect("tick events");
                if let Some(row) = events.iter().find(|e| e.event_type == "cron_tick_end")
                    && row.data["outcome"] == "skipped_busy"
                {
                    assert_eq!(row.data["chain_index"], 1);
                    return tick.id;
                }
                // There is one initial re-entry, then five busy retries.
                // Only jump after the retry is recorded and the old link
                // evicted, never while doing socket I/O on a new link.
                if let Some(retry) = events.iter().find(|e| e.event_type == "cron_reentry")
                    && context_manager.get_context(tick.id).await.is_err()
                    && advanced.insert(tick.id)
                {
                    let attempt = retry.data["busy_retry"].as_u64().unwrap_or(1);
                    let seconds = (2u64 << attempt.min(5)).min(60);
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(seconds)).await;
                    tokio::time::resume();
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("skipped_busy tick end never persisted");

    assert_eq!(
        busy_rejections.load(Ordering::SeqCst),
        6,
        "one busy rejection plus five retries, without spending another re-entry"
    );
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert_eq!(
        status.consecutive_abandoned, 0,
        "a skipped-busy tick must not feed the circuit breaker"
    );
    assert!(!status.paused);
    let _ = skipped;
}

/// Seed one terminal cron tick row (title = the supervisor-authored prompt
/// prefix) with a `cron_tick`/`cron_tick_end` event pair, `age` in the past.
#[cfg(feature = "libsql")]
async fn seed_tick_row(
    db: &Arc<dyn Database>,
    id: Uuid,
    owner: &str,
    mission: &str,
    age_secs: i64,
) {
    use lunarwing::orchestrator::cron_worker::cron_tick_title_prefix;

    let created = chrono::Utc::now() - chrono::Duration::seconds(age_secs);
    db.save_sandbox_job(&lunarwing::history::SandboxJobRecord {
        id,
        task: format!(
            "{}, firing on cron schedule 'seeded'",
            cron_tick_title_prefix(mission)
        ),
        status: "completed".to_string(),
        user_id: owner.to_string(),
        project_dir: format!("missions/{mission}"),
        success: Some(true),
        failure_reason: None,
        created_at: created,
        started_at: Some(created),
        completed_at: Some(created),
        credential_grants_json: "[]".to_string(),
        job_mode: "external:mock".to_string(),
    })
    .await
    .expect("seed tick row");
    db.save_job_event(
        id,
        "cron_tick",
        &serde_json::json!({ "mission_id": mission }),
    )
    .await
    .expect("seed cron_tick event");
    db.save_job_event(
        id,
        "cron_tick_end",
        &serde_json::json!({ "mission_id": mission, "outcome": "completed" }),
    )
    .await
    .expect("seed cron_tick_end event");
}

/// WI#370 retention: the supervisor's STARTUP sweep bounds the mission's
/// seeded tick rows to the configured window, always keeps the persisted
/// last-job anchor (even outside the window), never touches ordinary jobs,
/// other missions' ticks, or other owners' rows, and deletes `job_events`
/// with their row so no orphan events remain.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_retention_startup_sweep_bounds_seeded_rows() {
    use lunarwing::orchestrator::cron_worker::cron_tick_title_prefix;

    let (db, _guard) = cron_event_db("cron-retention-startup.db").await;
    let oldest = Uuid::new_v4();
    let middle = Uuid::new_v4();
    let newest = Uuid::new_v4();
    seed_tick_row(&db, oldest, "owner-1", "test-mission", 300).await;
    seed_tick_row(&db, middle, "owner-1", "test-mission", 200).await;
    seed_tick_row(&db, newest, "owner-1", "test-mission", 100).await;
    // Negative controls: same worker + owner, but not this mission's ticks.
    let ordinary = Uuid::new_v4();
    db.save_sandbox_job(&lunarwing::history::SandboxJobRecord {
        id: ordinary,
        task: "Ordinary task-mode job".to_string(),
        status: "completed".to_string(),
        user_id: "owner-1".to_string(),
        project_dir: String::new(),
        success: Some(true),
        failure_reason: None,
        created_at: chrono::Utc::now(),
        started_at: None,
        completed_at: None,
        credential_grants_json: "[]".to_string(),
        job_mode: "external:mock".to_string(),
    })
    .await
    .expect("seed ordinary row");
    let other_mission = Uuid::new_v4();
    seed_tick_row(&db, other_mission, "owner-1", "other-mission", 250).await;
    let other_owner = Uuid::new_v4();
    seed_tick_row(&db, other_owner, "owner-2", "test-mission", 250).await;

    // Anchor = the OLDEST row: pins that the anchor survives even outside
    // the newest-N window (DQ-6).
    db.set_setting(
        "owner-1",
        "cron-mission:test-mission:last-job",
        &serde_json::json!(oldest.to_string()),
    )
    .await
    .expect("seed anchor setting");

    // retain_last_ticks = 1: after the startup sweep only the newest row and
    // the anchor row may remain.
    let (request_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let mut config = cron_config_for(&url, 30, 0);
    config.cron.as_mut().expect("cron block").retain_last_ticks = Some(1);
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![config])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    let prefix = cron_tick_title_prefix("test-mission");
    tokio::time::timeout(TEST_BOUND, async {
        loop {
            let ticks = db
                .list_cron_mission_ticks("owner-1", "external:mock", &prefix)
                .await
                .expect("mission ticks");
            if ticks.len() <= 2 {
                return ticks;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("startup retention sweep never bounded the mission rows");

    // The middle row is gone with its events (no orphans); the newest row
    // and the out-of-window anchor survive with theirs.
    assert!(
        db.get_sandbox_job(middle)
            .await
            .expect("middle row")
            .is_none(),
        "the middle row is beyond keep(1) and is not the anchor"
    );
    assert!(
        db.list_job_events(middle, None)
            .await
            .expect("events")
            .is_empty(),
        "deleted rows must not leave orphan job_events"
    );
    for kept in [newest, oldest] {
        assert!(db.get_sandbox_job(kept).await.expect("kept row").is_some());
        assert!(
            !db.list_job_events(kept, None)
                .await
                .expect("events")
                .is_empty(),
            "kept rows keep their events"
        );
    }
    // Negative controls are untouched.
    for untouched in [ordinary, other_mission, other_owner] {
        assert!(
            db.get_sandbox_job(untouched).await.expect("row").is_some(),
            "retention must not touch ordinary/other-mission/other-owner rows"
        );
    }
    // The anchor row still backs the persisted setting.
    let anchor = db
        .get_setting("owner-1", "cron-mission:test-mission:last-job")
        .await
        .expect("anchor setting")
        .expect("anchor setting present");
    assert_eq!(anchor.as_str(), Some(oldest.to_string().as_str()));
}

/// WI#370 retention end-to-end: live ticks accumulate rows only up to the
/// window (the sweep runs after every tick), the newest tick and its events
/// survive, and the persisted anchor follows the newest tick.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_retention_after_each_tick_keeps_anchor_following() {
    use lunarwing::orchestrator::cron_worker::cron_tick_title_prefix;

    let (db, _guard) = cron_event_db("cron-retention-live.db").await;
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let mut config = cron_config_for(&url, 30, 0);
    config.cron.as_mut().expect("cron block").retain_last_ticks = Some(1);
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![config])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    let _ = shutdown_tx;

    let mut last_job = None;
    for tick in 0..3 {
        timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
            .await
            .expect("tick timed out")
            .expect("tick errored");
        let request = request_rx.recv().await.expect("dispatch captured");
        let job_id = captured_task_id(&request);
        // Wait for the tick's end (and thus this tick's sweep trigger).
        let end = await_cron_event(&db, job_id, "cron_tick_end").await;
        assert_eq!(end["outcome"], "completed", "tick {tick}");
        last_job = Some(job_id);
    }
    let last_job = last_job.expect("fired ticks");

    let prefix = cron_tick_title_prefix("test-mission");
    let ticks = tokio::time::timeout(TEST_BOUND, async {
        loop {
            let ticks = db
                .list_cron_mission_ticks("owner-1", "external:mock", &prefix)
                .await
                .expect("mission ticks");
            // keep(1) + the anchor, which IS the newest tick here.
            if ticks.len() <= 1 {
                return ticks;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("post-tick retention never bounded the mission rows");
    assert_eq!(
        ticks.len(),
        1,
        "keep(1) with anchor == newest leaves one row"
    );
    assert_eq!(ticks[0].id, last_job);
    // The newest tick keeps its full supervisor record, and the anchor
    // setting points at it.
    let events = db
        .list_job_events(last_job, None)
        .await
        .expect("last tick events");
    assert!(events.iter().any(|e| e.event_type == "cron_tick"));
    assert!(events.iter().any(|e| e.event_type == "cron_tick_end"));
    let anchor = db
        .get_setting("owner-1", "cron-mission:test-mission:last-job")
        .await
        .expect("anchor setting")
        .expect("anchor setting present");
    assert_eq!(anchor.as_str(), Some(last_job.to_string().as_str()));
}

/// MR !1522 DE-3: owner commands are serviced while a tick chain is running
/// — status and pause must answer immediately, not after the chain ends.
/// (On the pre-fix loop this test timed out: `run_tick` was awaited inside
/// the sleep arm, so the command channel was not polled during a tick.)
#[tokio::test]
async fn cron_status_and_pause_answer_during_running_tick() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    // Long heartbeat: the link stays "alive" for the whole test, so the tick
    // chain is in its watch phase when the commands arrive.
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 300, 3));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    request_rx.recv().await.expect("dispatch captured");

    // Status during the running tick answers promptly.
    let status = timeout(TEST_BOUND, mgr.cron_mission_status("mock", "owner-1"))
        .await
        .expect("status starved by the running tick")
        .expect("status");
    assert_eq!(status.mission_id, "test-mission");
    assert!(!status.paused);

    // Pause during the running tick applies immediately...
    timeout(
        TEST_BOUND,
        mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool),
    )
    .await
    .expect("pause starved by the running tick")
    .expect("pause");
    let status = timeout(TEST_BOUND, mgr.cron_mission_status("mock", "owner-1"))
        .await
        .expect("status starved")
        .expect("status");
    assert!(status.paused);

    // ...and resume restores it (also immediately).
    timeout(
        TEST_BOUND,
        mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool),
    )
    .await
    .expect("resume starved")
    .expect("resume");
    let status = timeout(TEST_BOUND, mgr.cron_mission_status("mock", "owner-1"))
        .await
        .expect("status starved")
        .expect("status");
    assert!(!status.paused);
}

/// MR !1522 DE-3: an owner pause stops the re-entry chain at the next link
/// boundary — a wedged link that lapses while paused is NOT re-dispatched.
#[tokio::test]
async fn cron_pause_stops_pending_reentries() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureHang {
        requests: request_tx,
    })
    .await;
    // Short heartbeat so the link lapses quickly; re-entries would follow.
    let config = cron_config_for(&url, 2, 3);
    #[cfg(feature = "libsql")]
    let (mgr, db, _dir, _shutdown) = spawn_recorded_cron_manager(config).await;
    #[cfg(not(feature = "libsql"))]
    let (mgr, _cm, _shutdown) = spawn_cron_manager(config);

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let _first = request_rx.recv().await.expect("link 1 captured");

    mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("pause");

    #[cfg(feature = "libsql")]
    assert_single_link_end(&db, captured_task_id(&_first), "paused", &mut request_rx).await;
    #[cfg(not(feature = "libsql"))]
    assert_no_dispatch(
        &mut request_rx,
        Duration::from_secs(30),
        "a paused mission must not re-dispatch its tick chain",
    )
    .await;
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert!(status.paused);
}

/// MR !1522 DE-6: a non-retryable worker rejection abandons the tick with NO
/// re-dispatch, and three consecutive abandons trip the circuit breaker into
/// a persisted owner-visible pause.
#[tokio::test]
async fn cron_non_retryable_abandons_and_breaker_trips() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "timeout_ms must be an integer between 1 and 14400000".to_string(),
    })
    .await;
    // High re-entry budget: if non-retryable classification regressed, the
    // tick would re-dispatch several times instead of abandoning at once.
    let (mgr, _cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 30, 5));

    for tick in 1..=3u32 {
        timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
            .await
            .expect("tick timed out")
            .expect("tick errored");
        let request = timeout(TEST_BOUND, request_rx.recv())
            .await
            .expect("dispatch timed out")
            .expect("dispatch captured");
        assert_eq!(
            request["payload"]["context"]["cron_tick"]["chain_index"], 0,
            "tick {tick}: a non-retryable rejection must not re-dispatch"
        );
        // A retrying chain could also end in abandonment. Check its
        // completed count AND the queue for any extra dispatches.
        await_consecutive_abandoned(
            &mgr,
            tick,
            &format!("tick {tick}: non-retryable rejection must abandon immediately"),
        )
        .await;
        assert_no_dispatch(
            &mut request_rx,
            TERMINAL_NEGATIVE_BOUND,
            &format!("tick {tick}: non-retryable rejection must not re-dispatch"),
        )
        .await;
        let status = mgr
            .cron_mission_status("mock", "owner-1")
            .await
            .expect("status");
        assert_eq!(status.consecutive_abandoned, tick, "tick {tick}");
    }

    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert!(
        status.paused,
        "circuit breaker must pause the mission after 3 consecutive abandons"
    );

    // Owner resume clears the breaker (and is how the mission recovers).
    mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("resume");
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status");
    assert!(!status.paused);
    assert_eq!(status.consecutive_abandoned, 0);
}

/// MR !1522 DE-6: a terminal tick job's in-memory context is evicted so a
/// long-lived mission cannot grow the ContextManager without bound (the DB
/// record remains the durable log).
#[tokio::test]
async fn cron_tick_context_is_evicted_after_resolution() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let (mgr, cm, _shutdown) = spawn_cron_manager(cron_config_for(&url, 30, 0));

    timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
        .await
        .expect("tick timed out")
        .expect("tick errored");
    let request = request_rx.recv().await.expect("dispatch captured");
    let job_id = Uuid::parse_str(
        request["payload"]["task_id"]
            .as_str()
            .expect("task_id string"),
    )
    .expect("task_id uuid");

    // The Capture mock completes the job; the supervisor then persists the
    // tick end and evicts the context.
    timeout(TEST_BOUND, async {
        loop {
            if cm.get_context(job_id).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("terminal tick context was never evicted");
}

/// MR !1522 DE-9: for a non-owner caller the gate returns one uniform
/// `CronMissionNotOwned` error whether the named worker is cron-mode with a
/// live supervisor, a nonexistent worker, or plain task-mode —
/// the error surface must not reveal worker modes. The owner still gets the
/// precise distinctions.
#[tokio::test]
async fn cron_owner_gate_is_uniform_for_non_owners() {
    let (request_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    let mut plain = config_for(&url);
    plain.name = "plain".to_string();
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_for(&url, 30, 0), plain])
            .with_event_deps(event_tx, Arc::clone(&context_manager)),
    );
    let (_shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);

    for worker in ["mock", "plain", "nonexistent"] {
        let err = mgr
            .fire_cron_tick_now(worker, "someone-else")
            .await
            .expect_err("non-owner must be rejected");
        assert!(
            matches!(err, OrchestratorError::CronMissionNotOwned { .. }),
            "non-owner probing {worker} must get the uniform not-owned error, got: {err}"
        );
    }
    // The owner retains the precise distinctions.
    let err = mgr
        .fire_cron_tick_now("plain", "owner-1")
        .await
        .expect_err("task-mode worker must reject cron fire");
    assert!(matches!(
        err,
        OrchestratorError::ExternalWorkerNotCron { .. }
    ));
    mgr.fire_cron_tick_now("mock", "owner-1")
        .await
        .expect("owner fire on cron worker succeeds");
}

/// WI#375 DR-7: shared first-incarnation flow for the restart-persistence
/// tests. Runs a per-second mission over `db` until two ticks have fired
/// (draining both captured worker requests), pauses it, waits until the
/// pause is applied, then shuts the supervisor down. The caller restarts a
/// second manager over the same store and makes its own assertions.
#[cfg(feature = "libsql")]
async fn run_two_ticks_then_pause_and_shutdown(
    db: &Arc<dyn Database>,
    url: &str,
    request_rx: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
) {
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_with_schedule(url, "* * * * * *", 30, 0)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);

    timeout(TEST_BOUND * 2, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status");
            if status.tick_index >= 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("two scheduled ticks never fired");
    for _ in 0..2 {
        timeout(TEST_BOUND, request_rx.recv())
            .await
            .unwrap()
            .expect("persisted tick reached worker");
    }
    mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("pause");
    // pause_cron_mission returns when the command is queued, not applied:
    // wait until status reflects the pause (which is ordered after the
    // persisted write in the supervisor's command handling) before teardown,
    // so the shutdown broadcast cannot win the select race against it.
    timeout(TEST_BOUND, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status");
            if status.paused {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("pause was never applied");
    let _ = shutdown.send(());
    drop(mgr);
}

/// WI#375 DR-7: restart a mission supervisor over an existing store (the
/// shared "second incarnation" of the restart-persistence tests).
#[cfg(feature = "libsql")]
fn restart_cron_manager(
    db: &Arc<dyn Database>,
    url: &str,
) -> (
    Arc<ExternalWorkerManager>,
    tokio::sync::broadcast::Sender<()>,
) {
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_with_schedule(url, "* * * * * *", 30, 0)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    (mgr, shutdown)
}

/// MR !1522 DE-6: the persisted pause flag and tick counter survive a
/// supervisor restart — the mission resumes paused with its tick index
/// intact instead of silently resuming from zero.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_pause_and_tick_counter_survive_restart() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-restart.db"))
        .await
        .expect("test db");
    backend.run_migrations().await.expect("migrations");
    let db: Arc<dyn Database> = Arc::new(backend);

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    run_two_ticks_then_pause_and_shutdown(&db, &url, &mut request_rx).await;

    // Second incarnation over the same store: paused and tick_index persist.
    let (mgr, shutdown) = restart_cron_manager(&db, &url);
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status after restart");
    assert!(status.paused, "persisted pause must survive the restart");
    assert!(
        status.tick_index >= 2,
        "persisted tick counter must survive the restart, got {}",
        status.tick_index
    );
    let _ = shutdown.send(());
}

/// MR !1531 DN-4 / DO-4: after a restart, resume still uses the last real
/// job row as its audit anchor — the persisted lifecycle events land on the
/// pre-shutdown tick job. Status drains the command before reading the
/// store. Split out of `cron_pause_and_tick_counter_survive_restart`
/// (WI#375 DR-7).
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_resume_after_restart_anchors_events_to_last_job() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-restart-anchor.db"))
        .await
        .expect("test db");
    backend.run_migrations().await.expect("migrations");
    let db: Arc<dyn Database> = Arc::new(backend);

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    run_two_ticks_then_pause_and_shutdown(&db, &url, &mut request_rx).await;

    let (mgr, shutdown) = restart_cron_manager(&db, &url);
    let job_id: Uuid = serde_json::from_value(
        db.get_setting("owner-1", "cron-mission:test-mission:last-job")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .unwrap();
    assert!(
        !mgr.cron_mission_status("mock", "owner-1")
            .await
            .unwrap()
            .paused
    );
    let events = db.list_job_events(job_id, None).await.unwrap();
    for kind in ["cron_paused", "cron_resumed"] {
        assert!(
            events
                .iter()
                .any(|event| event.event_type == kind && event.data["origin"] == "owner_tool"),
            "missing persisted {kind} lifecycle event"
        );
    }
    let _ = shutdown.send(());
}

/// MR !1531 DR-2 / DN-6: when the job-row write fails, the tick must end
/// without the worker ever being asked to run — a failed persist prevents
/// dispatch. Sabotages only the `agent_jobs` table; the settings store
/// (pause flag / tick counter) keeps working so the supervisor stays alive.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_tick_with_failing_job_persistence_never_dispatches() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-persist-fail.db"))
        .await
        .expect("test db");
    backend.run_migrations().await.expect("migrations");
    backend
        .shared_db()
        .connect()
        .expect("raw connection")
        .execute("ALTER TABLE agent_jobs RENAME TO agent_jobs_sabotaged", ())
        .await
        .expect("sabotage agent_jobs");
    let db: Arc<dyn Database> = Arc::new(backend);
    // WI#375 DR-2: the job_events FK would mask orphan-event writes, so count
    // attempts through the recording decorator instead of reading rows.
    let recording = Arc::new(lunarwing::db::recording::RecordingDb::new(db));
    let db: Arc<dyn Database> = recording.clone();

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;

    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_with_schedule(&url, "* * * * * *", 30, 0)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db),
    );
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);

    // A tick fires (the counter advances) but no request may reach the worker.
    timeout(TEST_BOUND * 2, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status");
            if status.tick_index >= 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no tick fired");
    // Give the capacity-retry loop room to misbehave: three more seconds with
    // no request proves dispatch is gated on the persisted job row.
    let leak = timeout(Duration::from_secs(3), request_rx.recv()).await;
    assert!(
        leak.is_err(),
        "worker received a dispatch despite the failed job-row persist: {leak:?}"
    );
    // DN-6's no-orphan-event half: no save_job_event attempt may be made for
    // a job whose row was never persisted (the FK would mask the write).
    assert!(
        recording.job_event_attempts().is_empty(),
        "save_job_event attempted for an unpersisted job: {:?}",
        recording.job_event_attempts()
    );
    let _ = shutdown.send(());
}

/// WI#371: a store-backed cron manager on a DAILY schedule — no scheduled
/// tick can fire during the test, so only manual fires/commands drive state.
#[cfg(feature = "libsql")]
fn spawn_stored_cron_manager_daily(
    db: &Arc<dyn Database>,
    url: &str,
) -> (
    Arc<ExternalWorkerManager>,
    tokio::sync::broadcast::Sender<()>,
) {
    let context_manager = Arc::new(ContextManager::new(16));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        ExternalWorkerManager::new(vec![cron_config_with_schedule(url, "0 15 10 * * *", 30, 0)])
            .with_event_deps(event_tx, Arc::clone(&context_manager))
            .with_store(db.clone()),
    );
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", shutdown_rx);
    (mgr, shutdown)
}

/// WI#371: wait until the persisted atomic control-state row reads exactly as
/// expected — the durable-state assertion for the restart/write tests.
#[cfg(feature = "libsql")]
async fn await_control_row(db: &Arc<dyn Database>, paused: bool, consecutive_abandoned: u32) {
    let expected = serde_json::json!({
        "paused": paused,
        "consecutive_abandoned": consecutive_abandoned,
    });
    timeout(TEST_BOUND, async {
        loop {
            if let Ok(Some(row)) = db
                .get_setting("owner-1", "cron-mission:test-mission:control")
                .await
                && row == expected
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("control row never reached the expected durable state");
}

/// WI#371 AC1: a settings-store READ failure starts the mission paused with
/// the actionable fault on its status — never a silent resume — and no tick
/// fires. Healing the store lets the owner's resume become durable again.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_state_read_failure_starts_paused_and_recovers_on_resume() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;
    use lunarwing::db::recording::FaultingSettingsDb;

    let temp_dir = tempfile::tempdir().expect("temp dir"); // safety: test
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-read-fail.db"))
        .await
        .expect("test db"); // safety: test
    backend.run_migrations().await.expect("migrations"); // safety: test
    let faulting = Arc::new(FaultingSettingsDb::new(
        Arc::new(backend) as Arc<dyn Database>,
        "cron-mission:",
    ));
    faulting.set_fail_reads(true);
    let db: Arc<dyn Database> = faulting.clone();

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;

    let (mgr, shutdown) = restart_cron_manager(&db, &url);

    // Fail-closed: paused with the fault reported on the status reply.
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status"); // safety: test
    assert!(
        status.paused,
        "a control-state read failure must start the mission paused"
    );
    let fault = status
        .durability_error
        .as_deref()
        .expect("the read fault must be reported on the status"); // safety: test
    assert!(
        fault.contains("failed to read cron mission control state"),
        "the fault must be actionable, got: {fault}"
    );
    // The schedule fires every second; a fail-closed mission must never fire.
    assert!(
        timeout(Duration::from_secs(3), request_rx.recv())
            .await
            .is_err(),
        "a fail-closed mission dispatched a tick"
    );

    // Heal the reads; the owner's resume persists and clears the fault.
    faulting.set_fail_reads(false);
    mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("resume"); // safety: test
    timeout(TEST_BOUND, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status"); // safety: test
            if !status.paused && status.durability_error.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("resume never became durable");
    let _ = shutdown.send(());
}

/// WI#371 AC3/AC4: a pause whose control-state write exhausts its bounded
/// retries is applied live but REPORTED as not durable (never claimed as
/// persisted); after the store heals, the owner's resume is durable again.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_pause_write_exhaustion_is_reported_to_control_callers() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;
    use lunarwing::db::recording::FaultingSettingsDb;

    let temp_dir = tempfile::tempdir().expect("temp dir"); // safety: test
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-write-fail.db"))
        .await
        .expect("test db"); // safety: test
    backend.run_migrations().await.expect("migrations"); // safety: test
    let faulting = Arc::new(FaultingSettingsDb::new(
        Arc::new(backend) as Arc<dyn Database>,
        "cron-mission:test-mission:control",
    ));
    let db: Arc<dyn Database> = faulting.clone();

    let (request_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Capture {
        requests: request_tx,
    })
    .await;
    // Daily schedule: no scheduled tick can spend the injected write budget.
    let (mgr, shutdown) = spawn_stored_cron_manager_daily(&db, &url);

    faulting.fail_next_writes(10);
    mgr.pause_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("pause"); // safety: test
    timeout(TEST_BOUND, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status"); // safety: test
            if status.paused && status.durability_error.is_some() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the exhausted pause write was never reported");
    // PERSIST_MAX_ATTEMPTS (cron_worker.rs): initial + 3 bounded retries.
    assert_eq!(
        faulting.write_attempts().len(),
        4,
        "the write must stop at the bounded retry budget: {:?}",
        faulting.write_attempts()
    );
    assert!(
        db.get_setting("owner-1", "cron-mission:test-mission:control")
            .await
            .expect("read") // safety: test
            .is_none(),
        "an exhausted write must not leave a persisted row claiming success"
    );

    // Heal the store; the owner's resume writes durably and clears the fault.
    faulting.fail_next_writes(0);
    mgr.resume_cron_mission("mock", "owner-1", CronCommandOrigin::OwnerTool)
        .await
        .expect("resume"); // safety: test
    timeout(TEST_BOUND, async {
        loop {
            let status = mgr
                .cron_mission_status("mock", "owner-1")
                .await
                .expect("status"); // safety: test
            if !status.paused && status.durability_error.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("resume never became durable");
    await_control_row(&db, false, 0).await;
    let _ = shutdown.send(());
}

/// WI#371 AC2/AC4: the consecutive-abandon counter is durable across
/// supervisor restarts — restart after 1 and 2 abandoned ticks resumes the
/// count, the 3rd abandon trips the breaker into a persisted pause, and a
/// further restart still shows the tripped state.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_breaker_counter_survives_restart_between_abandons() {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    let temp_dir = tempfile::tempdir().expect("temp dir"); // safety: test
    let backend = LibSqlBackend::new_local(&temp_dir.path().join("cron-breaker-restart.db"))
        .await
        .expect("test db"); // safety: test
    backend.run_migrations().await.expect("migrations"); // safety: test
    let db: Arc<dyn Database> = Arc::new(backend);

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::CaptureFail {
        requests: request_tx,
        error: "timeout_ms must be an integer between 1 and 14400000".to_string(),
    })
    .await;

    for expected in 1..=3u32 {
        let (mgr, shutdown) = spawn_stored_cron_manager_daily(&db, &url);
        timeout(TEST_BOUND, mgr.fire_cron_tick_now("mock", "owner-1"))
            .await
            .expect("tick timed out")
            .expect("tick errored");
        let request = timeout(TEST_BOUND, request_rx.recv())
            .await
            .expect("dispatch timed out")
            .expect("dispatch captured");
        assert_eq!(request["payload"]["context"]["cron_tick"]["chain_index"], 0);
        // The abandon is recorded in the atomic control row (durable proof),
        // and the live status agrees.
        await_control_row(&db, expected >= 3, expected).await;
        let status = mgr
            .cron_mission_status("mock", "owner-1")
            .await
            .expect("status"); // safety: test
        assert_eq!(status.consecutive_abandoned, expected);
        assert_eq!(status.paused, expected >= 3);
        assert!(status.durability_error.is_none());
        let _ = shutdown.send(());
        drop(mgr);
    }

    // One more restart: the tripped breaker and its counter are both durable.
    let (mgr, shutdown) = spawn_stored_cron_manager_daily(&db, &url);
    let status = mgr
        .cron_mission_status("mock", "owner-1")
        .await
        .expect("status after restart"); // safety: test
    assert!(
        status.paused,
        "the tripped breaker must survive the restart"
    );
    assert_eq!(status.consecutive_abandoned, 3);
    assert!(status.durability_error.is_none());
    let _ = shutdown.send(());
}

#[cfg(feature = "libsql")]
async fn assert_cron_gateway_auth(client: &reqwest::Client, addr: std::net::SocketAddr) {
    let url = format!("http://{addr}/api/workers/mock/cron");
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .post(format!("{url}?token=owner-test-token"))
            .json(&serde_json::json!({"action":"resume"}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    for worker in ["mock", "nonexistent"] {
        let endpoint = format!("http://{addr}/api/workers/{worker}/cron");
        assert_eq!(
            client
                .get(&endpoint)
                .bearer_auth("other-test-token")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            client
                .post(&endpoint)
                .bearer_auth("other-test-token")
                .json(&serde_json::json!({"action":"resume"}))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        client
            .post(&url)
            .bearer_auth("owner-test-token")
            .json(&serde_json::json!({"action":"resume", "user_id":"other"}))
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
}

/// DN-3: recovery uses the authenticated gateway independently of either LLM
/// engine. No chat turn or model/tool invocation participates in this route.
/// WI#371: the seeded legacy `paused` flag still applies (read-only fallback),
/// and mutations are asserted against the atomic `control` row.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_gateway_recovers_persisted_pause_and_rejects_nonowners() {
    use std::collections::HashMap;

    use lunarwing::channels::web::{
        auth::{MultiAuthState, UserIdentity},
        test_helpers::TestGatewayBuilder,
    };
    use lunarwing::db::{Database, libsql::LibSqlBackend};

    let dir = tempfile::tempdir().unwrap();
    let backend = LibSqlBackend::new_local(&dir.path().join("recovery.db"))
        .await
        .unwrap();
    backend.run_migrations().await.unwrap();
    let db: Arc<dyn Database> = Arc::new(backend);
    db.set_setting(
        "owner-1",
        "cron-mission:test-mission:paused",
        &serde_json::json!(true),
    )
    .await
    .unwrap();
    let (events, _) = tokio::sync::broadcast::channel(16);
    let mgr = Arc::new(
        // Unreachable worker; a Feb-29 schedule can never fire mid-test
        // (DR-7 — the daily 10:15 UTC schedule could, in principle).
        ExternalWorkerManager::new(vec![cron_config_with_schedule(
            "ws://127.0.0.1:9",
            "0 0 0 29 2 *",
            30,
            0,
        )])
        .with_event_deps(events, Arc::new(ContextManager::new(16)))
        .with_store(db.clone()),
    );
    let (shutdown, rx) = tokio::sync::broadcast::channel(1);
    mgr.spawn_cron_supervisors("owner-1", rx);
    let auth = MultiAuthState::multi(HashMap::from([
        (
            "owner-test-token".into(),
            UserIdentity {
                user_id: "owner-1".into(),
                workspace_read_scopes: vec![],
            },
        ),
        (
            "other-test-token".into(),
            UserIdentity {
                user_id: "other".into(),
                workspace_read_scopes: vec![],
            },
        ),
    ]));
    let (addr, _state) = TestGatewayBuilder::new()
        .user_id("owner-1")
        .external_worker_manager(mgr.clone())
        .start_multi(auth)
        .await
        .unwrap();
    let client = reqwest::Client::builder()
        .timeout(TEST_BOUND)
        .build()
        .unwrap();
    let url = format!("http://{addr}/api/workers/mock/cron");
    assert_cron_gateway_auth(&client, addr).await;
    // WI#371: the legacy seed still pauses the mission (read-only fallback).
    assert!(
        mgr.cron_mission_status("mock", "owner-1")
            .await
            .unwrap()
            .paused
    );
    for (action, paused) in [("status", true), ("resume", false), ("pause", true)] {
        let response = if action == "status" {
            client
                .get(&url)
                .bearer_auth("owner-test-token")
                .send()
                .await
                .unwrap()
        } else {
            client
                .post(&url)
                .bearer_auth("owner-test-token")
                .json(&serde_json::json!({"action":action}))
                .send()
                .await
                .unwrap()
        };
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["action"], action);
        assert_eq!(body["mission"]["paused"], paused);
        assert_eq!(body["mission"]["worker_name"], "mock");
        // WI#371: a healthy store means the applied state is durable.
        assert_eq!(body["durable"], true);
        assert_eq!(body["mission"]["durability_error"], serde_json::Value::Null);
        // WI#371: durable state lives in the atomic control row; the seeded
        // legacy key is a read-only fallback and is never rewritten. A status
        // query writes nothing.
        let expected_row = if action == "status" {
            None
        } else {
            Some(serde_json::json!({"paused": paused, "consecutive_abandoned": 0}))
        };
        assert_eq!(
            db.get_setting("owner-1", "cron-mission:test-mission:control")
                .await
                .unwrap(),
            expected_row
        );
        assert_eq!(
            db.get_setting("owner-1", "cron-mission:test-mission:paused")
                .await
                .unwrap(),
            Some(serde_json::json!(true)),
            "the legacy key is read-only under the WI#371 contract"
        );
    }
    let _ = shutdown.send(());
}

/// MR !1531 DR-4: the handler-level owner gate fires before any manager
/// lookup — a non-owner gets 403 even when the gateway has no external worker
/// manager at all (never a 503 that would leak the gateway's shape).
#[cfg(feature = "libsql")]
#[tokio::test]
async fn cron_gateway_owner_gate_precedes_manager_lookup() {
    use std::collections::HashMap;

    use lunarwing::channels::web::{
        auth::{MultiAuthState, UserIdentity},
        test_helpers::TestGatewayBuilder,
    };

    let auth = MultiAuthState::multi(HashMap::from([(
        "other-test-token".to_string(),
        UserIdentity {
            user_id: "other".to_string(),
            workspace_read_scopes: vec![],
        },
    )]));
    let (addr, _state) = TestGatewayBuilder::new()
        .user_id("owner-1")
        .start_multi(auth)
        .await
        .unwrap();
    let client = reqwest::Client::builder()
        .timeout(TEST_BOUND)
        .build()
        .unwrap();
    let url = format!("http://{addr}/api/workers/mock/cron");
    let get_status = client
        .get(&url)
        .bearer_auth("other-test-token")
        .send()
        .await
        .unwrap()
        .status();
    let post_status = client
        .post(&url)
        .bearer_auth("other-test-token")
        .json(&serde_json::json!({"action":"pause"}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(get_status, 403);
    assert_eq!(post_status, 403);
}

/// WI#375 DR-5: owner-facing error mappings on the cron recovery route —
/// 503 when the gateway has no external worker manager at all, 404 for a
/// task-mode worker, 503 for a cron-configured worker whose supervisor is
/// not running — and GET with a `?token=` query bearer is rejected with 401
/// (query tokens are limited to SSE/WS endpoints; this route must not
/// accept them).
#[tokio::test]
async fn cron_gateway_maps_owner_errors_and_rejects_query_token() {
    use std::collections::HashMap;

    use lunarwing::channels::web::{
        auth::{MultiAuthState, UserIdentity},
        test_helpers::TestGatewayBuilder,
    };

    let owner_auth = || {
        MultiAuthState::multi(HashMap::from([(
            "owner-test-token".to_string(),
            UserIdentity {
                user_id: "owner-1".to_string(),
                workspace_read_scopes: vec![],
            },
        )]))
    };
    let client = reqwest::Client::builder()
        .timeout(TEST_BOUND)
        .build()
        .unwrap();

    // No external worker manager at all: 503 (never a misleading 404).
    let (addr, _state) = TestGatewayBuilder::new()
        .user_id("owner-1")
        .start_multi(owner_auth())
        .await
        .unwrap();
    let url = format!("http://{addr}/api/workers/mock/cron");
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("owner-test-token")
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    assert_eq!(
        client
            .post(&url)
            .bearer_auth("owner-test-token")
            .json(&serde_json::json!({"action":"pause"}))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    // GET with a query-string bearer is not accepted on this route (401).
    assert_eq!(
        client
            .get(format!("{url}?token=owner-test-token"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // The worker exists but is task-mode: 404 on both methods.
    let plain_manager = Arc::new(ExternalWorkerManager::new(vec![config_for(
        "ws://127.0.0.1:9",
    )]));
    let (addr, _state) = TestGatewayBuilder::new()
        .user_id("owner-1")
        .external_worker_manager(plain_manager)
        .start_multi(owner_auth())
        .await
        .unwrap();
    let url = format!("http://{addr}/api/workers/mock/cron");
    for method in ["get", "post"] {
        let request = if method == "get" {
            client.get(&url).bearer_auth("owner-test-token")
        } else {
            client
                .post(&url)
                .bearer_auth("owner-test-token")
                .json(&serde_json::json!({"action":"pause"}))
        };
        assert_eq!(request.send().await.unwrap().status(), 404, "{method}");
    }

    // A cron-configured worker whose supervisor was never spawned: 503.
    let cron_manager = Arc::new(ExternalWorkerManager::new(vec![cron_config_with_schedule(
        "ws://127.0.0.1:9",
        "0 0 0 29 2 *",
        30,
        0,
    )]));
    let (addr, _state) = TestGatewayBuilder::new()
        .user_id("owner-1")
        .external_worker_manager(cron_manager)
        .start_multi(owner_auth())
        .await
        .unwrap();
    let url = format!("http://{addr}/api/workers/mock/cron");
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("owner-test-token")
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    assert_eq!(
        client
            .post(&url)
            .bearer_auth("owner-test-token")
            .json(&serde_json::json!({"action":"pause"}))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
}

#[tokio::test]
async fn cron_mission_tool_success_routes_pause_status_resume() {
    use lunarwing::context::JobContext;
    use lunarwing::tools::{Tool, builtin::CronMissionTool};
    // Unreachable worker on a Feb-29 schedule: no tick can fire mid-test
    // (DR-7).
    let (mgr, _cm, shutdown) = spawn_cron_manager(cron_config_with_schedule(
        "ws://127.0.0.1:9",
        "0 0 0 29 2 *",
        30,
        0,
    ));
    let tool = CronMissionTool::new(mgr);
    let owner = JobContext {
        user_id: "owner-1".to_string(),
        ..Default::default()
    };
    for (action, paused) in [
        ("pause", true),
        ("status", true),
        ("resume", false),
        ("status", false),
    ] {
        let output = tool
            .execute(
                serde_json::json!({"worker":"mock", "action":action}),
                &owner,
            )
            .await
            .unwrap();
        assert_eq!(output.result["action"], action);
        assert_eq!(output.result["mission"]["paused"], paused);
        assert_eq!(output.result["mission"]["mission_id"], "test-mission");
        assert_eq!(output.result["mission"]["consecutive_abandoned"], 0);
    }
    let _ = shutdown.send(());
}

// ── WI#328 runtime control channel ───────────────────────────────────

#[tokio::test]
async fn control_channel_delivers_prompt_and_records_ack() {
    // End-to-end over the real WS path: a worker advertising `task_prompt`
    // receives the follow-up envelope while the task is running, acks it, and
    // the daemon records delivery + ack and completes the task normally.
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannel {
        messages: message_tx,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "do the thing",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });

    // The capability is published once the handshake completes; polling beats
    // sleeping a fixed guess.
    let mut attempts = 0;
    loop {
        if matches!(
            mgr.control_capability(job_id).await,
            Some(ControlCapability::Supported)
        ) {
            break;
        }
        attempts += 1;
        assert!(attempts < 1000, "capability handshake never completed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let seq = mgr
        .send_prompt(job_id, "user", "wrap up and report", true)
        .await
        .expect("send_prompt");
    assert_eq!(seq, 1);

    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    // The worker saw the task_request, then the task_prompt with the exact
    // envelope fields the WI specifies.
    let first = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("task_request timed out")
        .expect("channel closed");
    assert_eq!(first["type"], "task_request");
    let second = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("task_prompt timed out")
        .expect("channel closed");
    assert_eq!(second["type"], "task_prompt");
    assert_eq!(second["payload"]["task_id"], job_id.to_string());
    assert_eq!(second["payload"]["seq"], 1);
    assert_eq!(second["payload"]["prompt"], "wrap up and report");
    assert_eq!(second["payload"]["done"], true);

    // After the task ends, the queue is closed and late senders are rejected.
    let err = mgr
        .send_prompt(job_id, "user", "too late", false)
        .await
        .expect_err("post-completion prompt must fail");
    assert!(
        matches!(err, OrchestratorError::ExternalWorkerTaskNotActive { .. }),
        "expected TaskNotActive, got: {err}"
    );
}

#[tokio::test]
async fn control_channel_rejects_prompt_when_worker_lacks_capability() {
    // CT-1: a worker that never advertises `task_prompt` (every pre-WI#328
    // worker) gets the explicit rejection — never a false "queued".
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::WaitForCancel {
        messages: message_tx,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "task",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });

    let mut attempts = 0;
    loop {
        if matches!(
            mgr.control_capability(job_id).await,
            Some(ControlCapability::Unsupported)
        ) {
            break;
        }
        attempts += 1;
        assert!(attempts < 1000, "capability handshake never completed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let err = mgr
        .send_prompt(job_id, "user", "hello?", false)
        .await
        .expect_err("unsupported worker must reject");
    assert!(
        matches!(
            err,
            OrchestratorError::ExternalWorkerControlUnsupported { .. }
        ),
        "expected ControlUnsupported, got: {err}"
    );

    // The worker saw nothing after its task_request — no task_prompt frame
    // was ever pushed (WaitForCancel forwards every post-request envelope).
    assert!(
        message_rx.try_recv().is_err(),
        "no task_prompt may be sent to an unsupported worker"
    );

    // Clean up the still-running task.
    assert!(mgr.cancel_task(job_id).await);
    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Cancelled);
    let cancel = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("cancel envelope timed out")
        .expect("channel closed");
    assert_eq!(cancel["type"], "cancel");
}

// ── WI#328 control channel: audit rows, forged acks, cancel close (MR !1525 DI-9) ──

/// Poll until the job's control capability reaches `expected` (the handshake
/// completes asynchronously after dispatch).
async fn wait_for_capability(
    mgr: &ExternalWorkerManager,
    job_id: Uuid,
    expected: ControlCapability,
) {
    let mut attempts = 0;
    loop {
        if mgr.control_capability(job_id).await == Some(expected) {
            return;
        }
        attempts += 1;
        assert!(attempts < 1000, "capability handshake never completed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `(event_type, content)` pairs persisted for a job, oldest first.
#[cfg(feature = "libsql")]
async fn persisted_event_contents(
    store: &Arc<dyn lunarwing::db::Database>,
    job_id: Uuid,
) -> Vec<(String, String)> {
    store
        .list_job_events(job_id, Some(500))
        .await
        .expect("list job events")
        .into_iter()
        .map(|event| {
            let content = event
                .data
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            (event.event_type, content)
        })
        .collect()
}

/// libSQL-backed store for audit-row assertions — the same shape as the
/// `create_test_db()` helpers in the other tests/ targets (the in-crate
/// `testing` module is cfg(test)-gated and not visible here).
#[cfg(feature = "libsql")]
async fn test_store() -> (Arc<dyn lunarwing::db::Database>, tempfile::TempDir) {
    use lunarwing::db::Database;
    use lunarwing::db::libsql::LibSqlBackend;

    let dir = tempfile::tempdir().expect("temp dir");
    let backend = LibSqlBackend::new_local(&dir.path().join("test.db"))
        .await
        .expect("LibSqlBackend");
    backend.run_migrations().await.expect("migrations");
    (Arc::new(backend), dir)
}

/// job_events.job_id FK-references agent_jobs — seed the row the way
/// create_job would before any event can persist.
#[cfg(feature = "libsql")]
async fn seed_agent_job(store: &Arc<dyn lunarwing::db::Database>, job_id: Uuid) {
    let ctx = JobContext {
        job_id,
        user_id: "user".to_string(),
        title: "control channel test".to_string(),
        ..Default::default()
    };
    store.save_job(&ctx).await.expect("seed agent_jobs row");
}

/// WI#1217 / WI#1214: exercise each external result writer. A failed handshake
/// and a cancellation before dispatch bypass the normal task_result handler.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn external_results_share_activity_id_and_outcome_with_history() -> anyhow::Result<()> {
    let (store, _guard) = test_store().await;
    let success = MockBehavior::Success {
        progress: vec![],
        output: "done".into(),
    };
    let failure = MockBehavior::Failed {
        error: "boom".into(),
    };
    for (behavior, expected, status) in [
        (success, Some(ExternalTaskStatus::Success), "completed"),
        (failure, Some(ExternalTaskStatus::Failed), "failed"),
        (MockBehavior::CloseBeforeReady, None, "failed"),
        (
            MockBehavior::CloseBeforeReady,
            Some(ExternalTaskStatus::Cancelled),
            "cancelled",
        ),
    ] {
        let (url, _count) = spawn_mock_worker_async(behavior).await;
        let job_id = Uuid::new_v4();
        seed_agent_job(&store, job_id).await;
        let context_manager = Arc::new(ContextManager::new(1));
        context_manager
            .register_sandbox_job(job_id, "user", "task", "task")
            .await?;
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
            .with_event_deps(tx, context_manager)
            .with_store(store.clone());
        if expected == Some(ExternalTaskStatus::Cancelled) {
            mgr.reserve_task(job_id, "mock", "user").await?;
            assert!(mgr.cancel_task(job_id).await);
        }
        let context = TaskContext {
            user_id: "user".into(),
            ..Default::default()
        };
        let deadline = Some(MOCK_TASK_TIMEOUT_MS);
        let task = mgr.execute_task(job_id, "mock", "task", deadline, true, context);
        let result = timeout(TEST_BOUND, task).await?;
        if expected.is_some() {
            assert_eq!(result?.map(|r| r.status), expected);
        } else {
            assert!(matches!(
                result,
                Err(OrchestratorError::ExternalWorkerProtocolError { .. })
            ));
        }

        // wait=true returns after persistence and broadcast on all three paths.
        let mut live = Vec::new();
        while let Ok((id, owner, event)) = rx.try_recv() {
            if matches!(event, SseEvent::JobResult { .. }) {
                assert_eq!(id, job_id);
                assert_eq!(owner, "user");
                live.push(serde_json::to_value(event)?);
            }
        }
        let mut rows = store.list_job_events(job_id, None).await?;
        rows.retain(|row| row.event_type == "result");
        assert_eq!(rows.len(), 1, "{status}");
        assert_eq!(live.len(), 1, "{status}");
        let data = &rows[0].data;
        assert!(data["content"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(live[0]["event_id"].is_string());
        assert_eq!(data["_lw_activity_id"], live[0]["event_id"]);
        assert_eq!(data["status"], status);
        assert_eq!(data["success"], status == "completed");
        assert_eq!(live[0]["status"], data["status"]);
        assert_eq!(live[0]["success"], data["success"]);
    }
    Ok(())
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn control_channel_persists_delivery_and_ack_rows() {
    // MR !1525 DI-8/DI-9: the enqueue/deliver/ack lifecycle lands in the job
    // event log, and the ack row carries the worker's `accepted` flag.
    let (store, _db_guard) = test_store().await;
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannel {
        messages: message_tx,
    })
    .await;
    let mgr =
        Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]).with_store(store.clone()));
    let job_id = Uuid::new_v4();
    seed_agent_job(&store, job_id).await;
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "do the thing",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });
    wait_for_capability(&mgr, job_id, ControlCapability::Supported).await;

    let seq = mgr
        .send_prompt(job_id, "user", "status?", false)
        .await
        .expect("send_prompt");
    assert_eq!(seq, 1);

    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    // The mock acks before its task_result, so once the task resolves both
    // rows are persisted. (The worker saw task_request, then task_prompt.)
    let _ = timeout(TEST_BOUND, message_rx.recv()).await;
    let _ = timeout(TEST_BOUND, message_rx.recv()).await;

    let events = persisted_event_contents(&store, job_id).await;
    let prompt_rows: Vec<&str> = events
        .iter()
        .filter(|(kind, _)| kind == "control_prompt")
        .map(|(_, content)| content.as_str())
        .collect();
    assert!(
        prompt_rows.iter().any(|c| c.starts_with("enqueued seq=1")),
        "missing enqueued row, got: {prompt_rows:?}"
    );
    assert!(
        prompt_rows.contains(&"delivered seq=1 done=false"),
        "missing delivered row, got: {prompt_rows:?}"
    );
    let ack_rows: Vec<&str> = events
        .iter()
        .filter(|(kind, _)| kind == "control_ack")
        .map(|(_, content)| content.as_str())
        .collect();
    assert_eq!(
        ack_rows,
        vec!["seq=1 accepted=true"],
        "the ack row must carry the accepted flag (DI-8)"
    );
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn control_channel_persists_refused_and_legacy_acks_once() {
    // !1552 EJ-2: first ack wins, including accepted=false and legacy omission.
    // A duplicate with the opposite value must neither add nor rewrite a row.
    for (accepted, expected) in [
        (vec![Some(false), Some(true)], "seq=1 accepted=false"),
        (vec![None, Some(false)], "seq=1 accepted=true"),
    ] {
        let (store, _db_guard) = test_store().await;
        let (message_tx, _message_rx) = tokio::sync::mpsc::unbounded_channel();
        let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannelAcks {
            messages: message_tx,
            accepted,
        })
        .await;
        let mgr =
            Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]).with_store(store.clone()));
        let job_id = Uuid::new_v4();
        seed_agent_job(&store, job_id).await;
        mgr.reserve_task(job_id, "mock", "user")
            .await
            .expect("reserve task");
        let mgr_c = Arc::clone(&mgr);
        let task = tokio::spawn(async move {
            mgr_c
                .execute_task(
                    job_id,
                    "mock",
                    "build",
                    Some(MOCK_TASK_TIMEOUT_MS),
                    true,
                    TaskContext::default(),
                )
                .await
        });
        wait_for_capability(&mgr, job_id, ControlCapability::Supported).await;
        assert_eq!(
            mgr.send_prompt(job_id, "user", "status?", false)
                .await
                .expect("send prompt"),
            1
        );
        let result = timeout(TEST_BOUND, task)
            .await
            .expect("test timed out")
            .expect("task panicked")
            .expect("execute task")
            .expect("task result");
        assert_eq!(result.status, ExternalTaskStatus::Success);
        let events = persisted_event_contents(&store, job_id).await;
        let acks: Vec<_> = events
            .iter()
            .filter(|(kind, _)| kind == "control_ack")
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(acks, vec![expected]);
        assert!(
            !events
                .iter()
                .any(|(_, text)| text.starts_with("unacked seq=1"))
        );
    }
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn control_channel_ignores_forged_ack() {
    // MR !1525 DI-9 (CT-8 mutation coverage): an ack for a seq the daemon
    // never delivered must NOT produce a control_ack row — deleting the
    // delivered_seqs filter turns this test red.
    let (store, _db_guard) = test_store().await;
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannelHold {
        messages: message_tx,
        forged_ack_seq: Some(999),
    })
    .await;
    let mgr =
        Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]).with_store(store.clone()));
    let job_id = Uuid::new_v4();
    seed_agent_job(&store, job_id).await;
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "do the thing",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });
    wait_for_capability(&mgr, job_id, ControlCapability::Supported).await;

    // Do not let cancellation win the select before the forged ack is read.
    timeout(TEST_BOUND, async {
        loop {
            if persisted_event_contents(&store, job_id)
                .await
                .iter()
                .any(|(kind, text)| kind == "message" && text == "forged ack barrier")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forged ack barrier must be processed before cancellation");
    assert!(mgr.cancel_task(job_id).await);
    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Cancelled);

    // Every frame the worker sent has been processed by now: no control_ack
    // row may exist for the forged seq 999.
    let events = persisted_event_contents(&store, job_id).await;
    assert!(
        !events.iter().any(|(kind, _)| kind == "control_ack"),
        "forged ack must produce no control_ack row, got: {events:?}"
    );

    // The worker observed task_request and the cancel envelope (its forged
    // ack went out between them on the wire).
    let first = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("task_request timed out")
        .expect("channel closed");
    assert_eq!(first["type"], "task_request");
    let cancel = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("cancel envelope timed out")
        .expect("channel closed");
    assert_eq!(cancel["type"], "cancel");
}

#[tokio::test]
async fn control_channel_cancel_closes_queue_immediately() {
    // MR !1525 DI-7/DI-9: the cancel arm closes the control queue BEFORE the
    // bounded ack handoff, so a prompt sent while the (never-acking) worker
    // is being cancelled is rejected immediately rather than after
    // CANCEL_ACK_TIMEOUT (3s) — or worse, accepted and silently dropped.
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannelHold {
        messages: message_tx,
        forged_ack_seq: None,
    })
    .await;
    let mgr = Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]));
    let job_id = Uuid::new_v4();
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "do the thing",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });
    wait_for_capability(&mgr, job_id, ControlCapability::Supported).await;

    // Sanity: a prompt is accepted while the task runs, and the worker
    // receives it before we cancel (ordered wire: request, prompt, cancel).
    let seq = mgr
        .send_prompt(job_id, "user", "first", false)
        .await
        .expect("prompt while running");
    assert_eq!(seq, 1);
    let prompt_frame = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("task_prompt timed out")
        .expect("channel closed");
    assert_eq!(prompt_frame["type"], "task_request");
    let prompt_frame = timeout(TEST_BOUND, message_rx.recv())
        .await
        .expect("task_prompt timed out")
        .expect("channel closed");
    assert_eq!(prompt_frame["type"], "task_prompt");

    assert!(mgr.cancel_task(job_id).await);

    // The queue must close well before the 3s cancel-ack handoff expires:
    // poll briefly for the rejection.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1_500);
    let rejection = loop {
        match mgr
            .send_prompt(job_id, "user", "during cancel", false)
            .await
        {
            Err(error) => break error,
            Ok(_) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "control queue was still open 1.5s after cancel — cancel-arm close missing?"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    assert!(
        matches!(
            rejection,
            OrchestratorError::ExternalWorkerTaskNotActive { .. }
        ),
        "expected TaskNotActive, got: {rejection}"
    );

    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Cancelled);
    // Drain until the cancel frame: a prompt from the rejection poll may have
    // been delivered before the queue close landed.
    loop {
        let frame = timeout(TEST_BOUND, message_rx.recv())
            .await
            .expect("cancel envelope timed out")
            .expect("channel closed");
        if frame["type"] == "cancel" {
            break;
        }
    }
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn control_channel_records_unacked_delivered_seq() {
    // MR !1537 DW-6: a prompt the daemon delivered but the worker never acked
    // (the worker answered with a bare task_result) must produce an explicit
    // `unacked` row — "delivered, then vanished" is not a truthful audit.
    let (store, _db_guard) = test_store().await;
    let (message_tx, mut message_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ControlChannelNoAck {
        messages: message_tx,
    })
    .await;
    let mgr =
        Arc::new(ExternalWorkerManager::new(vec![config_for(&url)]).with_store(store.clone()));
    let job_id = Uuid::new_v4();
    seed_agent_job(&store, job_id).await;
    mgr.reserve_task(job_id, "mock", "user")
        .await
        .expect("reserve task");

    let mgr_c = Arc::clone(&mgr);
    let task = tokio::spawn(async move {
        mgr_c
            .execute_task(
                job_id,
                "mock",
                "do the thing",
                Some(MOCK_TASK_TIMEOUT_MS),
                true,
                TaskContext::default(),
            )
            .await
    });
    wait_for_capability(&mgr, job_id, ControlCapability::Supported).await;

    let seq = mgr
        .send_prompt(job_id, "user", "status?", false)
        .await
        .expect("send_prompt");
    assert_eq!(seq, 1);

    let res = timeout(TEST_BOUND, task)
        .await
        .expect("test timed out")
        .expect("task panicked")
        .expect("execute_task errored")
        .expect("expected result");
    assert_eq!(res.status, ExternalTaskStatus::Success);

    let _ = timeout(TEST_BOUND, message_rx.recv()).await; // task_request
    let _ = timeout(TEST_BOUND, message_rx.recv()).await; // task_prompt

    let events = persisted_event_contents(&store, job_id).await;
    let prompt_rows: Vec<&str> = events
        .iter()
        .filter(|(kind, _)| kind == "control_prompt")
        .map(|(_, content)| content.as_str())
        .collect();
    assert!(
        prompt_rows.contains(&"delivered seq=1 done=false"),
        "missing delivered row, got: {prompt_rows:?}"
    );
    assert!(
        prompt_rows.iter().any(|c| c.starts_with("unacked seq=1")),
        "missing unacked row, got: {prompt_rows:?}"
    );
    assert!(
        !events.iter().any(|(kind, _)| kind == "control_ack"),
        "no ack was sent, so no ack row may exist, got: {events:?}"
    );
}

/// WI#702: a granted credential value is injected into the external lane's
/// child env, so a task that prints it must not leak it into the streamed
/// `message` events, the broadcast SSE frames, or the terminal result. The
/// value has no recognizable vendor prefix, so only value-level redaction can
/// catch it; the base64 form proves an encoded print is covered too.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn granted_values_are_redacted_from_progress_and_result() {
    use base64::Engine;

    const VALUE: &str = "s3cret-db-password";
    let encoded = base64::engine::general_purpose::STANDARD.encode(VALUE);
    let (store, _db_guard) = test_store().await;

    let (url, _count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec![
            format!("env DB_PASSWORD={VALUE}\n"),
            format!("printenv | base64: {encoded}\n"),
        ],
        output: format!("report: {VALUE} / {encoded}"),
    })
    .await;

    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(64);
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager))
        .with_store(store.clone());
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");
    seed_agent_job(&store, job_id).await;

    let mut context = TaskContext {
        user_id: "test-user".to_string(),
        ..Default::default()
    };
    context
        .environment
        .insert("DB_PASSWORD".to_string(), VALUE.to_string());

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(job_id, "mock", "task", Some(5_000), true, context),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::Success);
    assert!(!res.output.contains(VALUE), "result output leaked: {res:?}");
    assert!(
        !res.output.contains(&encoded),
        "result output leaked base64"
    );

    let mut streamed = String::new();
    while let Ok((event_job_id, _, event)) = event_rx.try_recv() {
        if event_job_id == job_id
            && let SseEvent::JobMessage { content, .. } = event
        {
            streamed.push_str(&content);
        }
    }
    assert!(!streamed.is_empty(), "expected broadcast progress frames");
    assert!(
        !streamed.contains(VALUE),
        "broadcast JobMessage leaked: {streamed}"
    );
    assert!(
        !streamed.contains(&encoded),
        "broadcast JobMessage leaked base64: {streamed}"
    );

    let events = persisted_event_contents(&store, job_id).await;
    let message_rows: Vec<&str> = events
        .iter()
        .filter(|(kind, _)| kind == "message")
        .map(|(_, content)| content.as_str())
        .collect();
    assert!(!message_rows.is_empty(), "expected persisted message rows");
    for content in &message_rows {
        assert!(
            !content.contains(VALUE),
            "persisted message row leaked: {content}"
        );
        assert!(
            !content.contains(&encoded),
            "persisted message row leaked base64: {content}"
        );
    }
    for (kind, content) in &events {
        assert!(
            !content.contains(VALUE) && !content.contains(&encoded),
            "persisted {kind} row leaked the granted value: {content}"
        );
    }
}

/// WI#702: the timeout-evidence snapshot lives in `JobContext.metadata` and a
/// persisted `partial_output` event, not only in `job_events` message rows.
/// Both timeout-evidence sources are covered: a worker-reported timeout whose
/// own `task_result.output` carries the value, and one whose output is empty
/// so the daemon's streamed buffer supplies the evidence.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn granted_values_are_redacted_from_timeout_evidence() {
    const VALUE: &str = "s3cret-db-password";
    let (store, _db_guard) = test_store().await;

    // Source 1: the worker's own terminal output is the preserved evidence.
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![format!("investigation step: token {VALUE}")],
        result_output: format!("wedged while printing {VALUE}"),
    })
    .await;
    let (partial, events) =
        run_timed_out_task_with_grant(&store, &url, VALUE, "worker output").await;
    assert!(
        partial.contains("[redacted-secret]"),
        "worker timeout output must be scrubbed before the metadata write: {partial}"
    );
    assert_timeout_rows_are_clean(&events, VALUE);

    // Source 2: empty worker output, so `accumulated_output` supplies the
    // evidence — proving the streamed-progress scrub reaches the metadata and
    // the `partial_output` row, not just the message rows.
    let (url, _count) = spawn_mock_worker_async(MockBehavior::HeartbeatTimeout {
        progress: vec![format!("investigation step: token {VALUE}")],
        result_output: String::new(),
    })
    .await;
    let (partial, events) =
        run_timed_out_task_with_grant(&store, &url, VALUE, "streamed progress").await;
    assert!(
        partial.contains("investigation step"),
        "streamed evidence must survive to the metadata: {partial}"
    );
    assert!(
        !partial.contains(VALUE),
        "streamed evidence leaked into partial_output: {partial}"
    );
    assert_timeout_rows_are_clean(&events, VALUE);
}

/// Dispatch one grant-bearing task against a timeout-worker mock and return
/// the preserved `partial_output` plus every persisted `(event_type, content)`
/// row for the job.
#[cfg(feature = "libsql")]
async fn run_timed_out_task_with_grant(
    store: &Arc<dyn lunarwing::db::Database>,
    url: &str,
    value: &str,
    label: &str,
) -> (String, Vec<(String, String)>) {
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(64);
    let mgr = ExternalWorkerManager::new(vec![config_for(url)])
        .with_event_deps(event_tx, Arc::clone(&context_manager))
        .with_store(store.clone());
    let job_id = Uuid::new_v4();
    context_manager
        .register_sandbox_job(job_id, "test-user", "task", "task")
        .await
        .expect("register job");
    seed_agent_job(store, job_id).await;

    let mut context = TaskContext {
        user_id: "test-user".to_string(),
        ..Default::default()
    };
    context
        .environment
        .insert("DB_PASSWORD".to_string(), value.to_string());

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(job_id, "mock", "task", Some(5_000), true, context),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::TimedOut);
    assert!(
        !res.output.contains(value),
        "{label}: result output leaked: {res:?}"
    );

    let ctx = context_manager
        .get_context(job_id)
        .await
        .expect("job context");
    let partial = ctx
        .metadata
        .get("partial_output")
        .and_then(|v| v.as_str())
        .expect("timeout evidence must be preserved")
        .to_string();

    let events = persisted_event_contents(store, job_id).await;
    assert!(
        events.iter().any(|(kind, _)| kind == "partial_output"),
        "{label}: expected a persisted partial_output row, got {events:?}"
    );
    (partial, events)
}

#[cfg(feature = "libsql")]
fn assert_timeout_rows_are_clean(events: &[(String, String)], value: &str) {
    for (kind, content) in events {
        assert!(
            !content.contains(value),
            "persisted {kind} row leaked the granted value: {content}"
        );
    }
}

/// WI#711: serde quotes a wrongly typed string in its protocol error. Drive
/// the public create_job path to cover the parent error and both job records.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn granted_values_are_redacted_from_malformed_result_errors() {
    use lunarwing::secrets::SecretsStore as _;

    const VALUE: &str = "s3cret-db-password";
    let (db, _tmp) = test_db().await;
    let (reply_tx, _reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let (url, _count) = spawn_mock_worker_async(MockBehavior::ToolProxyRaw {
        frames: vec![(
            "task_result".to_string(),
            serde_json::json!({
                "task_id": "@task_id@",
                "status": "success",
                "output": "",
                "error": null,
                "duration_ms": VALUE,
            }),
        )],
        replies: reply_tx,
    })
    .await;
    let mut config = config_for(&url);
    config.supports_credentials = true;
    let context_manager = Arc::new(ContextManager::new(5));
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(16);
    let manager = ExternalWorkerManager::new(vec![config])
        .with_event_deps(event_tx, Arc::clone(&context_manager))
        .with_store(db.clone());
    let crypto = Arc::new(
        lunarwing::secrets::SecretsCrypto::new(secrecy::SecretString::from(
            lunarwing::secrets::keychain::generate_master_key_hex(),
        ))
        .expect("test crypto"),
    );
    let secrets = Arc::new(lunarwing::secrets::InMemorySecretsStore::new(crypto));
    secrets
        .create(
            "test-user",
            lunarwing::secrets::CreateSecretParams::new("db_password", VALUE),
        )
        .await
        .expect("create secret");
    let tool = CreateJobTool::new(Arc::clone(&context_manager))
        .with_external_workers(Arc::new(manager), Some(db.clone()))
        .with_secrets(secrets);
    let error = timeout(
        TEST_BOUND,
        tool.execute(
            serde_json::json!({
                "title": "Malformed result",
                "description": "Return a wrongly typed terminal field",
                "mode": "mock",
                "wait": true,
                "credentials": {"db_password": "DB_PASSWORD"},
            }),
            &JobContext::with_user("test-user", "parent", "parent"),
        ),
    )
    .await
    .expect("test timed out")
    .expect_err("malformed task_result must fail");
    let parent_error = error.to_string();
    assert!(
        !parent_error.contains(VALUE),
        "parent error: {parent_error}"
    );
    assert!(parent_error.contains("[redacted-secret]"));

    let jobs = context_manager.all_jobs_for("test-user").await;
    assert_eq!(jobs.len(), 1);
    let job_id = jobs[0];
    tokio::time::sleep(Duration::from_millis(100)).await;
    let record = db
        .get_sandbox_job(job_id)
        .await
        .expect("job row")
        .expect("missing job row");
    let status_reason = record.failure_reason.unwrap_or_default();
    assert!(
        !status_reason.contains(VALUE),
        "job status: {status_reason}"
    );
    assert!(status_reason.contains("[redacted-secret]"));

    let context = context_manager.get_context(job_id).await.expect("context");
    let context_reasons = context
        .transitions
        .iter()
        .filter_map(|transition| transition.reason.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !context_reasons.contains(VALUE),
        "job context: {context_reasons}"
    );
    assert!(context_reasons.contains("[redacted-secret]"));
}

/// WI#702: a dispatch with no grants must behave exactly as before — no
/// redactor is armed and worker text is returned verbatim.
#[tokio::test]
async fn task_without_grants_keeps_worker_text_verbatim() {
    let output = "unchanged output with no grant in sight";
    let (url, _count) = spawn_mock_worker_async(MockBehavior::Success {
        progress: vec!["progress line".to_string()],
        output: output.to_string(),
    })
    .await;
    let mgr = ExternalWorkerManager::new(vec![config_for(&url)]);

    let res = timeout(
        TEST_BOUND,
        mgr.execute_task(
            Uuid::new_v4(),
            "mock",
            "task",
            Some(5_000),
            true,
            TaskContext::default(),
        ),
    )
    .await
    .expect("test timed out")
    .expect("execute_task errored")
    .expect("expected a result for wait=true");

    assert_eq!(res.status, ExternalTaskStatus::Success);
    assert_eq!(res.output, output);
}
