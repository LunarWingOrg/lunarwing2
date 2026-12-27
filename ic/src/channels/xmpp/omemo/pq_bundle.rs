//! Test-only §4.3 bundle producer and consumer for the pinned peer profile.
//!
//! ## Why this module exists
//!
//! Gate G2 of `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` asks for a *compatible
//! session implementation* in an isolated test build, with its own store,
//! device list and PEP nodes, showing bundle production and consumption
//! separately. This module is that implementation's bundle half, pinned to
//! proto-XEP revision 0.0.16 (`f2bfba88d`).
//!
//! It is **not** a session stack and it is **not** production code:
//!
//! - there is no PQXDH key agreement here, no post-quantum ratchet step and
//!   no hybrid identity in the session state — the handshake half of §4.4 is
//!   out of reach for a `libsignal-protocol` 0.1.0 store, which is exactly the
//!   gap [`pq::OFFERS_POST_QUANTUM`] records;
//! - every item is behind `#[cfg(test)]`, so a production build cannot name
//!   any of it and cannot publish or route a bundle in this namespace.
//!
//! What it does establish is the part G2 called "show bundle production and
//! consumption separately": the seven §4.3 child elements are produced with
//! real ML-KEM-1024 and ML-DSA-87 key material, serialised to the peer's XML
//! shape, parsed back, and verified under the peer's own §4.9.2 rules — with
//! each refusal path exercised rather than assumed.
//!
//! ## The peer's transcript, reproduced from source
//!
//! §4.9.1 defines the bytes both `<pq-sig>` and `<ik-sig>` cover, and
//! §4.9.1's `KEM-BINDING` binds every ML-KEM pre-key in the bundle. The two
//! known-answer vectors the peer's own reference implementation asserts are
//! embedded below and checked, so this module's encoding is verified against
//! the peer's bytes rather than against a restatement of them.

#![cfg(test)]

