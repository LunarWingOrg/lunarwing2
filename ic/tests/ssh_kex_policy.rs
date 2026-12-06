//! Live proof of the hybrid-first SSH KEX policy (WI#1052).
//!
//! Spawns a real OpenSSH `sshd` on loopback and drives it through the
//! `ssh_client` surface, so the policy is proven on the wire rather than by
//! inspecting config structs:
//!
//! - forced hybrid: connect, command, rekey, multi-channel
//! - classical-only server: `hybrid-first` falls through, `hybrid-required`
//!   fails closed
//! - classical-only policy against a hybrid server
//! - `ssh_git` preflight inherits the same policy
//!
//! `sshd` runs unprivileged on a high port; auth uses a throwaway keypair.
//! Skipped (not failed) when `sshd`/`ssh` are absent, so CI without an SSH
//! server does not go red.
//!
//! Each test passes its KEX policy explicitly.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunarwing::bridge::ssh::{HostKeyMode, SSHHostConfig, SSHKeyType};
use lunarwing::bridge::ssh_client::{self, connect_and_verify_host_key_with_policy};
use lunarwing::bridge::ssh_hostkeys::HostKeyVerifier;
use lunarwing::bridge::ssh_kex::SshKexPolicy;
use russh::ChannelMsg;
use tempfile::TempDir;

const HYBRID: &str = "mlkem768x25519-sha256";
const CLASSICAL: &str = "curve25519-sha256";
/// Both families, hybrid first (OpenSSH's own default order).
const BOTH: &str = "mlkem768x25519-sha256,curve25519-sha256";

struct Sshd {
    child: Child,
    dir: TempDir,
    port: u16,
    client_key: PathBuf,
    host_key_line: String,
}

/// Absolute path to `sshd`.
///
/// sshd re-executes itself and refuses to start when argv[0] is a bare name,
/// so a plain `Command::new("sshd")` never becomes a listening daemon.
fn sshd_bin() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("sshd"))
        .find(|candidate| candidate.is_file())
}

fn ssh_available() -> bool {
    if sshd_bin().is_none() {
        return false;
    }
    ["ssh", "sshd", "ssh-keygen"]
        .iter()
        .all(|bin| Command::new(bin).arg("-V").output().is_ok())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(42_422)
}

fn keygen(path: &Path) {
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .expect("ssh-keygen runs");
    assert!(status.success(), "ssh-keygen failed for {}", path.display());
}

impl Sshd {
    /// Start `sshd` with an explicit `KexAlgorithms` list; `None` keeps the
    /// server defaults.
    fn start(kex_env: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let host_key = dir.path().join("hostkey");
        let client_key = dir.path().join("clientkey");
        keygen(&host_key);
        keygen(&client_key);

        let authorized_keys = dir.path().join("authorized_keys");
        std::fs::copy(client_key.with_extension("pub"), &authorized_keys).expect("authorized_keys");

        let port = free_port();
        let mut config = format!(
            "Port {port}\n\
             ListenAddress 127.0.0.1\n\
             HostKey {}\n\
             PidFile {}\n\
             UsePAM no\n\
             PasswordAuthentication no\n\
             PubkeyAuthentication yes\n\
             AuthorizedKeysFile {}\n\
             StrictModes no\n\
             HostKeyAlgorithms ssh-ed25519\n\
             LogLevel VERBOSE\n",
            host_key.display(),
            dir.path().join("sshd.pid").display(),
            authorized_keys.display(),
        );
        if let Some(kex) = kex_env {
            config.push_str(&format!("KexAlgorithms {kex}\n"));
        }
        let config_path = dir.path().join("sshd_config");
        std::fs::File::create(&config_path)
            .and_then(|mut file| file.write_all(config.as_bytes()))
            .expect("write sshd_config");

        let stderr_log = dir.path().join("sshd.log");
        let child = Command::new(sshd_bin().expect("sshd located"))
            .arg("-f")
            .arg(&config_path)
            .args(["-D", "-e"])
            .stderr(Stdio::from(
                std::fs::File::create(&stderr_log).expect("sshd log"),
            ))
            .stdout(Stdio::null())
            .spawn()
            .expect("sshd spawns");

        let host_key_line = std::fs::read_to_string(host_key.with_extension("pub"))
            .expect("host public key")
            .trim()
            .to_string();

        let sshd = Self {
            child,
            dir,
            port,
            client_key,
            host_key_line,
        };
        sshd.wait_until_ready();
        sshd
    }

