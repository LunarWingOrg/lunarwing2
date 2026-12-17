#![cfg(all(feature = "postgres", feature = "integration"))]
//! WI#1211: gateway chat history pagination against real PostgreSQL.
//!
//! The reader used to derive `has_more` from the remainder of a `limit + 4`
//! look-behind batch and page on `created_at` alone. Both lose history: a
//! strict `created_at < before` window skips rows sharing the cursor
//! timestamp, and a batch that ran out mid-turn reported "no more" while
//! older turns were still stored.
//!
//! This target runs in the `rust-test-postgres-integration` CI lane
//! (`DATABASE_URL` + pgvector service).

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use lunarwing::config::DatabaseConfig;
use lunarwing::db::{ConversationStore, Database};
use lunarwing::db::postgres::PgBackend;
use lunarwing::history::MessageCursor;
use lunarwing::history::roles::{
    ASSISTANT_ROLE, TOOL_CALLS_ROLE, TURN_RECOVERY_ROLE, USER_ROLE,
};

async fn test_backend() -> Arc<PgBackend> {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/lunarwing_test".to_string());
    let backend = PgBackend::new(&DatabaseConfig::from_postgres_url(&url, 4))
        .await
        .expect("failed to connect to PostgreSQL test service");
    backend
        .run_migrations()
        .await
        .expect("failed to run PostgreSQL test migrations");
    Arc::new(backend)
}

/// Insert one row with an explicit timestamp.
///
/// The trait-level `add_conversation_message` always stamps `NOW()`, which
/// cannot place a page boundary or create a deliberate timestamp tie, so the
/// rows are written directly. That mirrors how the report reproduced the
/// failure.
async fn insert_row(
    db: &PgBackend,
    conv: Uuid,
    role: &str,
    content: &str,
    created_at: DateTime<Utc>,
) {
    let conn = db.pool().get().await.expect("pool connection");
    conn.execute(
        "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) \
         VALUES ($1, $2, $3, $4, $5)",
        &[&Uuid::new_v4(), &conv, &role, &content, &created_at],
    )
    .await
    .expect("insert conversation message");
}

async fn seed_conversation(
    db: &PgBackend,
    rows: &[(String, String)],
    tie_at: Option<usize>,
) -> Uuid {
    let conv = db
        .create_conversation("gateway", &format!("wi1211-{}", Uuid::new_v4()), None)
        .await
        .expect("create conversation");
    let base = Utc::now() - Duration::seconds(rows.len() as i64 + 10);

    for (idx, (role, content)) in rows.iter().enumerate() {
        // `tie_at` gives that row the timestamp of its predecessor.
        let offset = match tie_at {
            Some(tie) if idx >= tie => idx.saturating_sub(1),
            _ => idx,
        } as i64;
        insert_row(
            db,
            conv,
            role,
            content,
            base + Duration::seconds(offset),
        )
        .await;
    }
    conv
}

/// Page to exhaustion with `limit` and return every row, oldest first.
async fn drain(db: &PgBackend, conv: Uuid, limit: i64) -> (Vec<(String, String)>, usize) {
    let (first, mut has_more) = db
        .list_conversation_messages_paginated(conv, None, limit)
        .await
        .expect("first page");
    let mut collected: Vec<(String, String)> = first
        .iter()
        .map(|m| (m.role.clone(), m.content.clone()))
        .collect();
    let mut cursor = MessageCursor::oldest(&first);
    let mut pages = 1;
    while has_more {
        let current = cursor.expect("a page with has_more must expose a cursor");
        let (page, more) = db
            .list_conversation_messages_paginated(conv, Some(current), limit)
            .await
            .expect("next page");
        assert!(!page.is_empty(), "a page with has_more must not be empty");
        let next = MessageCursor::oldest(&page);
        assert_ne!(next, Some(current), "the cursor must advance");
        cursor = next;
        has_more = more;
        pages += 1;
        assert!(pages <= 16, "pagination did not terminate");
        collected.extend(page.iter().map(|m| (m.role.clone(), m.content.clone())));
    }
    (collected, pages)
}