use aws_lc_rs::signature::{
    KeyPair as _, ML_DSA_87, ML_DSA_87_SIGNING, ParsedPublicKey, PqdsaKeyPair, PqdsaVerifier,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use getrandom::SysRng;
use libsignal_protocol::crypto::DefaultCrypto;
use libsignal_protocol::keys::{IdentityKeyPair, PublicKey};
use libsignal_protocol::{Context, Serializable};
use minidom::rxml::NcName;
use minidom::{Element, Node};
use ml_kem::kem::{Generate, KeyExport, TryKeyInit};
use ml_kem::{DecapsulationKey1024, EncapsulationKey1024};
use sha3::{Digest, Sha3_512};

/// The namespace this profile speaks. §1.2: distinct from `urn:xmpp:omemo:2`,
/// and distinct from the legacy namespace LunarWing ships.
pub(super) const NAMESPACE: &str = "urn:monocles:omemo-pq:1";

/// The PEP node a bundle is published on. §4.2.
pub(super) const BUNDLES_NODE: &str = "urn:monocles:omemo-pq:1:bundles";

/// The PEP node a device list is published on. §4.2.
pub(super) const DEVICES_NODE: &str = "urn:monocles:omemo-pq:1:devices";

/// The transcript version this revision implements. §4.3.1: the `rev`
/// attribute is diagnostic only, is covered by no signature and MUST NOT
/// select behaviour.
pub(super) const BUNDLE_REV: &str = "4";

/// §4.9.1: the label every identity transcript starts with.
const BUNDLE_LABEL: &[u8] = b"monocles:omemo2:pq-bundle:v4";

/// §4.9.1: the label `KEM-BINDING` is computed under.
const KEM_BINDING_LABEL: &[u8] = b"monocles:omemo2:kem-binding:v2";

/// §4.9.1.1: the one algorithm this namespace version fixes for `<pq-ik>`.
pub(super) const PQ_IK_ALGORITHM: &str = "ML-DSA-87";

/// §4.9.1.1: the one algorithm this namespace version fixes for KEM keys.
pub(super) const KEM_ALGORITHM: &str = "ML-KEM-1024";

/// §4.9.1: the FIPS 204 signing context `<pq-sig>` is produced under.
pub(super) const PQ_SIGNING_CONTEXT: &[u8] = b"monocles:omemo2:pqid:v1";

/// The peer publishes raw EC keys. Libsignal and §4.9.1 include this tag.
const EC_KEY_TAG: u8 = 0x05;
const EC_KEY_LEN: usize = 32;

/// §5.1.1: the one-byte algorithm tag that begins every serialized ML-KEM
/// public key, ahead of the 1568-byte key.
pub(super) const KEM_KEY_TAG: u8 = 0x0A;

/// §4.9.1: `<pq-ik>` carries a 2592-byte ML-DSA-87 verification key.
pub(super) const PQ_IK_LEN: usize = 2592;

/// §4.9.1: `<pq-sig>` carries a 4627-byte ML-DSA-87 signature.
pub(super) const PQ_SIG_LEN: usize = 4627;

/// §4.3.1: `<ik-sig>` carries a 64-byte XEdDSA signature.
pub(super) const IK_SIG_LEN: usize = 64;

/// §4.3.1: `<kem-spks>` and each `<kem-pk>` `sig` carry a 64-byte signature.
pub(super) const KEM_SIG_LEN: usize = 64;

/// Why a §4.3 bundle could not be produced, parsed or verified.
///
/// No variant carries key material, a signature or a persisted value: a
/// refusal names a fixed reason, the same rule the store's profile-tag and
/// selection refusals follow.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum PqBundleError {
    #[error("the bundle is not well-formed XML in the expected namespace")]
    Malformed,
    #[error("the bundle is missing the mandatory element `{0}`")]
    MissingElement(&'static str),
    #[error("the `{0}` attribute has an unexpected value")]
    UnexpectedAttribute(&'static str),
    #[error("the `{0}` element has the wrong length: expected {1} bytes")]
    WrongLength(&'static str, usize),
    #[error("the `{0}` element is not valid base64")]
    InvalidBase64(&'static str),
    #[error("the `{0}` EC key must be 32 bytes, optionally prefixed with 0x05")]
    InvalidEcKey(&'static str),
    #[error("the ML-KEM public key is not a valid encapsulation key")]
    InvalidKemKey,
    #[error("the `{0}` signature did not verify")]
    SignatureInvalid(&'static str),
    #[error("the ML-DSA-87 key pair or signature could not be produced: {0}")]
    SignatureUnavailable(&'static str),
    #[error("the operating system CSPRNG failed during {0}")]
    KeyGeneration(&'static str),
    #[error("the libsignal key operation failed: {0}")]
    Signal(String),
}

/// Big-endian `u32`, as every transcript length and id field is encoded.
fn u32_be(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

/// A length-prefixed field: `u32_be(len) || value`.
fn length_prefixed(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + value.len());
    out.extend_from_slice(&u32_be(value.len() as u32));
    out.extend_from_slice(value);
    out
}

/// SHA3-512, the digest §4.9.1 uses for `KEM-MANIFEST` and `KEM-BINDING`.
fn sha3_512(parts: &[&[u8]]) -> Vec<u8> {
    let mut hasher = Sha3_512::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().to_vec()
}

/// §4.9.1 `KEM-MANIFEST`: 64 zero bytes when the bundle has no `<kem-pk>`,
/// else the SHA3-512 over every `<kem-pk>` in bundle document order.
pub(super) fn kem_manifest(kem_prekeys: &[(u32, Vec<u8>)]) -> Vec<u8> {
    if kem_prekeys.is_empty() {
        return vec![0u8; 64];
    }
    let mut encoded = Vec::new();
    for (id, public_key) in kem_prekeys {
        encoded.extend_from_slice(&u32_be(*id));
        encoded.extend_from_slice(&length_prefixed(public_key));
    }
    sha3_512(&[&encoded])
}

/// §4.9.1 `KEM-BINDING`: binds the signed KEM pre-key directly and every
/// one-time KEM pre-key through the manifest hash.
///
/// Both key kinds use the complete base64-decoded serialization, including
/// the 0x0A tag. The manifest preserves the order of the XML entries.
pub(super) fn kem_binding(
    kem_spk_id: u32,
    kem_spk: &[u8],
    kem_prekeys: &[(u32, Vec<u8>)],
) -> Vec<u8> {
    let manifest = kem_manifest(kem_prekeys);
    let mut preimage = Vec::new();
    preimage.extend_from_slice(KEM_BINDING_LABEL);
    preimage.extend_from_slice(&length_prefixed(KEM_ALGORITHM.as_bytes()));
    preimage.extend_from_slice(&u32_be(kem_spk_id));
    preimage.extend_from_slice(&length_prefixed(kem_spk));
    preimage.extend_from_slice(&length_prefixed(&manifest));
    sha3_512(&[&preimage])
}

/// §4.9.3: the value a user verifies out of band, committing to both identity
/// keys. Rendered as lowercase hex by the caller.
pub(super) fn hybrid_fingerprint(ik: &[u8], pq_ik: &[u8]) -> Vec<u8> {
    let mut preimage = Vec::new();
    preimage.extend_from_slice(b"monocles:omemo2:ik:v2");
    preimage.extend_from_slice(&length_prefixed(ik));
    preimage.extend_from_slice(&length_prefixed(pq_ik));
    sha3_512(&[&preimage])
}

/// §4.9.1: the bytes both `<pq-sig>` and `<ik-sig>` cover.
///
/// `ik` and `spk` are the libsignal 33-byte type-prefixed serializations;
/// `pq_ik` is the raw 2592-byte ML-DSA-87 verification key.
pub(super) fn identity_transcript(
    ik: &[u8],
    pq_ik: &[u8],
    signed_prekey_id: u32,
    spk: &[u8],
    kem_binding: &[u8],
) -> Vec<u8> {
    let mut transcript = Vec::new();
    transcript.extend_from_slice(BUNDLE_LABEL);
    transcript.extend_from_slice(&length_prefixed(PQ_IK_ALGORITHM.as_bytes()));
    transcript.extend_from_slice(&length_prefixed(ik));
    transcript.extend_from_slice(&length_prefixed(pq_ik));
    transcript.extend_from_slice(&u32_be(signed_prekey_id));
    transcript.extend_from_slice(&length_prefixed(spk));
    transcript.extend_from_slice(&length_prefixed(kem_binding));
    transcript
}

/// One `<kem-pk>` entry: its id, its tagged public key and its `sig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct KemPreKey {
    pub(super) id: u32,
    pub(super) public_key: Vec<u8>,
    pub(super) signature: Vec<u8>,
}

/// A §4.3 bundle in the shape a verifier needs.
///
/// Holding parsed fields rather than the XML is deliberate: §4.9.2 requires
/// the receiver to recompute `KEM-BINDING` over the bundle it *fetched*, so
/// verification must read values back out of the document rather than reuse
/// the producer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedBundle {
    pub(super) signed_prekey_id: u32,
    pub(super) spk: Vec<u8>,
    pub(super) spks: Vec<u8>,
    pub(super) ik: Vec<u8>,
    pub(super) ec_prekeys: Vec<(u32, Vec<u8>)>,
    pub(super) kem_spk_id: u32,
    pub(super) kem_spk: Vec<u8>,
    pub(super) kem_spks: Vec<u8>,
    pub(super) kem_prekeys: Vec<KemPreKey>,
    pub(super) pq_ik: Vec<u8>,
    pub(super) pq_sig: Vec<u8>,
    pub(super) ik_sig: Vec<u8>,
}

/// The libsignal serialization of a public key: a `0x05` DJB-type byte
/// followed by the 32-byte key, which is the form §4.9.1 binds.
fn serialize_public(key: &PublicKey) -> Result<Vec<u8>, PqBundleError> {
    let bytes = key
        .serialize()
        .map_err(|error| PqBundleError::Signal(error.to_string()))?;
    if bytes.as_slice().len() != EC_KEY_LEN + 1 || bytes.as_slice()[0] != EC_KEY_TAG {
        return Err(PqBundleError::InvalidEcKey("libsignal"));
    }
    Ok(bytes.as_slice().to_vec())
}

/// A local device's hybrid identity and KEM material.
///
/// The classical half is a libsignal identity key pair; the post-quantum half
/// is an ML-DSA-87 key pair. §4.9: together they form the device's hybrid
/// identity, and the post-quantum half is never rotated with the pre-keys.
pub(super) struct PqIdentity {
    pub(super) identity_key_pair: IdentityKeyPair,
    pub(super) pq_key_pair: PqdsaKeyPair,
    pub(super) kem_signed_prekey: DecapsulationKey1024,
}

impl PqIdentity {
    /// Generate a fresh hybrid identity and KEM signed pre-key.
    pub(super) fn generate() -> Result<Self, PqBundleError> {
        let context = Context::new(DefaultCrypto)
            .map_err(|error| PqBundleError::Signal(error.to_string()))?;
        let classical = libsignal_protocol::generate_key_pair(&context)
            .map_err(|error| PqBundleError::Signal(error.to_string()))?;
        let identity_key_pair = IdentityKeyPair::new(&classical.public(), &classical.private())
            .map_err(|error| PqBundleError::Signal(error.to_string()))?;
        let pq_key_pair = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)
            .map_err(|_| PqBundleError::SignatureUnavailable("ML-DSA-87 key generation"))?;
        // `ml-kem` 0.3.8 takes a `rand_core` 0.10 CSPRNG; `getrandom` 0.4's
        // `SysRng` is that interface over the operating system's CSPRNG, so no
        // second `rand` major enters the tree for test-only key generation.
        // `SysRng` is a *fallible* `TryCryptoRng`, so the fallible `Generate`
        // entry point is used and a CSPRNG failure is reported rather than
        // silently producing a key from an unfilled buffer.
        let kem_signed_prekey =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng)
                .map_err(|_| PqBundleError::KeyGeneration("ML-KEM-1024 key generation"))?;
        Ok(Self {
            identity_key_pair,
            pq_key_pair,
            kem_signed_prekey,
        })
    }

    /// The classical identity public key in libsignal wire form.
    pub(super) fn ik_bytes(&self) -> Result<Vec<u8>, PqBundleError> {
        serialize_public(&self.identity_key_pair.public())
    }

    /// The post-quantum identity public key: the raw 2592-byte ML-DSA-87
    /// verification key.
    pub(super) fn pq_ik_bytes(&self) -> Vec<u8> {
        self.pq_key_pair.public_key().as_ref().to_vec()
    }

    /// Sign `message` with the classical identity key.
    ///
    /// §4.9.1 calls this "a plain XEdDSA signature with the classical identity
    /// key", which is what `curve_calculate_signature` produces.
    fn sign_classical(&self, message: &[u8]) -> Result<Vec<u8>, PqBundleError> {
        let context = Context::new(DefaultCrypto)
            .map_err(|error| PqBundleError::Signal(error.to_string()))?;
        let signature = libsignal_protocol::calculate_signature(
            &context,
            &self.identity_key_pair.private(),
            message,
        )
        .map_err(|error| PqBundleError::Signal(error.to_string()))?;
        Ok(signature.as_slice().to_vec())
    }

    /// Sign `message` with the post-quantum identity key under the §4.9.1
    /// FIPS 204 context string.
    fn sign_post_quantum(&self, message: &[u8]) -> Result<Vec<u8>, PqBundleError> {
        let mut signature = vec![0u8; PQ_SIG_LEN];
        let written = self
            .pq_key_pair
            .sign_with_context(message, PQ_SIGNING_CONTEXT, &mut signature)
            .map_err(|_| PqBundleError::SignatureUnavailable("ML-DSA-87 signing"))?;
        if written != PQ_SIG_LEN {
            return Err(PqBundleError::SignatureUnavailable(
                "ML-DSA-87 signature length",
            ));
        }
        signature.truncate(written);
        Ok(signature)
    }
}

/// Produce a §4.3 bundle document.
///
/// The signed last-resort KEM key is mandatory. Like the pinned publisher,
/// omit `<kem-prekeys>` once the one-time KEM set is exhausted (§4.5.3).
pub(super) fn produce_bundle(
    identity: &PqIdentity,
    signed_prekey_id: u32,
    signed_prekey: &PublicKey,
    ec_one_time: (u32, &PublicKey),
    kem_spk_id: u32,
    kem_one_time: &[(u32, DecapsulationKey1024)],
) -> Result<String, PqBundleError> {
    let ik = identity.ik_bytes()?;
    let spk = serialize_public(signed_prekey)?;
    let spks = identity.sign_classical(&spk)?;
    let pq_ik = identity.pq_ik_bytes();

    let kem_spk = serialize_kem_public(&identity.kem_signed_prekey);
    let kem_spks = identity.sign_classical(&kem_spk)?;

    let mut kem_prekey_rows = Vec::new();
    for (id, key) in kem_one_time {
        let public_key = serialize_kem_public(key);
        let signature = identity.sign_classical(&public_key)?;
        kem_prekey_rows.push(KemPreKey {
            id: *id,
            public_key,
            signature,
        });
    }

    let binding = kem_binding(
        kem_spk_id,
        &kem_spk,
        &kem_prekey_rows
            .iter()
            .map(|row| (row.id, row.public_key.clone()))
            .collect::<Vec<_>>(),
    );
    let transcript = identity_transcript(&ik, &pq_ik, signed_prekey_id, &spk, &binding);
    let pq_sig = identity.sign_post_quantum(&transcript)?;
    let ik_sig = identity.sign_classical(&transcript)?;

    let mut bundle = Element::builder("bundle", NAMESPACE)
        .attr(attribute_name("rev")?, BUNDLE_REV)
        .build();
    // IqGenerator publishes the 32-byte payloads. The signatures above use
    // the full libsignal serializations, including the 0x05 type byte.
    append_text_element(
        &mut bundle,
        "spk",
        &B64.encode(&spk[1..]),
        Some(("id", &signed_prekey_id.to_string())),
    )?;
    append_text_element(&mut bundle, "spks", &B64.encode(&spks), None)?;
    append_text_element(&mut bundle, "ik", &B64.encode(&ik[1..]), None)?;

    // The one-time EC pre-key contributes only classical forward secrecy, so
    // §4.9.1 omits it from the transcript; it is present because §4.3 keeps the
    // existing OMEMO2 elements unchanged.
    let mut prekeys = Element::builder("prekeys", NAMESPACE).build();
    let (id, key) = ec_one_time;
    append_text_element(
        &mut prekeys,
        "pk",
        &B64.encode(&serialize_public(key)?[1..]),
        Some(("id", &id.to_string())),
    )?;
    bundle.append_child(prekeys);

    append_text_element(
        &mut bundle,
        "kem-spk",
        &B64.encode(&kem_spk),
        Some(("id", &kem_spk_id.to_string())),
    )?;
    append_text_element(&mut bundle, "kem-spks", &B64.encode(&kem_spks), None)?;

    append_kem_prekeys(&mut bundle, &kem_prekey_rows)?;

    append_text_element(
        &mut bundle,
        "pq-ik",
        &B64.encode(&pq_ik),
        Some(("type", PQ_IK_ALGORITHM)),
    )?;
    append_text_element(&mut bundle, "pq-sig", &B64.encode(&pq_sig), None)?;
    append_text_element(&mut bundle, "ik-sig", &B64.encode(&ik_sig), None)?;

    let mut serialized = Vec::new();
    bundle
        .write_to(&mut serialized)
        .map_err(|_| PqBundleError::Malformed)?;
    String::from_utf8(serialized).map_err(|_| PqBundleError::Malformed)
}

fn append_kem_prekeys(bundle: &mut Element, rows: &[KemPreKey]) -> Result<(), PqBundleError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut kem_prekeys = Element::builder("kem-prekeys", NAMESPACE).build();
    for row in rows {
        kem_prekeys.append_child(
            Element::builder("kem-pk", NAMESPACE)
                .attr(attribute_name("id")?, row.id.to_string())
                .attr(attribute_name("sig")?, B64.encode(&row.signature))
                .append(Node::Text(B64.encode(&row.public_key)))
                .build(),
        );
    }
    bundle.append_child(kem_prekeys);
    Ok(())
}

/// Serialize once for the XML, the per-key signature and §4.9.1 KEM-BINDING.
fn serialize_kem_public(key: &DecapsulationKey1024) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + ML_KEM_1024_PUBLIC_LEN);
    out.push(KEM_KEY_TAG);
    out.extend_from_slice(key.encapsulation_key().to_bytes().as_slice());
    out
}

/// Only the ML-KEM constructor takes the untagged 1568-byte payload.
fn encapsulation_key(serialized: &[u8]) -> Result<EncapsulationKey1024, PqBundleError> {
    let payload = serialized
        .strip_prefix(&[KEM_KEY_TAG])
        .ok_or(PqBundleError::InvalidKemKey)?;
    EncapsulationKey1024::new_from_slice(payload).map_err(|_| PqBundleError::InvalidKemKey)
}

/// An attribute name in the no-colon form the DOM requires.
///
/// The names this module writes are fixed literals, so a failure here is a
/// programming error rather than a malformed document; it is reported through
/// `PqBundleError` rather than panicking.
fn attribute_name(name: &'static str) -> Result<NcName, PqBundleError> {
    NcName::try_from(name).map_err(|_| PqBundleError::UnexpectedAttribute(name))
}

fn append_text_element(
    parent: &mut Element,
    name: &'static str,
    text: &str,
    attribute: Option<(&'static str, &str)>,
) -> Result<(), PqBundleError> {
    let mut builder = Element::builder(name, NAMESPACE);
    if let Some((key, value)) = attribute {
        builder = builder.attr(attribute_name(key)?, value);
    }
    parent.append_child(builder.append(Node::Text(text.to_string())).build());
    Ok(())
}

/// The child element `name` in this namespace, or `MissingElement`.
///
/// §4.3.2 requires unknown additional children to be ignored, so this reads
/// only the elements it names and never rejects the document for carrying
/// others.
fn required_child<'a>(
    bundle: &'a Element,
    name: &'static str,
) -> Result<&'a Element, PqBundleError> {
    bundle
        .get_child(name, NAMESPACE)
        .ok_or(PqBundleError::MissingElement(name))
}

