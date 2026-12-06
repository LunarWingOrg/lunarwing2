//! SSH key-exchange policy (WI#1052).
//!
//! Locking the hybrid post-quantum KEX preference to intent instead of
//! inheritance: `russh`'s `SAFE_KEX_ORDER` happens to list
//! `mlkem768x25519-sha256` first today, but a future upgrade could silently
//! reorder it. [`SshKexPolicy::parse`] and [`SshKexPolicy::kex_order`] make the
//! policy explicit and testable.
//!
//! `LUNARWING_SSH_KEX_POLICY` selects the policy; the default (`hybrid-first`)
//! keeps hybrid first with X25519 as the documented classical fallback.
//!
//! Handshake outcome is judged after KEX completes ([`classify_negotiated_kex`]):
//! a classical session under `hybrid-required` fails closed with a distinct
//! error instead of silently downgrading.

use std::borrow::Cow;
use std::fmt;
use std::process::Command;
use std::str::FromStr;
use std::sync::OnceLock;

use russh::kex;

/// Environment variable naming the SSH KEX policy.
pub const SSH_KEX_POLICY_ENV: &str = "LUNARWING_SSH_KEX_POLICY";

/// Hybrid (ML-KEM-768 + X25519) key exchange.
pub const HYBRID_KEX: kex::Name = kex::MLKEM768X25519_SHA256;

/// OpenSSH spelling of [`HYBRID_KEX`]. Needs OpenSSH >= 9.9.
pub const OPENSSH_MLKEM_KEX: &str = "mlkem768x25519-sha256";

/// OpenSSH's NTRU Prime hybrid KEX, shipped since OpenSSH 8.5.
///
/// Not ML-KEM, so it does not satisfy [`SshKexPolicy::HybridRequired`], but it
/// keeps [`SshKexPolicy::HybridFirst`] honest on clients that predate the
/// mlkem spelling instead of failing at config-parse time.
pub const OPENSSH_SNTRUP_KEX: &str = "sntrup761x25519-sha512@openssh.com";

/// Explicit client KEX preference for [`SshKexPolicy::HybridFirst`].
///
/// Mirrors `russh::Preferred::DEFAULT`'s KEX slice, which keeps the rest of the
/// daemon's fallback order unchanged but pins hybrid to the front.
const HYBRID_FIRST_KEX_ORDER: &[kex::Name] = &[
    kex::MLKEM768X25519_SHA256,
    kex::CURVE25519,
    kex::CURVE25519_PRE_RFC_8731,
    kex::DH_GEX_SHA256,
    kex::DH_G18_SHA512,
    kex::DH_G17_SHA512,
    kex::DH_G16_SHA512,
    kex::DH_G15_SHA512,
    kex::DH_G14_SHA256,
    kex::EXTENSION_SUPPORT_AS_CLIENT,
    kex::EXTENSION_SUPPORT_AS_SERVER,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
];

/// Explicit client KEX preference for [`SshKexPolicy::HybridRequired`].
const HYBRID_REQUIRED_KEX_ORDER: &[kex::Name] = &[
    kex::MLKEM768X25519_SHA256,
    kex::EXTENSION_SUPPORT_AS_CLIENT,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
];

/// Explicit client KEX preference for [`SshKexPolicy::ClassicalOnly`].
const CLASSICAL_ONLY_KEX_ORDER: &[kex::Name] = &[
    kex::CURVE25519,
    kex::CURVE25519_PRE_RFC_8731,
    kex::DH_GEX_SHA256,
    kex::DH_G18_SHA512,
    kex::DH_G17_SHA512,
    kex::DH_G16_SHA512,
    kex::DH_G15_SHA512,
    kex::DH_G14_SHA256,
    kex::EXTENSION_SUPPORT_AS_CLIENT,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
];

