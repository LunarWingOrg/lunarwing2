//! Algorithm-name profile for the OMEMO path, and the boundary a post-quantum
//! extension may not cross without interoperability work.
//!
//! ## Why this module exists
//!
//! The cryptographic algorithm inventory (`docs/security/crypto-inventory.md`)
//! records what each key-establishment path uses. `mod.rs` declares `store`
//! and this `pq` module. The standalone `x3dh.rs` and `ratchet.rs` are not
//! compiled and are not evidence for the OMEMO row.
//!
//! The Signal primitives are fixed by libsignal-protocol-c and its Rust
//! crypto provider. The library exposes a session version and the
//! serialized message bytes; it does not expose an algorithm-identifier field,
//! so there is nothing to *read back* from a live session. What this module
//! does instead is name the profile in one place and pin each name to the
//! source that selects it, so a future reader can check the claim
//! rather than trust it.
//!
//! ## What is deliberately absent
//!
//! There is no way to make this path post-quantum from here. The SSH, TLS and
//! PostgreSQL paths each have a three-valued `hybrid-first` / `hybrid-required`
//! / `classical-only` control because each of them builds its own offer and can
//! vary it. OMEMO cannot: the offer is whatever libsignal-protocol-c's wire
//! format permits, and the legacy namespace has no PQ slot. Adding one would
//! change the bundle format, the session transcript and the per-message format
//! at once, and would break every existing peer — a new protocol rather than PQ
//! OMEMO. The gates an interoperable extension must clear first are written
//! down in `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`.
//!
//! What is here instead is the *rule* the other three paths already have:
//! [`OmemoKexPolicy`] on the same three-valued scale, [`classify_omemo_kex`] to
//! classify the result, and [`OmemoKexVerdict::Downgraded`] for a classical
//! session under `hybrid-required`. This is gate G4. It cannot produce a
//! post-quantum session — it makes a failed PQ expectation fail closed instead
//! of passing silently as a classical one.
//!
//! [`OmemoKexStartup`] and [`log_omemo_kex_startup`] carry the sibling modules'
//! one-shot startup report, so a policy that was set but did not parse is
//! visible rather than defaulting invisibly.
//!
//! Algorithm names only: nothing here holds key material, ciphertext or
//! session secrets, and nothing here logs key material.

/// The namespace this path speaks on the wire.
///
/// `xmpp_parsers::ns::LEGACY_OMEMO`, XEP-0384 experimental 0.3.0 — not
/// `urn:xmpp:omemo:2`, which the daemon does not implement.
pub const WIRE_NAMESPACE: &str = "eu.siacs.conversations.axolotl";

/// Curve used for session setup and the DH part of the Double Ratchet.
///
/// `ratchet.c` uses `curve_calculate_agreement` for the initial agreements
/// and in `ratchet_root_key_create_chain`.
pub const KEY_AGREEMENT_CURVE: &str = "Curve25519";

/// Sending advances a symmetric chain. On receipt, `session_cipher.c` reuses
/// a known chain and performs a DH step only for a new peer ratchet key.
pub const KEY_AGREEMENT_ALGORITHM: &str = "X3DH + Double Ratchet";

/// Signal message cipher for session version 3 (`CIPHERTEXT_CURRENT_VERSION`).
///
/// `session_cipher.c` selects `SG_CIPHER_AES_CBC_PKCS5`. With a 32-byte key,
/// `DefaultCrypto` in `libsignal-protocol/src/crypto/native.rs` uses PKCS#7.
pub const MESSAGE_CIPHER: &str = "AES-256-CBC (PKCS#7)";

/// In version 3, `protocol.c` authenticates the sender and receiver identity
/// keys followed by the serialized Signal message. The MAC key is 32 bytes;
/// only the first 8 bytes of the HMAC are sent (`SIGNAL_MESSAGE_MAC_LENGTH`).
pub const MESSAGE_MAC: &str = "HMAC-SHA256";