fn element_text(element: &Element) -> String {
    element.texts().collect::<String>().trim().to_string()
}

/// Normalize the peer's raw XML and legacy 0x05-prefixed XML to libsignal
/// form. Length disambiguates a raw key whose first byte happens to be 0x05.
fn decode_ec_key(element: &Element, name: &'static str) -> Result<Vec<u8>, PqBundleError> {
    let mut key = B64
        .decode(element_text(element))
        .map_err(|_| PqBundleError::InvalidBase64(name))?;
    if key.len() == EC_KEY_LEN {
        key.insert(0, EC_KEY_TAG);
    } else if key.len() != EC_KEY_LEN + 1 || key[0] != EC_KEY_TAG {
        return Err(PqBundleError::InvalidEcKey(name));
    }
    Ok(key)
}

fn decode_element(
    element: &Element,
    name: &'static str,
    expected_len: usize,
) -> Result<Vec<u8>, PqBundleError> {
    let decoded = B64
        .decode(element_text(element))
        .map_err(|_| PqBundleError::InvalidBase64(name))?;
    if decoded.len() != expected_len {
        return Err(PqBundleError::WrongLength(name, expected_len));
    }
    Ok(decoded)
}

fn parse_id(element: &Element, attribute: &'static str) -> Result<u32, PqBundleError> {
    element
        .attr(attribute)
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or(PqBundleError::UnexpectedAttribute(attribute))
}

