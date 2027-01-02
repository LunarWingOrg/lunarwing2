//! API-shape probe: mirrors LunarWing's libsql call sites (ic/src/db/libsql/*)
//! so a version bump can be checked for source compatibility without a build.
use libsql::{Connection, Database as LibSqlDatabase, Row, Value};

async fn build_local(path: &std::path::Path) -> Result<LibSqlDatabase, libsql::Error> {
    libsql::Builder::new_local(path).build().await
}

async fn build_memory() -> Result<LibSqlDatabase, libsql::Error> {
    libsql::Builder::new_local(":memory:").build().await
}

#[allow(dead_code)]
async fn build_remote_replica(
    path: &std::path::Path,
    url: &str,
    auth_token: &str,
) -> Result<LibSqlDatabase, libsql::Error> {
    libsql::Builder::new_remote_replica(path, url.to_string(), auth_token.to_string())
        .build()
        .await
}

fn lock_cause(error: &libsql::Error) -> Option<&'static str> {
    match error {
        libsql::Error::SqliteFailure(code, _) => match code & 0xff {
            libsql::ffi::SQLITE_BUSY => Some("database busy"),
            libsql::ffi::SQLITE_LOCKED => Some("database locked"),
            _ => None,
        },
        libsql::Error::RemoteSqliteFailure(code, _, _) => match code & 0xff {
            libsql::ffi::SQLITE_BUSY => Some("database busy"),
            libsql::ffi::SQLITE_LOCKED => Some("database locked"),
            _ => None,
        },
        _ => None,
    }
}

fn opt_text(s: Option<&str>) -> Value {
    match s {
        Some(s) => Value::Text(s.to_string()),
        None => Value::Null,
    }
}

/// Typed extraction per column's ACTUAL declared type. libsql's `FromValue`
/// impls use `unreachable!` on a type mismatch in BOTH 0.6.0 and 0.10.1, so a
/// probe must never request a mismatched type here.
fn typed_gets(row: &Row) {
    // schema: id TEXT, n INTEGER, b BLOB-or-NULL
    let _: Result<String, _> = row.get::<String>(0);
    let _: Result<i64, _> = row.get::<i64>(1);
    let _: Result<i32, _> = row.get::<i32>(1);
    let _: Result<bool, _> = row.get::<bool>(1);
    let _: Result<Vec<u8>, _> = row.get::<Vec<u8>>(2);
    let _: Result<Value, _> = row.get_value(0);
    let _: Result<Value, _> = row.get_value(2);
}

/// Demonstrate the shared type-mismatch hazard: `FromValue` panics rather
/// than returning `Err`. Present identically in 0.6.0 and 0.10.1.
fn type_mismatch_panics(row: &Row) -> bool {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<i64, _> = row.get::<i64>(0); // col 0 is TEXT
    }));
    r.is_err()
}

async fn core_workload(conn: &Connection) -> Result<(), libsql::Error> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS t (id TEXT PRIMARY KEY, n INTEGER, b BLOB)")
        .await?;
    conn.execute("INSERT INTO t (id, n, b) VALUES (?1, ?2, ?3)", libsql::params![
        "a".to_string(), 1i64, vec![1u8, 2, 3]
    ])
    .await?;
    conn.execute(
        "INSERT INTO t (id, n) VALUES (?1, ?2)",
        libsql::params![opt_text(Some("b")), Value::Integer(2)],
    )
    .await?;

    let mut mismatched_panicked = false;
    let mut rows = conn.query("SELECT id, n, b FROM t", libsql::params![]).await?;
    while let Some(row) = rows.next().await? {
        let id: String = row.get(0)?;
        let n: i64 = row.get(1)?;
        let blob: Value = row.get_value(2)?;
        let v: Value = row.get_value(0)?;
        let _ = (id, n, blob, v);
        typed_gets(&row);
        mismatched_panicked = mismatched_panicked || type_mismatch_panics(&row);
    }

    let tx = conn.transaction().await?;
    tx.execute("UPDATE t SET n = ?1", libsql::params![9i64]).await?;
    let mut q = tx.query("SELECT count(*) FROM t", ()).await?;
    if let Some(r) = q.next().await? {
        let _c: i64 = r.get(0)?;
    }
    tx.commit().await?;

    println!("type_mismatch_panics={mismatched_panicked}");
    let _ = conn.execute("DELETE FROM t", ()).await?;
    let mut q2 = conn.query("SELECT id FROM t", ()).await?;
    let _ = q2.next().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("wi1354-apiprobe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let db = build_local(&dir.join("probe.db")).await?;
    let conn = db.connect()?;
    core_workload(&conn).await?;

    let mem = build_memory().await?;
    let mconn = mem.connect()?;
    mconn.execute_batch("CREATE TABLE m (x INTEGER)").await?;
    mconn.execute("INSERT INTO m VALUES (?1)", libsql::params![1i64]).await?;
    let mut rows = mconn.query("SELECT x FROM m", ()).await?;
    while let Some(row) = rows.next().await? {
        let x: i64 = row.get(0)?;
        let _ = x;
    }

    let e = conn
        .execute("INSERT INTO nope (x) VALUES (1)", ())
        .await
        .err();
    if let Some(e) = e {
        println!("lock_cause={:?} display={}", lock_cause(&e), e);
    }
    println!("API PROBE OK");
    Ok(())
}