    fn wait_until_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let log = std::fs::read_to_string(self.dir.path().join("sshd.log")).unwrap_or_default();
        panic!("sshd did not start on port {}:\n{log}", self.port);
    }

    fn host(&self) -> SSHHostConfig {
        SSHHostConfig {
            host: "127.0.0.1".to_string(),
            port: self.port,
            user: whoami(),
            key_type: SSHKeyType::Ed25519,
            host_key_mode: HostKeyMode::Strict,
            known_host_key: Some(self.host_key_line.clone()),
            connect_timeout_secs: 10,
            operation_timeout_secs: 20,
            keepalive_interval_secs: 0,
            keepalive_max_misses: 0,
        }
    }

    fn ssh_agent_key_line(&self) -> String {
        std::fs::read_to_string(self.client_key.with_extension("pub"))
            .expect("client public key")
            .trim()
            .to_string()
    }

    fn verifier(&self) -> Arc<HostKeyVerifier> {
        Arc::new(HostKeyVerifier::new())
    }

    fn credentials(&self) -> lunarwing::bridge::ssh::SSHCredentials {
        let key_data = std::fs::read(&self.client_key).expect("read client key");
        lunarwing::bridge::ssh::SSHCredentials {
            key_data: zeroize::Zeroizing::new(key_data),
            passphrase: None,
        }
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn whoami() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "nobody".to_string())
}

/// `sshd -T` on the running config is the server's real view of its
/// `KexAlgorithms`.
fn server_kexes(sshd: &Sshd) -> Vec<String> {
    let output = Command::new(sshd_bin().expect("sshd located"))
        .args(["-T", "-f"])
        .arg(sshd.dir().join("sshd_config"))
        .output()
        .expect("sshd -T");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            line.split_once(' ')
                .filter(|(key, _)| key.eq_ignore_ascii_case("kexalgorithms"))
                .map(|(_, value)| value)
        })
        .map(|list| list.split(',').map(str::to_string).collect())
        .unwrap_or_default()
}

/// The whole daemon-side path: connect with host-key verification,
/// authenticate, run a command, report what KEX was negotiated.
async fn exec(sshd: &Sshd, policy: SshKexPolicy) -> (Result<String, String>, Option<String>) {
    let cfg = sshd.host();
    let verifier = Arc::clone(&sshd.verifier());
    let mut session = match ssh_client::connect_verified_with_policy(&cfg, verifier, policy).await {
        Ok(session) => session,
        Err(error) => return (Err(error.to_string()), None),
    };
    let kex = session.negotiated_kex();
    let creds = sshd.credentials();
    let result = ssh_client::connect_and_exec_with(&mut session, &cfg, &creds, "echo ping")
        .await
        .map(|out| String::from_utf8_lossy(&out.stdout).to_string())
        .map_err(|error| error.to_string());
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    (result, kex)
}

#[tokio::test]
async fn hybrid_first_negotiates_hybrid_on_a_hybrid_only_server() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(HYBRID));
    assert_eq!(server_kexes(&sshd), vec![HYBRID.to_string()]);

    let (result, kex) = exec(&sshd, SshKexPolicy::HybridFirst).await;
    assert!(result.expect("command succeeds").ends_with("ping\n"));
    assert_eq!(kex.as_deref(), Some(HYBRID));
}