/// §4.9.1.1: an unsigned type may repeat the fixed algorithm or be absent.
fn check_fixed_type(element: &Element, algorithm: &str) -> Result<(), PqBundleError> {
    if element.attr("type").is_some_and(|value| value != algorithm) {
        return Err(PqBundleError::UnexpectedAttribute("type"));
    }
    Ok(())
}

fn decode_kem_key(element: &Element, name: &'static str) -> Result<Vec<u8>, PqBundleError> {
    check_fixed_type(element, KEM_ALGORITHM)?;
    let wire = decode_element(element, name, 1 + ML_KEM_1024_PUBLIC_LEN)?;
    if wire.first() != Some(&KEM_KEY_TAG) {
        return Err(PqBundleError::InvalidKemKey);
    }
    Ok(wire)
}

/// Parse a §4.3 bundle document into the fields a verifier recomputes over.
///
/// `ML_KEM_1024_PUBLIC_LEN` is checked structurally here; whether the bytes
/// form a usable encapsulation key is a separate check, so a malformed key is
/// reported as such rather than as a signature failure.
pub(super) fn parse_bundle(document: &str) -> Result<ParsedBundle, PqBundleError> {
    let bundle: Element = document.parse().map_err(|_| PqBundleError::Malformed)?;
    if bundle.name() != "bundle" || bundle.ns() != NAMESPACE {
        return Err(PqBundleError::Malformed);
    }

    let spk_element = required_child(&bundle, "spk")?;
    let ik_element = required_child(&bundle, "ik")?;
    let kem_spk_element = required_child(&bundle, "kem-spk")?;
    let pq_ik_element = required_child(&bundle, "pq-ik")?;
    check_fixed_type(pq_ik_element, PQ_IK_ALGORITHM)?;
    let kem_spk = decode_kem_key(kem_spk_element, "kem-spk")?;

    let mut ec_prekeys = Vec::new();
    if let Some(prekeys) = bundle.get_child("prekeys", NAMESPACE) {
        for child in prekeys.children().filter(|child| child.is("pk", NAMESPACE)) {
            ec_prekeys.push((parse_id(child, "id")?, decode_ec_key(child, "pk")?));
        }
    }

    // An omitted set still contributes the empty manifest to KEM-BINDING.
    let mut kem_prekeys = Vec::new();
    if let Some(prekeys) = bundle.get_child("kem-prekeys", NAMESPACE) {
        for child in prekeys
            .children()
            .filter(|child| child.is("kem-pk", NAMESPACE))
        {
            kem_prekeys.push(KemPreKey {
                id: parse_id(child, "id")?,
                public_key: decode_kem_key(child, "kem-pk")?,
                signature: decode_attribute(child, "sig", KEM_SIG_LEN)?,
            });
        }
    }

    Ok(ParsedBundle {
        signed_prekey_id: parse_id(spk_element, "id")?,
        spk: decode_ec_key(spk_element, "spk")?,
        spks: decode_element(required_child(&bundle, "spks")?, "spks", IK_SIG_LEN)?,
        ik: decode_ec_key(ik_element, "ik")?,
        ec_prekeys,
        kem_spk_id: parse_id(kem_spk_element, "id")?,
        kem_spk,
        kem_spks: decode_element(
            required_child(&bundle, "kem-spks")?,
            "kem-spks",
            KEM_SIG_LEN,
        )?,
        kem_prekeys,
        pq_ik: decode_element(pq_ik_element, "pq-ik", PQ_IK_LEN)?,
        pq_sig: decode_element(required_child(&bundle, "pq-sig")?, "pq-sig", PQ_SIG_LEN)?,
        ik_sig: decode_element(required_child(&bundle, "ik-sig")?, "ik-sig", IK_SIG_LEN)?,
    })
}

/// Decode a base64 attribute of an expected length.
fn decode_attribute(
    element: &Element,
    attribute: &'static str,
    expected_len: usize,
) -> Result<Vec<u8>, PqBundleError> {
    let raw = element
        .attr(attribute)
        .ok_or(PqBundleError::MissingElement(attribute))?;
    let decoded = B64
        .decode(raw)
        .map_err(|_| PqBundleError::InvalidBase64(attribute))?;
    if decoded.len() != expected_len {
        return Err(PqBundleError::WrongLength(attribute, expected_len));
    }
    Ok(decoded)
}

/// The ML-KEM-1024 encapsulation key length §4.3.1 states: 1568 raw bytes,
/// 1569 with the algorithm tag.
pub(super) const ML_KEM_1024_PUBLIC_LEN: usize = 1568;

