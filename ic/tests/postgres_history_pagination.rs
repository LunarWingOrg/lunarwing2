#![cfg(all(feature = "postgres", feature = "integration"))]
//! WI#1211: run the gateway pagination contract against migrated PostgreSQL.

use std::process::{Command, Stdio};
use std::sync::Arc;

use lunarwing as app;
use lunarwing::config::DatabaseConfig;
use lunarwing::db::postgres::PgBackend;
use lunarwing::db::{ConversationStore, Database};
use lunarwing::history::ConversationMessage;
use serde_json::Value;
use uuid::Uuid;

#[path = "support/history_pagination.rs"]
mod history;

fn database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/lunarwing_test".to_string())
}

async fn test_backend() -> Arc<PgBackend> {
    let backend = PgBackend::new(&DatabaseConfig::from_postgres_url(&database_url(), 4))
        .await
        .expect("connect to PostgreSQL test service");
    backend.run_migrations().await.expect("run migrations");
    Arc::new(backend)
}

async fn seed(db: &PgBackend, rows: &[ConversationMessage]) -> Uuid {
    let conv = db
        .create_conversation("gateway", "test-user", None)
        .await
        .unwrap();
    let conn = db.pool().get().await.unwrap();
    for row in rows {
        conn.execute(
            "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at)
             VALUES ($1, $2, $3, $4, $5)",
            &[&row.id, &conv, &row.role, &row.content, &row.created_at],
        )
        .await
        .unwrap();
    }
    conv
}

fn import_kawarimi(session: Uuid, mode: &str) -> Uuid {
    let imported = Command::new("python3")
        .env("DATABASE_URL", database_url())
        .args([
            "-B",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/kawarimi_tool_history_fixture.py"
            ),
        ])
        .arg(session.to_string())
        .arg(mode)
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(imported.status.success(), "Kawarimi {mode} fixture failed");
    Uuid::parse_str(std::str::from_utf8(&imported.stdout).unwrap().trim()).unwrap()
}