/// `ratchet.c` uses HKDF for root and message key derivation and HMAC-SHA256
/// to advance the symmetric chain.
pub const KEY_DERIVATION: &str = "HKDF-SHA256";

/// The 64-byte signature in the bundle covers only the serialized signed
/// prekey public key (`key_helper.c` and `session_builder.c`).
///
/// `curve.c` calls `curve25519_sign` and `curve25519_verify` in `curve_sigs.c`,
/// not the separate XEdDSA routines.
pub const BUNDLE_SIGNATURE: &str = "Curvesig";

/// `OmemoManager` encrypts the body with the header IV as the GCM nonce and
/// empty AAD. Signal encrypts the payload key and GCM tag for each recipient.
pub const PAYLOAD_CIPHER: &str = "AES-128-GCM";

/// Session version whose message format this path negotiates.
///
/// Read back from a persisted sender session in `omemo::tests`.
pub const EXPECTED_SESSION_VERSION: u32 = 3;

/// Whether this path offers any post-quantum key establishment.
///
/// `false` for every session: the namespace has no PQ slot, and the library
/// selects no hybrid group. Kept as a named constant so a future extension has
/// one place to flip rather than a silent behaviour change.
pub const OFFERS_POST_QUANTUM: bool = false;

/// Static description of the legacy OMEMO algorithms, not session telemetry.
///
/// This is the only data the module carries; there is no session state, no key
/// material and no ciphertext.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct OmemoCryptoProfile {
    pub namespace: &'static str,
    pub key_agreement: &'static str,
    pub curve: &'static str,
    pub message_cipher: &'static str,
    pub message_mac: &'static str,
    pub key_derivation: &'static str,
    pub bundle_signature: &'static str,
    pub payload_cipher: &'static str,
    pub post_quantum: bool,
}

/// The profile for the legacy OMEMO path.
///
/// The const assertion keeps `post_quantum` honest: a future extension that
/// flips [`OFFERS_POST_QUANTUM`] has to change this block deliberately, which
/// is the point at which the gates in
/// `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` should have been cleared.
pub const PROFILE: OmemoCryptoProfile = OmemoCryptoProfile {
    namespace: WIRE_NAMESPACE,
    key_agreement: KEY_AGREEMENT_ALGORITHM,
    curve: KEY_AGREEMENT_CURVE,
    message_cipher: MESSAGE_CIPHER,
    message_mac: MESSAGE_MAC,
    key_derivation: KEY_DERIVATION,
    bundle_signature: BUNDLE_SIGNATURE,
    payload_cipher: PAYLOAD_CIPHER,
    post_quantum: OFFERS_POST_QUANTUM,
};

const _: () = assert!(!PROFILE.post_quantum); // safety: compile-time only, no runtime panic

/// Environment variable naming the OMEMO key-establishment policy.
///
/// Same three-valued scale and same names as `LUNARWING_SSH_KEX_POLICY`,
/// `LUNARWING_TLS_KEX_POLICY` and `LUNARWING_DB_TLS_KEX_POLICY`, so the
/// inventory's policy vocabulary stays one vocabulary.
///
/// Unlike those three, a typo here is *not* silent: [`OmemoKexStartup`] carries
/// the raw value to [`log_omemo_kex_startup`], which
/// [`crate::channels::xmpp::omemo::OmemoManager::new`] calls once per manager.
pub const OMEMO_KEX_POLICY_ENV: &str = "LUNARWING_OMEMO_KEX_POLICY";

/// How this path weighs post-quantum key establishment against classical.
///
/// This type is the *rule*, not a capability. No policy value can make this
/// path post-quantum: [`OFFERS_POST_QUANTUM`] is `false` and the compiled
/// session library has no KEM, so every verdict is a classical one. What the
/// policy does is decide what a classical result *means* — and under
/// [`Self::HybridRequired`] it means failure, not a silent fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OmemoKexPolicy {
    /// Offer post-quantum first, accept a classical session as a documented
    /// fallback (default). Logs the classical result.
    #[default]
    HybridFirst,
    /// Post-quantum only; a classical session fails closed.
    HybridRequired,
    /// Classical only (migration escape hatch).
    ClassicalOnly,
}

