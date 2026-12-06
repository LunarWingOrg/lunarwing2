//! In-process SSH client (Option 2) — runs a command on a remote host using the
//! russh client.
//!
//! This is the first live consumer of the `russh` client half (the harness
//! otherwise only uses russh's agent server, `ssh_agent.rs`). It is also
//! the first live wiring of [`HostKeyVerifier`](crate::bridge::ssh_hostkeys::HostKeyVerifier):
//! host-key verification runs inside russh's [`Handler::check_server_key`] during
//! key exchange, *before* authentication.
//!
//! Credentials are decoded from the encrypted secrets store (via
//! [`crate::bridge::ssh_agent::parse_key`]); keys never leave the daemon process.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use russh::client::{self, Handle, Handler};
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{Algorithm, EcdsaCurve, PublicKeyBase64, PublicKeyOrCertificate};
use russh::{AlgorithmKind, ChannelMsg, Disconnect};

use crate::bridge::ssh::{SSHCredentials, SSHHostConfig, SshBridgeError};
use crate::bridge::ssh_agent::parse_key;
use crate::bridge::ssh_hostkeys::{HostKeyVerifier, is_rsa_host_key_algorithm};
use crate::bridge::ssh_kex::{KexVerdict, SshKexPolicy, classify_negotiated_kex};

/// Maximum bytes captured per stream (stdout / stderr). Output beyond this is
/// dropped and the result is flagged `truncated` to avoid unbounded buffering.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

const HOST_KEY_ALGORITHMS: &[Algorithm] = &[
    Algorithm::Ed25519,
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP256,
    },
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP384,
    },
    Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP521,
    },
];

fn client_config(policy: SshKexPolicy) -> client::Config {
    let mut config = client::Config::default();
    config.preferred.key = Cow::Borrowed(HOST_KEY_ALGORITHMS);
    // Never inherit the KEX list: pin the hybrid preference (WI#1052) so an
    // upstream `SAFE_KEX_ORDER` reorder cannot silently change the wire offer.
    config.preferred.kex = policy.preferred_kex();
    config
}

fn map_connect_error(error: russh::Error) -> SshBridgeError {
    if let russh::Error::NoCommonAlgo {
        kind: AlgorithmKind::Key,
        theirs,
        ..
    } = &error
        && !theirs.is_empty()
        && theirs
            .iter()
            .all(|algorithm| is_rsa_host_key_algorithm(algorithm))
    {
        return SshBridgeError::ConnectionRefused(
            "the server offers only an RSA host key, which this build does not support (use Ed25519 or ECDSA host keys)"
                .to_string(),
        );
    }
    SshBridgeError::ConnectionRefused(error.to_string())
}

/// Key type and raw SSH wire blob of the host key the server presented.
///
/// `public_key_bytes()` yields the same representation `HostKeyVerifier`
/// compares against (it byte-compares, not fingerprint strings, so no
/// base64-padding mismatch). The client never offers a host key certificate
/// algorithm (`Preferred::host_key_certificates` stays empty) and pins are
/// plain host keys, so a certificate is refused instead of being trusted
/// without a configured authority.
fn presented_host_key(
    presented: &PublicKeyOrCertificate,
) -> Result<(String, Vec<u8>), SshBridgeError> {
    match presented {
        PublicKeyOrCertificate::PublicKey { key, .. } => {
            Ok((key.algorithm().to_string(), key.public_key_bytes()))
        }
        PublicKeyOrCertificate::Certificate(_) => Err(SshBridgeError::ConnectionRefused(
            "the server presented a host key certificate, which this build does not support (use a plain Ed25519 or ECDSA host key)"
                .to_string(),
        )),
    }
}

/// Result of a remote command execution.
#[derive(Debug)]
pub struct CommandResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
    /// True if stdout or stderr hit [`MAX_OUTPUT_BYTES`] and was truncated.
    pub truncated: bool,
}

