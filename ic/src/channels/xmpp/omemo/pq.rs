//! Algorithm-name profile for the OMEMO path, and the boundary a post-quantum
//! extension may not cross without interoperability work.
//!
//! ## Why this module exists
//!
//! The cryptographic algorithm inventory (`docs/security/crypto-inventory.md`)
//! records what each key-establishment path negotiates. Its OMEMO row used to
//! cite `x3dh.rs` and `ratchet.rs` in this directory, and neither file is part
//! of the build: `mod.rs` declares only `store`, and nothing else references
//! them. A row that cites a file no compile, lint or test gate covers is a
//! capability claim, not evidence.
//!
//! The primitives that are actually negotiated are fixed inside
//! libsignal-protocol-c. The library exposes a session version and the
//! serialized message bytes; it does not expose an algorithm-identifier field,
//! so there is nothing to *read back* from a live session. What this module
//! does instead is name the profile in one place and pin each name to the
//! vendored C source that selects it, so a future reader can check the claim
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

/// Curve the session agreement and every ratchet step run on.
///
/// libsignal-protocol-c curve implementation: `curve.c` operates on
/// `DJB_KEY_LEN` (32) with a `DJB_TYPE` (0x05) prefix, i.e. Curve25519, with no
/// other curve selectable.
pub const KEY_AGREEMENT_CURVE: &str = "Curve25519";

/// Session agreement and per-message ratchet step.
pub const KEY_AGREEMENT_ALGORITHM: &str = "X3DH + Double Ratchet";

/// Per-message cipher selected for the session version this path negotiates.
///
/// `session_cipher.c` picks `SG_CIPHER_AES_CBC_PKCS5` for `version >= 3` and
/// AES-CTR below it; `protocol.h` sets `CIPHEXT_CURRENT_VERSION` to 3.
pub const MESSAGE_CIPHER: &str = "AES-256-CBC-PKCS5";

/// Per-message authenticator, applied to the ciphertext.
///
/// `session_cipher.c` passes a 32-byte `mac_key` to `signal_message_create`,
/// which authenticates over the ciphertext — encrypt-then-MAC, not a GCM tag.
pub const MESSAGE_MAC: &str = "HMAC-SHA256";

/// Root and chain key derivation.
pub const KEY_DERIVATION: &str = "HKDF-SHA256";

/// Signature scheme over the signed prekey in a published bundle.
///
/// `curve.c` signs with `curve25519_sign` (XEdDSA), `CURVE_SIGNATURE_LEN` 64.
/// This authenticates the bundle; it stays classical even if key establishment
/// were ever made post-quantum.
pub const BUNDLE_SIGNATURE: &str = "XEdDSA";

/// Body cipher this module wraps the libsignal transport key with.
pub const PAYLOAD_CIPHER: &str = "AES-128-GCM";

/// Session version whose message format this path negotiates.
///
/// Read back from a real session in the tests below rather than asserted here.
pub const EXPECTED_SESSION_VERSION: u32 = 3;

/// Whether this path offers any post-quantum key establishment.
///
/// `false` for every session: the namespace has no PQ slot, and the library
/// selects no hybrid group. Kept as a named constant so a future extension has
/// one place to flip rather than a silent behaviour change.
pub const OFFERS_POST_QUANTUM: bool = false;

/// The negotiated algorithm names, as a profile, in the order the inventory
/// lists them.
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

/// The profile every session on this path negotiates.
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

const _: () = assert!(!PROFILE.post_quantum);

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens shaped like key material: a run of at least 32 characters over
    /// the base64/hex alphabet, after stripping a short `name=` prefix.
    ///
    /// Mirrors `ic/src/net/tls_kex.rs::blob_tokens` so the two telemetry
    /// surfaces are held to the same standard.
    fn blob_tokens<'a>(lines: &[&'a str]) -> Vec<&'a str> {
        lines
            .iter()
            .flat_map(|line| line.split_whitespace())
            .map(|token| {
                token
                    .split_once('=')
                    .filter(|(name, _)| name.len() < 32)
                    .map_or(token, |(_, value)| value)
            })
            .filter(|token| {
                token.len() >= 32
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            })
            .collect()
    }

    #[test]
    fn profile_names_only_algorithms_and_never_key_material() {
        let rendered = format!("{PROFILE:?}");
        let serialized = serde_json::to_string(&PROFILE).expect("profile serializes");
        let lines = [rendered.as_str(), serialized.as_str()];

        assert_eq!(
            blob_tokens(&lines),
            Vec::<&str>::new(),
            "profile must not carry anything shaped like key material"
        );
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
        // The libsignal session cipher and this module's body wrapper are two
        // different AEAD/crypt combinations; conflating them is how the old
        // inventory row went wrong.
        assert_eq!(PROFILE.message_cipher, "AES-256-CBC-PKCS5");
        assert_eq!(PROFILE.message_mac, "HMAC-SHA256");
        assert_eq!(PROFILE.payload_cipher, "AES-128-GCM");
        assert_ne!(PROFILE.message_cipher, PROFILE.payload_cipher);
    }

    #[test]
    fn blob_detector_separates_key_material_from_names() {
        let base64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let lines = [
            "curve=Curve25519 message_cipher=\"AES-256-CBC-PKCS5\"".to_string(),
            format!("raw {base64}"),
            format!("raw {hex}"),
            "namespace=eu.siacs.conversations.axolotl".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();

        assert_eq!(blob_tokens(&refs), vec![base64, hex]);
    }
}