/// How the SSH client weighs hybrid KEX against classical KEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SshKexPolicy {
    /// Offer hybrid first, but accept a classical session as a documented
    /// fallback (default).
    #[default]
    HybridFirst,
    /// Offer hybrid only and fail closed if the session ends up classical.
    HybridRequired,
    /// Offer classical KEX only (migration escape hatch).
    ClassicalOnly,
}

impl SshKexPolicy {
    /// Load the policy from `LUNARWING_SSH_KEX_POLICY`.
    ///
    /// Unset or empty means [`SshKexPolicy::HybridFirst`] with
    /// [`Self::kex_order`] remaining the default; a set-but-unparseable value
    /// is logged and also falls back to the default.
    pub fn from_env() -> Self {
        match std::env::var(SSH_KEX_POLICY_ENV) {
            Ok(raw) if !raw.is_empty() => match raw.parse() {
                Ok(policy) => policy,
                Err(()) => {
                    tracing::warn!(
                        env = SSH_KEX_POLICY_ENV,
                        value = %raw,
                        "unknown SSH KEX policy; using hybrid-first"
                    );
                    Self::HybridFirst
                }
            },
            _ => Self::HybridFirst,
        }
    }

    /// The KEX algorithms to offer, in preference order.
    ///
    /// The returned slice is always the caller's chosen policy order, so the
    /// wire offer cannot drift with an upstream `SAFE_KEX_ORDER` reorder.
    pub fn kex_order(self) -> &'static [kex::Name] {
        match self {
            Self::HybridFirst => HYBRID_FIRST_KEX_ORDER,
            Self::HybridRequired => HYBRID_REQUIRED_KEX_ORDER,
            Self::ClassicalOnly => CLASSICAL_ONLY_KEX_ORDER,
        }
    }

    /// Convenience wrapper for `client::Config::preferred.kex`.
    pub fn preferred_kex(self) -> Cow<'static, [kex::Name]> {
        Cow::Borrowed(self.kex_order())
    }

    /// OpenSSH `KexAlgorithms=` expression for this policy on `support`ed client.
    ///
    /// **Version gate (WI#1070).** OpenSSH validates a client-side
    /// `KexAlgorithms` list against its *own* algorithm table at config-parse
    /// time, before any TCP connection. `mlkem768x25519-sha256` only exists in
    /// OpenSSH >= 9.9, so handing that spelling to an older client fails every
    /// call with `Unsupported KEX algorithm` — and the `+`/`^` prefixes do not
    /// rescue it. [`OpensshKexSupport`] is therefore consulted: `hybrid-first`
    /// degrades to the NTRU Prime hybrid where ML-KEM is missing,
    /// `hybrid-required` fails closed with an error naming the client version,
    /// and `classical-only` is unchanged.
    ///
    /// The `russh` half of the policy needs no gate; russh drops names the peer
    /// does not offer.
    pub fn kex_config(
        self,
        support: &OpensshKexSupport,
    ) -> Result<&'static str, OpensshKexUnsupported> {
        if support.unknown {
            // Probe could not run: keep the pre-WI#1070 rendering rather than
            // guessing a downgrade.
            return Ok(self.native_kex_config());
        }
        match self {
            Self::HybridFirst => {
                if support.mlkem {
                    Ok(self.native_kex_config())
                } else if support.sntrup {
                    support.note_sntrup_fallback();
                    Ok(Self::SNTRUP_FIRST_CONFIG)
                } else {
                    support.note_classical_fallback();
                    Ok(Self::CLASSICAL_ONLY_CONFIG)
                }
            }
            Self::HybridRequired => {
                if support.mlkem {
                    Ok(self.native_kex_config())
                } else {
                    Err(OpensshKexUnsupported {
                        policy: self,
                        version: support.version.clone(),
                    })
                }
            }
            Self::ClassicalOnly => Ok(self.native_kex_config()),
        }
    }

    /// Ungated rendering, correct only on a client that knows every name.
    pub fn native_kex_config(self) -> &'static str {
        match self {
            Self::HybridFirst => "^mlkem768x25519-sha256,curve25519-sha256",
            Self::HybridRequired => OPENSSH_MLKEM_KEX,
            Self::ClassicalOnly => Self::CLASSICAL_ONLY_CONFIG,
        }
    }

    /// Preferred hybrid spelling for a client that lacks ML-KEM.
    const SNTRUP_FIRST_CONFIG: &'static str =
        "^sntrup761x25519-sha512@openssh.com,curve25519-sha256";

    /// Explicit classical list; parses on OpenSSH 8.5 and newer.
    const CLASSICAL_ONLY_CONFIG: &'static str = concat!(
        "curve25519-sha256,curve25519-sha256@libssh.org,",
        "ecdh-sha2-nistp256,ecdh-sha2-nistp384,ecdh-sha2-nistp521,",
        "diffie-hellman-group-exchange-sha256,diffie-hellman-group18-sha512,",
        "diffie-hellman-group16-sha512,diffie-hellman-group14-sha256",
    );

    /// Whether this policy accepts a session that negotiated a classical KEX.
    pub fn accepts_classical(self) -> bool {
        !matches!(self, Self::HybridRequired)
    }
}

