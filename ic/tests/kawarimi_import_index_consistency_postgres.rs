#![cfg(all(feature = "postgres", feature = "integration"))]
//! WI#1251: run the real Python import transaction, then reconnect and exercise
//! startup repair and search. The explicit PostgreSQL lane must not self-skip.

use std::process::{Command, Stdio};
use std::sync::Arc;

use lunarwing::config::DatabaseConfig;
use lunarwing::db::{Database, connect_from_config};
use lunarwing::workspace::{Workspace, paths};
use serde_json::json;
use uuid::Uuid;

async fn connect() -> Arc<dyn Database> {
    let url = std::env::var("DATABASE_URL").expect("PostgreSQL integration requires DATABASE_URL");
    connect_from_config(&DatabaseConfig::from_postgres_url(&url, 4))
        .await
        .expect("connect and migrate PostgreSQL")
}

fn populate(owner: &str, documents: &[(&str, &str)], rollback: bool) {
    let mut child = Command::new("python3")
        .arg("-B")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/kawarimi_import_fixture.py"
        ))
        .stdin(Stdio::piped())
        .spawn()
        .expect("launch Python importer");
    let request = json!({"owner": owner, "documents": documents, "rollback": rollback});
    serde_json::to_writer(child.stdin.take().unwrap(), &request).unwrap();
    assert!(child.wait().unwrap().success(), "Kawarimi fixture failed");
}

async fn assert_hits(ws: &Workspace, path: &str, token: &str, expected: usize) {
    let hits = ws.search(token, 20).await.unwrap();
    assert_eq!(
        hits.iter().filter(|hit| hit.document_path == path).count(),
        expected,
        "{path}: {token}"
    );
}

#[tokio::test]
async fn real_import_restart_rollback_and_scope_consistency() {
    let db = connect().await;
    let owner = format!("kawarimi-{}", Uuid::new_v4());
    let ws = Workspace::new_with_db(owner.clone(), db.clone());
    let other = Workspace::new_with_db(format!("other-{owner}"), db.clone());
    let agent = Workspace::new_with_db(owner.clone(), db.clone()).with_agent(Uuid::new_v4());
    let provider = "imported/hermes-memory/mem0/existing";
    let fresh = "imported/hermes-memory/mem0/fresh";
    let replacements = [
        (paths::MEMORY, "pristine", "foxtrot"),
        (paths::SOUL, "pristine", "golf"),
        (paths::USER, "pristine", "hotel"),
        (provider, "delta", "zulu"),
        ("memories/extra.md", "omega", "yankee"),
        ("imported/hermes-config.json", "epsilon", "xray"),
    ];
    for (path, old, _) in replacements {
        ws.write(path, old).await.unwrap();
        assert_hits(&ws, path, old, 1).await;
    }
    other.write(provider, "otherownerproof").await.unwrap();
    agent.write(provider, "agentproof").await.unwrap();
    let mut docs: Vec<_> = replacements
        .iter()
        .map(|&(path, _, new)| (path, new))
        .collect();
    docs.push((fresh, "whiskey"));
    populate(&owner, &docs, false);
    // The importer commits the full-text projection even without embeddings.
    for &(path, new) in &docs {
        assert_hits(&ws, path, new, 1).await;
    }
    for (path, old, _) in replacements {
        assert_hits(&ws, path, old, 0).await;
    }
    let restarted = Workspace::new_with_db(owner.clone(), connect().await);
    assert_eq!(restarted.repair_stale_index_at_boot(2).await.unwrap(), 0);
    for &(path, new) in &docs {
        assert_eq!(restarted.read_primary(path).await.unwrap().content, new);
        assert_hits(&restarted, path, new, 1).await;
    }
    for (path, old, _) in replacements {
        assert_hits(&restarted, path, old, 0).await;
    }
    populate(&owner, &[(provider, "victor")], true);
    assert_eq!(
        restarted.read_primary(provider).await.unwrap().content,
        "zulu"
    );
    assert_hits(&restarted, provider, "zulu", 1).await;
    assert!(
        db.list_stale_index_documents(&owner, None, 20)
            .await
            .unwrap()
            .is_empty()
    );
    populate(&owner, &[(provider, "uniform")], false);
    assert_hits(&restarted, provider, "uniform", 1).await;
    assert_hits(&restarted, provider, "zulu", 0).await;
    assert_eq!(restarted.repair_stale_index_at_boot(100).await.unwrap(), 0);
    populate(&owner, &[(provider, "")], false);
    assert_hits(&restarted, provider, "uniform", 0).await;
    assert_eq!(restarted.repair_stale_index_at_boot(100).await.unwrap(), 0);
    assert_hits(&other, provider, "otherownerproof", 1).await;
    assert_hits(&agent, provider, "agentproof", 1).await;
}