/// Verify a parsed bundle under §4.9.2, and return the `KEM-BINDING` and
/// transcript it recomputed.
///
/// Every check is separate and none is skipped on another's success: a
/// missing `<ik-sig>`, a wrong length, a bad `<kem-spks>`, a bad per-key
/// `sig`, a bad `<pq-sig>` and a bad `<ik-sig>` are each their own refusal.
/// §4.9.4: a bundle that fails any of them is refused, never downgraded to
/// classical-only.
pub(super) fn verify_bundle(parsed: &ParsedBundle) -> Result<(Vec<u8>, Vec<u8>), PqBundleError> {
    let context =
        Context::new(DefaultCrypto).map_err(|error| PqBundleError::Signal(error.to_string()))?;

    // §4.3.1: `<kem-spks>` and each `<kem-pk>` `sig` are validated first, so
    // an invalid one aborts before any session material is considered.
    let identity_key = PublicKey::decode_point(&context, &parsed.ik)
        .map_err(|error| PqBundleError::Signal(error.to_string()))?;
    identity_key
        .verify_signature(&parsed.spk, &parsed.spks)
        .map_err(|_| PqBundleError::SignatureInvalid("spks"))?;
    identity_key
        .verify_signature(&parsed.kem_spk, &parsed.kem_spks)
        .map_err(|_| PqBundleError::SignatureInvalid("kem-spks"))?;
    for row in &parsed.kem_prekeys {
        identity_key
            .verify_signature(&row.public_key, &row.signature)
            .map_err(|_| PqBundleError::SignatureInvalid("kem-pk sig"))?;
    }

    // §4.3.2: a bundle under this namespace that lacks KEM material is
    // malformed, not a classical peer, and MUST NOT fall back. `parse_bundle`
    // already refused a missing `<kem-spk>`; this refuses an unusable key.
    encapsulation_key(&parsed.kem_spk)?;
    for row in &parsed.kem_prekeys {
        encapsulation_key(&row.public_key)?;
    }

    let binding = kem_binding(
        parsed.kem_spk_id,
        &parsed.kem_spk,
        &parsed
            .kem_prekeys
            .iter()
            .map(|row| (row.id, row.public_key.clone()))
            .collect::<Vec<_>>(),
    );
    let transcript = identity_transcript(
        &parsed.ik,
        &parsed.pq_ik,
        parsed.signed_prekey_id,
        &parsed.spk,
        &binding,
    );

    // §4.9.2 step 1: both signatures over the same transcript.
    let parsed_pq_key = ParsedPublicKey::new(&ML_DSA_87, &parsed.pq_ik)
        .map_err(|_| PqBundleError::SignatureInvalid("pq-ik"))?;
    let verifier =
        PqdsaVerifier::new(&parsed_pq_key).map_err(|_| PqBundleError::SignatureInvalid("pq-ik"))?;
    verifier
        .verify_with_context(&transcript, PQ_SIGNING_CONTEXT, &parsed.pq_sig)
        .map_err(|_| PqBundleError::SignatureInvalid("pq-sig"))?;

    identity_key
        .verify_signature(&transcript, &parsed.ik_sig)
        .map_err(|_| PqBundleError::SignatureInvalid("ik-sig"))?;

    Ok((binding, transcript))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_kem::kem::Decapsulate;

    /// 32 bytes from the operating system's CSPRNG, as ML-KEM's encapsulation
    /// randomness `m`. A CSPRNG failure is unrecoverable for a test that needs
    /// real randomness, so it is reported rather than filled with zeros.
    fn fresh_randomness() -> ml_kem::B32 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the operating system CSPRNG must be readable");
        bytes.into()
    }

    fn test_bundle(identity: &PqIdentity, kem_one_time: &[(u32, DecapsulationKey1024)]) -> String {
        let context = Context::new(DefaultCrypto).unwrap();
        let signed = libsignal_protocol::generate_key_pair(&context).unwrap();
        let one_time = libsignal_protocol::generate_key_pair(&context).unwrap();
        produce_bundle(
            identity,
            7,
            &signed.public(),
            (100, &one_time.public()),
            1,
            kem_one_time,
        )
        .unwrap()
    }

    /// The §4.9.1 known-answer vector: the SHA3-512 of the identity transcript
    /// with the peer's stated inputs.
    ///
    /// This is the peer's own assertion, reproduced from
    /// `docs/proto-xep-omemo-pqxdh.md` at revision 0.0.16. Matching it is what
    /// shows this module's encoding is the peer's encoding.
    #[test]
    fn the_identity_transcript_matches_the_peers_published_vector() {
        let ik = [0x05u8]
            .into_iter()
            .chain([0x11u8; 32])
            .collect::<Vec<u8>>();
        let pq_ik = vec![0x22u8; PQ_IK_LEN];
        let spk = [0x05u8]
            .into_iter()
            .chain([0x33u8; 32])
            .collect::<Vec<u8>>();
        let binding = vec![0x44u8; 64];

        let digest = sha3_512(&[&identity_transcript(&ik, &pq_ik, 7, &spk, &binding)]);

        assert_eq!(
            hex::encode(&digest),
            "51006cbeb032541274a0222b2b2e6ef68250803ccd9f8921ffcd8a93b4be7028\
             dec4c46f0dfb1d50a3add5593871157dd0c1ce958d5aa35f320ffbdafcfd621a",
            "the §4.9.1 identity transcript must reproduce the peer's vector"
        );
    }

    /// The §4.9.1 known-answer vector for `KEM-BINDING`.
    #[test]
    fn the_kem_binding_matches_the_peers_published_vector() {
        let binding = kem_binding(
            1,
            &[0xAAu8; 4],
            &[(2, vec![0xBBu8; 3]), (3, vec![0xCCu8; 5])],
        );

        assert_eq!(
            hex::encode(&binding),
            "7f93e76279a9e5c4dffe34e20c809fb2d1ef8dafaebf26742725aa4a1eba4d0f\
             fac892689509fa655a04fb8a6d6c0beff91f757ab714b6cb8c8cd3303c8c98f2",
            "the §4.9.1 KEM-BINDING must reproduce the peer's vector"
        );
    }

    /// Read the inputs as IqGenerator publishes them, independently of
    /// parse_bundle. Nonmonotonic IDs distinguish document order from ID order.
    #[test]
    fn kem_signatures_and_binding_cover_the_tagged_xml_bytes() {
        let identity = PqIdentity::generate().unwrap();
        let first = <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let second =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(9, first), (2, second)]);
        let xml: Element = document.parse().unwrap();
        let ik = identity.identity_key_pair.public();
        let spk = xml.get_child("kem-spk", NAMESPACE).unwrap();
        let signed = B64.decode(spk.text()).unwrap();
        let signature = B64
            .decode(xml.get_child("kem-spks", NAMESPACE).unwrap().text())
            .unwrap();
        assert_eq!(spk.attr("id"), Some("1"));
        assert_eq!(signed.len(), 1569);
        assert_eq!(signed[0], 0x0A);
        ik.verify_signature(&signed, &signature).unwrap();

        let mut keys = Vec::new();
        for child in xml.get_child("kem-prekeys", NAMESPACE).unwrap().children() {
            assert!(child.is("kem-pk", NAMESPACE));
            let id = child.attr("id").unwrap().parse::<u32>().unwrap();
            let bytes = B64.decode(child.text()).unwrap();
            let signature = B64.decode(child.attr("sig").unwrap()).unwrap();
            assert_eq!(bytes.len(), 1569);
            assert_eq!(bytes[0], 0x0A);
            ik.verify_signature(&bytes, &signature).unwrap();
            keys.push((id, bytes));
        }
        assert_eq!(keys.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [9, 2]);

        // Frame the decoded fields directly per §4.9.1, without using either
        // the codec's manifest or its binding helper for the expected digest.
        let manifest = sha3_512(&[
            &9u32.to_be_bytes(),
            &1569u32.to_be_bytes(),
            &keys[0].1,
            &2u32.to_be_bytes(),
            &1569u32.to_be_bytes(),
            &keys[1].1,
        ]);
        let expected = sha3_512(&[
            b"monocles:omemo2:kem-binding:v2",
            &11u32.to_be_bytes(),
            b"ML-KEM-1024",
            &1u32.to_be_bytes(),
            &1569u32.to_be_bytes(),
            &signed,
            &64u32.to_be_bytes(),
            &manifest,
        ]);
        let parsed = parse_bundle(&document).unwrap();
        assert_eq!(parsed.kem_spk, signed);
        assert_eq!(parsed.kem_prekeys.len(), keys.len());
        for (row, (id, bytes)) in parsed.kem_prekeys.iter().zip(keys) {
            assert_eq!(row.id, id);
            assert_eq!(row.public_key, bytes);
        }
        assert_eq!(verify_bundle(&parsed).unwrap().0, expected);
    }

    /// §4.9.1: an absent `<kem-pk>` set makes `KEM-MANIFEST` 64 zero bytes
    /// rather than the digest of an empty concatenation.
    #[test]
    fn an_absent_kem_prekey_set_binds_sixty_four_zero_bytes() {
        assert_eq!(kem_manifest(&[]), vec![0u8; 64]);
        assert_ne!(kem_manifest(&[]), sha3_512(&[b""]));
    }

    /// §4.9.3's hybrid-fingerprint vector.
    #[test]
    fn the_hybrid_fingerprint_matches_the_peers_published_vector() {
        let ik = [0x05u8]
            .into_iter()
            .chain([0x11u8; 32])
            .collect::<Vec<u8>>();
        let pq_ik = vec![0x22u8; PQ_IK_LEN];

        assert_eq!(
            hex::encode(hybrid_fingerprint(&ik, &pq_ik)),
            "6b6ea370b7cbc0078f992487b235ab384a7f272b232e508a2d27da9b42f1def7\
             f2def0daffbdfd91a33065c1e383473a1eacce6e5709833d286c5e399e19c77a",
            "the §4.9.3 hybrid fingerprint must reproduce the peer's vector"
        );
    }

    #[test]
    fn classical_xml_uses_raw_keys_and_signatures_use_prefixed_keys() {
        let identity = PqIdentity::generate().unwrap();
        let context = Context::new(DefaultCrypto).unwrap();
        let signed = libsignal_protocol::generate_key_pair(&context).unwrap();
        let one_time = libsignal_protocol::generate_key_pair(&context).unwrap();
        let document = produce_bundle(
            &identity,
            42,
            &signed.public(),
            (100, &one_time.public()),
            1,
            &[],
        )
        .unwrap();
        let xml: Element = document.parse().unwrap();
        let parsed = parse_bundle(&document).unwrap();
        let (binding, transcript) = verify_bundle(&parsed).unwrap();
        let ik = identity.identity_key_pair.public().serialize().unwrap();
        let spk = signed.public().serialize().unwrap();
        let pk = one_time.public().serialize().unwrap();
        let mut legacy = document.clone();
        for (parent, name, serialized) in [
            (&xml, "spk", spk.as_slice()),
            (&xml, "ik", ik.as_slice()),
            (
                xml.get_child("prekeys", NAMESPACE).unwrap(),
                "pk",
                pk.as_slice(),
            ),
        ] {
            let encoded = parent.get_child(name, NAMESPACE).unwrap().text();
            let raw = B64.decode(&encoded).unwrap();
            assert_eq!(raw.len(), 32);
            assert_eq!(serialized, [&[0x05], raw.as_slice()].concat());
            legacy = legacy.replace(&encoded, &B64.encode(serialized));

            let invalid = document.replace(&encoded, &B64.encode([7; 33]));
            assert_eq!(
                parse_bundle(&invalid),
                Err(PqBundleError::InvalidEcKey(name))
            );
        }
        assert_eq!(parsed.ec_prekeys, [(100, pk.as_slice().to_vec())]);
        assert_eq!(parse_bundle(&legacy).unwrap(), parsed);
        identity
            .identity_key_pair
            .public()
            .verify_signature(spk.as_slice(), &parsed.spks)
            .unwrap();
        assert_eq!(
            transcript,
            identity_transcript(
                ik.as_slice(),
                &identity.pq_ik_bytes(),
                42,
                spk.as_slice(),
                &binding
            )
        );
    }

    /// A produced bundle carries every §4.3 element, in the peer's namespace,
    /// and the peer's stated lengths.
    #[test]
    fn a_produced_bundle_carries_all_seven_pq_elements_at_the_peers_lengths() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();

        let document = test_bundle(&identity, &[(200, one_time)]);
        let parsed = parse_bundle(&document).expect("a produced bundle must parse");

        assert_eq!(parsed.signed_prekey_id, 7);
        assert_eq!(parsed.kem_spk_id, 1);
        assert_eq!(parsed.spk.len(), 33, "§4.9.1: the type-prefixed SPK form");
        assert_eq!(parsed.ik.len(), 33, "§4.9.1: the type-prefixed IK form");
        assert_eq!(parsed.pq_ik.len(), PQ_IK_LEN, "§4.9.1: 2592-byte ML-DSA-87");
        assert_eq!(
            parsed.pq_sig.len(),
            PQ_SIG_LEN,
            "§4.9.1: 4627-byte signature"
        );
        assert_eq!(parsed.ik_sig.len(), IK_SIG_LEN, "§4.3.1: 64-byte XEdDSA");
        assert_eq!(parsed.kem_spks.len(), KEM_SIG_LEN);
        assert_eq!(
            parsed.kem_spk.len(),
            1 + ML_KEM_1024_PUBLIC_LEN,
            "§4.3.1: 0x0A tag and 1568 bytes of key material"
        );
        assert_eq!(parsed.kem_prekeys.len(), 1);
        assert_eq!(parsed.kem_prekeys[0].id, 200);
        assert_eq!(
            parsed.kem_prekeys[0].public_key.len(),
            1 + ML_KEM_1024_PUBLIC_LEN
        );

        // §4.3.2: unknown additional children are ignored, so a document that
        // gained a future element still parses to the same fields.
        let with_unknown = document.replace(
            "</bundle>",
            "<future-element xmlns='urn:monocles:omemo-pq:1'>ignored</future-element></bundle>",
        );
        assert_eq!(
            parse_bundle(&with_unknown).unwrap(),
            parsed,
            "an unknown child must not change what a verifier recomputes over"
        );
    }

    /// Production and consumption, shown separately: what this module writes
    /// verifies under the peer's §4.9.2 rules, recomputing the same
    /// `KEM-BINDING` and transcript.
    #[test]
    fn a_produced_bundle_verifies_under_the_peers_receiver_rules() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();

        let document = test_bundle(&identity, &[(2, one_time)]);
        let parsed = parse_bundle(&document).unwrap();

        let (binding, transcript) =
            verify_bundle(&parsed).expect("a produced bundle must verify under §4.9.2");

        assert_eq!(binding.len(), 64, "§4.9.1: KEM-BINDING is a 64-byte digest");
        assert_eq!(
            transcript,
            identity_transcript(
                &parsed.ik,
                &parsed.pq_ik,
                parsed.signed_prekey_id,
                &parsed.spk,
                &binding
            ),
            "the verifier must recompute the transcript from the fetched bundle"
        );
    }

    /// §4.9.1: one signature commits to the whole published KEM set, so
    /// substituting the last-resort key or any one-time key fails both
    /// signature checks.
    #[test]
    fn substituting_any_kem_key_fails_both_signature_checks() {
        let identity = PqIdentity::generate().unwrap();
        let first = <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let second =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let replacement =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();

        let document = test_bundle(&identity, &[(2, first), (3, second)]);
        let parsed = parse_bundle(&document).unwrap();
        verify_bundle(&parsed).expect("the unmodified bundle must verify");

        // Substitute the last-resort key, keeping its own signature valid.
        let mut substituted = parsed.clone();
        substituted.kem_spk = serialize_kem_public(&replacement);
        substituted.kem_spks = identity
            .sign_classical(&substituted.kem_spk)
            .expect("the substituted key's own signature is well-formed");
        assert_eq!(
            verify_bundle(&substituted),
            Err(PqBundleError::SignatureInvalid("pq-sig")),
            "a substituted last-resort KEM key must fail the transcript checks"
        );

        // Substitute one one-time key, keeping its own signature valid.
        let mut substituted = parsed.clone();
        substituted.kem_prekeys[1].public_key = serialize_kem_public(&replacement);
        substituted.kem_prekeys[1].signature = identity
            .sign_classical(&substituted.kem_prekeys[1].public_key)
            .expect("the substituted key's own signature is well-formed");
        assert_eq!(
            verify_bundle(&substituted),
            Err(PqBundleError::SignatureInvalid("pq-sig")),
            "a substituted one-time KEM key must fail the transcript checks"
        );
    }

    /// §4.9.1.1: attaching a `<pq-ik>` to a device's genuine classical
    /// material requires that device's classical private key. Without
    /// `<ik-sig>` the planted key would verify; with it, it cannot.
    #[test]
    fn a_planted_post_quantum_identity_is_refused_by_the_classical_signature() {
        let victim = PqIdentity::generate().unwrap();
        let attacker = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();

        let document = test_bundle(&victim, &[(2, one_time)]);
        let parsed = parse_bundle(&document).unwrap();
        let (binding, _) = verify_bundle(&parsed).unwrap();

        // The attacker keeps every genuine classical field and every genuine
        // per-key signature, and swaps only the post-quantum identity and its
        // own signature over the recomputed transcript.
        let mut planted = parsed.clone();
        planted.pq_ik = attacker.pq_ik_bytes();
        let transcript = identity_transcript(
            &planted.ik,
            &planted.pq_ik,
            planted.signed_prekey_id,
            &planted.spk,
            &binding,
        );
        planted.pq_sig = attacker
            .sign_post_quantum(&transcript)
            .expect("the attacker can sign with its own post-quantum key");

        assert_eq!(
            verify_bundle(&planted),
            Err(PqBundleError::SignatureInvalid("ik-sig")),
            "the classical signature must refuse a planted post-quantum identity"
        );
    }

    /// §4.9.1.1 fixes the algorithm even when the unsigned `type` is omitted.
    #[test]
    fn only_the_fixed_type_is_accepted_for_each_pq_key_kind() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);

        let without = document.replace(" type='ML-DSA-87'", "");
        assert_ne!(without, document);
        let parsed = parse_bundle(&without).unwrap();
        verify_bundle(&parsed).unwrap();
        for (name, fixed, other) in [
            ("pq-ik", "ML-DSA-87", "ML-DSA-44"),
            ("kem-spk", "ML-KEM-1024", "ML-KEM-768"),
            ("kem-pk", "ML-KEM-1024", "ML-KEM-768"),
        ] {
            let next = if name == "pq-ik" { ">" } else { " " };
            let typed = |algorithm: &str| {
                without.replacen(
                    &format!("<{name}{next}"),
                    &format!("<{name} type='{algorithm}'{next}"),
                    1,
                )
            };
            let matching = typed(fixed);
            assert_ne!(matching, without);
            assert_eq!(parse_bundle(&matching).unwrap(), parsed);
            assert_eq!(
                parse_bundle(&typed(other)),
                Err(PqBundleError::UnexpectedAttribute("type")),
                "unexpected algorithm for <{name}>"
            );
        }
    }

    #[test]
    fn both_kem_key_kinds_require_the_binary_tag_and_full_payload() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);
        let parsed = parse_bundle(&document).unwrap();
        for (name, key) in [
            ("kem-spk", &parsed.kem_spk),
            ("kem-pk", &parsed.kem_prekeys[0].public_key),
        ] {
            let encoded = B64.encode(key);
            let mut wrong_tag = key.clone();
            wrong_tag[0] = 0;
            assert_eq!(
                parse_bundle(&document.replace(&encoded, &B64.encode(wrong_tag))),
                Err(PqBundleError::InvalidKemKey)
            );
            assert_eq!(
                parse_bundle(&document.replace(&encoded, &B64.encode(&key[1..]))),
                Err(PqBundleError::WrongLength(name, 1569))
            );
        }
    }

    #[test]
    fn exhausted_kem_prekeys_leave_a_signed_last_resort_bundle() {
        let identity = PqIdentity::generate().unwrap();
        let document = test_bundle(&identity, &[]);
        let xml: Element = document.parse().unwrap();
        assert!(xml.get_child("kem-prekeys", NAMESPACE).is_none());
        let mut parsed = parse_bundle(&document).unwrap();
        assert!(parsed.kem_prekeys.is_empty());
        let (binding, _) = verify_bundle(&parsed).unwrap();
        assert_eq!(binding, kem_binding(1, &parsed.kem_spk, &[]));
        let empty = document.replace("</bundle>", "<kem-prekeys/></bundle>");
        assert_ne!(empty, document);
        assert_eq!(parse_bundle(&empty).unwrap(), parsed);

        for name in ["kem-spk", "kem-spks"] {
            assert_eq!(
                parse_bundle(&strip_element(&document, name)),
                Err(PqBundleError::MissingElement(name))
            );
        }
        flip_one_bit(&mut parsed.kem_spks);
        assert_eq!(
            verify_bundle(&parsed),
            Err(PqBundleError::SignatureInvalid("kem-spks"))
        );
    }

    #[test]
    fn removing_published_kem_prekeys_invalidates_the_signed_transcript() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);
        let stripped = strip_element(&document, "kem-prekeys");
        let parsed = parse_bundle(&stripped).unwrap();
        assert_eq!(
            verify_bundle(&parsed),
            Err(PqBundleError::SignatureInvalid("pq-sig"))
        );
    }

    /// §4.3.2 and §4.9.4: a bundle under this namespace that lacks KEM
    /// material or a hybrid identity is malformed, not a classical peer, and
    /// MUST NOT fall back to classical-only session initiation.
    #[test]
    fn a_bundle_missing_kem_material_or_hybrid_identity_is_refused_not_downgraded() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);

        for (element, expected) in [
            ("kem-spk", PqBundleError::MissingElement("kem-spk")),
            ("kem-spks", PqBundleError::MissingElement("kem-spks")),
            ("pq-ik", PqBundleError::MissingElement("pq-ik")),
            ("pq-sig", PqBundleError::MissingElement("pq-sig")),
            ("ik-sig", PqBundleError::MissingElement("ik-sig")),
        ] {
            let stripped = strip_element(&document, element);
            assert_eq!(
                parse_bundle(&stripped),
                Err(expected),
                "a bundle without <{element}> must be refused, never treated as classical"
            );
        }

        // §4.9.4: a wrong length is refused too, before any verification.
        let truncated = document.replace(
            &B64.encode(identity.pq_ik_bytes()),
            &B64.encode([0u8; PQ_IK_LEN - 1]),
        );
        assert_eq!(
            parse_bundle(&truncated),
            Err(PqBundleError::WrongLength("pq-ik", PQ_IK_LEN))
        );
    }

    /// A tampered signature is refused by its own check, and the refusal names
    /// the element that failed.
    #[test]
    fn each_tampered_signature_is_refused_by_its_own_check() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);
        let parsed = parse_bundle(&document).unwrap();
        verify_bundle(&parsed).expect("the unmodified bundle must verify");

        for (field, expected) in [
            ("spks", PqBundleError::SignatureInvalid("spks")),
            ("kem_spks", PqBundleError::SignatureInvalid("kem-spks")),
            ("pq_sig", PqBundleError::SignatureInvalid("pq-sig")),
            ("ik_sig", PqBundleError::SignatureInvalid("ik-sig")),
        ] {
            let mut tampered = parsed.clone();
            flip_one_bit(match field {
                "spks" => &mut tampered.spks,
                "kem_spks" => &mut tampered.kem_spks,
                "pq_sig" => &mut tampered.pq_sig,
                _ => &mut tampered.ik_sig,
            });
            assert_eq!(
                verify_bundle(&tampered),
                Err(expected),
                "a tampered {field} must be refused by its own check"
            );
        }

        let mut tampered = parsed.clone();
        flip_one_bit(&mut tampered.kem_prekeys[0].signature);
        assert_eq!(
            verify_bundle(&tampered),
            Err(PqBundleError::SignatureInvalid("kem-pk sig")),
            "a tampered per-key signature must be refused"
        );
    }

    /// §4.9.2 step 1: both signatures cover the *same* transcript, so
    /// presenting one signature under the other's context or key fails.
    #[test]
    fn the_two_signatures_are_not_interchangeable() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        let document = test_bundle(&identity, &[(2, one_time)]);
        let parsed = parse_bundle(&document).unwrap();
        verify_bundle(&parsed).expect("the unmodified bundle must verify");

        // A `<pq-sig>` produced under a different FIPS 204 context must not
        // verify, even though it is a valid signature by the right key.
        let mut wrong_context = parsed.clone();
        let (_, transcript) = verify_bundle(&parsed).unwrap();
        let mut signature = vec![0u8; PQ_SIG_LEN];
        let written = identity
            .pq_key_pair
            .sign_with_context(&transcript, b"monocles:omemo2:pqid:v0", &mut signature)
            .expect("signing under another context succeeds");
        signature.truncate(written);
        wrong_context.pq_sig = signature;
        assert_eq!(
            verify_bundle(&wrong_context),
            Err(PqBundleError::SignatureInvalid("pq-sig")),
            "a signature under another FIPS 204 context must be refused"
        );

        // An `<ik-sig>` from a different classical identity must not verify.
        let other = PqIdentity::generate().unwrap();
        let mut wrong_key = parsed.clone();
        wrong_key.ik_sig = other
            .sign_classical(&transcript)
            .expect("another identity can sign the same bytes");
        assert_eq!(
            verify_bundle(&wrong_key),
            Err(PqBundleError::SignatureInvalid("ik-sig")),
            "a signature by another classical identity must be refused"
        );
    }

    /// The KEM material is real ML-KEM-1024: an encapsulation against a
    /// bundle's key decapsulates to the same shared secret only for the holder
    /// of that key's private half.
    #[test]
    fn the_published_kem_key_encapsulates_to_the_holders_shared_secret() {
        let identity = PqIdentity::generate().unwrap();
        let one_time =
            <DecapsulationKey1024 as Generate>::try_generate_from_rng(&mut SysRng).unwrap();
        // The producer takes the key by value; the round trip below still
        // needs the private half to decapsulate against.
        let document = test_bundle(&identity, &[(2, one_time.clone())]);
        let parsed = parse_bundle(&document).unwrap();

        // The consumer reads the key out of the document, not out of the
        // producer's state.
        //
        // `encapsulate_with_rng` needs an infallible `CryptoRng`, which
        // `getrandom`'s `SysRng` is not; `encapsulate_deterministic` is the
        // same operation `encapsulate_with_rng` performs once its 32 bytes of
        // randomness are drawn, so the randomness is drawn here from the
        // operating system's CSPRNG and the encapsulation is deterministic
        // from it. This is a test of the round trip, not a session handshake.
        let published = encapsulation_key(&parsed.kem_spk)
            .expect("the published KEM key must be a usable encapsulation key");
        let (ciphertext, encapsulated) = published.encapsulate_deterministic(&fresh_randomness());
        let decapsulated = identity.kem_signed_prekey.decapsulate(&ciphertext);
        assert_eq!(
            encapsulated.as_slice(),
            decapsulated.as_slice(),
            "only the holder of the KEM private key recovers the shared secret"
        );

        // A one-time key behaves the same way through the bundle's own entry.
        let one_time_published = encapsulation_key(&parsed.kem_prekeys[0].public_key).unwrap();
        let (ciphertext, encapsulated) =
            one_time_published.encapsulate_deterministic(&fresh_randomness());
        assert_eq!(
            encapsulated.as_slice(),
            one_time.decapsulate(&ciphertext).as_slice()
        );
    }

    /// The whole module is unreachable from a production build, and the
    /// classical profile is unchanged by its presence.
    #[test]
    fn the_bundle_half_is_test_only_and_leaves_the_classical_profile_alone() {
        // Read the constant through a `let` so the assertion is not a
        // constant expression: the point is to check the value the shipped
        // build carries, not to restate a literal.
        let offers_post_quantum = crate::channels::xmpp::omemo::pq::OFFERS_POST_QUANTUM;
        assert!(
            !offers_post_quantum,
            "the shipped stack must still offer no post-quantum session"
        );
        assert!(
            !crate::channels::xmpp::omemo::pq::advertises_namespace(NAMESPACE),
            "production must advertise no bundle in this namespace"
        );
        assert_eq!(
            crate::channels::xmpp::omemo::pq::route_encrypted_namespace(NAMESPACE),
            crate::channels::xmpp::omemo::pq::EncryptedRoute::Unsupported,
            "an inbound container in this namespace must still be refused"
        );
        assert_ne!(NAMESPACE, crate::channels::xmpp::omemo::pq::WIRE_NAMESPACE);
    }

    /// Remove the first `<name ...>...</name>` element from a document.
    fn strip_element(document: &str, name: &str) -> String {
        let open = document
            .find(&format!("<{name}"))
            .unwrap_or_else(|| panic!("the fixture must contain <{name}>"));
        let close = document
            .find(&format!("</{name}>"))
            .unwrap_or_else(|| panic!("the fixture must close <{name}>"))
            + format!("</{name}>").len();
        let mut stripped = String::with_capacity(document.len());
        stripped.push_str(&document[..open]);
        stripped.push_str(&document[close..]);
        stripped
    }

    /// Flip the lowest bit of the first byte, leaving the length unchanged.
    fn flip_one_bit(bytes: &mut [u8]) {
        if let Some(first) = bytes.first_mut() {
            *first ^= 1;
        }
    }
}
