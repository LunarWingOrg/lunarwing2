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

**Status as of 2026-12-19, second #1240 pass:** the four gates that need a
*written design* now have one — G1, G3, G5 and G6 are written up in
[Extension design](#extension-design-g1-g3-g5-g6), against the peer's
specification as it stands at revision 0.0.16. That is the artefact each of
those gates asks for, so each moves from "not written" to **design written,
decision open**: the namespace choice (G1) and the hybrid-identity decision (G6)
are maintainer calls, not defaults an agent may pick. G2 and G7 do not move —
they are blocked on the session library, and this pass found a *second,
independent* reason, recorded in
[Why the library is a hard dependency, not a convenience](#why-the-library-is-a-hard-dependency-not-a-convenience).
No PQ wire code was written. The one code change in this pass closes a review
finding against the G4 slice: a set-but-unparseable `LUNARWING_OMEMO_KEX_POLICY`
is now reported once at construction instead of defaulting silently.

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
| G1 | Versioned namespace distinct from `eu.siacs.conversations.axolotl` | **Design written, decision open** | Written in [G1](#g1-versioned-namespace). The namespace decision itself is a maintainer call: adopting `urn:monocles:omemo-pq:1` means adopting a third-party client's namespace and its churn. |
| G2 | Bundle format with PQ material, plus a peer that parses it | **Open, blocked** | A peer exists, and its bundle format is now written down in [G2](#g2-bundle-format-what-a-peer-would-have-to-parse) — but LunarWing can neither produce nor parse it with what it vendors. See [Why the extension is still not implemented](#why-the-extension-is-still-not-implemented). |
| G3 | Capability discovery with the downgrade rule written down | **Design written** | Written in [G3](#g3-capability-discovery-and-the-downgrade-rule). The classification half is code (G4); discovery itself is not implemented because there is no stack to discover. |
| G4 | Downgrade rule never silently reinterprets a failed PQ negotiation as success | **Discharged** | `ic/src/channels/xmpp/omemo/pq.rs`: [`OmemoKexPolicy`], [`OmemoKexVerdict`], [`classify_omemo_kex`], [`OmemoManager::enforce_kex_policy`], on the inventory's own `hybrid-first` / `hybrid-required` / `classical-only` scale. |
| G5 | Migration behaviour for existing sessions and persisted state | **Design written** | Written in [G5](#g5-migration-of-existing-sessions-and-persisted-state), against the peer's §1.2 stack-separation rules and §7.6 retained-key purge. |
| G6 | PQ authentication treated separately from PQ establishment | **Design written, decision open** | Written in [G6](#g6-post-quantum-authentication-is-a-separate-decision). The peer made a hybrid identity mandatory; whether LunarWing follows is a maintainer decision, and it is larger than this plan originally assumed. |
| G7 | Test plan with a real second implementation | **Open, blocked** | Named peer: monocles chat. The transcript bytes both sides must agree on are now written down in [G7](#g7-test-plan-the-transcript-both-sides-must-agree-on), with the peer's own known-answer vectors — but LunarWing cannot produce one. See below. |

A gate marked **design written** has the artefact its row in
[Gates before implementation](#gates-before-implementation) asks for. It is not
discharged: G1 and G6 also need a maintainer decision, and none of G1, G3, G5 or
G6 can be *tested* while G2 and G7 are blocked. No gate moved to Discharged in
this pass, and no PQ wire code exists.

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

### Why the library is a hard dependency, not a convenience

The peer's §5.3 settles a question this plan previously left open, and it makes
the blocker stricter than "we vendor an old libsignal". The proto-XEP **does not
define its own PQXDH key schedule.** The KEM encapsulation, the DH
concatenation, the associated-data construction and the binding of the KEM
shared secret into the session secret are all performed inside libsignal. The
document is explicit that the concrete parameters — the KDF hash, the HKDF
`info` label, the salt, the curve and the transcript encoding — are those
compiled into the libsignal release in use, and are *not* chosen by the
proto-XEP:

> Consequently, **interoperability under this proto-XEP is defined against other
> libsignal-based OMEMO2 implementations** that share the same PQXDH
> parameterisation. A from-scratch reimplementation MUST reproduce libsignal's
> PQXDH parameters exactly (it cannot derive them from the bundle XML alone).

That is a stronger statement than it first appears, and it closes the obvious
escape hatch. `ml-kem` 0.3.8 is vendored under `ic/vendor/ml-kem/` and could
perform FIPS 203 encapsulation locally — but a locally computed `SS` would then
have to be folded into a key schedule whose parameters we would have to guess,
and a wrong guess produces a session that fails *silently at the symmetric
layer* rather than at a signature check. The inventory's "evidence, not
capability" rule applies with full force here: there is no way to claim a PQ
OMEMO path that we cannot show completing a session.

The peer makes the same point about its own digests. §7.5 requires that every
transcript and digest of the profile be built by exactly one implementation — in
the fork's Rust code — and states that neither reference client reimplements
one. Adopting this profile therefore means adopting the fork, not implementing
its specification.

## Extension design (G1, G3, G5, G6)

The four gates that ask for a *written design* are written here. Source of
truth for the wire details is the peer's
[proto-XEP `docs/proto-xep-omemo-pqxdh.md`](https://codeberg.org/monocles/monocles_chat/src/branch/master/docs/proto-xep-omemo-pqxdh.md)
at **revision 0.0.16** (2026-12-06), fetched and read for this pass. Section
numbers below (§4.3, §4.9.1 …) refer to that document. Anything quoted from it
is the peer's text, not a LunarWing decision.

A caution that shapes every section: the peer's own revision history records a
**wire change** at 0.0.13 and breaks compatibility between its own releases
(the client changelog cites 0.0.14 against a document that now reads 0.0.16).
This profile is a moving target with a single implementer. Every design below is
therefore pinned to revision 0.0.16 and must be re-read before any of it is
implemented.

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
plus seven new children:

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

**Discovery, as the peer defines it.** There is no disco#info feature and no
separate PEP capability node. Support is signalled by the presence of the
`urn:monocles:omemo-pq:1:bundles` PEP node, and routing on receive follows the
*container's namespace*, not the availability of a session.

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

LunarWing's G4 code already makes property 1 structural — `enforce_kex_policy`
runs at the top of `encrypt`, before any ciphertext or session exists — but it
can only classify, because there is no discovery to feed it. Properties 2 and 3
are design constraints on a stack that does not exist here; they are recorded so
that a future implementation does not have to rediscover them.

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
- **Archive, do not delete, on upgrade.** The legacy store is what still
  decrypts history. Migrating to a PQ stack must leave the legacy store readable;
  a conversation that upgrades keeps its old ciphertext.

The migration behaviour that follows for LunarWing, stated so it can be
implemented rather than re-derived:

1. **The legacy store is immutable and permanent.** Nothing in a PQ stack
   writes to `omemo_store_dir`, and nothing deletes from it. Its identity key
   and prekeys keep serving legacy peers for as long as they exist.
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
handshake does not authenticate the bundle. Closing the authentication gap means
one of two things, and this is the maintainer decision:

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
  limitation, not left to be inferred, and the inventory's wording must not
  claim PQ authentication.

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

Two receiver rules are easy to get wrong and are recorded for that reason. The
JID must be taken **exactly as written** — the `<keys jid>` attribute value with
only a resource part removed, without parsing or re-normalising it as a JID, and
without merging `<keys>` blocks that name the same JID — because a receiver that
rebuilt the list from normalised JIDs computes a different transcript whenever
normalisation changes a JID, and refuses a genuine message. And entries whose
`rid` or content does not parse are left out by sender and receiver alike.

**What a future interop test must cover**, when a session library that can
complete a PQXDH handshake is available: (1) the three known-answer vectors
above, reproduced byte-exactly; (2) a session established against a real
monocles chat client over a real server, not a loopback; (3) refusal of a
bundle lacking KEM material; (4) refusal of a pre-key message lacking
`<pq-auth>`; (5) refusal of a bundle whose `<pq-ik>` does not match a pinned
key; (6) the cross-stack routing rule of G3 property 2.

### What #1240 did land

- G4, as code: a fail-closed policy classification on the inventory's existing
  three-valued scale, with negotiated-algorithm telemetry that logs algorithm
  names only.
- The classical path is unchanged. `OFFERS_POST_QUANTUM` is still `false`, and
  the const assertion beside `PROFILE` still fails the build if that is flipped
  without the gates above being cleared.
- A review finding against the G4 slice, closed: a set-but-unparseable
  `LUNARWING_OMEMO_KEX_POLICY` used to collapse into the default with no report
  path. [`OmemoKexStartup`] now mirrors `TlsKexStartup` in
  `ic/src/net/tls_kex.rs` (the WI#1092 pattern) and
  [`OmemoManager::new`] logs it once, at construction — the "would repeat per
  message" rationale in the old doc comment did not apply to a constructor.
- The written designs above for G1, G3, G5 and G6, against the peer's
  specification at revision 0.0.16.

[`OmemoKexPolicy`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoKexVerdict`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`classify_omemo_kex`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoManager::enforce_kex_policy`]: ../../ic/src/channels/xmpp/omemo/pq.rs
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
   [`OmemoKexStartup::resolve`] for unset, empty, configured and typo inputs:
   a typo keeps the default policy *and* reports the raw value, and
   `unrecognised` is `None` for every input that parses.

## Out of scope

- Any change to the OMEMO wire format, namespace, bundle format or key
  schedule, including behind a feature flag.
- Any local ML-KEM, hybrid-X3DH or PQXDH implementation. The vendored `ml-kem`
  0.3.8 stays unused here: the peer's §5.3 defines no key schedule of its own,
  so a locally computed shared secret could not be bound into a session that
  interoperates — see
  [Why the library is a hard dependency, not a convenience](#why-the-library-is-a-hard-dependency-not-a-convenience).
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