/// The recovered six-row turn from the report plus one older pair and `newer`
/// plain pairs. The 45..=51 sweep covers the boundary shapes that lost
/// history on the release build.
fn recovered_layout(newer: usize) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    rows.push((USER_ROLE.to_string(), "oldest question".to_string()));
    rows.push((ASSISTANT_ROLE.to_string(), "oldest answer".to_string()));
    rows.push((USER_ROLE.to_string(), "recovered question".to_string()));
    for marker in ["Retrying", "Processing", "Completed"] {
        rows.push((
            TURN_RECOVERY_ROLE.to_string(),
            format!(r#"{{"state":"{marker}"}}"#),
        ));
    }
    rows.push((TOOL_CALLS_ROLE.to_string(), "[]".to_string()));
    rows.push((ASSISTANT_ROLE.to_string(), "Complete.".to_string()));
    for i in 0..newer {
        rows.push((USER_ROLE.to_string(), format!("q{i}")));
        rows.push((ASSISTANT_ROLE.to_string(), format!("a{i}")));
    }
    rows
}

#[tokio::test]
async fn test_history_pagination_reaches_older_turns_across_boundary() {
    let db = test_backend().await;

    for newer in 45..=51 {
        let expected = recovered_layout(newer);
        let conv = seed_conversation(&db, &expected, None).await;
        let (collected, _pages) = drain(&db, conv, 50).await;
        assert_eq!(
            collected, expected,
            "newer={newer}: paging must reach every row exactly once"
        );
    }
}

#[tokio::test]
async fn test_history_pagination_keeps_equal_timestamp_rows() {
    let db = test_backend().await;

    let mut expected: Vec<(String, String)> = Vec::new();
    expected.push((USER_ROLE.to_string(), "oldest question".to_string()));
    expected.push((ASSISTANT_ROLE.to_string(), "oldest answer".to_string()));
    expected.push((USER_ROLE.to_string(), "tied first".to_string()));
    expected.push((USER_ROLE.to_string(), "tied second".to_string()));
    expected.push((ASSISTANT_ROLE.to_string(), "answer".to_string()));
    for i in 0..24 {
        expected.push((USER_ROLE.to_string(), format!("q{i}")));
        expected.push((ASSISTANT_ROLE.to_string(), format!("a{i}")));
    }

    // Row 3 ("tied second") reuses the timestamp of row 2.
    let conv = seed_conversation(&db, &expected, Some(3)).await;
    let (collected, _pages) = drain(&db, conv, 50).await;
    assert_eq!(
        collected, expected,
        "tied rows must appear exactly once and older history must stay reachable"
    );
}

#[tokio::test]
async fn test_history_pagination_reaches_below_standalone_rows() {
    let db = test_backend().await;

    let mut expected: Vec<(String, String)> = Vec::new();
    expected.push((USER_ROLE.to_string(), "oldest question".to_string()));
    expected.push((ASSISTANT_ROLE.to_string(), "oldest answer".to_string()));
    for i in 0..55 {
        expected.push((ASSISTANT_ROLE.to_string(), format!("notice {i}")));
    }

    let conv = seed_conversation(&db, &expected, None).await;
    let (collected, _pages) = drain(&db, conv, 50).await;
    assert_eq!(
        collected, expected,
        "standalone assistant rows must not hide older history"
    );
}

#[tokio::test]
async fn test_history_pagination_keeps_conversation_isolation() {
    let db = test_backend().await;

    let mine = db
        .create_conversation("gateway", &format!("wi1211-mine-{}", Uuid::new_v4()), None)
        .await
        .expect("create conversation");
    let theirs = db
        .create_conversation(
            "gateway",
            &format!("wi1211-theirs-{}", Uuid::new_v4()),
            None,
        )
        .await
        .expect("create conversation");

    for i in 0..3 {
        insert_row(
            &db,
            mine,
            USER_ROLE,
            &format!("mine {i}"),
            Utc::now() + Duration::seconds(i),
        )
        .await;
        insert_row(
            &db,
            theirs,
            USER_ROLE,
            &format!("theirs {i}"),
            Utc::now() + Duration::seconds(i),
        )
        .await;
    }

    let (rows, has_more) = db
        .list_conversation_messages_paginated(mine, None, 50)
        .await
        .expect("page");
    assert!(!has_more);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|m| m.content.starts_with("mine")));
}