/// russh client handler. The only behavior we customize is host-key
/// verification, which delegates to the harness `HostKeyVerifier`.
///
/// It also records the KEX name of every completed key exchange (initial and
/// rekeys) so the caller can log it and enforce `LUNARWING_SSH_KEX_POLICY`
/// after the fact.
pub struct ClientHandler {
    verifier: Arc<HostKeyVerifier>,
    host: SSHHostConfig,
    policy: SshKexPolicy,
    /// Latest negotiated KEX name, recorded by `kex_done`.
    negotiated_kex: Arc<std::sync::Mutex<Option<String>>>,
    /// Algorithm names of the latest key exchange (`kex`, host key, cipher),
    /// recorded by `kex_done` so callers can assert on them.
    negotiated_algorithms: Arc<std::sync::Mutex<Option<NegotiatedAlgorithms>>>,
    /// Records host-key and KEX policy rejections for the connection caller.
    reject_reason: Arc<std::sync::Mutex<Option<SshBridgeError>>>,
    /// Set once a policy downgrade has been reported.
    policy_checked: Arc<AtomicBool>,
    /// Count of completed key exchanges (initial + rekeys).
    kex_completions: Arc<AtomicUsize>,
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> + Send {
        let presented = presented_host_key(server_public_key);
        let verifier = Arc::clone(&self.verifier);
        let host = self.host.clone();
        let reject_reason = Arc::clone(&self.reject_reason);

        async move {
            let (key_type, key_bytes) = match presented {
                Ok(presented) => presented,
                Err(e) => {
                    if let Ok(mut slot) = reject_reason.lock() {
                        *slot = Some(e);
                    }
                    return Ok(false);
                }
            };
            match verifier
                .verify_from_config_with_key_type(&host, &key_type, &key_bytes)
                .await
            {
                Ok(_) => Ok(true),
                Err(e) => {
                    if let Ok(mut slot) = reject_reason.lock() {
                        *slot = Some(e);
                    }
                    // Returning Ok(false) aborts the handshake; the precise
                    // reason was stashed above for the caller to report.
                    Ok(false)
                }
            }
        }
    }

    /// Record the negotiated KEX and, on a post-connection (`hybrid-required`)
    /// downgrade, fail the session so the handshake aborts immediately.
    fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        names: &russh::Names,
        _session: &mut client::Session,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        let negotiated = names.kex.as_ref().to_string();
        if let Ok(mut slot) = self.negotiated_kex.lock() {
            *slot = Some(negotiated.clone());
        }
        self.kex_completions.fetch_add(1, Ordering::SeqCst);

        let verdict = classify_negotiated_kex(self.policy, Some(negotiated.as_str()));
        // Algorithm names only (WI#1051): the negotiated host-key algorithm and
        // cipher round out the row without any key material.
        let host_key_alg = names.key.to_string();
        let cipher = names.cipher.as_ref().to_string();
        if let Ok(mut slot) = self.negotiated_algorithms.lock() {
            *slot = Some(NegotiatedAlgorithms {
                kex: negotiated.clone(),
                host_key_alg: host_key_alg.clone(),
                cipher: cipher.clone(),
            });
        }
        // A rekey can downgrade too, so re-check on every KEX.
        let failure = if verdict == KexVerdict::Downgraded
            && !self.policy_checked.swap(true, Ordering::SeqCst)
        {
            Some(SshBridgeError::KexPolicyViolation {
                negotiated: negotiated.clone(),
            })
        } else {
            None
        };

