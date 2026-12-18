#![cfg(all(feature = "postgres", feature = "integration"))]
//! WI#1211: run the gateway pagination contract against migrated PostgreSQL.

use std::sync::Arc;

use lunarwing as app;
use lunarwing::config::DatabaseConfig;
use lunarwing::db::postgres::PgBackend;
use lunarwing::db::{ConversationStore, Database};
use lunarwing::history::ConversationMessage;
use uuid::Uuid;

#[path = "support/history_pagination.rs"]
mod history;

async fn test_backend() -> Arc<PgBackend> {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/lunarwing_test".to_string());
    let backend = PgBackend::new(&DatabaseConfig::from_postgres_url(&url, 4))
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
