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
//! `initdb`/`postgres`/`pg_ctl` and `openssl` are required, and the toolchain
//! must be PostgreSQL 18+ on OpenSSL 3.5+: PG 18 is the first server that
//! reads `ssl_ecdh_curve` as a TLS 1.3 group list, and OpenSSL 3.5 knows the
//! hybrid group. The suite **fails** when the toolchain is absent (WI#1083) —
//! a skip would report a green "5 passed" without proving anything. The
//! `initdb` binary is taken from `LUNARWING_TEST_PG_BIN` when set, otherwise
//! from `PATH`.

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

/// First PostgreSQL that treats `ssl_ecdh_curve` as a TLS 1.3 group list.
const MIN_POSTGRES_MAJOR: u64 = 18;
/// First OpenSSL that knows `X25519MLKEM768`.
const MIN_OPENSSL: (u64, u64) = (3, 5);

fn pg_bin() -> Result<PathBuf, String> {
    if let Some(configured) = std::env::var_os("LUNARWING_TEST_PG_BIN") {
        let path = PathBuf::from(configured);
        if path.join("initdb").is_file() {
            return Ok(path);
        }
        return Err(format!(
            "LUNARWING_TEST_PG_BIN={} does not contain initdb",
            path.display()
        ));
    }
    let path = std::env::var_os("PATH")
        .ok_or_else(|| "PATH is unset; PostgreSQL 18+ is required".to_string())?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("initdb"))
        .find(|candidate| candidate.is_file())
        .and_then(|initdb| initdb.parent().map(Path::to_path_buf))
        .ok_or_else(|| "initdb not found on PATH; install PostgreSQL 18+".to_string())
}

/// First `major.minor` in a version banner, e.g. `18.7` in
/// `postgres (PostgreSQL) 18.7 ...` or `3.5.9` in `OpenSSL 3.5.9 ...`.
fn version_floor(banner: &str) -> Option<(u64, u64)> {
    banner
        .split_whitespace()
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()))
        .and_then(|token| {
            let mut parts = token.split('.');
            let major = parts.next()?.parse().ok()?;
            let minor = parts.next().unwrap_or("0").parse().ok()?;
            Some((major, minor))
        })
}

fn tool_version(path: &Path) -> Option<(u64, u64)> {
    let output = Command::new(path).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    version_floor(&String::from_utf8_lossy(&output.stdout))
}

/// Everything that would stop the live harness, in the order a reader should
/// fix it. Empty means the proof can run.
fn missing_requirements() -> Vec<String> {
    let mut missing = Vec::new();
    let bin = match pg_bin() {
        Ok(bin) => bin,
        Err(reason) => {
            missing.push(reason);
            return missing;
        }
    };
    for tool in ["initdb", "postgres", "pg_ctl", "pg_isready"] {
        let path = bin.join(tool);
        if !path.is_file() {
            missing.push(format!("{} missing", path.display()));
        }
    }
    match tool_version(&bin.join("postgres")) {
        Some((major, _)) if major >= MIN_POSTGRES_MAJOR => {}
        Some((major, minor)) => missing.push(format!(
            "PostgreSQL {major}.{minor} is below the {MIN_POSTGRES_MAJOR} floor for \
             the TLS 1.3 group list"
        )),
        None => missing.push(format!(
            "{} --version failed",
            bin.join("postgres").display()
        )),
    }
    match tool_version(Path::new("openssl")) {
        Some(version) if version >= MIN_OPENSSL => {}
        Some((major, minor)) => missing.push(format!(
            "OpenSSL {major}.{minor} is below the {}.{} floor for X25519MLKEM768",
            MIN_OPENSSL.0, MIN_OPENSSL.1
        )),
        None => missing.push("openssl --version failed (OpenSSL 3.5+ is required)".to_string()),
    }
    missing
}