#[tokio::test]
async fn kawarimi_repairs_tied_calls_without_moving_native_messages() {
    let db = test_backend().await;
    let session = Uuid::new_v4();
    let id = import_kawarimi(session, "malformed");
    let initial = db.list_conversation_messages(id).await.unwrap();
    assert_eq!(initial.len(), 7);
    assert_eq!(initial[1].role, "tool");
    assert_eq!(initial[1].content, "remembered");
    assert_eq!(initial[2].content, "answer");

    // A later native message shares the timestamp. The importer must neither
    // rewrite its identity nor push the repaired exchange past it.
    let native = Uuid::new_v4();
    let conn = db.pool().get().await.unwrap();
    let order: i64 = conn
        .query_one(
            "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at)
         VALUES ($1, $2, 'assistant', 'native', $3) RETURNING write_order",
            &[&native, &id, &initial[0].created_at],
        )
        .await
        .unwrap()
        .get(0);

    let fresh = import_kawarimi(Uuid::new_v4(), "corrected");
    let first = history::history_client(db.clone()).await;
    let reference = history::get(first(fresh)).await;
    let turns = reference["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["tool_calls"][0]["result_preview"], "remembered");
    assert_eq!(turns[0]["response"], "answer");
    assert_eq!(turns[1]["preamble"], "going to check");
    assert_eq!(turns[1]["response"], "final");
    assert_eq!(turns[1]["tool_calls"], serde_json::json!([]));
    assert!(!reference.to_string().contains("private-"));

    for _ in 0..2 {
        assert_eq!(import_kawarimi(session, "corrected"), id);
        let rows = db.list_conversation_messages(id).await.unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[0].id, initial[0].id);
        assert_eq!(rows[1].role, "tool_calls");
        assert_eq!(rows[2].id, initial[2].id);
        assert_eq!(rows[3].id, native);
        assert!(
            rows[..4]
                .iter()
                .all(|r| r.created_at == initial[0].created_at)
        );
        assert_eq!(rows[6].content, "unassociated-private-result");
        let current: i64 = conn
            .query_one(
                "SELECT write_order FROM conversation_messages WHERE id = $1",
                &[&native],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(current, order);
        let reopened = history::history_client(test_backend().await).await;
        let body = history::get(reopened(id)).await;
        assert_eq!(body["turns"][0], turns[0]);
        assert_eq!(body["turns"][1]["response"], "native");
        assert_eq!(body["turns"][2]["preamble"], "going to check");
        assert_eq!(body["turns"][2]["response"], "final");
        assert!(!body.to_string().contains("private-"));
        let older = history::get(reopened(id).query(&[
            ("before", rows[3].created_at.to_rfc3339()),
            ("before_id", native.to_string()),
            ("limit", "1".to_string()),
        ]))
        .await;
        assert_eq!(older["turns"].as_array().unwrap(), &turns[..1]);
    }
}

#[tokio::test]
async fn kawarimi_growing_tied_exchange_keeps_the_answer_before_a_native_question() {
    let db = test_backend().await;
    let conn = db.pool().get().await.unwrap();
    for result in ["absent", "blank", "unmatched"] {
        let session = Uuid::new_v4();
        let id = import_kawarimi(session, &format!("malformed:{result}"));
        let initial = db.list_conversation_messages(id).await.unwrap();
        let answer = initial.last().unwrap();
        assert_eq!(answer.content, "answer");
        let native = Uuid::new_v4();
        let order: i64 = conn
            .query_one(
                "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at)
                 VALUES ($1, $2, 'user', 'native request', $3) RETURNING write_order",
                &[&native, &id, &answer.created_at],
            )
            .await
            .unwrap()
            .get(0);

        for _ in 0..2 {
            assert_eq!(import_kawarimi(session, &format!("corrected:{result}")), id);
            let rows = db.list_conversation_messages(id).await.unwrap();
            assert_eq!(rows.len(), initial.len() + 2);
            assert_eq!(rows[0].id, initial[0].id);
            assert_eq!(rows[1].role, "tool_calls");
            assert_eq!(rows[rows.len() - 2].id, answer.id);
            assert_eq!(rows.last().unwrap().id, native);
            assert!(rows.iter().all(|r| r.created_at == answer.created_at));
            let current: i64 = conn
                .query_one(
                    "SELECT write_order FROM conversation_messages WHERE id = $1",
                    &[&native],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(current, order);

            let reopened = history::history_client(test_backend().await).await;
            let body = history::get(reopened(id)).await;
            let turns = body["turns"].as_array().unwrap();
            assert_eq!(turns.len(), 2);
            assert_eq!(turns[0]["user_input"], "question");
            assert_eq!(turns[0]["tool_calls"][0]["result_missing"], true);
            assert_eq!(turns[0]["response"], "answer");
            assert_eq!(turns[1]["user_input"], "native request");
            assert!(turns[1]["tool_calls"].as_array().unwrap().is_empty());
            assert!(turns[1]["response"].is_null());
        }
    }
}

#[tokio::test]
async fn kawarimi_reopens_imported_tools_after_gateway_restart() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/kawarimi_tool_history.json")).unwrap();
    let db = test_backend().await;
    let first = history::history_client(db.clone()).await;
    for mode in ["fresh", "reimport"] {
        let id = import_kawarimi(Uuid::new_v4(), mode);
        let rows = db.list_conversation_messages(id).await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.role.as_str()).collect::<Vec<_>>(),
            [
                "user",
                "tool_calls",
                "tool",
                "tool_calls",
                "assistant",
                "user",
                "assistant",
                "user",
                "tool_calls",
                "assistant",
                "user",
                "tool_calls",
                "assistant",
                "user",
                "tool",
                "assistant",
            ]
        );
        for (row, expected) in rows.iter().zip(fixture["rows"].as_array().unwrap()) {
            let value = if row.role == "tool_calls" {
                serde_json::from_str(&row.content).unwrap()
            } else {
                Value::String(row.content.clone())
            };
            assert_eq!(value, expected[2]);
        }
        assert_eq!(rows[14].content, "recoverable");
        let original = history::get(first(id)).await;
        // A new DB pool, gateway and session manager must give the same answer.
        let restarted = history::history_client(test_backend().await).await;
        let reopened = history::get(restarted(id)).await;
        assert_eq!(original, reopened);
        let turns = reopened["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 5);
        for (key, value) in fixture["turn"].as_object().unwrap() {
            assert_eq!(&turns[0][key], value, "{key}");
        }
        // A one-row page ending at the first answer still needs both batches
        // and the question on the other side of the unassociated result.
        let page = history::get(restarted(id).query(&[
            ("before", rows[5].created_at.to_rfc3339()),
            ("before_id", rows[5].id.to_string()),
            ("limit", "1".to_string()),
        ]))
        .await;
        assert_eq!(page["turns"].as_array().unwrap(), &turns[..1]);
        assert_eq!(turns[1]["response"], "hello");
        assert_eq!(turns[1]["tool_calls"], serde_json::json!([]));
        assert_eq!(turns[2]["tool_calls"][0]["result_preview"], "remembered");
        assert_eq!(turns[2]["response"], "recorded");
        assert_eq!(turns[3]["preamble"], "Checking.");
        assert_eq!(turns[3]["tool_calls"][0]["result_preview"], "found");
        assert_eq!(turns[3]["response"], "checked");
        assert_eq!(turns[4]["response"], "final");
        for hidden in [
            "unassigned",
            "recoverable",
            "private-argument",
            "malformed-private-call",
        ] {
            assert!(!reopened.to_string().contains(hidden));
        }
    }
}

