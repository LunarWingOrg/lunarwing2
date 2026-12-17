#![cfg(all(feature = "postgres", feature = "integration"))]
//! Integration tests for the workspace module.
//!
//! Requires a running PostgreSQL with pgvector extension.
//! Set DATABASE_URL=postgres://localhost/lunarwing_test

use std::sync::Arc;
use std::time::Duration;

use lunarwing::config::DatabaseConfig;
use lunarwing::db::Database;
use lunarwing::db::postgres::PgBackend;
use lunarwing::error::WorkspaceError;
use lunarwing::workspace::{MockEmbeddings, Repository, SearchConfig, Workspace, paths};

async fn get_pool() -> deadpool_postgres::Pool {
    get_pool_with_size(4).await
}

async fn get_pool_with_size(size: usize) -> deadpool_postgres::Pool {
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/lunarwing_test".to_string());
    let backend = PgBackend::new(&DatabaseConfig::from_postgres_url(&database_url, size))
        .await
        .expect("failed to connect to PostgreSQL test service");
    backend
        .run_migrations()
        .await
        .expect("failed to run PostgreSQL test migrations");
    backend.pool()
}

async fn cleanup_user(pool: &deadpool_postgres::Pool, user_id: &str) {
    let conn = pool.get().await.expect("Failed to get connection");
    conn.execute(
        "DELETE FROM memory_documents WHERE user_id = $1",
        &[&user_id],
    )
    .await
    .ok();
}