#[tokio::test]
async fn hybrid_required_fails_closed_against_a_classical_server() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(CLASSICAL));
    let (result, kex) = exec(&sshd, SshKexPolicy::HybridRequired).await;
    let error = result.expect_err("hybrid-required must fail");
    // The message names the requirement *and* what the wire actually
    // negotiated, so the downgrade was observed rather than assumed.
    assert!(error.contains(HYBRID), "error should name hybrid: {error}");
    assert!(
        error.contains(CLASSICAL),
        "error should name what was negotiated: {error}"
    );
    let _ = kex;
}

#[tokio::test]
async fn hybrid_first_still_works_against_a_classical_server() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    for algorithm in [CLASSICAL, "diffie-hellman-group14-sha256"] {
        let sshd = Sshd::start(Some(algorithm));
        let (result, kex) = exec(&sshd, SshKexPolicy::HybridFirst).await;
        assert!(
            result
                .expect("classical fallback succeeds")
                .ends_with("ping\n")
        );
        assert_eq!(kex.as_deref(), Some(algorithm));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn negotiated_algorithm_telemetry_carries_no_key_material() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(HYBRID));
    let host_key_b64 = sshd
        .host_key_line
        .split_whitespace()
        .nth(1)
        .expect("host key base64")
        .to_string();
    let user_key_b64 = sshd
        .ssh_agent_key_line()
        .split_whitespace()
        .nth(1)
        .expect("client key base64")
        .to_string();

    // Install a permissive thread-local subscriber instead of relying on
    // `logs_contain`: `#[traced_test]` filters by this test binary's own crate
    // name (`ssh_kex_policy=trace`), which drops the library log targets the
    // assertion is about. A `trace` filter keeps them.
    let subscriber = tracing_test::internal::get_subscriber(
        tracing_test::internal::MockWriter::new(tracing_test::internal::global_buf()),
        "trace",
    );
    let dispatch: tracing::Dispatch = subscriber.into();
    let _guard = tracing::dispatcher::set_default(&dispatch);

    let (result, _) = exec(&sshd, SshKexPolicy::HybridFirst).await;
    result.expect("hybrid session succeeds");

    // The row names every negotiated algorithm...
    let captured = {
        let buf = tracing_test::internal::global_buf().lock().unwrap().clone();
        String::from_utf8_lossy(&buf).to_string()
    };
    assert!(
        captured.contains("SSH KEX negotiated (hybrid)"),
        "no hybrid KEX telemetry line"
    );
    assert!(captured.contains(HYBRID));
    assert!(captured.contains("host_key_alg"));
    assert!(captured.contains("ssh-ed25519"));
    assert!(captured.contains("cipher"));

    // ...and no key blob, which is what would leak if the handler formatted
    // the presented key instead of the algorithm name.
    for (label, blob) in [("host", &host_key_b64), ("user", &user_key_b64)] {
        assert!(
            !captured.contains(blob.as_str()),
            "{label} key blob appeared in telemetry"
        );
    }
}

#[tokio::test]
async fn classical_only_policy_still_works_against_a_hybrid_server() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    // A server that offers both: the point is that the *client* refuses hybrid.
    let sshd = Sshd::start(Some(BOTH));
    assert!(server_kexes(&sshd).contains(&HYBRID.to_string()));
    let (result, kex) = exec(&sshd, SshKexPolicy::ClassicalOnly).await;
    assert!(
        result
            .expect("classical-only escape hatch succeeds")
            .ends_with("ping\n")
    );
    assert_eq!(kex.as_deref(), Some(CLASSICAL));
}