#[tokio::test]
async fn test_preallocated_notice_identity_reaches_history() {
    let db = test_backend().await;
    history::assert_preallocated_notice_identity(db.as_ref()).await;
}

#[tokio::test]
async fn test_history_pagination_reaches_older_turns_across_boundary() {
    let db = test_backend().await;
    for rows in history::recovery_cases() {
        let conv = seed(&db, &rows).await;
        history::assert_recovery_pages(db.clone(), conv, &rows).await;
    }
}

#[tokio::test]
async fn test_history_pagination_keeps_equal_timestamp_rows() {
    let db = test_backend().await;
    let rows = history::tied_questions();
    let conv = seed(&db, &rows).await;
    assert_eq!(
        history::assert_pages(db.as_ref(), conv, &rows, 50).await,
        [50, 3]
    );
    let foreign = db
        .create_conversation("gateway", "other", None)
        .await
        .unwrap();
    history::assert_gateway_cursors(db, conv, foreign).await;
}

#[tokio::test]
async fn test_history_pagination_reaches_below_standalone_rows() {
    let db = test_backend().await;
    let rows = history::standalone();
    let conv = seed(&db, &rows).await;
    assert_eq!(
        history::assert_pages(db.as_ref(), conv, &rows, 50).await,
        [50, 33]
    );
}

#[tokio::test]
async fn test_history_pagination_keeps_conversation_isolation() {
    let db = test_backend().await;
    let rows = history::interrupted();
    let conv = seed(&db, &rows).await;
    history::assert_isolation(db.as_ref(), conv, &rows).await;
}

#[tokio::test]
async fn test_history_pagination_upgrade_assigns_existing_rows_and_continues_on_insert() {
    let db = test_backend().await;
    let mut conn = db.pool().get().await.unwrap();
    let tx = conn.transaction().await.unwrap();
    // Shadow the migrated table for this transaction only. All three writes
    // have the same timestamp, including the one made after the upgrade.
    tx.batch_execute(
        "CREATE TEMP TABLE conversation_messages (
            id UUID PRIMARY KEY, conversation_id UUID NOT NULL, created_at TIMESTAMPTZ DEFAULT NOW()
         ) ON COMMIT DROP;
         INSERT INTO conversation_messages (id, conversation_id)
         SELECT gen_random_uuid(), '00000000-0000-0000-0000-000000000001'
         FROM generate_series(1, 2);",
    )
    .await
    .unwrap();
    tx.batch_execute(include_str!(
        "../migrations/V29__conversation_message_order.sql"
    ))
    .await
    .unwrap();
    let latest = tx
        .query_one(
            "INSERT INTO conversation_messages (id, conversation_id)
             VALUES (gen_random_uuid(), '00000000-0000-0000-0000-000000000001')
             RETURNING write_order",
            &[],
        )
        .await
        .unwrap();
    let stats = tx
        .query_one(
            "SELECT count(DISTINCT write_order), max(write_order) FROM conversation_messages",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(stats.get::<_, i64>(0), 3);
    assert_eq!(stats.get::<_, i64>(1), latest.get::<_, i64>(0));
    tx.rollback().await.unwrap();
}