/// KEX capabilities of the locally installed OpenSSH client.
///
/// Probed once from `ssh -Q kex` and cached, because the emitted
/// `KexAlgorithms` list must be parseable by the same binary that will run it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpensshKexSupport {
    /// Client advertises `mlkem768x25519-sha256` (OpenSSH >= 9.9).
    pub mlkem: bool,
    /// Client advertises `sntrup761x25519-sha512@openssh.com` (OpenSSH >= 8.5).
    pub sntrup: bool,
    /// Client version token for error text, e.g. `9.2p1`.
    pub version: Option<String>,
    /// The probe did not run; capability is unknown and the caller should not
    /// downgrade.
    pub unknown: bool,
}

impl OpensshKexSupport {
    /// Probe the local `ssh` once and cache the result.
    pub fn probe() -> &'static Self {
        static CACHE: OnceLock<OpensshKexSupport> = OnceLock::new();
        CACHE.get_or_init(Self::run_probe)
    }

    fn run_probe() -> Self {
        let algorithms = Command::new("ssh").args(["-Q", "kex"]).output();
        let Ok(output) = algorithms else {
            tracing::warn!("could not probe the local OpenSSH client; assuming mlkem support");
            return Self {
                unknown: true,
                ..Self::default()
            };
        };
        if !output.status.success() {
            tracing::warn!(
                status = output.status.code(),
                "`ssh -Q kex` failed; assuming mlkem support"
            );
            return Self {
                unknown: true,
                ..Self::default()
            };
        }
        let listed = String::from_utf8_lossy(&output.stdout);
        let has = |name: &str| listed.lines().any(|line| line.trim() == name);
        Self {
            mlkem: has(OPENSSH_MLKEM_KEX),
            sntrup: has(OPENSSH_SNTRUP_KEX),
            version: probe_client_version(),
            unknown: false,
        }
    }

    /// A client assumed to know every spelling; for tests and callers without
    /// a probe.
    pub fn assume_capable() -> Self {
        Self {
            mlkem: true,
            sntrup: true,
            version: None,
            unknown: false,
        }
    }

    fn note_sntrup_fallback(&self) {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            tracing::warn!(
                version = self.version.as_deref().unwrap_or("unknown"),
                "client OpenSSH predates mlkem768x25519-sha256 (needs >= 9.9); \
                 falling back to the NTRU Prime hybrid for ssh_git"
            );
        });
    }

    fn note_classical_fallback(&self) {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            tracing::warn!(
                version = self.version.as_deref().unwrap_or("unknown"),
                "client OpenSSH offers no hybrid KEX (needs >= 8.5); \
                 ssh_git is limited to classical key exchange"
            );
        });
    }
}

