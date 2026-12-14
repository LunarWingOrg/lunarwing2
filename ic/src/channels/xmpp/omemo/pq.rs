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
//! There is no policy knob here. The SSH, TLS and PostgreSQL paths each have a
//! three-valued `hybrid-first` / `hybrid-required` / `classical-only` control
//! because each of them builds its own offer and can vary it. OMEMO cannot: the
//! offer is whatever libsignal-protocol-c's wire format permits, and the legacy
//! namespace has no PQ slot. Adding one would change the bundle format, the
//! session transcript and the per-message format at once, and would break every
//! existing peer — a new protocol rather than PQ OMEMO. The gates an
//! interoperable extension must clear first are written down in
//! `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`.
//!
//! Algorithm names only: nothing here holds key material, ciphertext or
//! session secrets, and nothing here logs.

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
}
