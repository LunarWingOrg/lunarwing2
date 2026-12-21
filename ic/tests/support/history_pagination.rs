//! WI#1211: identical persisted layouts and gateway assertions on both stores.

use std::sync::Arc;

use chrono::{DateTime, Duration};
use serde_json::{Value, json};
use uuid::Uuid;

use super::app;
use app::agent::SessionManager;
use app::channels::web::auth::MultiAuthState;
use app::channels::web::server::start_server;
use app::channels::web::test_helpers::{TestGatewayBuilder, build_turns_from_db_messages};
use app::db::Database;
use app::history::roles::{
    ASSISTANT_ROLE, INTERRUPTED_ROLE, TOOL_CALLS_ROLE, TURN_RECOVERY_ROLE, USER_ROLE,
};
use app::history::{ConversationMessage, MessageCursor};

const TOOL: &str = r#"[{"name":"list_jobs","result_preview":"3 jobs"}]"#;
const COMPLETED_AT: &str = "2026-12-17T00:00:00Z";

/// The identity allocated before broadcast must survive both stores and the
/// history envelope; equal content must never collapse separate deliveries.
pub async fn assert_preallocated_notice_identity(db: &dyn Database) {
    let conv = db
        .create_conversation("gateway", "notice-test-user", None)
        .await
        .unwrap();
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        assert_eq!(
            db.add_conversation_message_with_id(conv, id, "mission_notice", "same notice")
                .await
                .unwrap(),
            id
        );
    }
    assert!(
        db.add_conversation_message_with_id(conv, ids[0], "mission_notice", "replacement")
            .await
            .is_err(),
        "duplicate identity must not overwrite a delivered notice"
    );
    let rows = db.list_conversation_messages(conv).await.unwrap();
    assert_eq!(rows.len(), 2);
    let turns = build_turns_from_db_messages(&rows);
    for (turn, id) in turns.iter().zip(ids) {
        assert_eq!(turn.notice_id, Some(id));
        assert_eq!(turn.response.as_deref(), Some("same notice"));
        assert!(turn.user_input.is_empty());
        assert_eq!(
            serde_json::to_value(turn).unwrap()["notice_id"],
            id.to_string()
        );
    }
}

/// Descending UUIDs deliberately invert the insertion order on every tie.
fn push(rows: &mut Vec<ConversationMessage>, role: &str, content: impl Into<String>) -> Uuid {
    let id = match rows.last() {
        Some(last) => Uuid::from_u128(last.id.as_u128() - 1),
        None => Uuid::new_v4(),
    };
    rows.push(ConversationMessage {
        id,
        role: role.into(),
        content: content.into(),
        created_at: DateTime::UNIX_EPOCH + Duration::seconds(rows.len() as i64),
    });
    id
}

fn older_pair() -> Vec<ConversationMessage> {
    let mut rows = Vec::new();
    push(&mut rows, USER_ROLE, "oldest question");
    push(&mut rows, ASSISTANT_ROLE, "oldest answer");
    rows
}

fn newer_rows(rows: &mut Vec<ConversationMessage>, count: usize) {
    for i in 0..count / 2 {
        push(rows, USER_ROLE, format!("q{i}"));
        if i == 0 && count % 2 == 1 {
            push(rows, TOOL_CALLS_ROLE, TOOL);
        }
        push(rows, ASSISTANT_ROLE, format!("a{i}"));
    }
}

fn recovery(owner: Uuid, attempt: usize, state: &str) -> String {
    json!({
        "user_message_id": owner,
        "state": state,
        "completed_at": matches!(state, "Completed" | "Failed").then_some(COMPLETED_AT),
        "recovery": {
            "failure_kind": "transient",
            "recovery_state": match state {
                "Retrying" => "retrying",
                "Failed" => "failed",
                _ => "recovered",
            },
            "recovery_attempt": attempt,
            "error": "Transient model error"
        }
    })
    .to_string()
}

fn recovered(newer: usize, attempts: usize, notices: usize) -> Vec<ConversationMessage> {
    let mut rows = older_pair();
    let owner = push(&mut rows, USER_ROLE, "recovered question");
    for attempt in 1..=attempts {
        push(
            &mut rows,
            TURN_RECOVERY_ROLE,
            recovery(owner, attempt, "Retrying"),
        );
        if attempt == 1 {
            for i in 0..notices {
                push(&mut rows, "mission_notice", format!("notice {i}"));
            }
        }
        push(
            &mut rows,
            TURN_RECOVERY_ROLE,
            recovery(owner, attempt, "Processing"),
        );
    }
    push(
        &mut rows,
        TURN_RECOVERY_ROLE,
        recovery(owner, attempts, "Completed"),
    );
    push(&mut rows, TOOL_CALLS_ROLE, TOOL);
    push(&mut rows, ASSISTANT_ROLE, "Complete.");
    newer_rows(&mut rows, newer);
    rows
}

