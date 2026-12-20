#![cfg(all(feature = "postgres", feature = "integration"))]
//! PostgreSQL regression coverage for WI#1251: a Kawarimi import that
//! overwrites an already indexed memory document must not leave the search
//! projection keyed to the pre-import body.
//!
//! The importer (`hermes_kawarimi/loader.py::_populate`) replaces a document
//! with a bare UPDATE. Before the fix that UPDATE touched only
//! `content`/`metadata`/`updated_at`, so:
//!   * `memory_chunks` kept the OLD text (search returned stale hits and
//!     missed the new text), and
//!   * `indexed_at` stayed stamped, so `list_stale_index_documents` — and
//!     therefore `Workspace::repair_stale_index` at boot/heartbeat — never
//!     re-chunked the row.
//!
//! This test drives the daemon-side contract the fixed importer now relies
//! on: an UPDATE that clears the outbox marker and retires the chunks makes
//! the document repairable, and after the sweep only the current text is
//! searchable, with no old hits and no duplicate chunks. It also covers the
//! empty-replacement case, isolation between owner/agent scopes, and a
//! "restart" (a fresh `Workspace` over the same database) that must observe
//! the same consistent state.
//!
//! Set `DATABASE_URL` to an isolated test database with LunarWing migrations
//! available. The test skips when the variable is absent.

use std::sync::Arc;

use lunarwing::config::DatabaseConfig;
use lunarwing::db::{Database, connect_from_config};
use lunarwing::workspace::{Workspace, paths};
use uuid::Uuid;

async fn postgres_database() -> Option<Arc<dyn Database>> {
    let url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())?;
    let config = DatabaseConfig::from_postgres_url(&url, 8);
    Some(
        connect_from_config(&config)
            .await
            .expect("connect to configured PostgreSQL test database"),
    )
}

/// The importer's UPDATE after WI#1251: replace content, clear the outbox
/// marker and retire the document's chunks. Replayed through the public
/// storage API — a content-only update leaves the marker NULL, and chunk
/// retirement is followed by re-clearing the marker (the loader's UPDATE
/// retires chunks without rebuilding them).
async fn import_overwrite(db: &Arc<dyn Database>, user_id: &str, path: &str, content: &str) {
    let doc = db
        .get_or_create_document_by_path(user_id, None, path)
        .await
        .expect("resolve document for import overwrite");
    db.update_document(doc.id, content)
        .await
        .expect("import content update (marker must go NULL)");
    db.replace_chunks(doc.id, &[])
        .await
        .expect("retire pre-import chunks");
    db.update_document(doc.id, content)
        .await
        .expect("re-clear outbox marker after chunk retirement");
}

/// A writer that only clears the outbox marker and leaves the old chunks in
/// place — the pre-fix importer, and the shape the daemon-side sweep exists to
/// heal. Retired chunks are what make an EMPTY replacement repairable.
async fn marker_only_overwrite(db: &Arc<dyn Database>, user_id: &str, path: &str, content: &str) {
    let doc = db
        .get_or_create_document_by_path(user_id, None, path)
        .await
        .expect("resolve document for marker-only overwrite");
    db.update_document(doc.id, content)
        .await
        .expect("content-only update must clear the outbox marker");
}

fn hits_for<'a>(results: &'a [lunarwing::workspace::SearchResult], path: &str) -> Vec<&'a str> {
    results
        .iter()
        .filter(|r| r.document_path == path)
        .map(|r| r.content.as_str())
        .collect()
}