#[tokio::test]
async fn boot_repair_covers_changed_and_unchanged_bulk_reimports() {
    let db = connect().await;
    let owner = format!("kawarimi-bulk-{}", Uuid::new_v4());
    let ws = Workspace::new_with_db(owner.clone(), db.clone());
    let rows: Vec<_> = (0..151)
        .map(|n| {
            (
                format!("memories/{n}.md"),
                format!("oldtoken{n}"),
                format!("newtoken{n}"),
            )
        })
        .collect();
    let initial: Vec<_> = rows
        .iter()
        .map(|(path, old, _)| (path.as_str(), old.as_str()))
        .collect();
    populate(&owner, &initial, false);
    for &(path, old) in &initial {
        assert_hits(&ws, path, old, 1).await;
    }
    assert_eq!(ws.repair_stale_index_at_boot(100).await.unwrap(), 0);
    let before = ws.read_primary(initial[0].0).await.unwrap();
    populate(&owner, &initial, false);
    let after = ws.read_primary(initial[0].0).await.unwrap();
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(ws.repair_stale_index_at_boot(100).await.unwrap(), 0);
    for &(path, old) in &initial {
        assert_hits(&ws, path, old, 1).await;
    }

    // Simulate an older import whose body matches but whose stamped chunks
    // still contain the previous text, plus an already-stale versioned row.
    let legacy = ws.read_primary(initial[0].0).await.unwrap();
    db.update_document_metadata(legacy.id, &json!({"imported_from": "hermes"}))
        .await
        .unwrap();
    db.replace_chunks(legacy.id, &[(0, "strandedtoken".into(), None)])
        .await
        .unwrap();
    let stale = ws.read_primary(initial[1].0).await.unwrap();
    db.update_document(stale.id, initial[1].1).await.unwrap();
    populate(&owner, &initial, false);
    assert_hits(&ws, initial[0].0, "strandedtoken", 0).await;
    for &(path, old) in &initial[..2] {
        assert_hits(&ws, path, old, 1).await;
    }
    assert_eq!(ws.repair_stale_index_at_boot(100).await.unwrap(), 0);
    let changed: Vec<_> = rows
        .iter()
        .map(|(path, _, new)| (path.as_str(), new.as_str()))
        .collect();
    populate(&owner, &changed, false);
    for (path, old, new) in &rows {
        assert_hits(&ws, path, old, 0).await;
        assert_hits(&ws, path, new, 1).await;
    }
    assert_eq!(ws.repair_stale_index_at_boot(100).await.unwrap(), 0);

    // Simulate interrupted writes after import. Only these rows need boot
    // repair, and there are more than one batch of them.
    for (n, (path, _, _)) in rows.iter().enumerate() {
        let doc = ws.read_primary(path).await.unwrap();
        db.update_document(doc.id, &format!("recovered{n}"))
            .await
            .unwrap();
    }
    let restarted = Workspace::new_with_db(owner.clone(), connect().await);
    assert_eq!(
        restarted.repair_stale_index_at_boot(100).await.unwrap(),
        rows.len()
    );
    assert_eq!(restarted.repair_stale_index_at_boot(100).await.unwrap(), 0);
    for (n, (path, _, new)) in rows.iter().enumerate() {
        assert_hits(&restarted, path, new, 0).await;
        assert_hits(&restarted, path, &format!("recovered{n}"), 1).await;
    }
}