pub fn recovery_cases() -> Vec<Vec<ConversationMessage>> {
    let mut cases: Vec<_> = (45..=51).map(|newer| recovered(newer, 1, 0)).collect();
    cases.push(recovered(49, 16, 0));
    cases.push(recovered(49, 1, 30));
    // The first read stops well inside a run of equal-time recovery rows.
    // Ordering UUIDs instead would put the answer before the tool and leave
    // the Retrying marker newer than Completed.
    let mut tied = recovered(49, 16, 0);
    let end = tied.len() - 49;
    let timestamp = tied[3].created_at;
    for row in &mut tied[3..end] {
        row.created_at = timestamp;
    }
    cases.push(tied);
    // Include an unrelated question between a marker and its owner.
    let mut overlap = older_pair();
    let owner = push(&mut overlap, USER_ROLE, "previous");
    push(&mut overlap, USER_ROLE, "current");
    push(
        &mut overlap,
        TURN_RECOVERY_ROLE,
        recovery(owner, 1, "Failed"),
    );
    push(&mut overlap, ASSISTANT_ROLE, "current answer");
    newer_rows(&mut overlap, 47);
    cases.push(overlap);
    cases
}

pub fn tied_questions() -> Vec<ConversationMessage> {
    let mut rows = older_pair();
    push(&mut rows, USER_ROLE, "tied first");
    push(&mut rows, USER_ROLE, "tied second");
    rows[3].created_at = rows[2].created_at;
    push(&mut rows, ASSISTANT_ROLE, "answer");
    newer_rows(&mut rows, 48);
    rows
}

pub fn standalone() -> Vec<ConversationMessage> {
    let mut rows = older_pair();
    for i in 0..81 {
        push(&mut rows, ASSISTANT_ROLE, format!("standalone {i}"));
    }
    rows
}

pub fn interrupted() -> Vec<ConversationMessage> {
    let mut rows = older_pair();
    push(&mut rows, USER_ROLE, "stopped");
    push(&mut rows, TOOL_CALLS_ROLE, TOOL);
    push(&mut rows, INTERRUPTED_ROLE, "");
    push(&mut rows, ASSISTANT_ROLE, "late answer");
    newer_rows(&mut rows, 49);
    rows
}

pub async fn assert_isolation(db: &dyn Database, conv: Uuid, rows: &[ConversationMessage]) {
    for (channel, user) in [("gateway", "other"), ("xmpp", "test-user")] {
        let other = db.create_conversation(channel, user, None).await.unwrap();
        db.add_conversation_message(other, USER_ROLE, "unrelated")
            .await
            .unwrap();
    }
    assert_eq!(assert_pages(db, conv, rows, 50).await, [53, 2]);
    let turns = project(rows);
    assert_eq!(turns[1]["state"], "Interrupted");
    assert_eq!(turns[1]["response"], "late answer");
    assert_eq!(turns[1]["tool_calls"][0]["name"], "list_jobs");
}

/// Project each page independently, as the gateway does. Only turn numbers
/// restart at each page; all other fields must match the full projection.
fn project(rows: &[ConversationMessage]) -> Vec<Value> {
    build_turns_from_db_messages(rows)
        .into_iter()
        .map(|mut turn| {
            turn.turn_number = 0;
            serde_json::to_value(turn).unwrap()
        })
        .collect()
}

pub async fn assert_pages(
    db: &dyn Database,
    conv: Uuid,
    expected: &[ConversationMessage],
    limit: i64,
) -> Vec<usize> {
    let full = db.list_conversation_messages(conv).await.unwrap();
    let ids = |rows: &[ConversationMessage]| rows.iter().map(|m| m.id).collect::<Vec<_>>();
    assert_eq!(
        ids(&full),
        ids(expected),
        "full read must preserve write order"
    );
    let mut cursor = None;
    let mut remaining = full.len();
    let mut turns = Vec::new();
    let mut sizes = Vec::new();
    loop {
        let (page, more) = db
            .list_conversation_messages_paginated(conv, cursor, limit)
            .await
            .unwrap();
        assert!(!page.is_empty(), "has_more must lead to a nonempty page");
        let start = remaining.checked_sub(page.len()).expect("duplicate rows");
        assert_eq!(ids(&page), ids(&full[start..remaining]));
        assert_eq!(more, start > 0, "has_more must be exact");
        sizes.push(page.len());
        turns.splice(0..0, project(&page));
        if !more {
            break;
        }
        remaining = start;
        let next = MessageCursor::oldest(&page).expect("cursor");
        assert_ne!(Some(next), cursor);
        cursor = Some(next);
    }
    assert_eq!(turns, project(&full));
    sizes
}

