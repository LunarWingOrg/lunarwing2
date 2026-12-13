# OMEMO post-quantum extension: compatibility and test plan

**Tracker:** [#1154](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1154)
(continue introducing PQE into the project). **Status as of 2026-12-13:** the
four actionable steps below shipped; no protocol change is proposed and none is
implemented. Gates G2 and G7 (a real second implementation) remain open and
block any implementation.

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

The inventory's row 8 cites `ic/src/channels/xmpp/omemo/x3dh.rs` and
`ratchet.rs`. **Neither file is part of the build.** `ic/src/channels/xmpp/omemo/mod.rs`
declares `pub mod store;` and nothing else; no `mod x3dh`, no `mod ratchet`, no
`#[path]` attribute and no `include!` pulls them in, and nothing else in
`ic/src`, `ic/tests` or `ic/benches` references either module. Both carry
`#![allow(dead_code)]`, are not covered by any compile, lint or test gate, and
are not compiled as test targets either, because `--all-targets` compiles the
same module tree.

The code that actually encrypts and decrypts is the libsignal-protocol-c
session in `ic/src/channels/xmpp/omemo/mod.rs` and `store.rs`, over the
**legacy** namespace `eu.siacs.conversations.axolotl`
(`xmpp_parsers::legacy_omemo`, XEP-0384 experimental 0.3.0), not `urn:xmpp:omemo:2`:

| Layer | Primitive | Source evidence |
|---|---|---|
| Session agreement | X3DH over Curve25519 | `curve.c:curve_calculate_signature`, `ec_public_key_serialize` over `DJB_KEY_LEN` 32 |
| Per-message ratchet | Curve25519 ECDH ratchet step | `ratchet.c` `ratchet_chain_key_*`, `session_state` |
| Message encryption | AES-256-CBC-PKCS5 + HMAC-SHA256 (encrypt-then-MAC), 32-byte cipher and MAC keys | `session_cipher.c:804` `SG_CIPHER_AES_CBC_PKCS5` for `version >= 3`; `protocol.h:17` `CIPHERTEXT_CURRENT_VERSION 3`; `signal_protocol_types.h:84-85` |
| Key derivation | HKDF-SHA256 | `hkdf.c` `hkdf_extract` / `hkdf_expand` over `signal_hmac_sha256_*` |
| Bundle authentication | XEdDSA (64-byte) over the signed prekey | `curve.c:573` `curve25519_sign`, `curve.h:12` `CURVE_SIGNATURE_LEN 64` |
| Payload transport | AES-128-GCM, empty AAD | `omemo/mod.rs::encrypt` / `::decrypt` |

So the path is classical at every layer, and a PQ migration would touch key
establishment **and** bundle authentication independently. X3DH with a KEM and
PQ signatures are separate problems; solving one leaves the other classical.

Two further properties constrain any future design and are not specific to PQ:

- The payload cipher is AES-128-GCM with **no AAD** (`b""` at both call sites).
  The header — sender device id, per-recipient keys, IV — is not authenticated
  by the payload tag, and the recipient list is therefore not bound to the
  body. That is a conventional-cryptography finding about the current code, not
  something a PQ extension introduces, and it is recorded here only because an
  extension would inherit the format.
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
| G6 | PQ authentication treated separately from PQ establishment | A design that says what happens to the XEdDSA signed-prekey signature |
| G7 | A test plan with a real second implementation | Named interop peers and the exact transcript both sides must agree on |

G2 and G7 are the ones that block. No interop participant has been identified,
and a loopback test between two LunarWing stores proves only self-consistency,
not interoperability.

## Test plan for the current classical path

This is the part that is actionable now and does not require a protocol
decision. It is deliberately narrow: it pins the behaviour the inventory claims,
so that a future extension has a regression baseline and so the inventory's
evidence column stops citing files outside the build.

1. **Fix the inventory's evidence column.** Row 8 should cite the compiled
   modules and the vendored C sources above, and should say that `x3dh.rs` and
   `ratchet.rs` are not compiled. Until that is corrected, the row asserts an
   implementation that no build gate covers.
2. **Assert the negotiated primitives, not the library's capability.** A test
   that inspects a decrypted session and records the algorithm names, in the
   shape of the existing `ic/tests/ssh_kex_policy.rs` assertions, so the row is
   evidence rather than capability.
3. **Assert no key material in telemetry.** The inventory's telemetry table has
   no OMEMO row. Any OMEMO log line must carry algorithm names and presence
   flags only, verified the way `ic/src/net/tls_kex.rs` verifies its own rows.
4. **Keep the fail-closed direction.** A malformed or unexpected bundle already
   causes the recipient to be skipped rather than silently downgraded; a test
   should pin that, so an extension cannot regress it.

Steps 1 to 4 shipped under #1154, each in one file:

1. Row 8 of the inventory now cites the compiled modules and the vendored C
   sources, and says that `x3dh.rs` and `ratchet.rs` are not compiled.
2. `ic/src/channels/xmpp/omemo/pq.rs` names the negotiated profile, each name
   pinned to the C source that selects it, with a no-key-material test on the
   rendered profile. It deliberately exposes no policy knob — see the module
   doc.
3. The inventory's telemetry section now states that OMEMO has no telemetry
   row and names the three tests that stand in for a per-session observation.
4. `omemo::tests::established_session_negotiates_the_version_the_profile_assumes`
   reads the session version back from a real established session, and
   `omemo::tests::a_rejected_bundle_never_downgrades_to_a_session` pins that a
   bundle with a tampered signed-prekey signature is refused with a reason and
   leaves no session behind.

One limit on step 2 is worth stating plainly: libsignal-protocol-c exposes a
session version and serialized message bytes, but no algorithm-identifier field,
so the algorithm names cannot be *read back* from a live session the way the
SSH, TLS and PostgreSQL rows read their negotiated result. The profile is a
source-pinned claim with a version assertion behind it, not a per-session
observation. Making it one would mean either parsing the library's internal
protobuf state or a protocol change, and both are out of scope.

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
WireGuard/OMEMO protocol changes, no version pinning. This plan adds the
inventory correction and the gate list to those non-goals; it does not reopen
#1052, #1053 or #1054.