/// Hard requirement, not a skip: CI must fail when the live proof cannot run,
/// otherwise the job reports a green "5 passed" that proves nothing (WI#1083).
fn require_tools() {
    let missing = missing_requirements();
    assert!(
        missing.is_empty(),
        "db_tls_kex_policy cannot run: {}",
        missing.join("; ")
    );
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
        let bin = pg_bin().expect("require_tools proved initdb is available");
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

        let child = Command::new(bin.join("postgres"))
            .args(["-D"])
            .arg(&data_dir)
            .args(["-k", &dir.path().to_string_lossy()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("postgres spawns");
        // The guard owns the postmaster across `wait_ready`, which panics on
        // a missed deadline; it is declared after `dir` so the reaper runs
        // before the temp data directory is removed.
        let mut guard = ChildGuard::adopt(child, &bin, &data_dir);
        wait_ready(guard.child_mut(), port, &bin);

        Self {
            data_dir: dir,
            bin,
            port,
            child: Some(guard.release()),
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
            stop_cluster(&self.bin, &self.data_dir.path().join("data"));
            let _ = child.wait();
        }
    }
}

/// Owns a spawned postmaster until the caller releases it.
///
/// `wait_ready` panics when the cluster misses its deadline, and a panic
/// unwinds past a plain `Child` without reaping it: the postmaster survives,
/// keeps the port, and outlives the temp data directory it was given. The
/// guard stops the server on drop, so an aborted startup leaves nothing
/// behind for the next test to collide with.
struct ChildGuard {
    child: Option<Child>,
    bin: PathBuf,
    data_dir: PathBuf,
}

impl ChildGuard {
    fn adopt(child: Child, bin: &Path, data_dir: &Path) -> Self {
        Self {
            child: Some(child),
            bin: bin.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("the guard holds the postmaster until it is released")
    }

    /// Hand the postmaster to `Cluster`, whose `Drop` stops it.
    fn release(mut self) -> Child {
        self.child
            .take()
            .expect("the guard holds the postmaster until it is released")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            stop_cluster(&self.bin, &self.data_dir);
            let _ = child.wait();
        }
    }
}

/// Stop a cluster immediately, ignoring an already-dead server.
fn stop_cluster(bin: &Path, data_dir: &Path) {
    let _ = Command::new(bin.join("pg_ctl"))
        .args(["-D"])
        .arg(data_dir)
        .args(["-m", "immediate", "stop"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Outcome of one readiness probe against the throwaway cluster.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// The server answered a real startup packet and is accepting connections.
    Ready,
    /// Nothing answered the connection attempt yet.
    NoResponse,
    /// The server answered but is rejecting connections, e.g. while it is
    /// still starting up. Carries the probe's own diagnostics.
    Starting(String),
}

/// Classify a `pg_isready` exit status.
///
/// `pg_isready(1)` documents `0` as "accepting connections", `1` as
/// "rejecting connections (for example during startup)", `2` as "no response
/// to the connection attempt", and `3` as "no attempt was made". Anything
/// else (a signal, say) is not a probe result at all, so it is an error
/// rather than something to keep waiting on.
fn classify_probe(code: Option<i32>, detail: &str) -> Result<Probe, String> {
    match code {
        Some(0) => Ok(Probe::Ready),
        Some(1) => Ok(Probe::Starting(detail.to_string())),
        Some(2) => Ok(Probe::NoResponse),
        other => Err(format!(
            "pg_isready made no usable attempt (exit {other:?}): {detail}"
        )),
    }
}

/// One `pg_isready` probe over loopback TCP.
///
/// A bare TCP accept is *not* readiness: PostgreSQL binds its listening
/// socket before it can serve queries and answers `FATAL: the database system
/// is starting up` in that window, which is exactly the race that made
/// `classical_server_falls_back_under_hybrid_first` red on pipeline 9581
/// (WI#1109). The probe therefore asks the server itself, so readiness means
/// "answered a real startup packet" rather than "accepted a socket".
///
/// `pg_isready` needs no authentication: it sends a startup packet and only
/// checks that the server replies, so the cluster's `-A trust` is irrelevant.
fn probe_ready(bin: &Path, port: u16) -> Result<Probe, String> {
    let output = Command::new(bin.join("pg_isready"))
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            &port.to_string(),
            "-U",
            "postgres",
            "-d",
            "postgres",
        ])
        .output()
        .map_err(|error| format!("pg_isready from {} is unusable: {error}", bin.display()))?;
    // `pg_isready` reports its verdict on stdout ("... - accepting
    // connections"); stderr stays empty except for usage errors.
    let verdict = String::from_utf8_lossy(&output.stdout);
    classify_probe(output.status.code(), verdict.trim())
        .map_err(|reason| format!("{}: {reason}", bin.join("pg_isready").display()))
}

fn wait_ready(child: &mut Child, port: u16, bin: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = String::from("no probe completed");
    while Instant::now() < deadline {
        match probe_ready(bin, port) {
            Ok(Probe::Ready) => return,
            Ok(Probe::NoResponse) => {}
            Ok(Probe::Starting(detail)) => last = detail,
            Err(reason) => panic!("{reason}"),
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("postgres exited early: {status}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("postgres did not accept connections on 127.0.0.1:{port} within 30s ({last})");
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

#[tokio::test]
async fn hybrid_server_negotiates_hybrid_under_hybrid_first() {
    require_tools();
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
    require_tools();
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
    require_tools();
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
    require_tools();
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
    require_tools();
    let server = Cluster::start_with_curves(HYBRID_CAPABLE_CURVES);
    let observed = connect(&server, DbTlsKexPolicy::HybridRequired)
        .await
        .expect("hybrid-required connects to a hybrid server");
    assert_eq!(observed[0].group.as_deref(), Some(HYBRID_GROUP));
    assert!(!server.cert.as_os_str().is_empty());
}

#[cfg(test)]
mod tools {
    use super::{MIN_OPENSSL, MIN_POSTGRES_MAJOR, Probe, classify_probe, version_floor};

    #[test]
    fn probe_classification_follows_the_documented_exit_statuses() {
        assert_eq!(classify_probe(Some(0), "accepting"), Ok(Probe::Ready));
        assert_eq!(
            classify_probe(Some(1), "rejecting"),
            Ok(Probe::Starting("rejecting".to_string()))
        );
        assert_eq!(
            classify_probe(Some(2), "no response"),
            Ok(Probe::NoResponse)
        );
        // `3` means the probe never tried, and a signal death is not a probe
        // result: neither may be mistaken for "not ready yet".
        for unusable in [Some(3), None] {
            let error = classify_probe(unusable, "bad flag")
                .expect_err("a probe that made no attempt is an error");
            assert!(error.contains("no usable attempt"), "{error}");
        }
    }

    #[test]
    fn version_floor_reads_postgres_and_openssl_banners() {
        assert_eq!(
            version_floor("postgres (PostgreSQL) 18.7 (Debian 18.7-1.pgdg13+5)"),
            Some((18, 7))
        );
        assert_eq!(
            version_floor("OpenSSL 3.5.9 29 Sep 2026 (Library: OpenSSL 3.5.9 29 Sep 2026)"),
            Some((3, 5))
        );
        assert_eq!(version_floor("initdb (PostgreSQL) 18"), Some((18, 0)));
        assert_eq!(version_floor("no version here"), None);
    }

    #[test]
    fn version_floor_rejects_the_old_toolchain() {
        for banner in ["postgres (PostgreSQL) 17.12", "postgres (PostgreSQL) 16.16"] {
            let version = version_floor(banner).expect("parses");
            assert!(
                version.0 < MIN_POSTGRES_MAJOR,
                "{banner} must be below the floor"
            );
        }
        let openssl = version_floor("OpenSSL 3.0.22 4 Nov 2025").expect("parses");
        assert!(
            openssl < MIN_OPENSSL,
            "bookworm OpenSSL must be below the floor"
        );
    }
}