        async move {
            match verdict {
                KexVerdict::Hybrid => tracing::info!(
                    host = %self.host.host,
                    kex = %negotiated,
                    host_key_alg = %host_key_alg,
                    cipher = %cipher,
                    policy = %self.policy,
                    "SSH KEX negotiated (hybrid)"
                ),
                KexVerdict::ClassicalFallback => tracing::info!(
                    host = %self.host.host,
                    kex = %negotiated,
                    host_key_alg = %host_key_alg,
                    cipher = %cipher,
                    policy = %self.policy,
                    "SSH KEX negotiated (classical fallback)"
                ),
                KexVerdict::Downgraded => tracing::warn!(
                    host = %self.host.host,
                    kex = %negotiated,
                    host_key_alg = %host_key_alg,
                    cipher = %cipher,
                    policy = %self.policy,
                    "SSH KEX negotiated (classical) below hybrid-required policy"
                ),
            }

            if let Some(error) = failure {
                // Abort the handshake instead of shipping a classical session.
                let message = error.to_string();
                if let Ok(mut slot) = self.reject_reason.lock() {
                    *slot = Some(error);
                }
                return Err(russh::Error::InvalidConfig(message));
            }
            Ok(())
        }
    }
}

/// Algorithm names of one completed key exchange. Never key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedAlgorithms {
    pub kex: String,
    pub host_key_alg: String,
    pub cipher: String,
}

/// A verified SSH session plus its negotiated-KEX state, as observed by the
/// client handler.
///
/// Wraps `Handle<ClientHandler>` so a caller can follow a session across
/// rekeys and extra channels without depending on handler internals.
pub struct VerifiedSession {
    handle: Handle<ClientHandler>,
    negotiated_kex: Arc<std::sync::Mutex<Option<String>>>,
    negotiated_algorithms: Arc<std::sync::Mutex<Option<NegotiatedAlgorithms>>>,
    kex_completions: Arc<AtomicUsize>,
    authenticated: bool,
}

impl VerifiedSession {
    /// KEX name of the most recent completed key exchange.
    pub fn negotiated_kex(&self) -> Option<String> {
        self.negotiated_kex
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Algorithm names of the most recent key exchange.
    pub fn negotiated_algorithms(&self) -> Option<NegotiatedAlgorithms> {
        self.negotiated_algorithms
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// How many key exchanges have completed (initial + rekeys).
    pub fn kex_completions(&self) -> usize {
        self.kex_completions.load(Ordering::SeqCst)
    }

    /// Whether this session has already authenticated successfully.
    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }
}

impl std::ops::Deref for VerifiedSession {
    type Target = Handle<ClientHandler>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl std::ops::DerefMut for VerifiedSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handle
    }
}

/// Connect and verify the server key, returning the live session.
///
/// Exposed for callers that need to drive several channels or rekeys on one
/// session (the KEX policy integration test does).
pub async fn connect_verified(
    host: &SSHHostConfig,
    verifier: Arc<HostKeyVerifier>,
) -> Result<VerifiedSession, SshBridgeError> {
    connect_verified_with_policy(host, verifier, SshKexPolicy::from_env()).await
}

/// Connect and verify the server key using an explicit KEX policy.
pub async fn connect_verified_with_policy(
    host: &SSHHostConfig,
    verifier: Arc<HostKeyVerifier>,
    policy: SshKexPolicy,
) -> Result<VerifiedSession, SshBridgeError> {
    let reject_reason = Arc::new(std::sync::Mutex::new(None));
    let negotiated_kex = Arc::new(std::sync::Mutex::new(None));
    let negotiated_algorithms = Arc::new(std::sync::Mutex::new(None));
    let kex_completions = Arc::new(AtomicUsize::new(0));
    let handler = ClientHandler {
        verifier,
        host: host.clone(),
        policy,
        negotiated_kex: Arc::clone(&negotiated_kex),
        negotiated_algorithms: Arc::clone(&negotiated_algorithms),
        reject_reason: Arc::clone(&reject_reason),
        policy_checked: Arc::new(AtomicBool::new(false)),
        kex_completions: Arc::clone(&kex_completions),
    };
    let connect_secs = host.connect_timeout_secs.max(1);
    let connect_res = tokio::time::timeout(
        Duration::from_secs(connect_secs),
        client::connect(
            Arc::new(client_config(policy)),
            (host.host.as_str(), host.port),
            handler,
        ),
    )
    .await;

    match connect_res {
        Err(_) => Err(SshBridgeError::ConnectionTimeout(connect_secs)),
        Ok(Err(error)) => {
            if let Some(reason) = reject_reason.lock().ok().and_then(|mut slot| slot.take()) {
                Err(reason)
            } else {
                Err(map_connect_error(error))
            }
        }
        Ok(Ok(session)) => Ok(VerifiedSession {
            handle: session,
            negotiated_kex,
            negotiated_algorithms,
            kex_completions,
            authenticated: false,
        }),
    }
}