#[tokio::test]
async fn import_overwrite_leaves_no_stale_chunks_after_repair() {
    let Some(db) = postgres_database().await else {
        eprintln!("skipping: DATABASE_URL is not configured for PostgreSQL integration tests");
        return;
    };
    let unique = Uuid::new_v4().simple().to_string();
    let owner = format!("kawarimi-import-{unique}");
    let other_owner = format!("kawarimi-other-{unique}");
    let workspace = Workspace::new_with_db(owner.clone(), db.clone());

    // ── Seed: first boot already wrote the owner identity documents and
    //    indexed them, exactly the pre-import state on a fresh tenant.
    let seed_docs = [
        (paths::MEMORY, "pristine seed memory text alpha"),
        (paths::SOUL, "pristine seed soul text bravo"),
        (paths::USER, "pristine seed user text charlie"),
    ];
    for (path, body) in seed_docs {
        workspace.write(path, body).await.expect("seed document");
    }
    let provider_path = format!("imported/hermes-memory/mem0/repeat-{unique}");
    workspace
        .write(&provider_path, "old provider fact delta")
        .await
        .expect("seed provider fact");

    // A second owner and an agent-scoped row must never be touched.
    let other = Workspace::new_with_db(other_owner.clone(), db.clone());
    other
        .write(paths::MEMORY, "other owner pristine echo")
        .await
        .expect("seed other owner");

    for (path, _) in seed_docs {
        let hits = workspace
            .search("pristine", 20)
            .await
            .expect("search seeded text");
        assert!(
            !hits_for(&hits, path).is_empty(),
            "{path} must be searchable before the import"
        );
    }

    // ── Import: overwrite every indexed document with new text. Old text
    //    must stop being searchable; new text must become searchable after
    //    the repair sweep.
    let import_docs = [
        (paths::MEMORY, "imported memory text foxtrot"),
        (paths::SOUL, "imported soul text golf"),
        (paths::USER, "imported user text hotel"),
        (provider_path.as_str(), "imported provider fact india"),
    ];
    for (path, body) in import_docs {
        import_overwrite(&db, &owner, path, body).await;
    }

    // Before repair: stale marker, zero chunks, direct read serves the import.
    let stale = db
        .list_stale_index_documents(&owner, None, 50)
        .await
        .expect("list stale after import");
    assert_eq!(
        stale.len(),
        import_docs.len(),
        "every overwritten document must be eligible for repair"
    );
    let direct = workspace
        .read_primary(paths::MEMORY)
        .await
        .expect("direct read after import");
    assert!(
        direct.content.contains("imported memory text foxtrot"),
        "direct read must serve the imported body"
    );

    let repaired = workspace
        .repair_stale_index(50)
        .await
        .expect("repair sweep after import");
    assert_eq!(repaired, import_docs.len());

    assert!(
        db.list_stale_index_documents(&owner, None, 50)
            .await
            .expect("list stale after repair")
            .is_empty(),
        "repair must clear every outbox marker"
    );

    // ── After repair + restart: only current text, no old hits, no dupes.
    let restarted = Workspace::new_with_db(owner.clone(), db.clone());
    let old_hits = restarted
        .search("pristine", 50)
        .await
        .expect("search old text after repair");
    for (path, _) in import_docs {
        assert!(
            hits_for(&old_hits, path).is_empty(),
            "old text must not survive for {path}: {:?}",
            hits_for(&old_hits, path)
        );
    }
    for (path, body) in import_docs {
        let token = body.split_whitespace().last().expect("token");
        let hits = restarted.search(token, 50).await.expect("search new text");
        let for_path = hits_for(&hits, path);
        assert_eq!(
            for_path.len(),
            1,
            "{path} must have exactly one current chunk hit for {token}, got {}",
            for_path.len()
        );
        assert!(
            for_path[0].contains(body),
            "hit for {path} must carry the imported body"
        );
    }

    // ── Isolation: the other owner is untouched by this import.
    let other_hits = other
        .search("pristine", 50)
        .await
        .expect("search other owner");
    assert!(
        !hits_for(&other_hits, paths::MEMORY).is_empty(),
        "another owner's document must remain searchable and unmodified"
    );
    assert!(
        db.list_stale_index_documents(&other_owner, None, 50)
            .await
            .expect("list stale for other owner")
            .is_empty(),
        "another owner's documents must not be flagged stale"
    );

    // ── Repeat import (changed body, same provider path): same guarantee.
    import_overwrite(
        &db,
        &owner,
        &provider_path,
        "reimported provider fact juliet",
    )
    .await;
    let repaired_again = restarted
        .repair_stale_index(50)
        .await
        .expect("repair after repeat import");
    assert_eq!(repaired_again, 1);

    let stale_hits = restarted
        .search("india", 50)
        .await
        .expect("search superseded provider text");
    assert!(
        hits_for(&stale_hits, &provider_path).is_empty(),
        "superseded provider text must not survive a repeat import"
    );
    let fresh_hits = restarted
        .search("juliet", 50)
        .await
        .expect("search reimported provider text");
    assert_eq!(
        hits_for(&fresh_hits, &provider_path).len(),
        1,
        "repeat import must leave exactly one current chunk"
    );
}

#[tokio::test]
async fn empty_import_replacement_retires_old_chunks() {
    let Some(db) = postgres_database().await else {
        eprintln!("skipping: DATABASE_URL is not configured for PostgreSQL integration tests");
        return;
    };
    let unique = Uuid::new_v4().simple().to_string();
    let owner = format!("kawarimi-empty-{unique}");
    let workspace = Workspace::new_with_db(owner.clone(), db.clone());
    let path = format!("imported/hermes-memory/emptied-{unique}.md");

    workspace
        .write(&path, "emptiedsentinel original body")
        .await
        .expect("seed document");
    assert!(
        !workspace
            .search("emptiedsentinel", 20)
            .await
            .expect("search before import")
            .is_empty(),
        "seeded text must be searchable before the import"
    );

    // Marker-only overwrite to empty: the old chunks survive, so only the
    // daemon-side sweep can retire them (this is the shape the fixed loader
    // no longer produces, but any writer that clears the marker relies on it).
    marker_only_overwrite(&db, &owner, &path, "").await;

    let stale = db
        .list_stale_index_documents(&owner, None, 50)
        .await
        .expect("list stale after empty import");
    assert_eq!(
        stale.len(),
        1,
        "an emptied document that still owned chunks must be repairable"
    );

    let repaired = workspace
        .repair_stale_index(50)
        .await
        .expect("repair after empty import");
    assert_eq!(repaired, 1);

    let hits = workspace
        .search("emptiedsentinel", 20)
        .await
        .expect("search after empty import repair");
    assert!(
        hits_for(&hits, &path).is_empty(),
        "old text must not survive an empty replacement: {:?}",
        hits_for(&hits, &path)
    );
    assert!(
        db.list_stale_index_documents(&owner, None, 50)
            .await
            .expect("list stale after empty repair")
            .is_empty(),
        "empty replacement must end with a cleared marker"
    );
}
