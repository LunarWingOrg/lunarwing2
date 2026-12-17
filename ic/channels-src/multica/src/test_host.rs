//! Native callback tests: replace only the guest imports, not the poll/reply logic.
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use super::lunarwing::agent::channel_host::HttpResponse;
pub use super::lunarwing::agent::channel_host::LogLevel;
use super::{load_state, AgentResponse, EmittedMessage, Guest, MulticaChannel};

type Reply = (&'static str, u16, &'static str);
const PRIVATE: &str = "synthetic-multica-body";
const REGISTER: Reply = ("/register", 200, r#"{"runtimes":[{"id":"a"}]}"#);
const HEARTBEAT: Reply = ("/heartbeat", 200, "{}");
const SKILLS: Reply = (
    "/heartbeat",
    200,
    r#"{"pending_local_skills":{"request_id":"r"}}"#,
);
const EMPTY: Reply = ("/tasks/claim", 204, "");

#[derive(Default)]
struct Host {
    workspace: HashMap<String, String>,
    replies: VecDeque<Reply>,
    logs: Vec<String>,
    emitted: Vec<String>,
}

thread_local! { static HOST: RefCell<Host> = RefCell::default(); }

pub fn workspace_read(path: &str) -> Option<String> {
    HOST.with_borrow(|h| h.workspace.get(path).cloned())
}

pub fn workspace_write(path: &str, value: &str) -> Result<(), String> {
    HOST.with_borrow_mut(|h| h.workspace.insert(path.into(), value.into()));
    Ok(())
}

pub fn secret_exists(name: &str) -> bool {
    name == "multica_api_token"
}

pub fn log(_: LogLevel, message: &str) {
    HOST.with_borrow_mut(|h| h.logs.push(message.into()));
}

pub fn emit_message(message: &EmittedMessage) {
    HOST.with_borrow_mut(|h| h.emitted.push(message.metadata_json.clone()));
}

pub fn http_request(
    method: &str,
    url: &str,
    _: &str,
    _: Option<&[u8]>,
    _: Option<u32>,
) -> Result<HttpResponse, String> {
    let (path, status, body) =
        HOST.with_borrow_mut(|h| h.replies.pop_front().expect("unexpected request"));
    assert_eq!(method, "POST");
    assert!(url.ends_with(path), "{url} did not end in {path}");
    Ok(HttpResponse {
        status,
        headers_json: "{}".into(),
        body: body.as_bytes().to_vec(),
    })
}

fn start(replies: Vec<Reply>) {
    HOST.set(Host {
        replies: replies.into(),
        ..Host::default()
    });
    let config = MulticaChannel::on_start(
        r#"{"multica_url":"https://multica.invalid","workspace_id":"w"}"#.into(),
    )
    .unwrap();
    assert!(config.poll.unwrap().enabled);
}

fn finish() -> Host {
    let host = HOST.take();
    assert!(host.replies.is_empty());
    assert!(!host.logs.join("\n").contains(PRIVATE));
    assert!(!host.emitted.join("\n").contains(PRIVATE));
    host
}

#[test]
fn poll_errors_retain_operation_and_status_without_the_body() {
    for (operation, replies) in [
        ("Multica registration", vec![("/register", 503, PRIVATE)]),
        (
            "heartbeat",
            vec![REGISTER, ("/heartbeat", 503, PRIVATE), EMPTY],
        ),
        (
            "report local skills",
            vec![
                REGISTER,
                SKILLS,
                ("/local-skills/r/result", 503, PRIVATE),
                EMPTY,
            ],
        ),
        (
            "claim_task",
            vec![REGISTER, HEARTBEAT, ("/tasks/claim", 503, PRIVATE)],
        ),
        (
            "claim_task",
            vec![REGISTER, HEARTBEAT, ("/tasks/claim", 503, "null")],
        ),
    ] {
        start(replies);
        MulticaChannel::on_poll();
        assert_eq!(load_state().registered, operation != "Multica registration");
        let host = finish();
        assert!(host.emitted.is_empty());
        assert!(host
            .logs
            .contains(&format!("{operation} failed: HTTP 503, body omitted")));
    }
}

#[test]
fn reply_errors_are_body_free_and_successes_are_accepted() {
    for (action, path, operation) in [
        ("comment", "/issues/i/comments", "post_comment"),
        ("complete", "/tasks/t/complete", "complete_task"),
    ] {
        for status in [503, 204] {
            start(vec![(path, status, PRIVATE)]);
            let result = MulticaChannel::on_respond(AgentResponse {
                message_id: "m".into(),
                content: "reply".into(),
                thread_id: None,
                metadata_json: serde_json::json!({
                    "issue_id":"i", "task_id":"t", "response_action":action
                })
                .to_string(),
                attachments: vec![],
            });
            if status == 503 {
                assert_eq!(
                    result.unwrap_err(),
                    format!("{operation} failed: HTTP 503, body omitted")
                );
            } else {
                result.unwrap();
            }
            assert!(finish().emitted.is_empty());
        }
    }
}

#[test]
fn poll_persists_registration_and_emits_only_a_real_claim() {
    start(vec![
        REGISTER,
        HEARTBEAT,
        EMPTY,
        HEARTBEAT,
        ("/tasks/claim", 200, "null"),
        SKILLS,
        ("/local-skills/r/result", 200, "{}"),
        ("/tasks/claim", 200, r#"{"id":"t"}"#),
        ("/tasks/t/start", 204, ""),
    ]);
    for _ in 0..2 {
        MulticaChannel::on_poll();
        assert_eq!(load_state().runtime_id.as_deref(), Some("a"));
        HOST.with_borrow(|h| assert!(h.emitted.is_empty()));
    }
    MulticaChannel::on_poll();
    let host = finish();
    assert!(host.logs.iter().all(|line| !line.contains("failed")));
    assert_eq!(host.emitted.len(), 1);
    let meta: serde_json::Value = serde_json::from_str(&host.emitted[0]).unwrap();
    assert_eq!(meta["task_id"], "t");
}