/// Run `ssh -V` and extract the bare version token (`OpenSSH_9.2p1 ...` ->
/// `9.2p1`). Version text only ever reaches a log line or an error message.
fn probe_client_version() -> Option<String> {
    let output = Command::new("ssh").arg("-V").output().ok()?;
    let banner = String::from_utf8_lossy(&output.stderr);
    parse_openssh_version(&banner)
}

/// Extract the version out of `OpenSSH_<version>[ <distro suffix>, ...]`.
fn parse_openssh_version(banner: &str) -> Option<String> {
    let rest = banner.trim().strip_prefix("OpenSSH_")?;
    let token = rest
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// The local OpenSSH client is too old to express
/// [`SshKexPolicy::HybridRequired`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpensshKexUnsupported {
    /// The policy that could not be rendered.
    pub policy: SshKexPolicy,
    /// The client version, when it could be read.
    pub version: Option<String>,
}

impl fmt::Display for OpensshKexUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} needs mlkem768x25519-sha256, but the local OpenSSH client is {} \
             (needs >= 9.9). Set LUNARWING_SSH_KEX_POLICY=hybrid-first for ssh_git, \
             upgrade openssh-client, or use the in-process `ssh` tool",
            self.policy.as_str(),
            self.version.as_deref().unwrap_or("unreadable/too old"),
        )
    }
}

impl std::error::Error for OpensshKexUnsupported {}

impl fmt::Display for SshKexPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SshKexPolicy {
    /// Canonical name, as accepted by [`FromStr`] and used by `ssh -o KexAlgorithms`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HybridFirst => "hybrid-first",
            Self::HybridRequired => "hybrid-required",
            Self::ClassicalOnly => "classical-only",
        }
    }
}

impl FromStr for SshKexPolicy {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "hybrid-first" => Ok(Self::HybridFirst),
            "hybrid-required" => Ok(Self::HybridRequired),
            "classical-only" => Ok(Self::ClassicalOnly),
            _ => Err(()),
        }
    }
}

/// Outcome of judging the negotiated KEX name against the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KexVerdict {
    /// The session used a hybrid KEX.
    Hybrid,
    /// The session used a classical KEX accepted by the policy.
    ClassicalFallback,
    /// The session used a classical KEX but the policy requires hybrid.
    Downgraded,
}

/// Is `name` the negotiated hybrid KEX?
pub fn is_hybrid_kex(name: &str) -> bool {
    name == HYBRID_KEX.as_ref()
}

