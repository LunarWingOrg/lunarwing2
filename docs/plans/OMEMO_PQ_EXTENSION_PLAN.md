# OMEMO post-quantum extension: compatibility and test plan

**Tracker:** [#1154](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1154)
(continue introducing PQE into the project), continued by
[#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240).

**Status as of 2026-12-13:** this work documents and tests the classical
baseline. It neither proposes nor implements a protocol change. Gates G2 and G7
(a real second implementation) remain open and block implementation.

**Status as of 2026-12-19 (#1240):** the ecosystem moved. Real second
implementations now exist, so G2's "no interop participant has been identified"
premise no longer holds — but a new, harder blocker replaced it: the only
credible peer's profile needs a libsignal that this repository does not vendor.
G4 is discharged in code. G1, G2, G3, G5, G6 and G7 are **not** discharged and
no PQ wire code was written. See [Gate status](#gate-status-2026-12-19) and
[Why the extension is still not implemented](#why-the-extension-is-still-not-implemented).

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

G2 and G7 are the ones that block. No interop participant has been identified,
and a loopback test between two LunarWing stores proves only self-consistency,
not interoperability.

## Gate status (2026-12-19)

The premise under "No interop participant has been identified" no longer holds.
Two shipping second implementations exist:

| Peer | Namespace | Spec | Status |
|---|---|---|---|
| [monocles chat](https://codeberg.org/monocles/monocles_chat) | `urn:monocles:omemo-pq:1` | [proto-XEP `docs/proto-xep-omemo-pqxdh.md`](https://codeberg.org/monocles/monocles_chat/src/branch/master/docs/proto-xep-omemo-pqxdh.md), 0.0.13 (0.0.14 referenced in the client changelog) | Ships on Android; Linux/macOS/Windows desktop buildable from source. Built on libsignal >= 0.94.1 plus the [`monocles/pq-omemo-2`](https://codeberg.org/monocles/pq-omemo-2) fork. Breaks compatibility between its own releases. |
| [ResonChat](https://github.com/resonchat-org/resonchat) | not published | no public wire specification | Developer preview, debug-keystore signed, explicitly unaudited. |

| # | Gate | Status | Discharged by / blocked by |
|---|---|---|---|
| G1 | Versioned namespace distinct from `eu.siacs.conversations.axolotl` | **Open** | Not written. The only named peer's namespace is `urn:monocles:omemo-pq:1`; adopting a third-party client's namespace is a decision for a maintainer, not a default. |
| G2 | Bundle format with PQ material, plus a peer that parses it | **Open, blocked** | A peer exists, but see [Why the extension is still not implemented](#why-the-extension-is-still-not-implemented): LunarWing cannot produce or parse that peer's bundles with what it vendors. |
| G3 | Capability discovery with the downgrade rule written down | **Open** | No disco/PEP signal is implemented. The rule's *classification* half is now code — see G4 — but no discovery exists to feed it. |
| G4 | Downgrade rule never silently reinterprets a failed PQ negotiation as success | **Discharged** | `ic/src/channels/xmpp/omemo/pq.rs`: [`OmemoKexPolicy`], [`OmemoKexVerdict`], [`classify_omemo_kex`], [`OmemoManager::enforce_kex_policy`], on the inventory's own `hybrid-first` / `hybrid-required` / `classical-only` scale. |
| G5 | Migration behaviour for existing sessions and persisted state | **Open** | Not written. The legacy-stack separation rules in the monocles spec §1.2 (separate PEP nodes, device lists and session stores; no session reuse across stacks) are the constraint any answer must satisfy. |
| G6 | PQ authentication treated separately from PQ establishment | **Open** | Not designed. The peer went further than this plan assumed and made a hybrid identity mandatory: ML-DSA-87 alongside the classical identity key, both signing one bundle transcript (§4.9). That is a different and larger design decision than "what happens to the Curvesig signature". |
| G7 | Test plan with a real second implementation | **Open, blocked** | Named peer: monocles chat. No agreed transcript, and no ability to produce one — see below. |

### Why the extension is still not implemented

G2 and G7 are blocked by the session library, not by the absence of a peer.

LunarWing's session establishment is `libsignal-protocol` **0.1.0** (an
`libsignal-protocol-rs` binding over `libsignal-protocol-c`), vendored at
`ic/vendor/libsignal-protocol/` and `ic/vendor/libsignal-protocol-sys/`. A
search of both trees for `pqxdh`, `ml-kem`/`mlkem`, `kyber`, `ml-dsa`/`mldsa`
and `spqr` returns nothing: the library has no KEM, no post-quantum ratchet and
no way to carry PQ material into a session.

The peer profile requires libsignal >= 0.94.1 *plus* the monocles fork, which
adds:

- `libsignal-protocol::pqid` — ML-DSA-87 identity keys and signatures;
- `PreKeyBundle::with_pq_identity` / `pq_identity` and a `pq_bundle_transcript`
  binding the post-quantum identity to the classical identity key and signed
  prekey;
- an ML-DSA-87 verification in `process_prekey_bundle` that aborts session
  establishment when it fails;
- a `DeviceId` widened past Signal's 1..=127 because OMEMO device ids are 31-bit.

It also mandates ML-KEM-1024 (FIPS 203) — explicitly *not* Round-3
CRYSTALS-Kyber-1024, which Signal deploys and which does not interoperate.

Adopting that means swapping the vendored session library for a fork of a fork,
adding ML-DSA-87 and SPQR, and moving from the legacy 0.3.0 namespace to an
OMEMO2-derived SCE profile. That is a session-library replacement and a second
OMEMO stack in the daemon, not an extension to the existing one. It is out of
scope for one work item, and the inventory's own rule — "evidence, not
capability" — forbids claiming a PQ OMEMO path that cannot complete a session.

A LunarWing-to-LunarWing loopback would not discharge G7 even if the library
supported it: the gate names a real second implementation for exactly this
reason.

### What #1240 did land

- G4, as code: a fail-closed policy classification on the inventory's existing
  three-valued scale, with negotiated-algorithm telemetry that logs algorithm
  names only.
- The classical path is unchanged. `OFFERS_POST_QUANTUM` is still `false`, and
  the const assertion beside `PROFILE` still fails the build if that is flipped
  without the gates above being cleared.

[`OmemoKexPolicy`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoKexVerdict`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`classify_omemo_kex`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoManager::enforce_kex_policy`]: ../../ic/src/channels/xmpp/omemo/pq.rs

## Test plan for the current classical path

1. **Check the source.** Compare inventory row 8 and `omemo/pq.rs` against
   the compiled path above, including the Rust crypto provider. The profile
   adds no policy control.
2. **Check the session version.**
   `omemo::tests::established_session_negotiates_the_version_the_profile_assumes`
   reads version 3 from the sender's persisted session after encryption.
   libsignal-protocol-c exposes no per-session algorithm identifier, so this
   checks the version assumption, not each algorithm or cross-client interop.
3. **Check the static profile.** `omemo::pq::tests` checks the profile and
   its Debug rendering against allowed values and pins the JSON field names
   and values independently of the serializer. The same checks reject
   generated base64 and hex strings in algorithm fields.
   These tests do not inspect emitted logs; OMEMO has no algorithm telemetry.
4. **Check fresh-session refusal.**
   `omemo::tests::tampered_signed_prekey_fails_fresh_session_bootstrap`
   requires a bootstrap failure naming the recipient and device when the
   signed-prekey signature is tampered with, and verifies no session was
   created. An existing session is reused without processing the new bundle.

## Out of scope

- Any change to the OMEMO wire format, namespace, bundle format or key
  schedule, including behind a feature flag.
- Any local ML-KEM, hybrid-X3DH or PQXDH implementation.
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
