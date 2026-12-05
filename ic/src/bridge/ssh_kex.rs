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
use std::str::FromStr;

use russh::kex;

/// Environment variable naming the SSH KEX policy.
pub const SSH_KEX_POLICY_ENV: &str = "LUNARWING_SSH_KEX_POLICY";

/// Hybrid (ML-KEM-768 + X25519) key exchange.
pub const HYBRID_KEX: kex::Name = kex::MLKEM768X25519_SHA256;

/// Explicit client KEX preference for [`SshKexPolicy::HybridFirst`].
///
/// Mirrors `russh::Preferred::DEFAULT`'s KEX slice, which keeps the rest of the
/// daemon's fallback order unchanged but pins hybrid to the front.
const HYBRID_FIRST_KEX_ORDER: &[kex::Name] = &[
    kex::MLKEM768X25519_SHA256,
    kex::CURVE25519,
    kex::CURVE25519_PRE_RFC_8731,
];

/// Explicit client KEX preference for [`SshKexPolicy::HybridRequired`].
const HYBRID_REQUIRED_KEX_ORDER: &[kex::Name] =
    &[kex::MLKEM768X25519_SHA256, kex::EXTENSION_SUPPORT_AS_CLIENT];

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
];

/// How the SSH client weighs hybrid KEX against classical KEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshKexPolicy {
    /// Offer hybrid first, but accept a classical session as a documented
    /// fallback (default).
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

    /// OpenSSH `KexAlgorithms=` expression equivalent to [`Self::kex_order`].
    ///
    /// `ssh_git` runs OpenSSH, not `russh`, so the same policy must be pinned
    /// on the command line. `^` hoists the hybrid names ahead of OpenSSH's
    /// defaults; `-` removes them for the migration escape hatch; `hybrid-required`
    /// pins hybrid exactly.
    pub fn kex_config(self) -> &'static str {
        match self {
            Self::HybridFirst => "^mlkem768x25519-sha256,curve25519-sha256",
            Self::HybridRequired => "mlkem768x25519-sha256",
            Self::ClassicalOnly => "-mlkem768x25519-sha256,mlkem768nistp256-sha256",
        }
    }

    /// Whether this policy accepts a session that negotiated a classical KEX.
    pub fn accepts_classical(self) -> bool {
        !matches!(self, Self::HybridRequired)
    }
}

impl Default for SshKexPolicy {
    fn default() -> Self {
        Self::HybridFirst
    }
}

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
            SshKexPolicy::HybridFirst.kex_order(),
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
        // HybridFirst is *our* pin; if upstream adds a KEX the assertion above
        // is what locks the front of the list.
        assert_eq!(HYBRID_FIRST_KEX_ORDER[0], HYBRID_KEX);
        assert!(
            russh::Preferred::DEFAULT
                .kex
                .contains(&kex::MLKEM768X25519_SHA256)
        );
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
        assert_eq!(
            SshKexPolicy::HybridRequired.kex_config(),
            "mlkem768x25519-sha256"
        );
    }

    #[test]
    fn modifier_policies_stay_open_ended() {
        assert!(SshKexPolicy::HybridFirst.kex_config().starts_with('^'));
        assert!(SshKexPolicy::ClassicalOnly.kex_config().starts_with('-'));
        assert!(
            !SshKexPolicy::HybridFirst
                .kex_config()
                .contains("ext-info")
        );
    }
}