#[tokio::test]
async fn test_workspace_write_and_read() {
    let pool = get_pool().await;
    let user_id = "test_write_read";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write a file
    let doc = workspace
        .write("README.md", "# Hello World\n\nThis is a test.")
        .await
        .expect("Failed to write");

    assert_eq!(doc.path, "README.md");
    assert!(doc.content.contains("Hello World"));

    // Read it back
    let doc2 = workspace.read("README.md").await.expect("Failed to read");
    assert_eq!(doc2.content, "# Hello World\n\nThis is a test.");

    // Cleanup
    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_append() {
    let pool = get_pool().await;
    let user_id = "test_append";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write initial content
    workspace
        .write("notes.md", "Line 1")
        .await
        .expect("Failed to write");

    // Append more
    workspace
        .append("notes.md", "Line 2")
        .await
        .expect("Failed to append");

    // Read and verify
    let doc = workspace.read("notes.md").await.expect("Failed to read");
    assert_eq!(doc.content, "Line 1\nLine 2");

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_nested_paths() {
    let pool = get_pool().await;
    let user_id = "test_nested";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write nested files
    workspace
        .write("projects/alpha/README.md", "# Alpha")
        .await
        .expect("Failed to write alpha");
    workspace
        .write("projects/alpha/notes.md", "Notes here")
        .await
        .expect("Failed to write notes");
    workspace
        .write("projects/beta/README.md", "# Beta")
        .await
        .expect("Failed to write beta");

    // List root
    let root = workspace.list("").await.expect("Failed to list root");
    assert_eq!(root.len(), 1); // just "projects/"
    assert!(root[0].is_directory);
    assert_eq!(root[0].name(), "projects");

    // List projects
    let projects = workspace
        .list("projects")
        .await
        .expect("Failed to list projects");
    assert_eq!(projects.len(), 2); // alpha/, beta/

    // List alpha
    let alpha = workspace
        .list("projects/alpha")
        .await
        .expect("Failed to list alpha");
    assert_eq!(alpha.len(), 2); // README.md, notes.md

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_delete() {
    let pool = get_pool().await;
    let user_id = "test_delete";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write and verify exists
    workspace
        .write("temp.md", "temporary")
        .await
        .expect("Failed to write");
    assert!(workspace.exists("temp.md").await.expect("exists failed"));

    // Delete
    workspace.delete("temp.md").await.expect("Failed to delete");

    // Verify gone
    assert!(!workspace.exists("temp.md").await.expect("exists failed"));

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_memory_operations() {
    let pool = get_pool().await;
    let user_id = "test_memory_ops";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Append to memory
    workspace
        .append_memory("User prefers dark mode")
        .await
        .expect("Failed to append memory");
    workspace
        .append_memory("User's timezone is PST")
        .await
        .expect("Failed to append memory");

    // Read memory
    let memory = workspace.memory().await.expect("Failed to get memory");
    assert!(memory.content.contains("dark mode"));
    assert!(memory.content.contains("PST"));
    // Entries should be separated by double newline
    assert!(memory.content.contains("\n\n"));

    cleanup_user(&pool, user_id).await;
}

/// WI#1186: append_memory reads MEMORY.md before updating its content. Lock
/// after lookup so the test exercises the UPDATE, not the initial upsert.
#[tokio::test]
async fn memory_content_update_preserves_postgres_lock_timeout() {
    let pool = get_pool_with_size(2).await;
    let repo = Repository::new(pool.clone());
    let user_id = format!("memory-lock-{}", uuid::Uuid::new_v4());
    let doc = repo
        .get_or_create_document_by_path(&user_id, None, paths::MEMORY)
        .await
        .unwrap();
    let mut holder = pool.get().await.unwrap();
    let tx = holder.transaction().await.unwrap();
    tx.query_one(
        "SELECT id FROM memory_documents WHERE id = $1 FOR UPDATE",
        &[&doc.id],
    )
    .await
    .unwrap();

    // The holder stays checked out, so only this session can run the UPDATE.
    let writer = pool.get().await.unwrap();
    writer
        .batch_execute("SET lock_timeout = '100ms'")
        .await
        .unwrap();
    drop(writer);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        repo.update_document(doc.id, "blocked"),
    )
    .await;
    tx.rollback().await.unwrap();
    let retry = repo.update_document(doc.id, "recovered").await;
    cleanup_user(&pool, &user_id).await;
    assert!(
        matches!(&result, Ok(Err(WorkspaceError::DatabaseLocked { reason })) if reason == "lock not available"),
        "expected typed lock contention, got {result:?}"
    );
    retry.expect("content update should succeed after rollback");
}

#[tokio::test]
async fn test_workspace_daily_log() {
    let pool = get_pool().await;
    let user_id = "test_daily_log";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Append to daily log (timestamped)
    workspace
        .append_daily_log("Started working on feature X")
        .await
        .expect("Failed to append daily log");

    // Read today's log
    let log = workspace
        .today_log()
        .await
        .expect("Failed to get today log");
    assert!(log.content.contains("feature X"));
    // Should have timestamp prefix like [HH:MM:SS]
    assert!(log.content.contains("["));

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_fts_search() {
    let pool = get_pool().await;
    let user_id = "test_fts_search";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write some documents
    workspace
        .write(
            "docs/authentication.md",
            "# Authentication\n\nThe system uses JWT tokens for authentication.",
        )
        .await
        .expect("write failed");
    workspace
        .write(
            "docs/database.md",
            "# Database\n\nWe use PostgreSQL with pgvector for vector search.",
        )
        .await
        .expect("write failed");
    workspace
        .write(
            "docs/api.md",
            "# API\n\nThe REST API uses JSON for request and response bodies.",
        )
        .await
        .expect("write failed");

    // Search for JWT (FTS only since no embeddings)
    let results = workspace
        .search_with_config("JWT authentication", SearchConfig::default().fts_only())
        .await
        .expect("search failed");

    assert!(!results.is_empty(), "Should find results for JWT");
    assert!(
        results[0].content.contains("JWT"),
        "Top result should contain JWT"
    );

    // Search for PostgreSQL
    let results = workspace
        .search_with_config("PostgreSQL database", SearchConfig::default().fts_only())
        .await
        .expect("search failed");

    assert!(!results.is_empty(), "Should find results for PostgreSQL");
    assert!(
        results[0].content.contains("PostgreSQL"),
        "Top result should contain PostgreSQL"
    );

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_hybrid_search_with_mock_embeddings() {
    let pool = get_pool().await;
    let user_id = "test_hybrid_search";
    cleanup_user(&pool, user_id).await;

    // Create workspace with mock embeddings (1536 dimensions to match OpenAI)
    let embeddings = Arc::new(MockEmbeddings::new(1536));
    let workspace = Workspace::new(user_id, pool.clone()).with_embeddings_uncached(embeddings);

    // Write documents
    workspace
        .write(
            "memory.md",
            "The user prefers dark mode and vim keybindings.",
        )
        .await
        .expect("write failed");
    workspace
        .write(
            "prefs.md",
            "Settings: theme=dark, editor=vim, font=monospace",
        )
        .await
        .expect("write failed");

    // Hybrid search
    let results = workspace
        .search("dark theme preference", 5)
        .await
        .expect("search failed");

    assert!(!results.is_empty(), "Should find results");
    // At least one result should be a hybrid match (found by both FTS and vector)
    // or we should have results from either method

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_list_all() {
    let pool = get_pool().await;
    let user_id = "test_list_all";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write files at various depths
    workspace.write("README.md", "root").await.unwrap();
    workspace.write("docs/intro.md", "intro").await.unwrap();
    workspace.write("docs/api/rest.md", "rest").await.unwrap();
    workspace.write("src/main.md", "main").await.unwrap();

    // List all
    let all = workspace.list_all().await.expect("list_all failed");
    assert_eq!(all.len(), 4);
    assert!(all.contains(&"README.md".to_string()));
    assert!(all.contains(&"docs/intro.md".to_string()));
    assert!(all.contains(&"docs/api/rest.md".to_string()));
    assert!(all.contains(&"src/main.md".to_string()));

    cleanup_user(&pool, user_id).await;
}

#[tokio::test]
async fn test_workspace_system_prompt() {
    let pool = get_pool().await;
    let user_id = "test_system_prompt";
    cleanup_user(&pool, user_id).await;

    let workspace = Workspace::new(user_id, pool.clone());

    // Write identity files
    workspace
        .write(paths::AGENTS, "You are a helpful assistant.")
        .await
        .unwrap();
    workspace
        .write(paths::SOUL, "Be kind and thorough.")
        .await
        .unwrap();
    workspace.write(paths::USER, "Name: Alice").await.unwrap();

    // Get system prompt
    let prompt = workspace
        .system_prompt()
        .await
        .expect("system_prompt failed");

    assert!(
        prompt.contains("helpful assistant"),
        "Should include AGENTS.md"
    );
    assert!(
        prompt.contains("kind and thorough"),
        "Should include SOUL.md"
    );
    assert!(prompt.contains("Alice"), "Should include USER.md");

    cleanup_user(&pool, user_id).await;
}

// ── Multi-scope workspace read tests ──────────────────────────────────
//
// These exercise the PostgreSQL-optimized `_multi` query paths
// (repository.rs) that the libSQL backend covers via default trait impls.

#[tokio::test]
async fn test_multi_scope_read_across_scopes() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_read";
    let alice_id = "ms_alice_read";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    // Write a doc as "shared"
    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("docs/team-standup.md", "Team standup notes from Monday")
        .await
        .expect("shared write failed");

    // Alice with "shared" as an additional read scope
    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    let doc = ws_alice
        .read("docs/team-standup.md")
        .await
        .expect("cross-scope read failed");
    assert_eq!(doc.content, "Team standup notes from Monday");

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_write_stays_in_primary() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_write";
    let alice_id = "ms_alice_write";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    ws_alice
        .write("notes/personal.md", "Alice's private note")
        .await
        .expect("alice write failed");

    // Shared workspace should NOT see Alice's note
    let ws_shared = Workspace::new(shared_id, pool.clone());
    let result = ws_shared.read("notes/personal.md").await;
    assert!(result.is_err(), "Shared scope should not see Alice's note");

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_list_all_merges() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_list";
    let alice_id = "ms_alice_list";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    // Write as alice (plain, no multi-scope)
    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    ws_alice_plain
        .write("notes/personal.md", "My notes")
        .await
        .expect("alice write failed");

    // Write as shared
    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("docs/shared-doc.md", "Shared document")
        .await
        .expect("shared write failed");

    // Alice with multi-scope should see both
    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    let all_paths = ws_alice.list_all().await.expect("list_all failed");
    assert!(
        all_paths.contains(&"notes/personal.md".to_string()),
        "Should contain alice's note: {:?}",
        all_paths
    );
    assert!(
        all_paths.contains(&"docs/shared-doc.md".to_string()),
        "Should contain shared doc: {:?}",
        all_paths
    );

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_list_directory_merges() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_dir";
    let alice_id = "ms_alice_dir";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    ws_alice_plain
        .write("docs/alice-doc.md", "Alice's doc")
        .await
        .expect("alice write failed");

    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("docs/shared-doc.md", "Shared doc")
        .await
        .expect("shared write failed");

    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    let entries = ws_alice.list("docs").await.expect("list failed");
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert!(
        paths.contains(&"docs/alice-doc.md"),
        "Should contain alice's doc: {:?}",
        paths
    );
    assert!(
        paths.contains(&"docs/shared-doc.md"),
        "Should contain shared doc: {:?}",
        paths
    );

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_read_priority_primary_first() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_prio";
    let alice_id = "ms_alice_prio";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    // Write same path in both scopes
    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("config/settings.md", "Shared settings v1")
        .await
        .expect("shared write failed");

    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    ws_alice_plain
        .write("config/settings.md", "Alice's settings override")
        .await
        .expect("alice write failed");

    // Alice with multi-scope should get her own version (primary scope wins)
    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    let doc = ws_alice
        .read("config/settings.md")
        .await
        .expect("read failed");
    assert_eq!(
        doc.content, "Alice's settings override",
        "Primary scope should take priority"
    );

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_exists_spans_scopes() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_exists";
    let alice_id = "ms_alice_exists";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("docs/shared-only.md", "Shared content")
        .await
        .expect("shared write failed");

    // Alice without multi-scope should NOT see it
    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    assert!(
        !ws_alice_plain
            .exists("docs/shared-only.md")
            .await
            .expect("exists failed"),
        "Alice without multi-scope should not see shared doc"
    );

    // Alice with multi-scope should see it
    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);
    assert!(
        ws_alice
            .exists("docs/shared-only.md")
            .await
            .expect("exists failed"),
        "Alice with multi-scope should see shared doc"
    );

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_search_spans_scopes() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_search";
    let alice_id = "ms_alice_search";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write(
            "docs/architecture.md",
            "The microservice architecture uses gRPC for inter-service communication",
        )
        .await
        .expect("shared write failed");

    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    ws_alice_plain
        .write("notes/ideas.md", "Consider switching to GraphQL federation")
        .await
        .expect("alice write failed");

    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);

    // Search for content in the shared scope
    let results = ws_alice
        .search_with_config(
            "microservice gRPC architecture",
            SearchConfig::default().fts_only(),
        )
        .await
        .expect("search failed");
    assert!(!results.is_empty(), "Should find results from shared scope");

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_multi_scope_append_stays_in_primary() {
    let pool = get_pool().await;
    let shared_id = "ms_shared_append";
    let alice_id = "ms_alice_append";
    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;

    // Write a document as "shared"
    let ws_shared = Workspace::new(shared_id, pool.clone());
    ws_shared
        .write("notes/log.md", "shared original content")
        .await
        .expect("shared write failed");

    // Alice has "shared" as a read scope and appends to the same path
    let ws_alice = Workspace::new(alice_id, pool.clone())
        .with_additional_read_scopes(vec![shared_id.to_string()]);
    ws_alice
        .append("notes/log.md", "alice appended line")
        .await
        .expect("alice append failed");

    // Shared document must be unchanged (write isolation)
    let shared_doc = ws_shared
        .read("notes/log.md")
        .await
        .expect("shared read failed");
    assert_eq!(
        shared_doc.content, "shared original content",
        "Append must not modify the secondary scope's document"
    );

    // Alice should have her own copy with the appended content
    let ws_alice_plain = Workspace::new(alice_id, pool.clone());
    let alice_doc = ws_alice_plain
        .read("notes/log.md")
        .await
        .expect("alice read failed");
    assert_eq!(
        alice_doc.content, "alice appended line",
        "Append should create a new document in alice's scope"
    );

    cleanup_user(&pool, shared_id).await;
    cleanup_user(&pool, alice_id).await;
}

#[tokio::test]
async fn test_knowledge_sync_refresh_additive_on_postgres() {
    let pool = get_pool().await;
    let user_id = "test_knowledge_sync";
    cleanup_user(&pool, user_id).await;

    // Published-generation fixture: two notes plus the manifest the daemon's
    // load_generation() requires (schema 1, 12+ hex-digit source revision).
    let fixture = tempfile::tempdir().expect("fixture");
    let notes = fixture.path().join("agent-notes-by-agent/rarity");
    std::fs::create_dir_all(&notes).expect("notes dir");
    for topic in ["a", "b"] {
        std::fs::write(
            notes.join(format!("{topic}.md")),
            format!("# {topic}\n\nsource {topic}\n"),
        )
        .expect("note");
    }
    let manifest = fixture
        .path()
        .join(".git/lunarwing-study-notes-generation.json");
    std::fs::create_dir_all(manifest.parent().expect("git dir")).expect("git dir");
    std::fs::write(
        manifest,
        serde_json::json!({
            "schema_version": 1,
            "source_revision": "aaaaaaaaaaaa",
            "published_at": "2026-09-09T00:00:00Z",
        })
        .to_string(),
    )
    .expect("manifest");

    let workspace = Workspace::new(user_id, pool.clone());
    let state_dir = tempfile::tempdir().expect("state");
    let config = lunarwing::workspace::knowledge_sync::KnowledgeSyncConfig {
        enabled: true,
        source_home: fixture.path().to_path_buf(),
        state_dir: state_dir.path().to_path_buf(),
        cadence_hours: 6,
        max_records_per_run: 1,
        max_bytes_per_run: 1_024,
    };

    // Bounded passes: one note per run, then the unchanged-generation skip.
    let first =
        lunarwing::workspace::knowledge_sync::run_knowledge_sync_once(&workspace, &config, false)
            .await;
    assert!(first.successful);
    assert_eq!(first.notes_added, 1);
    assert_eq!(first.notes_deferred, 1);
    let second =
        lunarwing::workspace::knowledge_sync::run_knowledge_sync_once(&workspace, &config, false)
            .await;
    assert!(second.successful);
    assert_eq!(second.notes_added, 1);
    assert_eq!(second.notes_deferred, 0);
    let unchanged =
        lunarwing::workspace::knowledge_sync::run_knowledge_sync_once(&workspace, &config, false)
            .await;
    assert!(unchanged.skipped);
    assert_eq!(unchanged.skip_reason, Some("source_unchanged"));

    // Local operator edits are never overwritten by a later generation.
    workspace
        .write("study-notes/rarity/a.md", "# Local\n\noperator edit\n")
        .await
        .expect("operator edit");
    std::fs::write(notes.join("c.md"), "# c\n\nsource c\n").expect("new note");
    std::fs::write(
        fixture
            .path()
            .join(".git/lunarwing-study-notes-generation.json"),
        serde_json::json!({
            "schema_version": 1,
            "source_revision": "bbbbbbbbbbbb",
            "published_at": "2026-09-09T01:00:00Z",
        })
        .to_string(),
    )
    .expect("manifest refresh");
    let refreshed =
        lunarwing::workspace::knowledge_sync::run_knowledge_sync_once(&workspace, &config, false)
            .await;
    assert!(refreshed.successful);
    assert_eq!(refreshed.notes_added, 1);
    let local = workspace
        .read_primary("study-notes/rarity/a.md")
        .await
        .expect("local note");
    assert!(local.content.contains("operator edit"));
    assert!(
        workspace
            .read_primary("study-notes/rarity/c.md")
            .await
            .is_ok()
    );

    cleanup_user(&pool, user_id).await;
}