pub(super) async fn history_client(
    db: Arc<dyn Database>,
) -> impl Fn(Uuid) -> reqwest::RequestBuilder {
    let mut state = TestGatewayBuilder::new().build();
    let inner = Arc::get_mut(&mut state).unwrap();
    inner.store = Some(db);
    inner.session_manager = Some(Arc::new(SessionManager::new()));
    let token = Uuid::new_v4().to_string();
    let addr = start_server(
        "127.0.0.1:0".parse().unwrap(),
        state,
        MultiAuthState::single(token.clone(), "test-user".into()).into(),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    move |id: Uuid| {
        client
            .get(format!("http://{addr}/api/chat/history?thread_id={id}"))
            .bearer_auth(&token)
    }
}

pub(super) async fn get(request: reqwest::RequestBuilder) -> Value {
    request
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Exercise both HTTP requests from the original 48/49-row reproductions,
/// including the cases where reaching the owner needs multiple SQL batches.
pub async fn assert_recovery_pages(
    db: Arc<dyn Database>,
    conv: Uuid,
    rows: &[ConversationMessage],
) {
    let sizes = assert_pages(db.as_ref(), conv, rows, 50).await;
    let Some(answer) = rows.iter().position(|row| row.content == "Complete.") else {
        // A late marker belongs to the previous question, not the current one.
        assert_eq!(sizes, [rows.len() - 2, 2]);
        return;
    };
    let newer = rows.len() - answer - 1;
    if !matches!(newer, 48 | 49) {
        return;
    }
    assert_eq!(sizes, [rows.len() - 2, 2]);
    let history = history_client(db).await;
    let first = get(history(conv).query(&[("limit", "50")])).await;
    assert_eq!(first["has_more"], true);
    assert_eq!(first["oldest_message_id"], rows[2].id.to_string());
    let turn = &first["turns"][0];
    assert_eq!(turn["user_input"], "recovered question");
    assert_eq!(turn["state"], "Completed");
    assert_eq!(turn["completed_at"], COMPLETED_AT);
    assert_eq!(turn["recovery_state"], "recovered");
    let notices = rows.iter().filter(|m| m.role == "mission_notice").count();
    // WI#1210 adds notice projection on the release branch. Check the
    // complete raw turn and page/full parity even on pre-WI#1210 builds.
    if notices == 0 || app::history::roles::ALL_ROLES.contains(&"mission_notice") {
        assert_eq!(turn["response"], "Complete.");
        assert_eq!(turn["tool_calls"][0]["result_preview"], "3 jobs");
        assert_eq!(first["turns"].as_array().unwrap().len(), 25 + notices);
    }
    let older = get(history(conv).query(&[
        ("before", first["oldest_timestamp"].as_str().unwrap()),
        ("before_id", first["oldest_message_id"].as_str().unwrap()),
    ]))
    .await;
    assert_eq!(older["has_more"], false);
    assert_eq!(older["turns"].as_array().unwrap().len(), 1);
    assert_eq!(older["turns"][0]["user_input"], "oldest question");
    assert_eq!(older["turns"][0]["response"], "oldest answer");
}

/// The two users sharing a timestamp straddle the 53-row fixture's boundary.
pub async fn assert_gateway_cursors(db: Arc<dyn Database>, conv: Uuid, foreign: Uuid) {
    let history = history_client(db).await;
    let first = get(history(conv)).await;
    assert_eq!(first["has_more"], true);
    assert_eq!(first["turns"][0]["user_input"], "tied second");
    let before = first["oldest_timestamp"].as_str().unwrap();
    let id = first["oldest_message_id"].as_str().unwrap();
    let paired = get(history(conv).query(&[("before", before), ("before_id", id)])).await;
    assert_eq!(paired["has_more"], false);
    assert_eq!(paired["turns"].as_array().unwrap().len(), 2);
    assert_eq!(paired["turns"][1]["user_input"], "tied first");
    let legacy = get(history(conv).query(&[("before", before)])).await;
    assert_eq!(legacy["turns"].as_array().unwrap().len(), 1);
    assert_eq!(legacy["turns"][0]["user_input"], "oldest question");
    let zero =
        get(history(conv).query(&[("before", before), ("before_id", id), ("limit", "0")])).await;
    assert_eq!(zero["has_more"], true);
    assert_eq!(zero["turns"][0]["user_input"], "tied first");
    assert_ne!(zero["oldest_message_id"].as_str().unwrap(), id);
    assert_eq!(
        history(foreign)
            .query(&[("before", before), ("before_id", id)])
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
}
