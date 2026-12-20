# OMEMO post-quantum extension: compatibility and test plan

**Tracker:** [#1154](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1154)
(continue introducing PQE into the project), continued by
[#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240).

**Status as of 2026-12-13:** this work documents and tests the classical
baseline. It neither proposes nor implements a protocol change. Gates G2 and G7
(a real second implementation) remain open and block implementation.

**Status as of 2026-12-19 (#1240):** monocles chat is a candidate interop
peer. Its profile needs capabilities missing from the vendored session library.
G4 is discharged in code. G1, G2, G3, G5, G6 and G7 are **not** discharged and
no PQ wire code was written. See [Gate status](#gate-status-2026-12-19) and
[Why the extension is still not implemented](#why-the-extension-is-still-not-implemented).

**Status as of 2026-12-19, second #1240 pass:** the four gates that need a
*written design* now have one — G1, G3, G5 and G6 are written up in
[Extension design](#extension-design-g1-g3-g5-g6), against the peer's
specification as it stands at revision 0.0.16. That is the artefact each of
those gates asks for, so each moves from "not written" to **design written,
decision open**: the namespace choice (G1) and the hybrid-identity decision (G6)
are maintainer calls. G2 and G7 still need a compatible session stack and
evidence from a real peer. See
[Session stack requirements](#session-stack-requirements).
No PQ wire code was written. The one code change in this pass closes a review
finding against the G4 slice: a set-but-unparseable `LUNARWING_OMEMO_KEX_POLICY`
is now reported once at construction instead of defaulting silently.

**Status as of 2026-12-20, third #1240 pass:** **no gate moved.** This pass is a
verification and correction pass, not an implementation pass, and it is worth
being blunt about why: the work item asks for G1–G7 to be discharged and the
versioned extension implemented, and **that is not possible in this tree.** G2
and G7 are blocked by the vendored session library, which has no KEM, no
post-quantum ratchet and no way to carry PQ material into a session. G1 and G6
need maintainer decisions that no agent should take. G3 and G5 are design-written
but untestable while G2 and G7 are blocked. So the honest outcome of this pass is
a sharper record, not new wire code.

What this pass did do, all against the peer's specification re-read at revision
0.0.16 (commit `f2bfba88d`, fetched and checked in this pass — it is still the
current revision):

- **Re-verified every claim in the plan against the peer's specification and its
  fork.** The §1.2 legacy-v0.3 incompatibility, §4.9.4 mandatory hybrid identity,
  §7.1 API mapping, §7.5 `pq_kem_binding` sharing advice, §7.6 retained-key
  purge and the §11 diagnostic disco features all hold as written.
- **Reproduced all three G7 known-answer vectors byte-exactly** from this plan's
  own prose, independently of the peer's specification and fork, via a committed
  script ([`ic/scripts/verify-omemo-pq-transcripts.py`](../../ic/scripts/verify-omemo-pq-transcripts.py)).
  Mutation testing then established which conventions those vectors actually
  pin: they do **not** pin the `(JID, rid, DIGEST)` sort order, resource
  stripping or KEM-MANIFEST document order, so they are not sufficient as an
  interop oracle on their own. See
  [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on). This validates the
  transcription; it does not discharge the gate.
- **Recorded the peer's payload layer (§5.4, §5.5), which the written designs did
  not cover** and which is a second, independent wire incompatibility. See
  [Scope of the peer's profile](#scope-of-the-peers-profile-and-what-the-designs-below-do-not-cover).
- **Corrected the scope of "the building block exists".** `ml-kem` 0.3.8 is one
  of five primitives a compatible stack needs and the only one present; ML-DSA-87
  and KMAC256 are absent from the tree entirely. See
  [What a LunarWing stack would have to add](#what-a-lunarwing-stack-would-have-to-add).
- **Recorded two requirements the designs omitted**: the peer's §7.7 MUST to
  serialise session access per account, and the 0.0.16 heal and members-only
  receiver rules. See [G5](#g5-migration-of-existing-sessions-and-persisted-state).
- **Corrected the `DeviceId` widening claim** against the fork's own source.

No PQ wire code was written and no gate moved to Discharged. The shipped path is
unchanged and remains classical at every layer.

**Purpose.** The cryptographic algorithm inventory
([`../security/crypto-inventory.md`](../security/crypto-inventory.md)) names two
remaining post-quantum directions after the SSH, outbound-TLS and PostgreSQL
work landed: the upstream NetBird replacement check and OMEMO interoperability.
This plan takes the OMEMO one. It records what the shipped OMEMO path actually
negotiates, why a local ML-KEM addition is out of scope, and the gates an
interoperable extension would have to clear before any code is written.

**Authority.** This plan is not a specification of current behaviour. The
inventory is the source of truth for what each key-establishment path negotiates
today; [`../research/post-quantum-cryptography.md`](../research/post-quantum-cryptography.md)
is the research brief it was derived from. Where this plan and the inventory
disagree, the inventory wins and this file is wrong.

## What the shipped path actually negotiates

`ic/src/channels/xmpp/omemo/mod.rs` declares `store` (persisted Signal
sessions) and `pq` (a static algorithm profile). The standalone `x3dh.rs` and
`ratchet.rs` are **not compiled**. Row 8 of the inventory describes the
libsignal-protocol-c path over the **legacy** `eu.siacs.conversations.axolotl`
namespace (`xmpp_parsers::legacy_omemo`, XEP-0384 experimental 0.3.0), not
`urn:xmpp:omemo:2`. C source references below are relative to
`ic/vendor/libsignal-protocol-sys/libsignal-protocol-c/src/`.

| Layer | Primitive | Source evidence |
|---|---|---|
| Session agreement | X3DH over Curve25519 | `ratchet.c:1010–1055` calls `curve_calculate_agreement` for the initial agreements |
| Double Ratchet | Sending advances the symmetric chain. Receiving reuses a known chain; a new peer ratchet key triggers a Curve25519 DH step. | `session_cipher.c:145,226–231,573–605`; `ratchet.c:318` |
| Key derivation | HKDF-SHA256 for root and message keys; HMAC-SHA256 for symmetric chain advancement | `ratchet.c:118–136,163–195,228–239,300–332`; `hkdf.c` |
| Signal v3 encryption | AES-256-CBC with PKCS#7 padding, 32-byte cipher key | `session_cipher.c:804` selects `SG_CIPHER_AES_CBC_PKCS5`; `store.rs:159` installs `DefaultCrypto`, which uses `Pkcs7` in `ic/vendor/libsignal-protocol/src/crypto/native.rs:102–109` |
| Signal v3 authentication | HMAC-SHA256 over the sender and receiver identity keys followed by the serialized Signal message; 32-byte MAC key, first **8 bytes** of the MAC transmitted | `signal_protocol_types.h:84–85`; `protocol.c:10,455–507` |
| Signed prekey | 64-byte Curvesig signature over the serialized signed prekey public key, not the entire bundle | `key_helper.c:225–237` signs and `session_builder.c:231–247` verifies via `curve.c:550,573` (`curve25519_verify` / `curve25519_sign` in `curve25519/ed25519/additions/curve_sigs.c`) |
| Payload | AES-128-GCM with the header IV as nonce and empty AAD; each recipient's Signal message carries the payload key and tag | `omemo/mod.rs::encrypt` / `::decrypt` |

The path is classical at every layer. Adding a KEM to key establishment would
still leave signed-prekey authentication classical. A PQ signature requires
a separate design decision.

Two further properties constrain any future design and are not specific to PQ:

- Both payload calls pass empty AAD (`b""`), so the GCM tag does not bind
  the outer sender device ID or recipient list to the body. The 12-byte IV
  **is the GCM nonce**: changing it invalidates the tag even with empty AAD.
- Persisted ratchet, identity and prekey state lives under
  `XmppConfig::omemo_store_dir` in files written by `store.rs`; the ratchet state
  that `ratchet.rs` would serialise is not among them, because that module is
  not compiled.

## Why this is not a local change

`docs/research/post-quantum-cryptography.md` is explicit: adding ML-KEM to the
local X3DH or ratchet outputs "would produce a new incompatible protocol, not PQ
OMEMO". XEP-0384 has no PQ slot in either the 0.3.0 legacy namespace the daemon
speaks or in 0.9.1. A unilateral ML-KEM addition would:

1. change the bundle format a peer must parse and publish,
2. change the session-establishment transcript both peers derive,
3. change the per-message wire format or the key schedule feeding it,
4. and silently break every existing OMEMO client, because nothing in the
   legacy namespace signals an extension.

That is a protocol fork, which this plan rules out. `ml-kem` 0.3.8 is already
vendored under `ic/vendor/ml-kem/` (pulled in by `russh` 0.65.4), so the
building block exists; the reason not to use it here is interoperability, not
availability.

## Gates before implementation

An extension may only be proposed once every gate below is satisfiable. Each
gate names the artefact that would discharge it.

| # | Gate | Discharged by |
|---|---|---|
| G1 | A versioned extension namespace distinct from `eu.siacs.conversations.axolotl` | A written namespace and element format, reviewed before code |
| G2 | A bundle format that carries PQ material alongside the classical fields, with a peer that parses it | Interop participant running a real client, not a LunarWing-to-LunarWing loopback |
| G3 | Capability discovery, so a peer can tell whether an extension is supported | An explicit disco/PEP signal, with the downgrade rule written down |
| G4 | A documented downgrade rule that never silently reinterprets a failed PQ negotiation as success | Policy wording matching the inventory's existing three-valued scale |
| G5 | Migration behaviour for existing sessions and persisted state | A stated upgrade path for sessions established before the extension |
| G6 | PQ authentication treated separately from PQ establishment | A design that says what happens to the Curvesig signature on the signed prekey |
| G7 | A test plan with a real second implementation | Named interop peers and the exact transcript both sides must agree on |

G2 and G7 require a session with an independent peer. A loopback test between
two LunarWing stores proves only self-consistency.

## Gate status (2026-12-19)

Two possible peers have been identified:

| Peer | Namespace | Spec | Status |
|---|---|---|---|
| [monocles chat](https://codeberg.org/monocles/monocles_chat) | `urn:monocles:omemo-pq:1` | [proto-XEP 0.0.16 at `f2bfba88d`][monocles-spec] | Ships on Android; Linux/macOS/Windows desktop buildable from source. The reference clients use the [`monocles/pq-omemo-2`](https://codeberg.org/monocles/pq-omemo-2) fork of libsignal. |
| [ResonChat](https://github.com/resonchat-org/resonchat) | not published | no public wire specification | Developer preview, debug-keystore signed, explicitly unaudited. |

| # | Gate | Status | Discharged by / blocked by |
|---|---|---|---|
| G1 | Versioned namespace distinct from `eu.siacs.conversations.axolotl` | **Design written, decision open** | Written in [G1](#g1-versioned-namespace). The namespace decision itself is a maintainer call: adopting `urn:monocles:omemo-pq:1` means adopting a third-party client's namespace and its churn. |
| G2 | Bundle format with PQ material, plus a peer that parses it | **Open, blocked** | A peer exists, and its bundle format is now written down in [G2](#g2-bundle-format-what-a-peer-would-have-to-parse) — but LunarWing can neither produce nor parse it with what it vendors. See [Why the extension is still not implemented](#why-the-extension-is-still-not-implemented). |
| G3 | Capability discovery with the downgrade rule written down | **Design written** | Written in [G3](#g3-capability-discovery-and-the-downgrade-rule). The classification half is code (G4); discovery itself is not implemented because there is no stack to discover. |
| G4 | Downgrade rule never silently reinterprets a failed PQ negotiation as success | **Discharged** | `ic/src/channels/xmpp/omemo/pq.rs`: [`OmemoKexPolicy`], [`OmemoKexVerdict`], [`classify_omemo_kex`], [`OmemoManager::enforce_kex_policy`], on the inventory's own `hybrid-first` / `hybrid-required` / `classical-only` scale. |
| G5 | Migration behaviour for existing sessions and persisted state | **Design written** | Written in [G5](#g5-migration-of-existing-sessions-and-persisted-state), against the peer's §1.2 stack-separation rules and §7.6 retained-key purge. |
| G6 | PQ authentication treated separately from PQ establishment | **Design written, decision open** | Written in [G6](#g6-post-quantum-authentication-is-a-separate-decision). The peer made a hybrid identity mandatory; whether LunarWing follows is a maintainer decision, and it is larger than this plan originally assumed. |
| G7 | Test plan with a real second implementation | **Open, blocked** | Named peer: monocles chat. The transcript bytes both sides must agree on are now written down in [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on), with the peer's own known-answer vectors — but LunarWing cannot produce one. See below. |

A gate marked **design written** has the artefact its row in
[Gates before implementation](#gates-before-implementation) asks for. It is not
discharged: G1 and G6 also need a maintainer decision, and none of G1, G3, G5 or
G6 can be *tested* while G2 and G7 are blocked. No gate moved to Discharged in
this pass, and no PQ wire code exists.

**Re-verified 2026-12-20.** The table above was re-checked against the peer's
specification re-read at revision 0.0.16 and against its fork's source; every
status in it stands, and no gate moved. Two cells gained evidence and one
gained a correction rather than a status change:

- **G2** — the bundle format is written down, and this pass added the payload
  layer the format depends on, which the written designs had not covered. The
  gate stays **Open, blocked**: LunarWing can neither produce nor parse either
  layer with what it vendors, and two of the primitives a parser would need
  (ML-DSA-87, KMAC256) are absent from the tree. See
  [Scope of the peer's profile](#scope-of-the-peers-profile-and-what-the-designs-below-do-not-cover).
- **G5** — the design now also records the peer's §7.7 MUST to serialise session
  access per account, and the 0.0.16 heal and members-only receiver rules. The
  gate stays **Design written**: these are requirements a future stack inherits,
  not defects in the shipped path.
- **G7** — the three known-answer vectors now reproduce byte-exactly from this
  plan's prose. That confirms the transcripts are written unambiguously; it is
  not interoperability evidence, and the gate stays **Open, blocked**.

### Why the extension is still not implemented

G2 and G7 are blocked by the session library, not by the absence of a peer.

LunarWing's session establishment is `libsignal-protocol` **0.1.0** (an
`libsignal-protocol-rs` binding over `libsignal-protocol-c`), vendored at
`ic/vendor/libsignal-protocol/` and `ic/vendor/libsignal-protocol-sys/`. A
search of both trees for `pqxdh`, `ml-kem`/`mlkem`, `kyber`, `ml-dsa`/`mldsa`
and `spqr` returns nothing: the library has no KEM, no post-quantum ratchet and
no way to carry PQ material into a session.

The reference clients use the monocles fork based on libsignal >= 0.94.1
(§7.1). Its implementation choices include:

- `libsignal-protocol::pqid` — ML-DSA-87 identity keys and signatures
  (`PqIdentityKey`, `PqIdentityKeyPair`, `PqSignature`);
- `PreKeyBundle::with_pq_identity` and `pq_bundle_transcript` /
  `pq_bundle_verify` in `state::bundle`, binding the post-quantum identity to
  the classical identity key and signed prekey, with `pq_kem_binding` alongside;
- `pqauth::pq_kex_auth_transcript` and `pq_kex_auth_verify` for the handshake;
- an ML-DSA-87 verification in `process_prekey_bundle` that aborts session
  establishment when it fails;
- a `DeviceId` widened past Signal's 1..=127 for XMPP OMEMO device ids.

The `DeviceId` widening is stated loosely above and the fork's own source is more
precise, so the precise form is recorded here rather than left as a paraphrase:
`rust/core/src/address.rs` keeps `MAX_VALID_DEVICE_ID = u32::MAX` and accepts
the whole non-zero `u32` range, because XEP-0384 device ids are 32-bit unsigned
integers and Java's signed `int` caps them at 2^31-1. Its doc comment separately
describes the type as "extended from Signal's 1–127 range to 1–2^24", which
disagrees with its own constant; the constant is the operative one. The fork
states there is no wire-format impact, because the only paths that serialise a
`DeviceId` as a byte (sealed sender, `ws/messages`) operate on Signal
service-ID addresses, and XMPP JID names fail
`ServiceId::parse_from_service_id_string` before that point.

This is a fork implementation detail, not a profile requirement: §11 point 3
specifies capabilities rather than library versions, and the spec itself does not
name a device-id range. It matters only as a data point for anyone porting the
fork's assumptions — a LunarWing implementation must accept 32-bit OMEMO device
ids regardless of which stack it uses, and must not inherit a 127 cap from an
upstream Signal assumption.

The profile specifies capabilities independently of library versions (§11,
point 3). These include FIPS 203 ML-KEM-1024 with key tag `0x0A` (incompatible
with Round-3 Kyber-1024), SPQR, the specified transcript versions and mandatory
hybrid identity. LunarWing would need a separate OMEMO2-derived SCE stack for
that profile alongside its legacy stack. The fork is one implementation option;
an independent stack meeting the same requirements is another.

A LunarWing-to-LunarWing loopback would not discharge G7 even if the library
supported it: the gate names a real second implementation for exactly this
reason.

### Session stack requirements

The [peer's §5.3][monocles-spec] recommends libsignal. An independent
implementation **must** reproduce the peer's PQXDH parameters exactly, including
the KDF hash, HKDF `info` label, salt, curve and transcript encoding. The
bundle XML alone does not specify these. The vendored `ml-kem` crate supplies
one primitive; it cannot establish a compatible session on its own.

Section 7.5 describes how the reference clients share `pq_kem_binding` between
the application and session builder. Implementations that cannot share code
**should** check the §4.9.1 vector in both places. This advice concerns the
KEM binding; it does not require the monocles fork or a single implementation
of every digest.

## Extension design (G1, G3, G5, G6)

The four gates that ask for a *written design* are written here. Source of
truth for the wire details is the peer's
[proto-XEP `docs/proto-xep-omemo-pqxdh.md`][monocles-spec]
at **revision 0.0.16** (2026-12-06), commit `f2bfba88d`. Section
numbers below (§4.3, §4.9.1 …) refer to that document. Anything quoted from it
is the peer's text, not a LunarWing decision.

[monocles-spec]: https://codeberg.org/monocles/monocles_chat/src/commit/f2bfba88dbf229b6d65f490d9aba8c7a41efe590/docs/proto-xep-omemo-pqxdh.md

A caution that shapes every section: the peer's own revision history records a
**wire change** at 0.0.13 and breaks compatibility between its own releases
(the client changelog cites 0.0.14 against a document that now reads 0.0.16).
This profile is a moving target with a single implementer. Every design below is
therefore pinned to revision 0.0.16 and must be re-read before any of it is
implemented.

### Scope of the peer's profile, and what the designs below do not cover

The peer's profile is wire-incompatible with classical XEP-0384 v0.9 at **two**
layers, not one: the handshake (mandatory PQXDH) *and* the payload layer (§5.4,
§5.5). The four designs written below cover the handshake, the bundle, discovery
and migration. They do **not** cover the payload layer, which no gate asked
about when this plan was written and which is a second, independent
incompatibility. A reader who takes "the design is written" to mean "the stack is
specified" would be wrong by exactly this much:

| Layer | Peer 0.0.16 | LunarWing shipped | Status here |
|---|---|---|---|
| Bundle | OMEMO2 elements plus six PQ children, own namespace (§4.3) | legacy v0.3 bundle | [G2](#g2-bundle-format-what-a-peer-would-have-to-parse) |
| Handshake | PQXDH with ML-KEM-1024, hybrid identity, `<pq-auth>` (§4.4, §4.9) | Curve25519 X3DH, Curvesig on the signed prekey | [G6](#g6-post-quantum-authentication-is-a-separate-decision), [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on) |
| Payload | AES-256-GCM, KMAC256-derived key and IV, context-bound AAD, published key commitment (§5.4, §5.5) | AES-128-GCM, HKDF-derived key, header IV as nonce, **empty AAD** | **not designed** |

The payload half of the peer's profile, stated so it is not discovered later:

- **Key derivation (§5.4).** The message key `MK` is the **KMAC256 key**, not an
  HKDF input. `derived = KMAC256(key = MK, data = Binding, L = 352 bits,
  S = "monocles:omemo2:payload:v3")`; `derived[0..31]` is the AES-256 key and
  `derived[32..43]` the 12-byte IV.
- **Context binding (§5.4.2).** `Binding = "OMEMO2" || 0x00 || SENDER_BARE_JID
  || 0x00 || RECIPIENT_BARE_JID || 0x00 || u32_be(SOURCE_DEVICE_ID)` is supplied
  as **both** the KMAC message and the GCM **AAD**. The receiver MUST recompute it
  from the verified from/to JIDs and the observed `sid`, and decryption MUST fail
  on an invalid tag.
- **Key commitment (§5.5).** AES-256-GCM is not a committing AEAD, so a
  malicious but authenticated sender could wrap different message keys to
  different recipient devices and craft one `<payload>` that each opens to
  different content (sender equivocation, the "invisible salamander"). The
  sender MUST publish one shared `Commit = KMAC256(key = MK, data = Binding,
  L = 512 bits, S = "monocles:omemo2:key-commitment:v3")` for all recipients.

Two consequences for LunarWing that follow from this and are recorded here
rather than re-derived:

1. **The AES-128-GCM empty-AAD finding is not merely a separate conventional
   item.** It is also the reason the shipped payload could not be carried under
   this profile even if the handshake were solved: the peer *requires* a
   context-bound AAD and a published key commitment, and the shipped payload
   supplies neither. This does not change the finding's tracking — it stays a
   conventional security item, not PQ work — but it does mean a future PQ stack
   replaces the payload path wholesale rather than reusing it.
2. **§7.5 explicitly does not extend the "one implementation of each digest"
   rule to §5.4/§5.5.** Those are per-message operations on the hot path, so the
   peer's own reference clients compute them in the application rather than
   crossing a bridge. The peer also notes a platform's default crypto provider
   may not supply Keccak or KMAC at all (Android's JCA has neither below API 29).
   So a LunarWing implementation would need KMAC256 locally, which means it needs
   a Keccak-family implementation in this tree — see
   [What a LunarWing stack would have to add](#what-a-lunarwing-stack-would-have-to-add).

### What a LunarWing stack would have to add

The plan says `ml-kem` 0.3.8 being vendored means "the building block exists".
Checked against revision 0.0.16, that sentence is true for the KEM and false as a
statement about the profile. A compatible stack needs, at minimum:

| Primitive | Needed for | In this tree |
|---|---|---|
| ML-KEM-1024 (FIPS 203) | PQXDH KEM prekeys, tag `0x0A` | `ic/vendor/ml-kem/` 0.3.8 — **present**, unused here |
| ML-DSA-87 (FIPS 204) | hybrid identity: `<pq-ik>`, `<pq-sig>`, `<pq-auth>` | **absent** — no `ml-dsa` in `ic/Cargo.lock` or `ic/vendor/` |
| SHA3-512 | bundle transcript, KEM binding, handshake transcript, per-key digests | `sha3` 0.12.0 in `ic/Cargo.lock` (transitive via `ml-kem` and `xmpp-parsers`) — present, not a direct dependency |
| KMAC256 (SP 800-185) | payload key derivation and key commitment | **absent** — no `kmac` in `ic/Cargo.lock` or `ic/vendor/`; `sha3` supplies SHA-3, not KMAC |
| SPQR / ML-KEM Braid | ongoing post-compromise healing (§4.8) | **absent** — nothing in the vendored `libsignal-protocol` |

So the honest statement is: the KEM is one of five primitives a compatible stack
needs, and it is the only one present. The reason not to use it here remains
interoperability, not availability — but availability is also not a solved
problem for the other four, and a maintainer deciding on G1 or G6 should read the
"building block exists" sentence as scoped to the KEM alone. Each addition would
also require a vendor refresh (`ic/scripts/refresh-vendor.sh`) and an advisory
check.

### G1: versioned namespace

The gate asks for a namespace distinct from
`eu.siacs.conversations.axolotl`, written and reviewed before code. The shape is
not in doubt; the *choice* is.

**What a peer does.** The proto-XEP lives at `urn:monocles:omemo-pq:1`, with PEP
nodes `urn:monocles:omemo-pq:1:devices` (item id `current`) and
`urn:monocles:omemo-pq:1:bundles` (item id = device id), mirroring the XEP-0384
v0.9.1 node layout under its own namespace. It refuses to squat
`urn:xmpp:omemo:2` for a stated reason worth repeating: a conformant classical
client would discover the bundles, consume one-time prekeys, build a session
that can never work, and surface undecryptable messages with no way to diagnose
why.

**LunarWing's constraint is different, and larger.** LunarWing does not speak
`urn:xmpp:omemo:2` at all — it speaks the legacy `eu.siacs.conversations.axolotl`
namespace (XEP-0384 experimental 0.3.0). The peer's profile is derived from
XEP-0384 **v0.9.1** and requires the SCE-based message shape; §1.2 states it is
likewise incompatible with legacy v0.3, because v0.3 bundles carry no KEM
prekeys and cannot produce a Kyber signature, and that "PQXDH-mandating clients
MUST refuse to fall back to v0.3". So this is not "add a namespace to the
existing stack": it is a second stack, on a namespace three versions away from
the one we ship.

**The decision, for a maintainer.** Three options, none of which an agent should
pick by default:

1. **Adopt `urn:monocles:omemo-pq:1` verbatim.** Interop with the only named
   peer, at the cost of tracking a third-party namespace whose owner states it
   breaks compatibility between releases, and whose `:1` version suffix has no
   defined relationship to its document revisions.
2. **Publish a LunarWing namespace** (e.g. `urn:lunarwing:omemo-pq:1`) with the
   same element shapes. Avoids squatting and third-party churn, but forfeits
   interop with the named peer — which is precisely what G2 and G7 require.
3. **Do not extend; stay on legacy v0.3.** Remains the shipped default. The
   honest reading of the evidence is that this is the only option that does not
   claim a capability we cannot demonstrate.

Recommendation: option 3 until a session library that can complete a PQXDH
handshake is in the tree, then revisit option 1 against whatever revision the
peer ships at that time. Nothing in this plan is implemented, so no choice here
constrains code yet.

### G2: bundle format (what a peer would have to parse)

Not discharged — this section records what the format *is*, so the gate's
requirement is concrete rather than abstract. A `<bundle xmlns='urn:monocles:omemo-pq:1' rev='4'>`
carries the existing OMEMO2 elements (`<spk id>`, `<spks>`, `<ik>`, `<prekeys>`)
plus six new direct children: `<kem-spk>`, `<kem-spks>`, `<kem-prekeys>`,
`<pq-ik>`, `<pq-sig>` and `<ik-sig>`. The `<kem-pk>` entries are nested
inside `<kem-prekeys>` (§4.3).

| Element | Content | Signed by |
|---|---|---|
| `<kem-spk id>` | `0x0A` tag ‖ ML-KEM-1024 public key, 1569 bytes | `<kem-spks>`: Ed25519 over the raw key bytes, by IK |
| `<kem-prekeys>` / `<kem-pk id sig>` | one-time ML-KEM-1024 keys, same encoding, `sig` attribute per key | Ed25519, by IK |
| `<pq-ik type='ML-DSA-87'>` | ML-DSA-87 public key, 2592 bytes | — (bound by the two signatures below) |
| `<pq-sig>` | ML-DSA-87 signature, 4627 bytes, over the identity transcript | `pq-ik`, FIPS 204 context `monocles:omemo2:pqid:v1` |
| `<ik-sig>` | XEdDSA signature, 64 bytes, over the **same** transcript | classical IK |

The `rev` attribute is diagnostic only — not covered by any signature and
explicitly not allowed to select behaviour; it exists so a receiver whose
verification fails can say "the contact's client must be updated" rather than
report an opaque signature failure.

Two refusal rules matter for any future parser. A bundle under this namespace
that lacks `<kem-spk>` MUST be refused rather than treated as a classical peer
("malformed, not a classical peer. It MUST NOT fall back to classical-only
session initiation"). And unknown additional children MUST be ignored, which is
the forward-compatibility half of the same rule. The KEM ciphertext itself needs
no new stanza element: it rides inside the serialised `PreKeySignalMessage`,
base64'd into the existing `<key>` element.

### G3: capability discovery and the downgrade rule

**Discovery, as the peer defines it.** The `urn:monocles:omemo-pq:1:bundles`
PEP node signals support (§4.2). The reference clients also advertise five
`disco#info` features (§11, point 3): `urn:monocles:omemo-pq:1` and that name
with the suffixes `:pqxdh`, `:spqr`, `:bundle-v4` and `:kex-auth`. These are
unauthenticated diagnostics only. Their presence or absence cannot determine
protection or authorize a downgrade. The authenticated decision requires a
valid bundle, including its hybrid identity. The container namespace selects
the receiving stack.

**The downgrade rule, written down.** This is the half G4 already implemented as
classification; what follows is the rule that classification is meant to
enforce, stated against the inventory's three-valued scale:

| `LUNARWING_OMEMO_KEX_POLICY` | Peer publishes a PQ stack | Peer is classical-only | Outcome |
|---|---|---|---|
| `hybrid-first` (default) | use the PQ stack | use the legacy stack | classical result is a documented fallback, logged, never silent |
| `hybrid-required` | use the PQ stack | **refuse** | `Downgraded` — fail closed before any ciphertext exists |
| `classical-only` | legacy stack only | legacy stack | no PQ offer is made |

Three properties this rule must keep, all of which the peer states independently:

1. **A failed PQ negotiation is never success.** A missing or malformed
   `<pq-auth>`, an invalid transcript signature, or a bundle under the PQ
   namespace lacking KEM material is a refusal — never a fallback to classical
   session initiation.
2. **Routing is by namespace, not by convenience.** A legacy container is
   processed by the legacy stack only, and a PQ container by the PQ stack only,
   for every message shape including empty key-transport ones. The peer's reason
   is a concrete attack: handing a legacy container to the OMEMO2 session cipher
   lets anyone who can inject a stanza from the peer's JID re-wrap a captured
   OMEMO2 key blob in a legacy container and drive the OMEMO2 ratchet with it —
   consuming a one-time prekey and turning the genuine message into a duplicate
   that is then dropped.
3. **A conversation never silently drops to classical.** The peer implements
   this by keeping legacy OMEMO disabled by default and requiring per-chat
   fallback to be enabled explicitly, so "a client never silently downgrades a
   post-quantum conversation to a classical-only one".

Today `OmemoManager::encrypt` calls `enforce_kex_policy` before producing
ciphertext. G4 can reject a classical result under `hybrid-required`; no PQ
discovery, bundle verification or negotiation exists here yet. XMPP can also
send a plaintext DM before reaching `encrypt` when its separate fallback
setting allows it. G4 alone gives no channel-wide delivery guarantee.

### G5: migration of existing sessions and persisted state

LunarWing's persisted state is `XmppConfig::omemo_store_dir`, written by
`store.rs`: identity keys, signed prekeys, one-time prekeys and Signal sessions
for the legacy stack. Any PQ stack must not share it. The peer's §1.2 rules,
which any LunarWing answer must satisfy:

- **Separate everything.** Different PEP nodes, different device-id lists,
  different session stores. Not a namespace flag over one store.
- **No cross-stack session reuse, in either direction.** PQXDH establishment
  MUST always build a fresh session from the peer's PQ bundle even when a
  legacy session exists for that device; a legacy send MUST NOT consume a PQ
  session.

The migration behaviour that follows for LunarWing, stated so it can be
implemented rather than re-derived:

1. **The legacy stack retains control of its store.** Migration and the PQ
   stack must leave `omemo_store_dir` intact. The legacy stack continues to
   consume one-time prekeys and update or delete its sessions as usual
   (`omemo/store.rs:612–616,708–728`).
2. **A PQ stack gets a new store directory**, with its own identity, prekeys and
   sessions, and its own device id list on its own PEP node.
3. **Per-conversation selection is explicit.** Which stack a conversation uses
   is a stored property of that conversation, never inferred from "a session
   happens to exist". Upgrading a conversation to PQ does not delete its legacy
   session; it stops *using* it for sends.
4. **Algorithm changes purge retained key material.** The peer's §7.6 describes
   the failure mode precisely, and it is a trap rather than a rule: a device that
   changes a published key's algorithm and merely generates new keys leaves its
   *retention* path serving the old ones, every peer refuses the bundle, and the
   one-time pool never refills because its count already sits at target — "the
   device is locked out of new sessions indefinitely rather than for one rotation
   window", and fresh installs are unaffected, "which is precisely why testing
   misses it". The remedy is to purge non-conforming key material at load or
   publish time, keyed off the algorithm tag rather than a migration flag, so
   the repair is idempotent.
5. **LunarWing's current `migration_state`** (exposed in `OmemoDiagnostics`)
   describes the legacy store's own initialisation, not a PQ migration. It must
   not be reused to mean the latter.

Two further constraints the peer's revision 0.0.16 places on any implementation,
recorded here because both are requirements a future design has to satisfy and
neither is implied by the five points above:

6. **Session access must be serialised (§7.7, a MUST).** libsignal does not lock
   a session record: each `SessionBuilder.process()`, `SessionCipher.encrypt()`
   and `SessionCipher.decrypt()` loads the record, advances the ratchet and
   stores it again, so two interleaved calls on one session lose a ratchet step
   and every later message fails to decrypt on one side. The peer notes this
   "shows only under fast traffic in both directions, such as WebXDC realtime
   data, so it is easily missed in testing". Implementations MUST serialise all
   bundle processing, encryption and decryption **per account**, and deleting a
   session record MUST take the same lock — otherwise an encryption running at
   that moment stores back the record it loaded after the delete. The lock SHOULD
   be the innermost one, so nothing reached while it is held waits on another.
   The peer adds that "the legacy v0.3 library serialises internally, but
   libsignal does not", so a LunarWing PQ stack cannot inherit this property from
   the shipped path. This is a property of a stack LunarWing does not have, so it
   is a design input rather than a finding against the shipped code.

7. **Receiver rules added at 0.0.16 that a PQ stack would inherit.** Two are
   named here because both interact with migration and neither appears in
   §1.2/§7.6: a PreKey message naming a prekey the receiver no longer holds is
   treated as a broken session and **healed**, with heals sent only to senders
   the receiver already has a relationship with (or members of a private group
   chat), because a heal reveals that the device is online, and never to a key
   marked compromised (§4.5.1); and encrypted messages from rooms that are not
   **both members-only and non-anonymous** are dropped before processing (§4.6.12,
   which the reference clients also apply to legacy OMEMO). The 0.0.16 entry
   states no wire change, so these are receiver behaviour, not format.

### G6: post-quantum authentication is a separate decision

The gate asks what happens to the Curvesig signature on the signed prekey. The
answer from the peer is that the question was too small: its profile makes a
**hybrid identity mandatory** and never downgradable (§4.9.4). A device always
publishes `<pq-ik>`/`<pq-sig>`/`<ik-sig>`; a peer that fetches a bundle lacking a
valid post-quantum identity refuses the session rather than falling back to
classical-only authentication, and a pre-key message without a valid `<pq-auth>`
is refused, "never processed classically".

**Why both keys sign.** The peer learned this the hard way, and the reason is
worth keeping because it is a design constraint, not an anecdote. With only
`<pq-sig>`, the post-quantum key vouched for the classical one but nothing
classical vouched for the post-quantum one — allowing a *pre-positioning* attack
needing no quantum computer at all: a malicious server serves a device's genuine
`<ik>`, genuine prekeys and genuine Ed25519 signatures, next to a `<pq-ik>` of
its own with a `<pq-sig>` it made itself. Every check passes and the session
works, but the initiator pins the attacker's PQ key. Once a quantum computer
exists the attacker can forge Ed25519, and its bundles then match the pin.
`<ik-sig>` over the same transcript means attaching a `<pq-ik>` to a classical
identity requires that identity's private key.

**Direction matters, and PQXDH alone does not cover it.** Each direction is
authenticated differently: the initiator authenticates the responder through the
responder's bundle (both signatures over the transcript, which binds the KEM
prekeys the handshake encapsulates to — so only the holder of those KEM private
keys can complete the agreement); the responder authenticates the initiator
through `<pq-auth>` on the handshake, checked *before* libsignal sees the
`PreKeySignalMessage`, because libsignal stores the new session as soon as it
processes one. Without it, an inbound first message is authenticated only by the
classical DH of the initiator's identity key. Pinning must happen before the
pre-key message is processed and atomically — pinning after payload decryption
would leave a live session without a pin if the payload then failed.

**LunarWing's position.** LunarWing's signed prekey carries a 64-byte Curvesig
signature over the serialized signed prekey public key only. That signature is
classical and stays classical under any PQ *establishment*: a KEM in the
handshake does not authenticate the bundle. The maintainer needs to decide
whether to adopt the peer's authentication requirements:

- **(a) Follow the peer**: hybrid identity, ML-DSA-87 alongside the classical
  identity key, both signing one transcript, mandatory and never downgraded.
  This is a second identity key, a second signature on every bundle, a second
  signature on every handshake, and a pinning model with its own reconciliation
  rules — substantially larger than the "what happens to Curvesig" question this
  gate was written to ask.
- **(b) PQ establishment only**, with the explicit and documented limitation
  that bundle and handshake authentication remain classical. That buys
  harvest-now-decrypt-later resistance and nothing else: an adversary able to
  break X25519 can still substitute a bundle. This must be stated as a
  limitation, and the inventory must not claim PQ authentication.
  **This option is incompatible with monocles 0.0.16**: §4.9.4 requires
  hybrid identity for both bundles and handshakes. Option (b) cannot satisfy
  G2 or G7 with that peer.

Either way the two must not be conflated. The inventory's row 8 says
"**Classical, not near-term**", and that stays true under both options.

### G7: test plan — the transcript both sides must agree on

Not discharged, and not dischargeable here. What this section records is the
*exact bytes* both sides must agree on, so that a future interop test has a
target rather than a description. All three come from the peer at revision
0.0.16 and carry the peer's own known-answer vectors.

**Bundle identity transcript (§4.9.1).** Length-prefixed concatenation, all
integers big-endian:

```
"monocles:omemo2:pq-bundle:v4"
  || u32_be(len(PQ-IK-ALG)) || PQ-IK-ALG      ("ML-DSA-87", UTF-8)
  || u32_be(len(IK))        || IK             (33-byte type-prefixed classical identity key)
  || u32_be(len(PQ-IK))     || PQ-IK          (raw ML-DSA-87 verification key, 2592 bytes)
  || u32_be(signedPreKeyId)
  || u32_be(len(SPK))       || SPK            (33-byte type-prefixed EC signed prekey)
  || u32_be(len(KEM-BINDING)) || KEM-BINDING  (64-byte SHA3-512 digest)
```

Signed twice over the same bytes: ML-DSA-87 under FIPS 204 context
`monocles:omemo2:pqid:v1`, and plain XEdDSA by the classical identity key.

Peer test vector: with `IK = 0x05 ‖ 0x11×32`, `PQ-IK = 0x22×2592`,
`signedPreKeyId = 7`, `SPK = 0x05 ‖ 0x33×32`, `KEM-BINDING = 0x44×64`, the
SHA3-512 of the transcript is
`51006cbeb032541274a0222b2b2e6ef68250803ccd9f8921ffcd8a93b4be7028dec4c46f0dfb1d50a3add5593871157dd0c1ce958d5aa35f320ffbdafcfd621a`.

**KEM binding (§4.9.1).** Binds every ML-KEM prekey in the bundle, so that
substituting the last-resort key *or any* one-time key changes the digest and
both signature checks fail:

```
KEM-MANIFEST = 64 zero bytes if the bundle has no <kem-pk>, else
    SHA3-512( for each <kem-pk>, in bundle document order:
              u32_be(id) || u32_be(len(pub)) || pub )

KEM-BINDING = SHA3-512(
      "monocles:omemo2:kem-binding:v2"
   || u32_be(len(KEM-ALG)) || KEM-ALG          ("ML-KEM-1024", UTF-8)
   || u32_be(kemSpkId) || u32_be(len(KEM-SPK)) || KEM-SPK
   || u32_be(len(KEM-MANIFEST)) || KEM-MANIFEST )
```

Peer test vector: with `kemSpkId = 1`, `KEM-SPK = 0xAA×4`, and two `<kem-pk>`
`(id=2, pub=0xBB×3)`, `(id=3, pub=0xCC×5)`, `KEM-BINDING` is
`7f93e76279a9e5c4dffe34e20c809fb2d1ef8dafaebf26742725aa4a1eba4d0ffac892689509fa655a04fb8a6d6c0beff91f757ab714b6cb8c8cd3303c8c98f2`.

SHA3-512 rather than SHA-256 is deliberate: an ML-DSA-87 signature offers
256-bit security but commits only to this digest, so a 32-byte value would cap
the real strength of "the signature covers every ML-KEM pre-key" at the 128-bit
birthday bound.

**Handshake transcript (§4.9.7).** Carried in `<pq-auth>` inside `<header>`
whenever at least one `<key kex='true'>` is present:

```
"monocles:omemo2:kex-auth:v1"
  || u32_be(len(ALG)) || ALG                   ("ML-DSA-87", UTF-8)
  || u32_be(len(SENDER)) || SENDER             (lowercase sender bare JID, UTF-8)
  || u32_be(sid)                               (<header sid>)
  || u32_be(len(IK)) || IK                     (sender identity key, 33-byte form)
  || u32_be(len(PQ-IK)) || PQ-IK               (sender ML-DSA-87 key, 2592 bytes)
  || u32_be(n)
  || for each <key kex='true'> of the header, sorted by (JID bytes, rid, DIGEST):
       u32_be(len(JID)) || JID                 (lowercase(<keys jid>) bare JID, UTF-8)
    || u32_be(rid)
    || u32_be(64) || DIGEST                    (SHA3-512 of the decoded <key> content)
```

Take each `<keys jid>` attribute as written and remove only the resource.
Then lowercase both the sender's bare JID and each extracted recipient bare
JID using Unicode default case mapping, encode as UTF-8 and sort the entries
as above. Do not apply other JID parsing or normalization, or merge `<keys>`
blocks for the same JID. Both sides omit entries with unparseable `rid` or
content.

Peer test vector (§4.9.7): sender `Alice@Example.com`, `sid = 42`,
`IK = 0x05 ‖ 0x11×32`, `PQ-IK = 0x22×2592`, and three `kex='true'` entries
given as (`jid`, `rid`, decoded key bytes): `(Bob@Example.org, 12, 0x55×40)`,
`(alice@example.com, 7, 0x66×50)`, `(alice@example.com, 3, 0x77×30)`.
The SHA3-512 digest of the handshake transcript is
`281cdeaf99a47eadaa3d51a49ae09c743afc7478b943d9995f7db71ef0533679988c4923ebf5ed8c1e1407c199fe6a0dee8439c6f2385cbb527b924bb9859248`.

**What a future interop test must cover**, when a session library that can
complete a PQXDH handshake is available: (1) the three known-answer vectors
above, reproduced byte-exactly; (2) a session established against a real
monocles chat client over a real server, not a loopback; (3) refusal of a
bundle lacking KEM material; (4) refusal of a pre-key message lacking
`<pq-auth>`; (5) refusal of a bundle whose `<pq-ik>` does not match a pinned
key; (6) the cross-stack routing rule of G3 property 2.

**The three vectors have been reproduced from this plan's prose.**
[`ic/scripts/verify-omemo-pq-transcripts.py`](../../ic/scripts/verify-omemo-pq-transcripts.py)
encodes only the transcript definitions written above — not the peer's
specification, not the peer's fork, not any LunarWing source — and recomputes
all three digests, which match the peer's published known-answer values byte
for byte:

| Vector | Expected (peer) | Recomputed from the prose above |
|---|---|---|
| Bundle identity transcript (§4.9.1) | `51006cbe…fd621a` | match |
| KEM binding (§4.9.1) | `7f93e762…c8c98f2` | match |
| Handshake transcript (§4.9.7) | `281cdeaf…9859248` | match |

It is **not** a discharge of G7, and must not be read as one. It proves this
document's transcription, not interoperability: no LunarWing code produced these
bytes, no session was established, and no peer was contacted. G7's gate asks for
a named second implementation and an agreed transcript; the transcription check
only shows that the second half — "the exact transcript both sides must agree
on" — is now stated precisely enough to be implemented without re-deriving it
from the peer's specification. The gate stays **Open, blocked**.

**What the vectors do and do not pin.** A reproduction is only as strong as the
conventions the published vector actually exercises, so the script was mutated
one convention at a time to find out which ones the peer's own known-answer
values constrain. This matters for G7: a convention the vector does not pin is
one an implementation could get wrong, pass its own vector test, and still fail
against a real peer.

**Pinned** — the digest changes when the convention is wrong:

- length-prefixing of the algorithm and key fields (removing it breaks the
  bundle transcript);
- the big-endian encoding of the `<header sid>` field (little-endian breaks the
  handshake transcript);
- the `u32_be(64)` length on each per-key digest (a 32-byte length breaks the
  handshake transcript, so the value is pinned as 64, not merely "the digest's
  own length");
- lowercasing of the sender JID and each recipient bare JID (breaks the
  handshake transcript);
- the two-stage KEM-BINDING construction — dropping the inner `KEM-MANIFEST`
  breaks the binding.

**Not pinned** — the vector still reproduces, so these rest on the specification
text alone:

- **the `(JID bytes, rid, DIGEST)` sort order.** Sorting by `rid` alone
  reproduces the vector, because the peer's three entries happen to sort
  identically under both keys (`alice` rid 3, `alice` rid 7, `bob` rid 12). The
  digest tiebreak is never reached at all: no two entries share a `(JID, rid)`
  pair. An implementation that sorted by `rid` alone would pass this vector and
  could diverge from a real peer on a header that produces a different order.
- **resource stripping.** No entry in the vector carries a resource, so removing
  the resource is never exercised.
- **KEM-MANIFEST document order.** The vector's two `<kem-pk>` ids (2, 3) are
  already ascending, so sorting them changes nothing; "bundle document order"
  is unpinned.

The practical consequence: the three vectors confirm the plan's transcripts are
internally consistent and match the peer's published values, but they are **not
sufficient as an interop oracle**. The sort order, resource stripping and
document order must be taken from the specification text, and a real
implementation needs a fixture that exercises them — ideally one from a live
peer session, which is exactly what G7's still-open half asks for. A LunarWing
implementation that passed only these three vectors would have weaker evidence
than this section's headline suggests.



### What #1240 did land

- G4 classifies each OMEMO encryption attempt against the configured policy.
  Its algorithm names come from the static classical profile.
- The classical path is unchanged. `OFFERS_POST_QUANTUM` is still `false`, and
  the const assertion beside `PROFILE` still fails the build if that is flipped
  without the gates above being cleared.
- [`OmemoManager::new`] reports the [`OmemoKexStartup`] decision once per
  manager and caches the effective policy. Invalid `LUNARWING_OMEMO_KEX_POLICY`
  input warns with a fixed reason and the default policy, without the input.
- The written designs above for G1, G3, G5 and G6, against the peer's
  specification at revision 0.0.16.

The 2026-12-20 pass added no code. It re-read the peer's specification at
revision 0.0.16 (commit `f2bfba88d`, still current) and its fork's source,
re-verified every claim in this plan against them, reproduced the three G7
known-answer vectors from this document's own prose, and corrected or extended
the written record in four places: the peer's payload layer (§5.4, §5.5), the
primitives a compatible stack would actually need, the §7.7 session-serialisation
MUST with the 0.0.16 receiver rules, and the `DeviceId` widening claim. **No gate
moved and no PQ wire code exists.**

[`OmemoKexPolicy`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoKexVerdict`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`classify_omemo_kex`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoManager::enforce_kex_policy`]: ../../ic/src/channels/xmpp/omemo/mod.rs#L167
[`OmemoKexStartup`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoManager::new`]: ../../ic/src/channels/xmpp/omemo/mod.rs

## Test plan for the current classical path

1. **Check the source.** Compare inventory row 8 and `omemo/pq.rs` against
   the compiled path above, including the Rust crypto provider. The profile
   itself is static; the policy control on top of it is G4, not the profile.
2. **Check the session version.**
   `omemo::tests::established_session_negotiates_the_version_the_profile_assumes`
   reads version 3 from the sender's persisted session after encryption.
   libsignal-protocol-c exposes no per-session algorithm identifier, so this
   checks the version assumption, not each algorithm or cross-client interop.
3. **Check the static profile.** `omemo::pq::tests` checks the profile and
   its Debug rendering against allowed values and pins the JSON field names
   and values independently of the serializer. The same checks reject
   generated base64 and hex strings in algorithm fields.
   These tests do not inspect emitted logs.
4. **Check fresh-session refusal.**
   `omemo::tests::tampered_signed_prekey_fails_fresh_session_bootstrap`
   requires a bootstrap failure naming the recipient and device when the
   signed-prekey signature is tampered with, and verifies no session was
   created. An existing session is reused without processing the new bundle.
5. **Check the policy vocabulary and the downgrade rule.**
   `omemo::pq::tests::policy_vocabulary_is_parsed_without_touching_the_environment`
   pins every accepted name and rejects an unrecognised one, and
   `hybrid_required_never_reinterprets_classical_as_success` pins that a
   classical result under `hybrid-required` is the *only* violation.
6. **Check the startup report.** `omemo::pq::tests` covers
   [`OmemoKexStartup::resolve`](../../ic/src/channels/xmpp/omemo/pq.rs#L242)
   for unset, blank, configured and invalid inputs. Invalid names and, on
   Unix, non-Unicode bytes keep `hybrid-first`. Tests capture the warning
   and check that neither it nor the Debug output includes the rejected marker.

## Out of scope

- Any change to the OMEMO wire format, namespace, bundle format or key
  schedule, including behind a feature flag.
- Any local ML-KEM, hybrid-X3DH or PQXDH implementation. The vendored `ml-kem`
  0.3.8 stays unused here: the peer's §5.3 defines no key schedule of its own,
  so a locally computed shared secret could not be bound into a session that
  interoperates — see
  [Session stack requirements](#session-stack-requirements).
- Any second OMEMO stack, PEP node, session store or identity key. The designs
  above describe what one would require; none of it exists.
- The upstream NetBird replacement check, which is tracked separately with its
  own re-check date in
  [`../ops/WI1064_ROSENPASS_SCOPE.md`](../ops/WI1064_ROSENPASS_SCOPE.md).
- Persisted-state and backup protection review for the OMEMO store.
- The AES-128-GCM empty-AAD finding, which is a separate conventional security
  item rather than PQ work.

## Non-goals restated

The inventory's non-goals apply unchanged: no algorithm swaps, no
WireGuard/OMEMO protocol changes, no version pinning. This plan does not
reopen #1052, #1053 or #1054.