/// Complete SSH key exchange and host-key verification without authenticating.
///
/// The `ssh_git` adapter uses this before launching OpenSSH. AcceptFirst pins
/// therefore reach encrypted persistence before any Git operation runs, and
/// the Git connection can enforce that newly materialized key strictly.
pub async fn connect_and_verify_host_key(
    host: &SSHHostConfig,
    verifier: Arc<HostKeyVerifier>,
) -> Result<(), SshBridgeError> {
    connect_and_verify_host_key_with_policy(host, verifier, SshKexPolicy::from_env()).await
}

/// Verify the server key without authenticating, using an explicit KEX policy.
pub async fn connect_and_verify_host_key_with_policy(
    host: &SSHHostConfig,
    verifier: Arc<HostKeyVerifier>,
    policy: SshKexPolicy,
) -> Result<(), SshBridgeError> {
    let session = connect_verified_with_policy(host, verifier, policy).await?;
    let _ = session
        .disconnect(Disconnect::ByApplication, "host key verified", "")
        .await;
    Ok(())
}

/// Connect to `host`, verify the server key, authenticate with `creds`, run
/// `command`, and return its output. Bounded by the host's connect/operation
/// timeouts.
pub async fn connect_and_exec(
    host: &SSHHostConfig,
    creds: &SSHCredentials,
    verifier: Arc<HostKeyVerifier>,
    command: &str,
) -> Result<CommandResult, SshBridgeError> {
    // Decode before connecting so a mislabelled key fails without a round trip.
    let key = parse_key(creds)?;
    let mut session = connect_verified(host, verifier).await?;
    // Parse once here and again inside the helper; the cost is small
    // compared to a network round trip.
    let _ = key;
    let result = connect_and_exec_with(&mut session, host, creds, command).await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
    result
}

/// Authenticate an already-connected, verified session and run `command`.
///
/// Unlike [`connect_and_exec`] the session is left open, so a caller can run
/// several commands, open extra channels, or rekey on it. Re-authenticating an
/// authenticated session makes russh wait forever, so it happens only once.
pub async fn connect_and_exec_with(
    session: &mut VerifiedSession,
    host: &SSHHostConfig,
    creds: &SSHCredentials,
    command: &str,
) -> Result<CommandResult, SshBridgeError> {
    if !session.authenticated {
        let key = parse_key(creds)?;
        authenticate(session, host, key).await?;
    }

    // Run the command, bounded by the operation timeout.
    let op_secs = host.operation_timeout_secs.max(1);
    let result =
        match tokio::time::timeout(Duration::from_secs(op_secs), run_command(session, command))
            .await
        {
            Err(_) => return Err(SshBridgeError::ConnectionTimeout(op_secs)),
            Ok(r) => r?,
        };

    Ok(result)
}

async fn authenticate(
    session: &mut VerifiedSession,
    host: &SSHHostConfig,
    key: russh::keys::PrivateKey,
) -> Result<(), SshBridgeError> {
    let authenticated = session
        .authenticate_publickey(
            host.user.as_str(),
            PrivateKeyWithHashAlg::new(Arc::new(key), None),
        )
        .await
        .map_err(|e| SshBridgeError::Internal(format!("SSH authentication error: {e}")))?;
    if !authenticated.success() {
        return Err(SshBridgeError::AuthenticationFailed {
            user: host.user.clone(),
            host: host.host.clone(),
        });
    }
    session.authenticated = true;
    Ok(())
}