/// Judge the KEX a session actually negotiated, or `None` when the name could
/// not be read (older/odd peers).
pub fn classify_negotiated_kex(policy: SshKexPolicy, negotiated: Option<&str>) -> KexVerdict {
    match negotiated {
        Some(name) if is_hybrid_kex(name) => KexVerdict::Hybrid,
        Some(_) if policy.accepts_classical() => KexVerdict::ClassicalFallback,
        _ => KexVerdict::Downgraded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_hybrid_first() {
        assert_eq!(SshKexPolicy::default(), SshKexPolicy::HybridFirst);
    }

    #[test]
    fn parses_all_documented_names() {
        assert_eq!(
            "hybrid-first".parse::<SshKexPolicy>(),
            Ok(SshKexPolicy::HybridFirst)
        );
        assert_eq!(
            " hybrid-required ".parse::<SshKexPolicy>(),
            Ok(SshKexPolicy::HybridRequired)
        );
        assert_eq!(
            "classical-only".parse::<SshKexPolicy>(),
            Ok(SshKexPolicy::ClassicalOnly)
        );
        assert!("nonsense".parse::<SshKexPolicy>().is_err());
    }

    #[test]
    fn display_round_trips_to_parse() {
        for policy in [
            SshKexPolicy::HybridFirst,
            SshKexPolicy::HybridRequired,
            SshKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(policy.to_string().parse::<SshKexPolicy>(), Ok(policy));
        }
    }

    #[test]
    fn hybrid_first_offers_hybrid_then_x25519() {
        assert_eq!(
            &SshKexPolicy::HybridFirst.kex_order()[..3],
            &[
                kex::MLKEM768X25519_SHA256,
                kex::CURVE25519,
                kex::CURVE25519_PRE_RFC_8731
            ]
        );
    }

    #[test]
    fn hybrid_required_offers_hybrid_only() {
        let order = SshKexPolicy::HybridRequired.kex_order();
        assert_eq!(order.first(), Some(&kex::MLKEM768X25519_SHA256));
        assert!(!order.contains(&kex::CURVE25519));
        assert!(!order.contains(&kex::DH_G14_SHA256));
    }

    #[test]
    fn classical_only_never_offers_hybrid() {
        let order = SshKexPolicy::ClassicalOnly.kex_order();
        assert!(!order.contains(&kex::MLKEM768X25519_SHA256));
        assert_eq!(order.first(), Some(&kex::CURVE25519));
    }

    #[test]
    fn preference_lists_do_not_drift_from_upstream_safe_order() {
        assert_eq!(
            HYBRID_FIRST_KEX_ORDER,
            russh::Preferred::DEFAULT.kex.as_ref()
        );
    }

    #[test]
    fn every_policy_advertises_client_extensions() {
        for order in [
            HYBRID_FIRST_KEX_ORDER,
            HYBRID_REQUIRED_KEX_ORDER,
            CLASSICAL_ONLY_KEX_ORDER,
        ] {
            assert!(order.contains(&kex::EXTENSION_SUPPORT_AS_CLIENT));
            assert!(order.contains(&kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT));
        }
    }

    #[test]
    fn classify_hybrid_is_hybrid_under_every_policy() {
        for policy in [
            SshKexPolicy::HybridFirst,
            SshKexPolicy::HybridRequired,
            SshKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(
                classify_negotiated_kex(policy, Some("mlkem768x25519-sha256")),
                KexVerdict::Hybrid
            );
        }
    }

    #[test]
    fn classify_classical_depends_on_policy() {
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::HybridFirst, Some("curve25519-sha256")),
            KexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::ClassicalOnly, Some("curve25519-sha256")),
            KexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::HybridRequired, Some("curve25519-sha256")),
            KexVerdict::Downgraded
        );
    }

    #[test]
    fn classify_unknown_kex_downgrades_under_required() {
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::HybridRequired, None),
            KexVerdict::Downgraded
        );
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::HybridFirst, None),
            KexVerdict::Downgraded
        );
        assert_eq!(
            classify_negotiated_kex(SshKexPolicy::HybridRequired, Some("sntrup761x25519-sha512")),
            KexVerdict::Downgraded
        );
    }

    #[test]
    fn hybrid_required_openssh_config_pins_hybrid_only() {
        let support = OpensshKexSupport::assume_capable();
        assert_eq!(
            SshKexPolicy::HybridRequired.kex_config(&support),
            Ok("mlkem768x25519-sha256")
        );
    }

    #[test]
    fn hybrid_first_openssh_config_keeps_default_fallbacks() {
        let support = OpensshKexSupport::assume_capable();
        let config = SshKexPolicy::HybridFirst
            .kex_config(&support)
            .expect("capable client renders hybrid-first");
        assert!(config.starts_with('^'));
        assert!(config.contains("mlkem768x25519-sha256"));
        assert!(!config.contains("ext-info"));
    }

    #[test]
    fn classical_only_openssh_config_pins_classical_algorithms() {
        let support = OpensshKexSupport::assume_capable();
        let config = SshKexPolicy::ClassicalOnly
            .kex_config(&support)
            .expect("classical renders everywhere");
        assert!(config.starts_with("curve25519-sha256,"));
        assert!(!config.contains("mlkem"));
        assert!(!config.contains("sntrup"));
    }

    /// The pre-9.9 client is the whole defect (WI#1070): it must not receive a
    /// name its own binary cannot parse.
    #[test]
    fn hybrid_first_degrades_to_sntrup_on_a_pre_9_9_client() {
        let support = OpensshKexSupport {
            mlkem: false,
            sntrup: true,
            version: Some("9.2p1".to_string()),
            unknown: false,
        };
        let config = SshKexPolicy::HybridFirst
            .kex_config(&support)
            .expect("hybrid-first must still render");
        assert_eq!(
            config,
            "^sntrup761x25519-sha512@openssh.com,curve25519-sha256"
        );
        assert!(!config.contains("mlkem"));
    }

    #[test]
    fn hybrid_first_degrades_to_classical_on_a_pre_8_5_client() {
        let support = OpensshKexSupport {
            mlkem: false,
            sntrup: false,
            version: Some("8.4".to_string()),
            unknown: false,
        };
        let config = SshKexPolicy::HybridFirst
            .kex_config(&support)
            .expect("hybrid-first must still render");
        assert_eq!(config, SshKexPolicy::CLASSICAL_ONLY_CONFIG);
    }

    #[test]
    fn hybrid_required_fails_closed_and_names_the_client_version() {
        let support = OpensshKexSupport {
            mlkem: false,
            sntrup: true,
            version: Some("9.6p1".to_string()),
            unknown: false,
        };
        let error = SshKexPolicy::HybridRequired
            .kex_config(&support)
            .expect_err("hybrid-required cannot render on a 9.6 client");
        let text = error.to_string();
        assert!(text.contains("9.6p1"), "{text}");
        assert!(text.contains("9.9"), "{text}");
        assert!(!text.contains("Unsupported KEX algorithm"), "{text}");
    }

    /// A failed probe must not silently downgrade a hybrid-required tenant.
    #[test]
    fn unknown_support_keeps_the_native_rendering() {
        let support = OpensshKexSupport {
            unknown: true,
            version: None,
            ..OpensshKexSupport::default()
        };
        assert_eq!(
            SshKexPolicy::HybridRequired.kex_config(&support),
            Ok("mlkem768x25519-sha256")
        );
    }

    #[test]
    fn version_parser_handles_the_openssh_banner() {
        assert_eq!(
            parse_openssh_version("OpenSSH_9.2p1 Debian-2+deb12u7, OpenSSL 3.0.17\n"),
            Some("9.2p1".to_string())
        );
        assert_eq!(
            parse_openssh_version("OpenSSH_10.6p2, OpenSSL 3.5.9\n"),
            Some("10.6p2".to_string())
        );
        assert_eq!(parse_openssh_version("not openssh"), None);
    }

    /// NEGATIVE CONTROL: the gate is only meaningful if `ssh -G` rejects the
    /// degraded name on a client that lacks it. Exercised against the installed
    /// binary so an OpenSSH naming change trips CI.
    #[test]
    fn emitted_config_parses_against_the_installed_client() {
        let support = OpensshKexSupport::probe();
        let config = SshKexPolicy::HybridFirst
            .kex_config(support)
            .expect("hybrid-first always renders");
        let status = Command::new("ssh")
            .args(["-F", "/dev/null", "-G", "-o"])
            .arg(format!("KexAlgorithms={config}"))
            .arg("localhost")
            .output();
        let Ok(output) = status else {
            eprintln!("skipping: ssh not installed");
            return;
        };
        assert!(
            output.status.success(),
            "installed OpenSSH rejected its own gated list {config:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn unknown_kex_name_is_still_rejected_by_the_installed_client() {
        let output = Command::new("ssh")
            .args([
                "-F",
                "/dev/null",
                "-G",
                "-o",
                "KexAlgorithms=^bogus-kex-xyz,curve25519-sha256",
                "localhost",
            ])
            .output();
        let Ok(output) = output else {
            eprintln!("skipping: ssh not installed");
            return;
        };
        assert!(!output.status.success(), "negative control must fail");
    }
}
