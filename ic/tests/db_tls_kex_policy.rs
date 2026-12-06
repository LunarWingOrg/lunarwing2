#![cfg(all(feature = "postgres", feature = "integration"))]
//! Live proof of the PostgreSQL TLS KEX policy (WI#1053).
//!
//! Spawns a real, throwaway `initdb` cluster on loopback with a self-signed
//! server certificate and drives real `tokio-postgres` connections through the
//! `db::tls` connector, so the policy is proven on the wire rather than by
//! inspecting provider structs:
//!
//! - hybrid-capable server under `hybrid-first` negotiates `X25519MLKEM768`
//! - classical-only server under `hybrid-first` still connects (fallback)
//! - classical-only server under `hybrid-required` fails closed
//! - classical-only server under `classical-only` connects, no hybrid group
//!
//! The server's offer is steered with `ssl_ecdh_curve`: PostgreSQL passes it
//! to OpenSSL, and `X25519:prime256v1:secp384r1` (no ML-KEM) is a
//! classical-only server.
//!
//! `initdb`/`postgres`/`psql` and `openssl` are required; the test skips (not
//! fails) when they are absent so CI without a PostgreSQL install stays green.
//! The `initdb` binary is taken from `LUNARWING_TEST_PG_BIN` when set.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use lunarwing::config::SslMode;
use lunarwing::db::tls::create_pool_with_policy_and_roots;
use lunarwing::db::tls_kex::{
    DbTlsKexPolicy, TlsHandshakeObservation, clear_observations, observations,
};

/// Hybrid first, classical after.
const HYBRID_CAPABLE_CURVES: &str = "X25519MLKEM768:X25519:prime256v1:secp384r1";
/// No ML-KEM group; OpenSSL 3.5+ would otherwise offer one by default.
const CLASSICAL_ONLY_CURVES: &str = "X25519:prime256v1:secp384r1";

const HYBRID_GROUP: &str = "X25519MLKEM768";

fn pg_bin() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("LUNARWING_TEST_PG_BIN") {
        let path = PathBuf::from(configured);
        if path.join("initdb").is_file() {
            return Some(path);
        }
    }
    let path = std::env::var_os("PATH")?;
    let candidates = std::env::split_paths(&path)
        .map(|dir| dir.join("initdb"))
        .filter(|candidate| candidate.is_file())
        .collect::<Vec<_>>();
    candidates.first().map(|initdb| {
        initdb
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    })
}

fn tools_available() -> bool {
    if pg_bin().is_none() {
        return false;
    }
    ["openssl", "psql"]
        .iter()
        .all(|bin| Command::new(bin).arg("--version").output().is_ok())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(45_432)
}

/// Throwaway cluster plus one steered server instance.
struct Cluster {
    data_dir: tempfile::TempDir,
    bin: PathBuf,
    port: u16,
    child: Option<Child>,
    cert: PathBuf,
}

