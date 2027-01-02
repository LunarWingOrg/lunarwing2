//! Production-migration probe: runs LunarWing's verbatim SCHEMA +
//! INCREMENTAL_MIGRATIONS + IDEMPOTENT_ADD_COLUMN_MIGRATIONS with the same
//! apply/record/transaction logic as ic/src/db/libsql_migrations.rs.
mod schema_gen;
use schema_gen::{IDEMPOTENT_ADD_COLUMN_MIGRATIONS, INCREMENTAL_MIGRATIONS, SCHEMA};

type R<T> = Result<T, String>;

async fn column_exists(conn: &libsql::Connection, table: &str, column: &str) -> R<bool> {
    let sql = format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1");
    let mut rows = conn.query(&sql, libsql::params![column]).await.map_err(|e| e.to_string())?;
    Ok(rows.next().await.ok().flatten().is_some())
}

async fn repair_misnumbered_v15(conn: &libsql::Connection) -> R<()> {
    let mut rows = conn
        .query(
            "SELECT name FROM _migrations WHERE version = 15",
            libsql::params![],
        )
        .await
        .map_err(|e| e.to_string())?;
    if let Some(row) = rows.next().await.map_err(|e| e.to_string())? {
        let name: String = row.get(0).map_err(|e| e.to_string())?;
        if name == "document_versions" {
            conn.execute("DELETE FROM _migrations WHERE version = 15", ())
                .await
                .map_err(|e| e.to_string())?;
            println!("repaired_misnumbered_v15=true");
        }
    }
    Ok(())
}

async fn run_incremental(conn: &libsql::Connection) -> R<usize> {
    repair_misnumbered_v15(conn).await?;
    let mut applied = 0usize;
    for &(version, name, sql) in INCREMENTAL_MIGRATIONS {
        let mut rows = conn
            .query("SELECT 1 FROM _migrations WHERE version = ?1", libsql::params![version])
            .await
            .map_err(|e| e.to_string())?;
        if rows.next().await.ok().flatten().is_some() {
            continue;
        }
        let skip_sql = if let Some(&(_, table, column)) = IDEMPOTENT_ADD_COLUMN_MIGRATIONS
            .iter()
            .find(|(v, _, _)| *v == version)
        {
            column_exists(conn, table, column).await?
        } else {
            false
        };
        let tx = conn.transaction().await.map_err(|e| format!("V{version} tx: {e}"))?;
        if skip_sql {
            println!("  V{version} {name}: column already exists, recorded only");
        } else {
            tx.execute_batch(sql).await.map_err(|e| format!("V{version} ({name}) failed: {e}"))?;
        }
        tx.execute(
            "INSERT INTO _migrations (version, name) VALUES (?1, ?2)",
            libsql::params![version, name],
        )
        .await
        .map_err(|e| format!("record V{version}: {e}"))?;
        tx.commit().await.map_err(|e| format!("commit V{version}: {e}"))?;
        applied += 1;
        println!("  applied V{version} {name}");
    }
    Ok(applied)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).cloned().unwrap_or_else(|| "/tmp/wi1354/mig.db".into());
    let mode = args.get(2).cloned().unwrap_or_else(|| "full".into());

    let db = libsql::Builder::new_local(&path).build().await?;
    let conn = db.connect()?;

    // Driver default BEFORE LunarWing's own `PRAGMA busy_timeout = 5000`.
    {
        let mut bt = conn.query("PRAGMA busy_timeout", ()).await?;
        if let Some(r) = bt.next().await? {
            let n: i64 = r.get(0)?;
            println!("driver_default_busy_timeout_ms={n}");
        }
    }
    let mut v = conn.query("SELECT sqlite_version()", ()).await?;
    if let Some(r) = v.next().await? {
        let s: String = r.get(0)?;
        println!("engine_sqlite_version={s}");
    }

    if mode == "schema-only" {
        conn.execute_batch(SCHEMA).await?;
        println!("schema_only=ok");
        return Ok(());
    }

    conn.execute_batch(SCHEMA).await?;
    println!("base_schema=ok");

    // V15 mis-record repair path: simulate the historical numbering conflict.
    if mode == "v15repair" {
        conn.execute("INSERT OR REPLACE INTO _migrations (version,name) VALUES (15,'document_versions')", ()).await?;
        println!("seeded_bad_v15=true");
    }

    let n = run_incremental(&conn).await?;
    println!("incremental_applied={n}");

    // Re-run: must be a no-op (idempotency).
    let n2 = run_incremental(&conn).await?;
    println!("rerun_applied={n2} (expect 0)");

    let mut rows = conn.query("SELECT count(*), max(version) FROM _migrations", ()).await?;
    if let Some(r) = rows.next().await? {
        let c: i64 = r.get(0)?;
        let m: i64 = r.get(1)?;
        println!("migrations_recorded={c} max_version={m}");
    }
    // Integrity + FK + WAL checks.
    let mut ic = conn.query("PRAGMA integrity_check", ()).await?;
    if let Some(r) = ic.next().await? {
        let s: String = r.get(0)?;
        println!("integrity_check={s}");
    }
    let mut jm = conn.query("PRAGMA journal_mode", ()).await?;
    if let Some(r) = jm.next().await? {
        let s: String = r.get(0)?;
        println!("journal_mode={s}");
    }
    let mut fk = conn.query("PRAGMA foreign_keys", ()).await?;
    if let Some(r) = fk.next().await? {
        let s: i64 = r.get(0)?;
        println!("foreign_keys={s}");
    }
    // Table count to prove every CREATE in SCHEMA landed.
    let mut tc = conn.query("SELECT count(*) FROM sqlite_master WHERE type IN ('table','index','trigger','view')", ()).await?;
    if let Some(r) = tc.next().await? {
        let c: i64 = r.get(0)?;
        println!("schema_objects={c}");
    }
    println!("MIG PROBE OK path={path} mode={mode}");
    Ok(())
}