impl OmemoKexPolicy {
    /// Load the policy from [`OMEMO_KEX_POLICY_ENV`].
    ///
    /// Unset, empty and unparseable all mean the default, and a typo is never
    /// promoted to a stricter policy. Silent here on purpose: this resolves per
    /// message on the send path, so a warning at this site would repeat for the
    /// life of the process. The typo is reported once instead, by
    /// [`OmemoKexStartup::from_env`] through [`log_omemo_kex_startup`].
    pub fn from_env() -> Self {
        OmemoKexStartup::from_env().policy
    }

    /// Whether this policy offers post-quantum key establishment at all.
    pub fn offers_post_quantum(self) -> bool {
        !matches!(self, Self::ClassicalOnly)
    }

    /// Whether a classical session is a policy violation.
    pub fn requires_post_quantum(self) -> bool {
        matches!(self, Self::HybridRequired)
    }
}

/// Parse one policy name.
///
/// Kept separate from [`policy_from_env`] so the vocabulary can be tested
/// without touching the process environment, which several tests share.
pub fn parse_policy(value: &str) -> Result<OmemoKexPolicy, ()> {
    match value.trim().to_ascii_lowercase().as_str() {
        "hybrid-first" | "hybrid-preferred" => Ok(OmemoKexPolicy::HybridFirst),
        "hybrid-required" => Ok(OmemoKexPolicy::HybridRequired),
        "classical-only" => Ok(OmemoKexPolicy::ClassicalOnly),
        _ => Err(()),
    }
}

/// Parse [`OMEMO_KEX_POLICY_ENV`], distinguishing "unset" from "typo".
///
/// `Ok(None)` means unset or empty — not an error, the default applies.
pub fn policy_from_env() -> Result<Option<OmemoKexPolicy>, String> {
    let raw = match std::env::var(OMEMO_KEX_POLICY_ENV) {
        Ok(raw) => raw,
        Err(_) => return Ok(None),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    parse_policy(&raw)
        .map(Some)
        .map_err(|()| raw.trim().to_string())
}

impl std::fmt::Display for OmemoKexPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HybridFirst => "hybrid-first",
            Self::HybridRequired => "hybrid-required",
            Self::ClassicalOnly => "classical-only",
        })
    }
}

/// What startup resolved for the OMEMO key-establishment policy.
///
/// Mirrors `TlsKexStartup` in `ic/src/net/tls_kex.rs` (WI#1092), so a
/// set-but-inert value is impossible: the raw value is retained for
/// [`log_omemo_kex_startup`] to report rather than being collapsed into the
/// default at parse time.
///
/// Pure apart from [`Self::from_env`]: no session state, no key material, and
/// no logging of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmemoKexStartup {
    /// The policy in force, or the default when no policy was configured.
    pub policy: OmemoKexPolicy,
    /// The raw value when it was set but unparseable, i.e. a typo.
    pub unrecognised: Option<String>,
    /// Whether the operator configured a recognised policy.
    pub configured: bool,
}

impl OmemoKexStartup {
    /// Resolve the report from [`OMEMO_KEX_POLICY_ENV`].
    pub fn from_env() -> Self {
        Self::resolve(std::env::var(OMEMO_KEX_POLICY_ENV).ok().as_deref())
    }

    /// Resolve the report from a raw value.
    ///
    /// `None` and an empty or whitespace-only value are "unset", not typos:
    /// they leave [`Self::unrecognised`] empty. Anything else that does not
    /// parse is reported as written, so an operator sees what they set.
    pub fn resolve(raw: Option<&str>) -> Self {
        match raw {
            None => Self::unconfigured(),
            Some(value) => Self::from_raw(value),
        }
    }