#[tokio::test]
async fn session_survives_a_rekey_and_reports_hybrid_each_time() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(HYBRID));
    let host = sshd.host();
    let creds = sshd.credentials();
    let mut session = ssh_client::connect_verified_with_policy(
        &host,
        sshd.verifier(),
        SshKexPolicy::HybridRequired,
    )
    .await
    .expect("initial handshake");
    // Authenticate; a rekey is only serviced once traffic flows.
    ssh_client::connect_and_exec_with(&mut session, &host, &creds, "echo pre")
        .await
        .expect("pre-rekey command");
    assert_eq!(session.negotiated_kex().as_deref(), Some(HYBRID));

    session.rekey_soon().await.expect("rekey requested");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = 0;
    while seen < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if session.is_closed() {
            break;
        }
        let _ = session.send_ping().await;
        seen = session.kex_completions();
    }
    assert!(seen >= 2, "rekey did not complete (completions: {seen})");
    assert_eq!(session.negotiated_kex().as_deref(), Some(HYBRID));

    // The session stays usable after the rekey.
    let out = ssh_client::connect_and_exec_with(&mut session, &host, &creds, "echo post")
        .await
        .expect("post-rekey command");
    assert!(String::from_utf8_lossy(&out.stdout).ends_with("post\n"));
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
}

#[tokio::test]
async fn second_channel_opens_on_the_same_hybrid_session() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(HYBRID));
    let host = sshd.host();
    let creds = sshd.credentials();
    let mut session = ssh_client::connect_verified_with_policy(
        &host,
        sshd.verifier(),
        SshKexPolicy::HybridRequired,
    )
    .await
    .expect("handshake");
    assert_eq!(session.negotiated_kex().as_deref(), Some(HYBRID));

    // First command authenticates the session; the second channel reuses it.
    let first = ssh_client::connect_and_exec_with(&mut session, &host, &creds, "echo 1")
        .await
        .expect("first command");
    assert!(String::from_utf8_lossy(&first.stdout).ends_with("1\n"));

    for attempt in 2..=3 {
        let mut channel = session.channel_open_session().await.expect("open channel");
        channel
            .exec(true, format!("echo {attempt}").as_bytes())
            .await
            .expect("exec");
        let mut out = String::new();
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.push_str(&String::from_utf8_lossy(&data)),
                ChannelMsg::ExitStatus { .. } | ChannelMsg::Close => break,
                _ => {}
            }
        }
        assert!(
            out.ends_with(&format!("{attempt}\n")),
            "channel {attempt}: {out:?}"
        );
    }
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
}

#[tokio::test]
async fn ssh_git_preflight_inherits_the_hybrid_requirement() {
    if !ssh_available() {
        eprintln!("skipping: ssh/sshd not installed");
        return;
    }

    let sshd = Sshd::start(Some(CLASSICAL));
    let error = connect_and_verify_host_key_with_policy(
        &sshd.host(),
        sshd.verifier(),
        SshKexPolicy::HybridRequired,
    )
    .await
    .expect_err("preflight must refuse a classical server");
    assert!(error.to_string().contains(HYBRID), "got {error}");

    // Same preflight against the hybrid server succeeds.
    let sshd = Sshd::start(Some(HYBRID));
    let host = sshd.host();
    connect_and_verify_host_key_with_policy(&host, sshd.verifier(), SshKexPolicy::HybridRequired)
        .await
        .expect("preflight accepts hybrid");
}

#[test]
fn ssh_git_command_pins_the_configured_policy() {
    let command = lunarwing::tools::builtin::git_ssh_command_for_test(
        &SSHHostConfig {
            host: "h".to_string(),
            port: 2222,
            user: "u".to_string(),
            key_type: SSHKeyType::Ed25519,
            host_key_mode: HostKeyMode::Strict,
            known_host_key: None,
            connect_timeout_secs: 10,
            operation_timeout_secs: 20,
            keepalive_interval_secs: 0,
            keepalive_max_misses: 0,
        },
        Path::new("/kh"),
        SshKexPolicy::HybridRequired,
    );
    assert!(
        command.contains("KexAlgorithms=mlkem768x25519-sha256"),
        "{command}"
    );
}