async fn run_command(
    session: &mut Handle<ClientHandler>,
    command: &str,
) -> Result<CommandResult, SshBridgeError> {
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| SshBridgeError::Internal(format!("failed to open SSH channel: {e}")))?;
    channel
        .exec(true, command.as_bytes())
        .await
        .map_err(|e| SshBridgeError::Internal(format!("failed to exec remote command: {e}")))?;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code: Option<i32> = None;
    let mut truncated = false;

    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { data }) => append_capped(&mut stdout, &data, &mut truncated),
            // ext == 1 is SSH_EXTENDED_DATA_STDERR.
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) => {
                append_capped(&mut stderr, &data, &mut truncated)
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status as i32),
            Some(ChannelMsg::Eof) => {}
            Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }

    Ok(CommandResult {
        stdout,
        stderr,
        exit_code: exit_code.unwrap_or(-1),
        truncated,
    })
}

/// Append `data` to `buf`, capping total length at [`MAX_OUTPUT_BYTES`] and
/// setting `truncated` if the cap is hit.
fn append_capped(buf: &mut Vec<u8>, data: &[u8], truncated: &mut bool) {
    if buf.len() >= MAX_OUTPUT_BYTES {
        *truncated = true;
        return;
    }
    let remaining = MAX_OUTPUT_BYTES - buf.len();
    if data.len() > remaining {
        buf.extend_from_slice(&data[..remaining]);
        *truncated = true;
    } else {
        buf.extend_from_slice(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_common_key_error(theirs: &[&str]) -> russh::Error {
        russh::Error::NoCommonAlgo {
            kind: AlgorithmKind::Key,
            ours: vec!["ssh-ed25519".to_string()],
            theirs: theirs
                .iter()
                .map(|algorithm| (*algorithm).to_string())
                .collect(),
        }
    }

    #[test]
    fn client_config_offers_only_default_non_rsa_host_key_algorithms() {
        let expected = russh::Preferred::DEFAULT
            .key
            .iter()
            .filter(|algorithm| !matches!(algorithm, Algorithm::Rsa { .. }))
            .cloned()
            .collect::<Vec<_>>();
        assert!(expected.contains(&Algorithm::Ed25519));

        let config = client_config(SshKexPolicy::HybridFirst);
        assert_eq!(config.preferred.key.as_ref(), expected.as_slice());
        assert!(
            config
                .preferred
                .key
                .iter()
                .all(|algorithm| !matches!(algorithm, Algorithm::Rsa { .. }))
        );
    }

    #[test]
    fn rsa_only_negotiation_failure_names_host_key_type() {
        let error = no_common_key_error(&["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"]);
        let mapped = map_connect_error(error);
        assert!(
            matches!(&mapped, SshBridgeError::ConnectionRefused(message) if message.contains("only an RSA host key") && message.contains("Ed25519 or ECDSA")),
            "got {mapped:?}"
        );
    }

    #[test]
    fn mixed_host_key_negotiation_failure_keeps_original_error() {
        let error = no_common_key_error(&["ecdsa-sha2-nistp256", "ssh-rsa"]);
        let mapped = map_connect_error(error);
        assert!(
            matches!(&mapped, SshBridgeError::ConnectionRefused(message) if message.contains("No common Key algorithm") && !message.contains("only an RSA host key")),
            "got {mapped:?}"
        );
    }

    // Public test material only: a throwaway Ed25519 host key and a host
    // certificate for it. The private keys of both the host and the signing
    // authority were discarded when the fixture was generated.
    const HOST_ED25519_OPENSSH: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIF3FmAjkaEyp/3WAchHG1OYyRH1hSdWDe94cqAeHBroX lunarwing-test-host";
    const HOST_CERTIFICATE_OPENSSH: &str = "ssh-ed25519-cert-v01@openssh.com AAAAIHNzaC1lZDI1NTE5LWNlcnQtdjAxQG9wZW5zc2guY29tAAAAIHjQiLHhOemXSPUbuEnOPQUheNrF1kIZUfooBul8F1IgAAAAIF3FmAjkaEyp/3WAchHG1OYyRH1hSdWDe94cqAeHBroXAAAAAAAAAAAAAAACAAAAE2x1bmFyd2luZy10ZXN0LWhvc3QAAAAYAAAAFHRlc3QuZXhhbXBsZS5pbnZhbGlkAAAAAGlVuQAAAAAAfCRfAAAAAAAAAAAAAAAAAAAAADMAAAALc3NoLWVkMjU1MTkAAAAgLAj7dc1CEW2O1O69e25jc7KhcaShawvTmfdey9KTrQoAAABTAAAAC3NzaC1lZDI1NTE5AAAAQE4V2VgJhnPCnDIitXbHfRUEcaQuUgqDxTpqv3vzwspNrgKIsEYEWYztDCNWWQoiXq4dPPdiRKryBI5pT6nv2gw= lunarwing-test-host";

    #[test]
    fn plain_host_key_yields_its_type_and_wire_blob() {
        let key = russh::keys::PublicKey::from_openssh(HOST_ED25519_OPENSSH).unwrap();
        let (key_type, key_bytes) = presented_host_key(&PublicKeyOrCertificate::PublicKey {
            key: key.clone(),
            hash_alg: None,
        })
        .unwrap();
        assert_eq!(key_type, "ssh-ed25519");
        assert_eq!(key_bytes, key.public_key_bytes());
    }

    #[test]
    fn host_key_certificate_is_refused() {
        let certificate = russh::keys::Certificate::from_openssh(HOST_CERTIFICATE_OPENSSH).unwrap();
        let refused = presented_host_key(&PublicKeyOrCertificate::Certificate(certificate));
        assert!(
            matches!(&refused, Err(SshBridgeError::ConnectionRefused(message)) if message.contains("host key certificate")),
            "got {refused:?}"
        );
    }

    #[test]
    fn client_config_offers_no_host_key_certificate_algorithm() {
        assert!(
            client_config(SshKexPolicy::HybridFirst)
                .preferred
                .host_key_certificates
                .is_empty()
        );
    }

    #[test]
    fn test_append_capped_under_limit() {
        let mut buf = Vec::new();
        let mut truncated = false;
        append_capped(&mut buf, b"hello", &mut truncated);
        assert_eq!(buf, b"hello");
        assert!(!truncated);
    }

    #[test]
    fn test_append_capped_crosses_limit() {
        let mut buf = vec![0u8; MAX_OUTPUT_BYTES - 3];
        let mut truncated = false;
        append_capped(&mut buf, b"abcdef", &mut truncated);
        assert_eq!(buf.len(), MAX_OUTPUT_BYTES);
        assert!(truncated);
    }

    #[test]
    fn test_append_capped_already_full() {
        let mut buf = vec![0u8; MAX_OUTPUT_BYTES];
        let mut truncated = false;
        append_capped(&mut buf, b"x", &mut truncated);
        assert_eq!(buf.len(), MAX_OUTPUT_BYTES);
        assert!(truncated);
    }

    #[tokio::test]
    async fn test_mislabeled_rsa_key_rejected_before_connect() {
        let host = SSHHostConfig {
            host: "127.0.0.1".to_string(),
            port: 9,
            user: "nobody".to_string(),
            key_type: crate::bridge::ssh::SSHKeyType::Ed25519,
            host_key_mode: crate::bridge::ssh::HostKeyMode::Strict,
            known_host_key: None,
            connect_timeout_secs: 1,
            operation_timeout_secs: 1,
            keepalive_interval_secs: 0,
            keepalive_max_misses: 0,
        };
        let creds = crate::bridge::ssh_agent::tests::rsa_test_credentials();
        let error = connect_and_exec(&host, &creds, Arc::new(HostKeyVerifier::new()), "true")
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SshBridgeError::InvalidKeyFormat(message) if message.contains("RSA")),
            "got {error:?}"
        );
    }
}