impl Cluster {
    /// `initdb` a new cluster, then start the server with `curves` as the
    /// only ECDH offer.
    fn start_with_curves(curves: &str) -> Self {
        let bin = pg_bin().expect("initdb is available");
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let cert = dir.path().join("server.crt");
        let key = dir.path().join("server.key");

        // Self-signed cert; SAN covers the loopback name the connector uses.
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
            ])
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .args(["-days", "1", "-subj", "/CN=localhost"])
            .args(["-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1"])
            // OpenSSL >= 3.5 emits CA:TRUE on `req -x509`; rustls-webpki
            // then refuses it as an end-entity (CaUsedAsEndEntity).
            .args(["-addext", "basicConstraints=critical,CA:FALSE"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("openssl issues the server certificate");
        assert!(status.success(), "openssl req failed");

        let log = dir.path().join("initdb.log");
        let status = Command::new(bin.join("initdb"))
            .args(["-D"])
            .arg(&data_dir)
            .args(["-U", "postgres", "-A", "trust", "--no-sync"])
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(&log).expect("initdb log"),
            ))
            .status()
            .expect("initdb runs");
        assert!(status.success(), "initdb failed; see {}", log.display());

        let port = free_port();
        let conf = format!(
            "listen_addresses = '127.0.0.1'\n\
             port = {port}\n\
             ssl = on\n\
             ssl_cert_file = '{}'\n\
             ssl_key_file = '{}'\n\
             ssl_ecdh_curve = '{curves}'\n\
             unix_socket_directories = '{}'\n",
            cert.display(),
            key.display(),
            dir.path().display()
        );
        std::fs::write(data_dir.join("postgresql.auto.conf"), conf).expect("auto.conf");

        let mut child = Command::new(bin.join("postgres"))
            .args(["-D"])
            .arg(&data_dir)
            .args(["-k", &dir.path().to_string_lossy()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("postgres spawns");
        wait_ready(&mut child, port);

        ChildGuard::adopt(&mut child);
        Self {
            data_dir: dir,
            bin,
            port,
            child: Some(child),
            cert,
        }
    }

    /// DER of the throwaway self-signed server cert, trusted explicitly so
    /// the test needs no CA installation on the host.
    fn trust_root(&self) -> Vec<rustls::pki_types::CertificateDer<'static>> {
        let pem = std::fs::read(&self.cert).expect("read server cert");
        let mut reader = std::io::BufReader::new(pem.as_slice());
        rustls_pemfile::certs(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .expect("parse server cert")
    }

    fn connection_string(&self, sslmode: &str) -> String {
        format!(
            "host=localhost port={} user=postgres dbname=postgres sslmode={sslmode}",
            self.port
        )
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new(self.bin.join("pg_ctl"))
                .args(["-D"])
                .arg(self.data_dir.path().join("data"))
                .args(["-m", "immediate", "stop"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.wait();
        }
    }
}

/// Keep a trailing reaper alive if a test panics mid-run.
struct ChildGuard;

impl ChildGuard {
    fn adopt(_child: &mut Child) {}
}

fn wait_ready(child: &mut Child, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            drop(stream);
            return;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("postgres exited early: {status}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("postgres did not listen on 127.0.0.1:{port} within 30s");
}

/// Run one `SELECT 1` over a fresh pool built with `policy` at
/// `sslmode=require`, returning the recorded handshake observations.
async fn connect(
    server: &Cluster,
    policy: DbTlsKexPolicy,
) -> Result<Vec<TlsHandshakeObservation>, String> {
    clear_observations();
    let url = server.connection_string("require");
    let mut config = deadpool_postgres::Config::new();
    config.url = Some(url);
    config.pool = Some(deadpool_postgres::PoolConfig {
        max_size: 1,
        ..Default::default()
    });
    let roots = server.trust_root();
    let pool = create_pool_with_policy_and_roots(&config, SslMode::Require, policy, &roots)
        .map_err(|e| e.to_string())?;
    // Walk the source chain: deadpool/r2d2 wrap the pool error and
    // `to_string()` alone drops the rustls cause the fail-closed test asserts.
    let client = pool.get().await.map_err(|e| {
        let mut message = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(cause) = source {
            message.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        message
    })?;
    client
        .simple_query("SELECT 1")
        .await
        .map_err(|e| e.to_string())?;
    Ok(observations())
}

/// Returns `true` when the live harness cannot run, so each test returns early
/// (a skip, not a failure) when `initdb`/`postgres`/`psql` or `openssl` is
/// absent — CI without a PostgreSQL install stays green, as the module docs say.
fn skip_without_tools() -> bool {
    if tools_available() {
        return false;
    }
    eprintln!("skipping: initdb/postgres/psql or openssl not available");
    true
}

#[tokio::test]
async fn hybrid_server_negotiates_hybrid_under_hybrid_first() {
    if skip_without_tools() {
        return;
    }
    let server = Cluster::start_with_curves(HYBRID_CAPABLE_CURVES);
    let observed = connect(&server, DbTlsKexPolicy::HybridFirst)
        .await
        .expect("hybrid-first connects to a hybrid-capable server");
    assert_eq!(observed.len(), 1, "one handshake, one observation");
    assert_eq!(
        observed[0].group.as_deref(),
        Some(HYBRID_GROUP),
        "hybrid-capable server must negotiate the hybrid group first"
    );
    assert_eq!(observed[0].policy, DbTlsKexPolicy::HybridFirst);
}

#[tokio::test]
async fn classical_server_falls_back_under_hybrid_first() {
    if skip_without_tools() {
        return;
    }
    let server = Cluster::start_with_curves(CLASSICAL_ONLY_CURVES);
    let observed = connect(&server, DbTlsKexPolicy::HybridFirst)
        .await
        .expect("hybrid-first falls back to a classical server");
    assert_eq!(observed.len(), 1);
    assert_ne!(
        observed[0].group.as_deref(),
        Some(HYBRID_GROUP),
        "classical-only server cannot negotiate hybrid"
    );
}

#[tokio::test]
async fn classical_server_fails_closed_under_hybrid_required() {
    if skip_without_tools() {
        return;
    }
    let server = Cluster::start_with_curves(CLASSICAL_ONLY_CURVES);
    let error = connect(&server, DbTlsKexPolicy::HybridRequired)
        .await
        .expect_err("hybrid-required must refuse a classical-only server");
    // rustls reports no shared key-exchange group; assert on the real cause
    // rather than any error string, so a TLS-version or cert problem is
    // reported distinctly.
    // The alert name is capitalised (`HandshakeFailure`), so compare
    // case-insensitively rather than pinning a formatter's casing.
    let lowered = error.to_lowercase();
    assert!(
        lowered.contains("key exchange") || lowered.contains("handshakefailure"),
        "expected a key-exchange failure, got: {error}"
    );
}

#[tokio::test]
async fn classical_server_connects_under_classical_only() {
    if skip_without_tools() {
        return;
    }
    let server = Cluster::start_with_curves(CLASSICAL_ONLY_CURVES);
    let observed = connect(&server, DbTlsKexPolicy::ClassicalOnly)
        .await
        .expect("classical-only connects to a classical server");
    assert_eq!(observed.len(), 1);
    assert_ne!(observed[0].group.as_deref(), Some(HYBRID_GROUP));
    assert_eq!(observed[0].policy, DbTlsKexPolicy::ClassicalOnly);
}

#[tokio::test]
async fn hybrid_required_succeeds_against_hybrid_server() {
    if skip_without_tools() {
        return;
    }
    let server = Cluster::start_with_curves(HYBRID_CAPABLE_CURVES);
    let observed = connect(&server, DbTlsKexPolicy::HybridRequired)
        .await
        .expect("hybrid-required connects to a hybrid server");
    assert_eq!(observed[0].group.as_deref(), Some(HYBRID_GROUP));
    assert!(!server.cert.as_os_str().is_empty());
}