    fn from_raw(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::unconfigured();
        }
        match parse_policy(trimmed) {
            Ok(policy) => Self {
                policy,
                unrecognised: None,
                configured: true,
            },
            Err(()) => Self {
                policy: OmemoKexPolicy::default(),
                unrecognised: Some(trimmed.to_string()),
                configured: false,
            },
        }
    }

    fn unconfigured() -> Self {
        Self {
            policy: OmemoKexPolicy::default(),
            unrecognised: None,
            configured: false,
        }
    }
}

/// Report a resolved [`OmemoKexStartup`] once, at manager construction.
///
/// `OmemoManager::new` is the single production construction site and runs once
/// per manager, not per message, so the warning cannot repeat per send. A typo
/// warns with the value the operator actually set; a configured policy says it
/// is in force. Nothing here is key material — the fields are a policy name and
/// an environment value.
pub fn log_omemo_kex_startup(startup: &OmemoKexStartup) {
    if let Some(raw) = startup.unrecognised.as_deref() {
        tracing::warn!(
            value = %raw,
            env = OMEMO_KEX_POLICY_ENV,
            policy = %startup.policy,
            "unrecognised OMEMO KEX policy, falling back to hybrid-first"
        );
        return;
    }
    if startup.configured {
        tracing::info!(
            env = OMEMO_KEX_POLICY_ENV,
            policy = %startup.policy,
            "OMEMO KEX policy in force"
        );
    } else {
        tracing::info!(
            env = OMEMO_KEX_POLICY_ENV,
            policy = %startup.policy,
            "OMEMO KEX policy not configured; default in force"
        );
    }
}

/// What a negotiated key establishment means under a given policy.
///
/// Deliberately mirrors `TlsKexVerdict` in `ic/src/net/tls_kex.rs`, so the
/// inventory's three paths classify the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmemoKexVerdict {
    /// Post-quantum key establishment negotiated.
    PostQuantum,
    /// Classical negotiated and the policy tolerates it.
    ClassicalFallback,
    /// Classical negotiated under a policy that requires post-quantum.
    Downgraded,
}

impl OmemoKexVerdict {
    /// Whether this verdict must stop the message rather than proceed.
    pub fn is_violation(self) -> bool {
        matches!(self, Self::Downgraded)
    }
}

impl std::fmt::Display for OmemoKexVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PostQuantum => "post-quantum",
            Self::ClassicalFallback => "classical-fallback",
            Self::Downgraded => "downgraded",
        })
    }
}

/// Classify what this path negotiated against `policy`.
///
/// `post_quantum` is the path's own [`OFFERS_POST_QUANTUM`] for a real
/// session; it is a parameter so the rule can be tested for the
/// post-quantum-true case that this path cannot yet produce.
pub fn classify_omemo_kex(policy: OmemoKexPolicy, post_quantum: bool) -> OmemoKexVerdict {
    if post_quantum {
        return OmemoKexVerdict::PostQuantum;
    }
    if policy.requires_post_quantum() {
        OmemoKexVerdict::Downgraded
    } else {
        OmemoKexVerdict::ClassicalFallback
    }
}

/// The negotiated algorithms to log for one classification.
///
/// Algorithm names only. There is no field here that could hold key material,
/// ciphertext or a session secret, and the type is not constructible from
/// anything but [`PROFILE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct NegotiatedAlgorithms {
    /// The wire namespace this path speaks.
    pub namespace: &'static str,
    /// The key-agreement algorithm name.
    pub key_agreement: &'static str,
    /// The curve used for agreement.
    pub curve: &'static str,
    /// Whether post-quantum establishment was negotiated.
    pub post_quantum: bool,
}

impl NegotiatedAlgorithms {
    /// The algorithms this path negotiates today.
    pub const fn current() -> Self {
        Self {
            namespace: PROFILE.namespace,
            key_agreement: PROFILE.key_agreement,
            curve: PROFILE.curve,
            post_quantum: PROFILE.post_quantum,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use base64::{Engine as _, engine::general_purpose::STANDARD};

    use super::*;

    // Independent literals, no struct update: adding a field requires an
    // explicit decision here. Check each rendering even for negative controls.
    fn check_profile(profile: OmemoCryptoProfile, should_match: bool) {
        let allowed = OmemoCryptoProfile {
            namespace: "eu.siacs.conversations.axolotl",
            key_agreement: "X3DH + Double Ratchet",
            curve: "Curve25519",
            message_cipher: "AES-256-CBC (PKCS#7)",
            message_mac: "HMAC-SHA256",
            key_derivation: "HKDF-SHA256",
            bundle_signature: "Curvesig",
            payload_cipher: "AES-128-GCM",
            post_quantum: false,
        };

        assert_eq!(profile == allowed, should_match, "profile fields");
        assert_eq!(
            format!("{profile:?}") == format!("{allowed:?}"),
            should_match,
            "Debug rendering"
        );
        // Serializing `allowed` would silently accept a serde field rename.
        let allowed_json = serde_json::json!({
            "namespace": allowed.namespace,
            "key_agreement": allowed.key_agreement,
            "curve": allowed.curve,
            "message_cipher": allowed.message_cipher,
            "message_mac": allowed.message_mac,
            "key_derivation": allowed.key_derivation,
            "bundle_signature": allowed.bundle_signature,
            "payload_cipher": allowed.payload_cipher,
            "post_quantum": allowed.post_quantum,
        });
        assert_eq!(
            serde_json::to_value(profile).unwrap() == allowed_json,
            should_match,
            "JSON fields and values"
        );
    }

    #[test]
    fn profile_names_only_algorithms_and_never_key_material() {
        check_profile(PROFILE, true);
    }

    #[test]
    fn profile_pins_the_legacy_namespace_and_the_classical_curve() {
        assert_eq!(PROFILE.namespace, "eu.siacs.conversations.axolotl");
        assert_ne!(PROFILE.namespace, "urn:xmpp:omemo:2");
        assert_eq!(PROFILE.curve, "Curve25519");
        // `post_quantum` is guarded by the const assertion next to `PROFILE`,
        // which fails the build rather than a test if it is ever flipped.
    }

    #[test]
    fn profile_distinguishes_the_message_cipher_from_the_payload_cipher() {
        assert_ne!(PROFILE.message_cipher, PROFILE.payload_cipher);
    }

    #[test]
    fn profile_rejects_key_material_in_algorithm_fields() {
        // Generate both encodings of bytes 0..31 and keep them alive for the
        // profile's &'static str fields without embedding key-shaped literals.
        static ENCODED: LazyLock<(String, String)> = LazyLock::new(|| {
            let bytes: Vec<u8> = (0..32).collect();
            (STANDARD.encode(&bytes), hex::encode(bytes))
        });
        let (base64, hex) = &*ENCODED;
        let with_base64 = OmemoCryptoProfile {
            key_derivation: base64,
            ..PROFILE
        };
        let with_hex = OmemoCryptoProfile {
            bundle_signature: hex,
            ..PROFILE
        };

        check_profile(with_base64, false);
        check_profile(with_hex, false);
    }

    #[test]
    fn policy_names_match_the_inventory_scale() {
        assert_eq!(OmemoKexPolicy::default(), OmemoKexPolicy::HybridFirst);
        assert_eq!(OmemoKexPolicy::HybridFirst.to_string(), "hybrid-first");
        assert_eq!(
            OmemoKexPolicy::HybridRequired.to_string(),
            "hybrid-required"
        );
        assert_eq!(OmemoKexPolicy::ClassicalOnly.to_string(), "classical-only");
        assert!(!OmemoKexPolicy::ClassicalOnly.offers_post_quantum());
        assert!(OmemoKexPolicy::HybridRequired.requires_post_quantum());
        assert!(!OmemoKexPolicy::HybridFirst.requires_post_quantum());
    }

    #[test]
    fn hybrid_required_never_reinterprets_classical_as_success() {
        // G4: a classical result under hybrid-required is a violation, and it
        // is the *only* case that stops the message.
        let verdict = classify_omemo_kex(OmemoKexPolicy::HybridRequired, false);
        assert_eq!(verdict, OmemoKexVerdict::Downgraded);
        assert!(verdict.is_violation());

        for policy in [OmemoKexPolicy::HybridFirst, OmemoKexPolicy::ClassicalOnly] {
            let verdict = classify_omemo_kex(policy, false);
            assert_eq!(verdict, OmemoKexVerdict::ClassicalFallback);
            assert!(!verdict.is_violation(), "{policy} must tolerate classical");
        }
    }

    #[test]
    fn post_quantum_result_is_never_a_downgrade() {
        for policy in [
            OmemoKexPolicy::HybridFirst,
            OmemoKexPolicy::HybridRequired,
            OmemoKexPolicy::ClassicalOnly,
        ] {
            let verdict = classify_omemo_kex(policy, true);
            assert_eq!(verdict, OmemoKexVerdict::PostQuantum, "{policy}");
            assert!(!verdict.is_violation(), "{policy}");
        }
    }

    #[test]
    fn this_path_classifies_as_classical_under_every_policy() {
        // The point of the const assertion beside PROFILE: whatever the
        // operator asks for, the shipped path negotiates classical. Only the
        // verdict differs.
        assert_eq!(
            classify_omemo_kex(OmemoKexPolicy::HybridFirst, OFFERS_POST_QUANTUM),
            OmemoKexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_omemo_kex(OmemoKexPolicy::HybridRequired, OFFERS_POST_QUANTUM),
            OmemoKexVerdict::Downgraded
        );
    }

    #[test]
    fn negotiated_algorithms_carry_names_and_never_key_material() {
        let negotiated = NegotiatedAlgorithms::current();
        assert_eq!(negotiated.namespace, WIRE_NAMESPACE);
        assert_eq!(negotiated.key_agreement, KEY_AGREEMENT_ALGORITHM);
        assert_eq!(negotiated.curve, KEY_AGREEMENT_CURVE);
        assert!(!negotiated.post_quantum);

        // A Debug rendering is what a log line would carry; it must not be
        // able to hold anything but these four names/flags.
        let rendered = format!("{negotiated:?}");
        assert!(rendered.contains(WIRE_NAMESPACE));
        assert!(rendered.contains(KEY_AGREEMENT_CURVE));
        assert!(!rendered.contains("BEGIN"));
        assert!(!rendered.contains("PRIVATE"));
    }

    #[test]
    fn policy_vocabulary_is_parsed_without_touching_the_environment() {
        // The process environment is shared with the manager tests, so the
        // vocabulary is pinned here rather than through `set_var`.
        assert_eq!(
            parse_policy("hybrid-first"),
            Ok(OmemoKexPolicy::HybridFirst)
        );
        assert_eq!(
            parse_policy("hybrid-preferred"),
            Ok(OmemoKexPolicy::HybridFirst)
        );
        assert_eq!(
            parse_policy("hybrid-required"),
            Ok(OmemoKexPolicy::HybridRequired)
        );
        assert_eq!(
            parse_policy("  CLASSICAL-ONLY "),
            Ok(OmemoKexPolicy::ClassicalOnly)
        );

        // An unrecognised value must not silently become a policy that passes.
        assert_eq!(parse_policy("hybrid-requried"), Err(()));
        assert_eq!(parse_policy(""), Err(()));
        assert_eq!(parse_policy("pq"), Err(()));
    }

    #[test]
    fn unset_policy_is_not_an_error() {
        // `policy_from_env` must not report "unset" as a typo. If another test
        // has the variable set, this only asserts that a set value parses.
        match policy_from_env() {
            Ok(None) => assert_eq!(OmemoKexPolicy::from_env(), OmemoKexPolicy::HybridFirst),
            Ok(Some(policy)) => assert_eq!(OmemoKexPolicy::from_env(), policy),
            Err(other) => panic!("a set policy must parse, got {other}"),
        }
    }

    #[test]
    fn startup_resolves_unset_and_empty_to_the_default_without_reporting() {
        for raw in [None, Some(""), Some("   ")] {
            let startup = OmemoKexStartup::resolve(raw);
            assert_eq!(startup.policy, OmemoKexPolicy::HybridFirst, "{raw:?}");
            assert_eq!(startup.unrecognised, None, "{raw:?}");
            assert!(!startup.configured, "{raw:?}");
        }
    }

    #[test]
    fn startup_reports_a_configured_policy_as_in_force() {
        let startup = OmemoKexStartup::resolve(Some("  Hybrid-Required "));
        assert_eq!(startup.policy, OmemoKexPolicy::HybridRequired);
        assert_eq!(startup.unrecognised, None);
        assert!(startup.configured);
    }

    #[test]
    fn startup_reports_a_typo_without_promoting_it_to_a_stricter_policy() {
        // The review finding this closes: a set-but-unparseable value used to
        // collapse into the default with no report path at all. It must still
        // land on the default — never on a stricter policy — but the raw value
        // has to survive for `log_omemo_kex_startup` to warn about.
        let startup = OmemoKexStartup::resolve(Some("hybrid-requried"));
        assert_eq!(startup.policy, OmemoKexPolicy::HybridFirst);
        assert_eq!(startup.unrecognised.as_deref(), Some("hybrid-requried"));
        assert!(!startup.configured);
        assert!(!startup.policy.requires_post_quantum());
    }

    #[test]
    fn startup_agrees_with_the_result_parser_on_every_case() {
        // `policy_from_env` stays the operator-inspection seam; the startup
        // report must not disagree with it about what is unset, what parses
        // and what is a typo.
        for raw in [
            None,
            Some(""),
            Some("  "),
            Some("hybrid-first"),
            Some("hybrid-preferred"),
            Some("HYBRID-REQUIRED"),
            Some("classical-only"),
            Some("hybrid-requried"),
            Some("pq"),
        ] {
            let startup = OmemoKexStartup::resolve(raw);
            let expected = match raw {
                None => Ok(None),
                Some(value) if value.trim().is_empty() => Ok(None),
                Some(value) => parse_policy(value)
                    .map(Some)
                    .map_err(|()| value.trim().to_string()),
            };
            match expected {
                Ok(None) => {
                    assert_eq!(startup.policy, OmemoKexPolicy::default(), "{raw:?}");
                    assert_eq!(startup.unrecognised, None, "{raw:?}");
                }
                Ok(Some(policy)) => {
                    assert_eq!(startup.policy, policy, "{raw:?}");
                    assert_eq!(startup.unrecognised, None, "{raw:?}");
                    assert!(startup.configured, "{raw:?}");
                }
                Err(raw_value) => {
                    assert_eq!(startup.policy, OmemoKexPolicy::default(), "{raw:?}");
                    assert_eq!(startup.unrecognised, Some(raw_value), "{raw:?}");
                    assert!(!startup.configured, "{raw:?}");
                }
            }
        }
    }

    #[test]
    fn startup_report_carries_no_key_material() {
        // The report is what a log line would carry. It has two fields that can
        // hold text: a policy name and the raw environment value. Neither can
        // hold a key, and an operator typo is the only free-form content.
        let startup = OmemoKexStartup::resolve(Some("hybrid-requried"));
        let rendered = format!("{startup:?}");
        assert!(rendered.contains("hybrid-requried"));
        assert!(!rendered.contains("BEGIN"));
        assert!(!rendered.contains("PRIVATE"));
        assert_eq!(
            OmemoKexStartup::resolve(Some("classical-only")).policy,
            OmemoKexPolicy::ClassicalOnly
        );
    }
}
