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

**Status as of 2026-12-20, third #1240 pass:** G4 remains the only completed
gate. G2 and G7 still require a compatible session stack and a real client
exchange. G1 and G6 need maintainer decisions; the G3 and G5 designs need
review and testing. This pass added a standalone verifier and made no runtime
changes.

**Status as of 2026-12-20, fourth #1240 pass:** the G3 routing property is now
enforced in code. An inbound `<encrypted>` element whose namespace is not the
legacy one is refused before parsing, decrypting or plaintext fallback, instead
of falling through the payload finder and being delivered as cleartext. G4
remains the only gate marked Discharged; G2 and G7 are still blocked on a
compatible session stack and a real client exchange, and G1 and G6 are still
maintainer decisions. No PQ wire code was written and the shipped path remains
classical at every layer.

**Status as of 2026-12-21, sixth #1240 pass:** G4 was the only discharged gate,
and this pass found that its guarantee did not hold across the whole send path.
`enforce_kex_policy` runs at the top of `OmemoManager::encrypt`, but four sites
in `ic/src/channels/xmpp/mod.rs` can emit a **plaintext DM** without ever
calling `encrypt`: local publish failure, recipient-device lookup failure,
own-device lookup failure, and an empty recipient list. A daemon configured
with `LUNARWING_OMEMO_KEX_POLICY=hybrid-required` *and*
`XMPP_ALLOW_PLAINTEXT_FALLBACK=1` therefore still sent cleartext whenever a
bundle lookup failed or no recipient devices existed — the fail-closed setting
was bypassable by a second setting, and a plaintext DM is a stronger downgrade
than the classical session G4 was written to refuse. All four sites now consult
[`OmemoKexPolicy::permits_plaintext_fallback`], which overrides the channel
setting under `hybrid-required` only. **No gate moved and no gate was
discharged by this pass**: it closed a defect *inside* the one gate already
marked Discharged, rather than advancing any open one. G2 and G7 remain blocked
on a compatible session stack and a real client exchange; G1 and G6 remain
maintainer decisions; G3's discovery half is still unwritten. No PQ wire code
was written and the shipped path remains classical at every layer.

**Status as of 2026-12-21, fifth #1240 pass:** a review of the fourth pass
found that its account of the routing fix overstated what the old code did.
Corrected here and in the inventory: the old plaintext branch was **not** gated
by `allow_plaintext_fallback` — only the decrypt-failure and parse-failure
paths were — so a stanza with no *recognized* payload had its own `<body>`
accepted for a DM and for an unencrypted groupchat alike, whatever that setting
said. No ciphertext was ever extracted from the foreign element. A new test
covers the refusal with the fallback **disabled**, which the three existing
refusal tests did not. G3's discovery half remains unimplemented: nothing is
advertised over disco or PEP, and refusing a namespace is not evidence of a
negotiated post-quantum session. **No gate moved.** G4 is still the only
discharged gate; G2 and G7 remain blocked on a compatible session stack and a
real client exchange; G1 and G6 remain maintainer decisions. No PQ wire code
was written and the shipped path remains classical at every layer.

**Status as of 2026-12-21, seventh #1240 pass:** this pass closed the two open
items from the [sixth-pass review](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35604).
It made no change to the wire protocol and **moved no gate**; G4 remains the
only discharged one.

1. **The empty-recipient-list branch is now exercised for real.** The sixth
   pass's coverage test passed `no_recipients` to `maybe_fallback_plaintext_dm`,
   which takes an *existing* error; the actual branch has no error and builds
   its own, so the test never ran it. The branch is now
   [`no_recipients_plaintext_dm`], with three tests over the real function:
   kept under `hybrid-first` / `classical-only`, refused under
   `hybrid-required`, and refused under every policy when the channel disables
   the fallback.
2. **The claim is narrowed to outbound OMEMO DMs.** The four send-path sites
   are all in `build_outbound_dm_stanza`. Plaintext rooms are a separate
   channel setting with separate handling: `build_outbound_groupchat_stanza`
   has no plaintext substitute and errors when an encrypted room has no
   recipient devices, and a room outside `encrypted_rooms` is a plaintext
   groupchat by design, whatever `LUNARWING_OMEMO_KEX_POLICY` says.

G2 and G7 remain blocked on a compatible session stack and a real client
exchange; G1 and G6 remain deferred maintainer decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G3's discovery half is still unwritten. No PQ wire code was written and the
shipped path remains classical at every layer.

**Status as of 2026-12-21, eighth #1240 pass:** this pass implemented the
**discovery half of G3 as code**, which every earlier pass had recorded as
unimplemented. `disco#info` and the XEP-0115 caps hash derived from it now
advertise the OMEMO namespace this daemon can actually receive:
[`advertised_omemo_features`] builds the published set from
[`ADVERTISED_NAMESPACES`], the same list [`route_encrypted_namespace`] routes
on, so the advertisement and the receive path cannot drift apart.
[`advertises_namespace`] is `const`, and two compile-time assertions fail the
build if a namespace this path cannot process is ever advertised.

**No gate moved to Discharged.** G4 remains the only discharged gate. What G3
gained is a *classical* signal: [`advertises_post_quantum_omemo`] returns
[`OFFERS_POST_QUANTUM`], which is `false`, so no post-quantum feature and no
post-quantum PEP node is published. That is deliberate — publishing a PQ node
this daemon cannot receive would tell a peer to begin a session that cannot
complete. G3 stays **partial**, and G2 and G7 remain blocked on a compatible
session stack and a real client exchange; G1 and G6 remain deferred maintainer
decisions. No PQ wire code was written and the shipped path remains classical
at every layer.

- **Checked design inputs** against [revision 0.0.16][monocles-spec]
  (`f2bfba88d`) and the peer's fork. The §1.2 legacy-v0.3 incompatibility,
  §4.9.4 mandatory hybrid identity,
  §7.1 API mapping, §7.5 `pq_kem_binding` sharing advice, §7.6 retained-key
  purge and the §11 diagnostic disco features all hold as written.
- **Reproduced the three published G7 examples** with the
  [standalone verifier](../../ic/scripts/verify-omemo-pq-transcripts.py).
  Mutation testing then established which conventions those vectors actually
  pin: they do **not** pin the `(JID, rid, DIGEST)` sort order, resource
  stripping or KEM-MANIFEST document order, so they are not sufficient as an
  interop oracle on their own. See
  [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on).
- **Recorded the peer's payload layer (§5.4, §5.5), which the written designs did
  not cover** and which is a second, independent wire incompatibility. See
  [Scope of the peer's profile](#scope-of-the-peers-profile-and-what-the-designs-below-do-not-cover).
- **Checked the dependency inventory.** The tree contains ML-KEM-1024,
  ML-DSA-87, SHA3-512 and KMAC256 source. The default build omits the
  `aws-lc-rs` feature for ML-DSA context strings and the `tiny-keccak` KMAC
  feature. The shipped OMEMO stack integrates none of these for the peer
  profile. See
  [What a LunarWing stack would have to add](#what-a-lunarwing-stack-would-have-to-add).
- **Recorded two requirements the designs omitted**: the peer's §7.7 MUST to
  serialise session access per account, and the 0.0.16 heal and members-only
  receiver rules. See [G5](#g5-migration-of-existing-sessions-and-persisted-state).
- **Corrected the `DeviceId` widening claim** against the fork's own source.

No PQ wire code was written and no gate moved to Discharged. The shipped path is
unchanged and remains classical at every layer.

**Status as of 2026-12-22, ninth #1240 pass:** this pass closed the three open
items from the [eighth-pass review](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_36087),
which was written against the final merged line numbers and so differed from
both MR heads. It changed no behaviour, added no test and **moved no gate**;
G4 remains the only discharged gate.

1. **The missing link definition was added.**
   [`OmemoKexPolicy::permits_failed_negotiation_fallback`] was referenced in
   prose with no definition, so it rendered as literal bracket text. It now
   resolves to the declaration in `pq.rs`.
2. **`OmemoKexStartup::resolve` pointed at a stale anchor.** `#L293` predated
   the receive predicate; the link now targets the function declaration.
3. **The two receive-gate comments now separate the inbound shapes.** Both said
   an inbound stanza that never claimed OMEMO "keeps whatever
   `allow_plaintext_fallback` decides". No such stanza reaches the gate: the
   no-payload branches read the `<body>` directly, and only the
   `decrypt_failure` and `parse_failure` branches call
   `receive_plaintext_fallback_body`, where the channel setting and the KEX
   policy both apply. Both comments now name the two shapes and say which one
   the gate governs. Delivery behaviour is deliberately unchanged.

The `disco#info` IQ node omission the eighth-pass review found is tracked
separately as [#1271](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1271)
and is not part of this plan's wire-format scope. G3 remains **partial**:
discovery advertises the classical namespace only. G2 and G7 remain blocked on
a compatible session stack and a real client exchange; G1 and G6 remain
deferred maintainer decisions. No PQ wire code was written and the shipped path
remains classical at every layer.

**Status as of 2026-12-22, tenth #1240 pass:** this pass closed the one
non-blocking item the
[ninth-pass review](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_36149)
left — the two stale `pq.rs` anchors — and
then made **one runtime change, inside G5 rather than towards an open gate**.
G5's row is *Design written*, and its point 6 records the peer's §7.7 MUST to
serialise session access per account as "a property of a stack LunarWing does
not have, so it is a design input rather than a finding against the shipped
code". That last clause was wrong, and the error is worth stating precisely
because it is the reason nothing had tested for it.

LunarWing does have a persisted session stack, and it was **not** serialised:

- `libsignal-protocol-c` does take a lock — `session_cipher.c:121,270,333,392,731,762`
  and `session_builder.c:211` call `signal_lock` around each operation.
- That lock belongs to the `signal_context`, and `OmemoStore::open_signal_state`
  builds a **fresh** `Context` per call (`omemo/store.rs:295–305`).
- Every store operation goes through `run_blocking`, which spawns its own
  blocking task.

So the library serialised nothing across two calls, and the two calls were free
to interleave. Each `encrypt`/`decrypt` loads a session record, advances the
ratchet and stores it back, so two concurrent calls on one session can lose a
ratchet step — exactly the peer's §7.7 failure mode, on the shipped path.

`OmemoManager` now carries an `Arc<tokio::sync::Mutex<()>>` held inside the
blocking closure: the innermost lock, released before the caller resumes, so
no diagnostic `RwLock` is ever taken while it is held, and clones of a manager
share it. The wire format, the policy default, every refusal and the classical
profile are unchanged.

**Ownership corrected on 2026-12-23 (eleventh pass).** The tenth pass built that
lock inside the constructor, which made it a property of the manager value
rather than of the account. The bridge can construct two channels for one
account before either publishes its configuration, so two managers over one
store directory carried two mutexes and could still interleave on one session
record. Managers now resolve a process-wide lock for the canonical `v2`
directory **before** the first state read. The tests cover concurrent first
opens, path aliases, replacement managers, independent stores and retries.

**No gate moved.** G5's artefact is a stated upgrade path for sessions
established before the extension, which still does not exist; G5 stays
**Design written**. This pass corrected a claim *inside* G5 that had been
recorded as not applicable to LunarWing, in the same shape as the sixth pass's
correction inside G4. G4 remains the only discharged gate; G1 and G6 remain
deferred maintainer decisions; G2 and G7 remain blocked on a compatible
session stack and a real client exchange. No PQ wire code was written and the
shipped path remains classical at every layer.

**Status as of 2026-12-26, seventeenth #1240 pass:** the inbound G3 reader now has
the boundary work item #1240's wiring-readiness bullet asks for. The earlier
passes recorded that [`PeerOmemoCapabilities::from_features`] has no production
caller; a note saying so is not a boundary, because any `use` of the module
would have compiled a production caller into the shipped binary. The reader, its
`impl` and the peer-side post-quantum namespace constants are now compiled only
under `cfg(test)`, so a production build cannot name them at all and wiring a
peer's `disco#info` into a send or receive decision fails to compile rather than
passing a review. Two negative controls keep that from eroding: this module's
own definitions must each carry `#[cfg(test)]` in each definition's own attribute
block, and no other module under `ic/src` may reference the test-only names. The
downgrade rule and its seven tests are unchanged — they now live in the test
build only, which is where they were already exercised.

**No gate moved, and none was expected to.** G4 remains the only discharged
gate; G3 stays **partial**, now with an enforced boundary rather than a
documented one; G5 stays partial with crash recovery merged; G1 and G6 remain
deferred maintainer decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G2 and G7 remain blocked on a compatible session stack and a real client
exchange. No PQ wire code was written, `OFFERS_POST_QUANTUM` is unchanged, the
production profile-transition list is still empty, and the shipped path remains
classical at every layer.

**Status as of 2026-12-26, eighteenth #1240 pass:** this pass closed the
seventeenth pass's two review notes and did the work the work item's next batch
asks for on the two items that do not need a second stack. **No gate moved.**

- **BJZ-1 and BJZ-2.** The source scan and its control share a matcher. It
  skips blank lines and lines starting with `//` after leading whitespace.
  Names in trailing comments still count. Each gated definition must carry
  `#[cfg(test)]` in its own attribute block; a derive can follow the gate.
- **G5's upgrade matrix gained the cases it was missing that a single stack can
  cover:** a backup taken before an upgrade and restored after it serves the
  original identity, pins and sessions; an import over an existing store is
  refused and changes nothing; and a completed transition never serves a retired
  prekey or session after a reopen. All three are test-only, like the transition
  they exercise. See [G5](#g5-migration-of-existing-sessions-and-persisted-state).
- **Local device IDs.** Earlier releases could persist a configured ID above
  `2^31−1`. The store checks `XMPP_OMEMO_DEVICE_ID` before recovery. After
  recovery it checks the ID read from `v2/identity.json` before any profile
  migration or envelope repair. A stored ID outside `1..=2^31−1` fails the
  open with `InvalidDeviceId` even with automatic selection or a valid override.
  The account keeps its identity, sessions and peer pins. Only when the `v2`
  identity is absent does the store read and check a root `identity_key.json`.
  Zero in the configuration or legacy file permits automatic selection.
- **G2 and G7 are pinned to named builds instead of a candidate.** See
  [Independent-client harness](#independent-client-harness-g2g7). The peer is
  identified; the gates stay blocked because LunarWing's session library cannot
  produce or consume the peer's bundle, and because no exchange has been run.

**Status as of 2026-12-26, nineteenth #1240 pass:** this pass did the three G5
items the work item's next batch asks for, in the order it lists them, and gave
G2/G7 a runnable preflight. **No gate moved.**

- **Per-conversation selection is persisted, never inferred (G5 item 1).**
  `pq::ConversationStack` names the two stacks a selection record may hold, and
  the test-only `stack_selection` module in `store.rs` persists the choice per
  conversation in `legacy/conversation-stacks.json` under the test account —
  deliberately outside `v2`, so a profile migration cannot retire, move or
  rewrite it. Two conversations on one account are used: one stays classical,
  the other is explicitly switched to the test profile, and two reopens serve
  each conversation from the same store. A conversation with no record and one
  with an explicit legacy record are both served by the legacy path. Selection
  is read from the record alone — sessions staged in either store never decide
  it. An invalid choice is refused without creating a record, and an
  unavailable selected store is refused with no silent fallback.
- **Isolation is proven in both directions (G5 item 2).** Distinct roots,
  identities, device IDs, device lists, bundle caches, prekey pools and PEP
  node names: the legacy `eu.siacs.conversations.axolotl.devicelist` / `.bundles`
  and the peer's §4.2 `urn:monocles:omemo-pq:1:devices` / `:bundles`. One peer
  address is reused across both stores, so any cross-store lookup would surface
  as the wrong record: each store serves only its own session and pin, and a
  peer present only in the second store is invisible to the legacy stack.
  Switching a conversation away leaves the legacy session and pins
  byte-identical, and switching back cannot consume a second-store record. The
  second stack is a clearly labelled test double (`SecondStackTestDouble`) that
  reuses the classical record format at its own root; it is **not** a
  post-quantum stack and cannot discharge G2 or G7.
- **Recovery and backup (G5 item 3).** An absent selection file defaults to
  legacy. A present file must contain the named `selections` map. Malformed
  records block reads and updates without changing either store. Interrupting
  a write at any of three points leaves the committed record and permits a
  retry after cleanup. The backup test restores both roots and the selection
  into a fresh account, resolves both conversations twice and compares the
  original and restored records. Import over a live account is refused.
- **G2/G7 gained an offline preflight and a runbook.**
  `ic/scripts/omemo-pq-interop-preflight.py` reports fixture results, local
  file and tool presence, and text matches in the vendored Rust sources.
  The [runbook](../ops/OMEMO_PQ_INTEROP_RUNBOOK.md) separates these checks
  from operator verification of the device, server and session implementation.
  The three fixtures reproduce. The exchange remains blocked (exit `2`).

**No gate moved, and none was expected to.** G5 stays **partial**: what it
gained is a checked per-conversation selection, an isolation proof and a
recovery matrix, all against a test double, while the gate's own artefact — an
upgrade path for sessions established before *the extension* — still needs a
compatible second stack. G4 remains the only discharged gate; G3 stays partial;
G1 and G6 remain deferred maintainer decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G2 and G7 remain blocked on a compatible session stack and a real client
exchange. No PQ wire code was written, `OFFERS_POST_QUANTUM` is unchanged, and
the shipped path remains classical at every layer.

**Status as of 2026-12-27, twenty-first #1240 pass:** this pass did the three
items the work item's next batch asks for, and gave G2/G7 a *compatible
implementation of the bundle half* in an isolated test build. **No gate moved.**

- **A compatible §4.3 implementation now produces and consumes the pinned
  bundle (G2, task 1).** `ic/src/channels/xmpp/omemo/pq_bundle.rs` is a
  test-only module that writes all seven §4.3 child elements with real
  ML-KEM-1024 and ML-DSA-87 key material and verifies them under the peer's own
  §4.9.2 receiver rules. Production and consumption are shown **separately**:
  the consumer parses the document and recomputes `KEM-BINDING` and the §4.9.1
  transcript from the fetched fields, never from the producer's state. Both of
  the peer's §4.9.1 known-answer vectors and the §4.9.3 hybrid-fingerprint
  vector are reproduced by this module's own encoder, so the encoding is checked
  against the peer's bytes rather than against a restatement of them. See
  [the G2/G7 harness](#independent-client-harness-g2g7).
- **The refusals are exercised, not assumed.** Substituting the last-resort KEM
  key or any one-time KEM key fails the transcript checks even when the
  substituted key carries its own valid signature; a planted `<pq-ik>` next to a
  device's genuine classical material is refused by `<ik-sig>`; a `<pq-sig>`
  under another FIPS 204 context is refused; each tampered signature is refused
  by its own check; and a bundle missing KEM material or a hybrid identity is
  refused rather than treated as a classical peer (§4.3.2, §4.9.4).
- **The 18-case upgrade matrix is rerun at this revision (G5, task 5).** Six
  prior-release stores — persisted IDs `1`, `42`, `2147483647`, `2147483648`,
  `2147483649` and `4294967295` — are each reopened with requested IDs `0`, `42`
  and `7`. Every in-range ID is preserved whatever is requested, every
  out-of-range ID is refused naming that ID, and all 18 combinations leave the
  store's files unchanged. This is the current revision's result; the earlier
  matrix at
  [note 37111](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_37111)
  covers !3528 only.
- **Dave's selection is persisted explicitly (BKM-3).** The restore test now
  writes a `Legacy` record for the second conversation instead of relying on the
  missing-key default, and checks the saved record byte for byte on each of the
  two reopens, so a restore that silently lost the entry cannot pass as a
  persisted choice.

**What this does not discharge.** `pq_bundle.rs` is the bundle half only. It
performs no PQXDH key agreement, no post-quantum ratchet step and no session
establishment, because the vendored `libsignal-protocol` 0.1.0 store cannot
carry KEM material in a `PreKeyBundle` — the gap
[the interface table](#independent-client-harness-g2g7) names. It contacts no
peer, and a LunarWing-to-LunarWing round trip is explicitly not evidence. **G2
and G7 remain blocked**, G1 and G6 remain deferred maintainer decisions, G3 and
G5 stay partial, and G4 remains the only discharged gate. `OFFERS_POST_QUANTUM`
is unchanged, production advertises and routes only
`eu.siacs.conversations.axolotl`, and every item in `pq_bundle.rs` is behind
`#[cfg(test)]` so a production build cannot name it.

**Status as of 2026-12-25, sixteenth #1240 pass:** this pass closed the
fifteenth pass's review and made **no code change at all**. Two documentation
defects were fixed: the crypto inventory's inbound discovery bullet had been
inserted into the middle of the outbound discovery bullet, leaving the
`OmemoManager::new` KEX-policy resolution sentence attached to
[`PeerOmemoCapabilities`], which resolves no policy — that tail is back under
the outbound bullet. And the plan now records, where a reader will meet it,
that [`PeerOmemoCapabilities::from_features`] has **no production caller**: it
is a library capability with no runtime path, its seven tests are its only
callers, and wiring it to a live peer's `disco#info` is deferred to the G2/G6
stack decision because the only thing a caller could do with the value today is
log a claim this daemon cannot act on.

**No gate moved, and none was expected to.** G4 remains the only discharged
gate; G3 stays **partial**; G5 stays partial with crash recovery merged; G1 and
G6 remain deferred maintainer decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G2 and G7 remain blocked on a compatible session stack and a real client
exchange. No PQ wire code was written, `OFFERS_POST_QUANTUM` is unchanged, and
the shipped path remains classical at every layer.

**Status as of 2026-12-25, fifteenth #1240 pass:** the *inbound* half of G3's
discovery signal is now code. Every earlier pass recorded G3's discovery as
something this daemon publishes; nothing in the tree read a **peer's** OMEMO
signal at all, so the gate's "explicit disco signal with the downgrade rule
written down" had no reader to be explicit to.
[`PeerOmemoCapabilities::from_features`] parses a peer's `disco#info` feature
set, matching exactly and case-sensitively on the same terms
[`advertises_namespace`] uses, and records two separate facts: whether the peer
advertises the legacy namespace, and whether it claims a post-quantum profile.
The downgrade rule is stated against that signal by
[`PeerOmemoCapabilities::downgrade_verdict`], which returns the same
classification [`classify_omemo_kex`] produces and deliberately does **not**
let a peer's claim enter it. A peer advertising `urn:monocles:omemo-pq:1`
therefore does not turn this path's classical session into a fallback: under
`hybrid-required` it stays `Downgraded`, whatever the peer advertised. That is
the property G4 names — a failed post-quantum expectation is never reported as
a successful negotiation — now tested against a real signal rather than only
against this path's own offer. Seven tests cover it, including the exact-match
cases and the assertion that reading a claim never causes one to be advertised
back or routed.

**No gate moved.** G3 stays **partial**: the signal this daemon reads is
unauthenticated diagnostics in the peer's own specification, whose presence
cannot establish protection or authorize a downgrade, and the authenticated
decision still needs a valid bundle with a hybrid identity — G2 and G6. The
published side remains classical only. G4 remains the only discharged gate; G5
stays partial with crash recovery merged; G1 and G6 remain deferred maintainer
decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G2 and G7 remain blocked on a compatible session stack and a real client
exchange. No PQ wire code was written, `OFFERS_POST_QUANTUM` is unchanged, and
the shipped path remains classical at every layer.

**Status as of 2026-12-23, twelfth #1240 pass:** the classical store writes
[`pq::PROFILE_TAG`] and rejects unknown or malformed tags before changing any
records. G5 point 4 permits replacement of retained material only for a
reviewed source and destination pair. No earlier tagged profile has shipped,
so the only transition exercised today is a test fixture.

**No gate moved.** G5 stays **Design written**: its artefact is an upgrade path
for sessions established before *the extension*, and there is still no second
stack to upgrade from or to. G4 remains the only discharged gate; G3 stays
partial; G1 and G6 remain deferred maintainer decisions
([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555));
G2 and G7 remain blocked on a compatible session stack and a real client
exchange. No PQ wire code was written and the shipped path remains classical at
every layer.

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
| Signal session key derivation | HKDF-SHA256 for root and message keys; HMAC-SHA256 for symmetric chain advancement | `ratchet.c:118–136,163–195,228–239,300–332`; `hkdf.c` |
| Signal v3 encryption | AES-256-CBC with PKCS#7 padding, 32-byte cipher key | `session_cipher.c:804` selects `SG_CIPHER_AES_CBC_PKCS5`; `store.rs:305` installs `DefaultCrypto`, which uses `Pkcs7` in `ic/vendor/libsignal-protocol/src/crypto/native.rs:102–109` |
| Signal v3 authentication | HMAC-SHA256 over the sender and receiver identity keys followed by the serialized Signal message; 32-byte MAC key, first **8 bytes** of the MAC transmitted | `signal_protocol_types.h:84–85`; `protocol.c:10,455–507` |
| Signed prekey | 64-byte Curvesig signature over the serialized signed prekey public key, not the entire bundle | `key_helper.c:225–237` signs and `session_builder.c:231–247` verifies via `curve.c:550,573` (`curve25519_verify` / `curve25519_sign` in `curve25519/ed25519/additions/curve_sigs.c`) |
| Payload | AES-128-GCM with a fresh random 16-byte key, an independently random 12-byte IV as nonce and empty AAD. Each recipient's Signal session transports the key and 16-byte tag; the header carries the IV. | `omemo/mod.rs:352–366,431,481` (send), `558–574` (recover key and tag, decrypt) |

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
| G2 | Bundle format with PQ material, plus a peer that parses it | **Open, blocked** | [G2](#g2-bundle-format-what-a-peer-would-have-to-parse) describes the peer's bundle, and the peer that parses it is now pinned to a named build — see [Independent-client harness](#independent-client-harness-g2g7). The shipped OMEMO stack still cannot produce or consume it. See [Why the extension is still not implemented](#why-the-extension-is-still-not-implemented). |
| G3 | Capability discovery with the downgrade rule written down | **Partial: routing and published discovery enforced, classical only; the inbound reader is test-only and enforced as such** | Written in [G3](#g3-capability-discovery-and-the-downgrade-rule). The classification half is code (G4), the namespace-routing half is code ([`route_encrypted_namespace`] refuses every foreign namespace on the receive path), and the **discovery** half is now code on both sides: `disco#info` and the caps hash advertise [`ADVERTISED_NAMESPACES`], derived from that same routing list, and [`PeerOmemoCapabilities`] reads a **peer's** advertised features and states the downgrade rule against them. What discovery advertises is the legacy namespace alone — [`advertises_post_quantum_omemo`] is `false`, so no PQ capability and no PQ PEP node is published. G3 stays partial because a classical signal is not the PQ signal the gate's row is about, and because the features it reads are unauthenticated diagnostics that cannot authorize a downgrade. Since 2026-12-26 the inbound reader is compiled only under `cfg(test)`, so no production build can name it and no production caller can exist — the boundary is enforced by the compiler rather than recorded in prose. |
| G4 | Downgrade rule never silently reinterprets a failed PQ negotiation as success | **Discharged** | `ic/src/channels/xmpp/omemo/pq.rs`: [`OmemoKexPolicy`], [`OmemoKexVerdict`], [`classify_omemo_kex`], [`OmemoManager::enforce_kex_policy`], on the inventory's own `hybrid-first` / `hybrid-required` / `classical-only` scale. |
| G5 | Migration behaviour for existing sessions and persisted state | **Design written; partial implementation** | [G5](#g5-migration-of-existing-sessions-and-persisted-state) covers the classical store's tag validation, test-only migration pair (§7.6), per-account locking (§7.7), crash recovery, and — since 2026-12-26 — a backup-restore, retained-material and device-ID boundary. Since the nineteenth pass it also covers a persisted per-conversation stack selection, an isolation proof across two stores with a labelled test double, and a recovery matrix for the new record — all test-only. An upgrade path for sessions predating the extension still requires a compatible second stack. |
| G6 | PQ authentication treated separately from PQ establishment | **Design written, decision open** | Written in [G6](#g6-post-quantum-authentication-is-a-separate-decision). The peer made a hybrid identity mandatory; whether LunarWing follows is a maintainer decision, and it is larger than this plan originally assumed. |
| G7 | Test plan with a real second implementation | **Open, blocked** | [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on) records the monocles chat examples, and the named build both sides must agree with is pinned in [Independent-client harness](#independent-client-harness-g2g7). A live exchange between LunarWing and that client is still required. |

A gate marked **design written** has the artefact its row in
[Gates before implementation](#gates-before-implementation) asks for. It is not
discharged: G1 and G6 also need a maintainer decision, and none of G1, G3, G5 or
G6 can be *tested* while G2 and G7 are blocked. No gate moved to Discharged in
this pass, and no PQ wire code exists. The 2026-12-21 pass moved no gate either;
it corrected the record of what the routing fix closed and added one test.
The later 2026-12-21 pass moved no gate to Discharged either: it implemented the
discovery half of G3 as code, in classical form only.

**Evidence reviewed on 2026-12-20** against revision 0.0.16 and the fork's
source:

- **G2** — the shipped session library lacks PQXDH and the peer's hybrid
  identity support. The separate payload layer also needs KMAC256. Vendored
  primitive implementations alone do not supply either integration. See
  [Scope of the peer's profile](#scope-of-the-peers-profile-and-what-the-designs-below-do-not-cover).
- **G5** — the design now also records the peer's §7.7 MUST to serialise session
  access per account, and the 0.0.16 heal and members-only receiver rules. The
  gate stays **Design written**: these are requirements a future stack inherits.
  The §7.7 serialisation is no longer only a requirement a future stack inherits
  — the tenth pass found the shipped legacy path did not satisfy it either, and
  fixed that. See [G5](#g5-migration-of-existing-sessions-and-persisted-state).
- **G7** — the verifier matches the three known-answer fixtures. A real
  client exchange remains outstanding.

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
- a `DeviceId` constructor that accepts values beyond Signal's `1..=127`.

Three distinct rules matter for device IDs:

- **Generation.** [XEP-0384 0.9.1 §5.1](https://xmpp.org/extensions/attic/xep-0384-0.9.1.html#usecases-setup)
  specifies a random, account-unique ID in `1..=2^31−1`. A cap of 127 would
  exclude valid IDs.
- **Representation.** [§11](https://xmpp.org/extensions/attic/xep-0384-0.9.1.html#schema)
  declares `device/@id`, `header/@sid` and `key/@rid` as `xs:unsignedInt`.
  This wider XML type does not change the generation rule.
- **Peer input.** The [fork's constructor at `a06359b29`](https://codeberg.org/monocles/pq-omemo-2/src/commit/a06359b299fa9b94281fa1beebd3465664cc93d1/rust/core/src/address.rs#L692-L714)
  accepts `1..=u32::MAX`. Neither the XML type nor that implementation
  establishes a requirement to accept peer IDs above `2^31−1`. The pinned
  profile specifies no such requirement. Wider acceptance remains a
  compatibility decision for a future stack.

The profile specifies capabilities independently of library versions (§11,
point 3). These include FIPS 203 ML-KEM-1024 with key tag `0x0A` (incompatible
with Round-3 Kyber-1024), SPQR, the specified transcript versions and mandatory
hybrid identity. LunarWing would need a separate OMEMO2-derived SCE stack for
that profile alongside its legacy stack. The fork is one implementation option;
an independent stack meeting the same requirements is another.

A LunarWing-to-LunarWing loopback would not discharge G7 even if the library
supported it: the gate names a real second implementation for exactly this
reason.

### Independent-client harness (G2/G7)

Earlier passes named monocles chat a *candidate*. The work item's next batch
asks for a pinned build and a session implementation, and that is now recorded
here. **None of this discharges G2 or G7**: what follows identifies the peer and
states the exact compatibility gap, which is the most either gate can be given
while LunarWing's session library cannot produce or consume the peer's bundle.
No live exchange was run, and no LunarWing code was changed to make one
possible.

**The client build, pinned.** All three rows were read from the peer's own
repository on 2026-12-26.

| What | Pin |
|---|---|
| Client | monocles chat **v2.3.2**, release commit `f2bfba88dbf229b6d65f490d9aba8c7a41efe590` (2026-12-07), F-Droid version code 20804 |
| Session implementation | [`monocles/pq-omemo-2`][monocles-fork], a libsignal fork; `deps/libsignal` submodule of the same client commit |
| proto-XEP revision | **0.0.16**, in `docs/proto-xep-omemo-pqxdh.md` |

The client version and the proto-XEP revision are different things and the work
item asks for both: the release is `v2.3.2`, while `0.0.16` is the revision the
profile's wire format is at, and a later release can carry the same revision.
Two earlier pre-releases of the same version are worth naming because they show
how fast the surface moves: `Experimental14-v2.3.2` (`e0d0cea6f0`, 2026-12-05)
added a post-quantum TLS-only option, and `Experimental15-v2.3.2` (`a07e6efe91`,
2026-12-07) changed the OMEMO receiver rules — heal prekey collisions, and
process OMEMO only in private rooms. `f2bfba88d` is the release that followed
both, and it is the pin this plan uses.

**The namespace and PEP nodes, as the pinned revision states them.** §4.2 puts
the device list on `urn:monocles:omemo-pq:1:devices` (item id `current`) and the
per-device bundle on `urn:monocles:omemo-pq:1:bundles` (item id = device ID).
§1.2 states that the legacy stack and the OMEMO2/PQXDH stack use different PEP
nodes, different device-id lists and different session stores — which is G5's
"separate everything" rule, restated by the peer rather than inferred by us.

**The bundle fields both sides must agree on.** §4.3 of the pinned revision
extends the OMEMO2 bundle with **seven** new child elements, not six:
`<kem-spk>`, `<kem-spks>`, `<kem-prekeys>`, `<pq-ik>`, `<pq-sig>`, `<ik-sig>`
and — inside `<kem-prekeys>` — `<kem-pk>` entries carrying a per-key `sig`
attribute. An earlier draft of [G2](#g2-bundle-format-what-a-peer-would-have-to-parse)
counted six direct children and treated `<kem-pk>` as nested only; the count
that matters for a parser is the one the pinned revision states. Every one of
the three transcript labels this plan's [G7](#g7-test-plan--the-transcript-both-sides-must-agree-on)
section records was re-read against that revision and is unchanged:
`monocles:omemo2:pq-bundle:v4`, `monocles:omemo2:kem-binding:v2` and
`monocles:omemo2:kex-auth:v1`, with the FIPS 204 signing context
`monocles:omemo2:pqid:v1`.

**The preflight and runbook (2026-12-26, nineteenth pass).**
`ic/scripts/omemo-pq-interop-preflight.py` runs the fixtures, checks for a
nonempty regular client file, lists server tools on `PATH` and reports text
matches in the vendored session sources. No device or server is contacted.
Even if all inputs are present, the build identity, device authorization,
server availability and session compatibility remain unverified. The script
exits `2` when required checks complete (exchange blocked) and `1` if a
required check fails. The [runbook](../ops/OMEMO_PQ_INTEROP_RUNBOOK.md) describes
how to verify prerequisites independently and report the exchange separately.

**The interface gap, named (2026-12-27, twentieth pass).** The preflight's
optional fourth section searches `ic/vendor/libsignal-protocol-sys/bindings.rs`
for text hints alongside the interfaces below. Missing or unreadable bindings
leave this section unevaluated without changing the exit code. Comments and
partial names count, so every operation remains unverified. The scan tracks
only three accessor suffixes (`kem_pk`, `pq_sig`, `ik_sig`) individually;
matching them cannot establish support for all seven §4.3 elements.

| Capability | Required interface |
|---|---|
| PQXDH key agreement | a session-establishment entry point that runs X3DH with a KEM |
| KEM encapsulation | a KEM public key on the bundle and its ciphertext on the handshake |
| ML-KEM key material | ML-KEM key generation, encapsulation and decapsulation |
| ML-DSA signatures | the FIPS 204 signature over the §4.9.1 identity transcript |
| Post-quantum ratchet | a post-quantum ratchet step beside the Double Ratchet |
| Hybrid identity | one identity that carries both a classical and a post-quantum key |

The bindings expose exactly eight bundle accessors — `registration_id`,
`device_id`, `pre_key_id`, `pre_key`, `signed_pre_key_id`, `signed_pre_key`,
`signed_pre_key_signature` and `identity_key` — and **none** of them reaches
`<kem-pk>`, `<pq-sig>` or `<ik-sig>`. That is the precise shape of the gap:
the vendored `PreKeyBundle` type has no field for post-quantum material, so
neither production nor consumption of a §4.3 bundle is expressible, and
`SessionBuilder::process_pre_key_bundle` takes a bundle that cannot carry one.

**A compatible bundle implementation, test-only (2026-12-27, twenty-first
pass).** `ic/src/channels/xmpp/omemo/pq_bundle.rs` is the bundle half of the
compatible session implementation G2 asks for, pinned to revision 0.0.16 and
compiled only under `#[cfg(test)]`. It is the answer to "produce and consume the
pinned client's §4.3 bundle"; it is **not** an answer to "complete a session".

What it does:

- **Produces** all seven §4.3 child elements — `<kem-spk>`, `<kem-spks>`,
  `<kem-prekeys>` with a signed `<kem-pk>`, `<pq-ik>`, `<pq-sig>` and
  `<ik-sig>` — alongside the existing OMEMO2 elements, in
  `urn:monocles:omemo-pq:1`, with real ML-KEM-1024 encapsulation keys and a real
  ML-DSA-87 hybrid identity. `<pq-sig>` is produced under the FIPS 204 context
  `monocles:omemo2:pqid:v1`; `<ik-sig>` is an XEdDSA signature over the same
  transcript.
- **Consumes** a document by parsing it and recomputing `KEM-BINDING` and the
  §4.9.1 transcript from the fetched fields, then verifying **both** signatures
  under §4.9.2. Every refusal is a separate check and none is skipped on
  another's success.
- **Reproduces the peer's own vectors.** The §4.9.1 identity-transcript vector,
  the §4.9.1 `KEM-BINDING` vector and the §4.9.3 hybrid-fingerprint vector are
  asserted against the digests the peer's document publishes, so this module's
  encoder is checked against the peer's bytes.
- **Refuses what §4.9.2 and §4.9.4 require it to refuse**, each as its own
  tested case: a substituted last-resort or one-time KEM key carrying its own
  valid signature, a planted `<pq-ik>` beside genuine classical material, a
  `<pq-sig>` under another FIPS 204 context, a tampered signature of each kind,
  a `<pq-ik>` `type` naming another algorithm, a wrong-length element, and a
  bundle missing KEM material or a hybrid identity — which is malformed under
  this namespace, never a classical peer.
- **Proves the KEM material is real.** An encapsulation against the key read out
  of the document decapsulates to the same shared secret only for the holder of
  that key's private half.

What it does **not** do, and why that matters for the gate: it runs no PQXDH key
agreement, no post-quantum ratchet step and no session establishment, and it
contacts no peer. The vendored `PreKeyBundle` still has no field for
post-quantum material, so `SessionBuilder::process_pre_key_bundle` cannot be
handed a §4.3 bundle by any code in this tree. Adopting a stack that can would
mean a second session store, device list and PEP node set — G5's design, not a
library bump. Fixtures, test doubles and a LunarWing-to-LunarWing round trip
cannot satisfy G2 or G7, and this module is none of those things either: it
removes one named blocker (the bundle format) and leaves the handshake and the
independent peer exactly where they were.

**What ran.** `ic/scripts/verify-omemo-pq-transcripts.py` recomputes the three
known-answer vectors and reports all three matching. That exercises no LunarWing
session code and contacts no peer, which the script itself says.

**What was blocked, precisely.** Not the peer — the peer exists and is pinned.
Three things block a live exchange, and each is a LunarWing-side or
operator-side gap rather than a missing client:

1. **The session library.** `libsignal-protocol` 0.1.0 over
   `libsignal-protocol-c` has no PQXDH, no KEM, no post-quantum ratchet and no
   hybrid identity, so LunarWing cannot produce the bundle in §4.3 nor consume
   one. Adopting `monocles/pq-omemo-2` would mean a second session stack
   alongside the legacy one, with its own store, PEP nodes and device-id list —
   which is G5's design, not a library bump.
2. **No headless peer.** The pinned build is an Android APK. A local live
   exchange needs either a device or emulator running that exact build against
   a local XMPP server, or a desktop build of the same commit. The client
   repository documents a Linux/macOS/Windows desktop build, but as "coming
   soon" and buildable from source — it is not a released artifact, so it is
   not pinned here.
3. **The G1/G6 decisions.** Even with a compatible stack, a bundle LunarWing
   publishes is a namespace choice (G1) and an authentication choice (G6), and
   both are deferred maintainer decisions
   ([maintainer direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555)).

**What an interop run must produce.** The work item asks for the bundle fields
and the exact transcripts each side must agree on, so they are stated as a
checklist rather than left to the run:

- both sides publish and fetch `urn:monocles:omemo-pq:1:bundles`, and LunarWing
  publishes nothing under `eu.siacs.conversations.axolotl` for that account's PQ
  identity;
- both sides recompute the §4.9.1 identity transcript over the *same* bytes and
  verify **both** `<pq-sig>` and `<ik-sig>`; a bundle missing either is refused,
  never downgraded to classical-only;
- both sides recompute `KEM-BINDING` over the same `<kem-pk>` set in the same
  document order, so substituting the last-resort key or any one-time key fails
  both signature checks;
- a `<pq-auth>` handshake transcript over the same sender bare JID, `sid`,
  identity keys and sorted `kex='true'` entries, verified before the
  `PreKeySignalMessage` is processed;
- a successful exchange and a refused one, reported as **negotiated algorithm
  names only** — never key material, never private session data.

[monocles-fork]: https://codeberg.org/monocles/pq-omemo-2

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
| Payload | AES-256-GCM, KMAC256-derived key and IV, context-bound AAD, published key commitment (§5.4, §5.5) | AES-128-GCM, fresh random 16-byte key and independent random 12-byte header IV as nonce, **empty AAD**; each recipient's Signal session carries the key and tag | **not designed** |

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
   A LunarWing implementation would need to enable and integrate KMAC256 — see
   [What a LunarWing stack would have to add](#what-a-lunarwing-stack-would-have-to-add).

### What a LunarWing stack would have to add

Versions below come from `ic/Cargo.lock`; source paths are relative to
`ic/vendor/`. Feature selection is for `lunarwing` with default features on
Linux, including build dependencies. Recheck from `ic/` with
`taskset -c 0-11 cargo tree --locked --offline -p lunarwing -e normal,build -f '{p} {f}'`.

| Profile requirement | Needed for | Vendored source | Default build and OMEMO integration |
|---|---|---|---|
| ML-KEM-1024 (FIPS 203) | PQXDH KEM prekeys, tag `0x0A` | `ml-kem` 0.3.8, `ml-kem/src/lib.rs:82` | Transitive via `russh` 0.65.4. The OMEMO session builder has no KEM support. |
| ML-DSA-87 (FIPS 204) | Hybrid identity: `<pq-ik>`, `<pq-sig>`, `<pq-auth>` | `aws-lc-rs` 1.20.0, `aws-lc-rs/src/signature.rs:1202–1214` defines verification and signing | The context-aware APIs require `unstable` (`signature.rs:135–140`), which is off. OMEMO has no hybrid identity integration. |
| SHA3-512 | Transcript and per-key digests, KEM binding | `sha3` 0.12.0, `sha3/src/lib.rs:153` | Transitive via `ml-kem`, `russh` and `xmpp-parsers`. The shipped OMEMO path does not compute these transcripts. |
| KMAC256 (SP 800-185) | Payload key derivation and commitment | `tiny-keccak` 2.0.2, `tiny-keccak/src/kmac.rs:38–47` defines `Kmac::v256` | `const-random-macro` requests `shake`. The `kmac` export (`tiny-keccak/src/lib.rs:182–186`) is off. OMEMO uses a random payload key. |
| SPQR / ML-KEM Braid | Ongoing post-compromise healing (§4.8) | Missing from the vendored `libsignal-protocol` stack | The shipped session stack has no post-quantum ratchet. |

The [session stack choice](#session-stack-requirements) remains open. For any
candidate, verify the peer's FIPS 204 context strings, key and signature
encodings, transcript bytes and payload rules against revision 0.0.16.
Source availability and enabled features alone cannot establish compatibility.
Dependency additions or updates require `ic/scripts/refresh-vendor.sh` and
an advisory check.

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
peer ships at that time. No extension namespace has been selected.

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
discovery, bundle verification or negotiation exists here yet.

**The send-path half of this rule is now enforced too.** Four sites in
`ic/src/channels/xmpp/mod.rs` can substitute a plaintext DM without calling
`encrypt` at all — local publish failure, recipient-device lookup failure,
own-device lookup failure, and an empty recipient list — so none of them
reached the classification above. Until the sixth pass, an operator who set
`LUNARWING_OMEMO_KEX_POLICY=hybrid-required` together with
`XMPP_ALLOW_PLAINTEXT_FALLBACK=1` still sent cleartext on every one of those
paths. A plaintext DM is a stronger downgrade than the classical session G4
refuses, so the policy now overrides the channel setting under
`hybrid-required` via [`OmemoKexPolicy::permits_plaintext_fallback`];
`hybrid-first` and `classical-only` still defer to the channel setting, since
`classical-only` is explicitly the migration escape hatch. The refusal logs at
`error` with `target`, `phase` and `policy` — no message body.

G4 still gives no channel-wide delivery guarantee: the *receive* path accepts
an inbound plaintext message, and accepting an inbound cleartext message is not
a negotiation this daemon performed. What changed is that this daemon no longer
*emits* cleartext **on the outbound OMEMO DM path** under a policy that forbids
it. That scope is deliberately narrow: the four sites above are all in
`build_outbound_dm_stanza`, and **plaintext rooms are not covered by them**.
A groupchat stanza is built by `build_outbound_groupchat_stanza` only for rooms
in `encrypted_rooms`; that builder has no plaintext substitute at all — it
returns an error when the room has no OMEMO recipient devices
(`ic/src/channels/xmpp/mod.rs:2508–2515`) — and a room that is *not* in
`encrypted_rooms` is sent as a plaintext groupchat by design, whatever the KEX
policy says (`ic/src/channels/xmpp/mod.rs:1623–1625`). That is a separate
channel setting with separate handling, not a fallback the OMEMO policy governs.

**The receive-path half of this rule is now enforced too (WI#1265).** The
sentence above — that the receive path accepts an inbound plaintext message —
still holds for stanzas that never claimed OMEMO, but it was read as covering
every inbound case, and it did not. Two sites in `handle_message_stanza`
handled an `<encrypted>` payload that *failed*: a decrypt failure and a parse
failure. Each consulted only `allow_plaintext_fallback`, so a daemon with
`LUNARWING_OMEMO_KEX_POLICY=hybrid-required` *and*
`XMPP_ALLOW_PLAINTEXT_FALLBACK=1` accepted and delivered the stanza's own
`<body>` after a failed negotiation — content chosen by a MITM or a compromised
peer device, acted on by the agent, with only a `warn` log. That is not an
inbound cleartext message arriving unannounced; it is a negotiation this daemon
attempted and lost, and G4's own rule forbids reinterpreting a failed
negotiation as success.

The receive rule is deliberately a **separate predicate**,
[`OmemoKexPolicy::permits_failed_negotiation_fallback`], because the decision
differs: `permits_plaintext_fallback` governs what this daemon *emits*, while
this one governs what it *accepts*. Both refuse under `hybrid-required` only, so
`hybrid-first` and `classical-only` still defer to the channel setting. The
refusal logs at `error` with `from`, `phase` (`decrypt_failure` /
`parse_failure`) and `policy` — no message body. Sender admission, room
handling, the foreign-namespace refusal and successful encrypted delivery are
untouched, and an inbound stanza that never claimed OMEMO is still not a
negotiation this daemon performed.

**Property 2 is now enforced on the shipped receive path.** The rule is code:
[`route_encrypted_namespace`] classifies an inbound `<encrypted>` element by
its namespace alone, and `handle_message_stanza` refuses any element it routes
as [`EncryptedRoute::Unsupported`] before parsing, decrypting or falling back.
`find_omemo_payload` matches only the legacy namespace, so a foreign container
can no longer reach the legacy session cipher.

This closed a gap the earlier passes did not test for, and it is worth stating
plainly because it was a *silent* failure rather than a refused one. Before this
change, `find_omemo_payload` matched only
`eu.siacs.conversations.axolotl`, so an
`<encrypted xmlns='urn:monocles:omemo-pq:1'>` stanza was not matched at all and
fell through to the `else` branch of the payload lookup, which handled the
message as **plaintext**.

Two properties of that old branch matter, and the first is the one an earlier
draft of this section got wrong:

- **The fall-through was not gated by `allow_plaintext_fallback`.** The old
  `else` branch called `extract_body_from_message` unconditionally. Only the
  decrypt-failure and parse-failure paths inside the matched branch consulted
  that setting. So a stanza with no *recognized* payload had its separate
  `<body>` accepted for a DM and for an unencrypted groupchat alike, whether or
  not the operator had enabled plaintext fallback. The exposure was wider than
  "when `allow_plaintext_fallback` is enabled".
- **No ciphertext was ever extracted from the foreign element.** The old
  handler delivered the stanza's own `<body>`, not anything decoded out of the
  unrecognized `<encrypted>` child. The body is attacker-supplied plaintext
  either way, which is what makes the silent reinterpretation the defect.

A peer speaking the PQ namespace therefore had its stanza's `<body>` delivered
to the model as if it were a cleartext message, with no diagnostic. That is
precisely the "never silently reinterprets" property G4 is named for, on the
receive side rather than the send side. The refusal now runs before any of the
three branches, so it holds for every message type and independently of
`allow_plaintext_fallback`; the test plan covers both settings.

What this is not: there is still no PQ stack. `route_encrypted_namespace`
returns `Unsupported` for **every** foreign namespace, because this path speaks
exactly one. A future PQ stack routes by namespace to *itself*, not to the
legacy cipher. Discovery, bundle verification and negotiation remain unwritten.

**The discovery half is now code, in its classical form.** `disco#info` and
the XEP-0115 caps hash derived from it now advertise the OMEMO namespace this
daemon can actually receive. `lunarwing_disco_info` extends its feature set
with [`advertised_omemo_features`], which is built from [`ADVERTISED_NAMESPACES`]
— the same list the routing rule uses — so the advertisement and the receive
path cannot drift into disagreeing. [`advertises_namespace`] is `const`, and
two compile-time assertions fail the build if any namespace this path cannot
process (`urn:xmpp:omemo:2`, `urn:monocles:omemo-pq:1`) is ever added to the
advertised set.

What this does and does not discharge. The gate's row asks for "an explicit
disco/PEP signal, with the downgrade rule written down". The downgrade rule was
already written down and implemented; the signal now exists and is truthful.
But the signal it publishes is **classical only**:
[`advertises_post_quantum_omemo`] returns [`OFFERS_POST_QUANTUM`], which is
`false`, so [`PQ_CAPABILITY_FEATURE`] is never in the published set. A peer can
now read this daemon's OMEMO support, and what it reads is "legacy XEP-0384
0.3.0, no post-quantum". That is the honest answer on this stack, and it is a
genuine advance over the previous state, where a peer asking `disco#info` got
no OMEMO answer at all.

This is **not** a post-quantum capability and does not make G3 "Discharged" in
the sense the plan's seven gates mean. The peer's §11 features are unauthenticated
diagnostics, and the authenticated decision requires a valid bundle with a
hybrid identity — which needs G2 and G6. The PEP node the peer uses
(`urn:monocles:omemo-pq:1:bundles`) is deliberately absent: publishing an empty
node under a namespace this daemon cannot receive would tell a peer to start a
session that cannot complete. G3 therefore stays **partial**: routing half and
discovery half are both code, and what discovery advertises is classical.

**The inbound half of the signal is now code too (2026-12-25).** Publishing a
signal is only half of discovery: a peer has to be able to read one, and until
this pass nothing in the tree read a peer's OMEMO features at all.
[`PeerOmemoCapabilities::from_features`] takes a peer's `disco#info` feature
set and records two *separate* facts — whether the peer advertises
[`WIRE_NAMESPACE`], and whether it claims a post-quantum profile by publishing
`urn:monocles:omemo-pq:1` or one of the four suffixed diagnostics from the
peer's §11. Matching is exact and case-sensitive, so a near-miss is not a claim
in either direction.

The downgrade rule is then stated *against that signal*, which is what the
gate's row asks for: [`PeerOmemoCapabilities::downgrade_verdict`] returns
exactly what [`classify_omemo_kex`] returns, and a peer's
`claims_post_quantum` deliberately does **not** enter the classification. The
reason is the same one the peer gives for its own features: they are
unauthenticated, so letting one turn this path's classical session into a
"fallback" would let anyone who can influence a `disco#info` result advertise
a protection this session cannot provide. Under `hybrid-required` a classical
session stays `Downgraded` whatever the peer advertised, and a failed
post-quantum expectation is never reported as success.

Two boundaries keep this from being more than it is. The features are
diagnostics, not a bundle: the authenticated decision still requires a valid
bundle with a hybrid identity (G2, G6). And reading a claim changes nothing
about what this daemon publishes or accepts — [`advertises_namespace`] still
excludes the PQ namespace at compile time and [`route_encrypted_namespace`]
still refuses it, both asserted by tests.

A third boundary is about where the reader sits, and since 2026-12-26 it is
enforced rather than stated: **the reader is compiled only under `cfg(test)`,
so nothing in production can call it.** Wiring it to a live peer's `disco#info`
result is deliberately deferred to the G2/G6 stack decision, because the only
thing a caller could do with the value today is log a claim this daemon cannot
act on, and a logged claim reads like an authenticated one. This is why G3's
row says the inbound half is *implemented*, not *in use*.

The sixteenth pass recorded that deferral as prose — "`from_features` has no
production caller" — which is true but is not a boundary: any `use` of this
module would have compiled a production caller into the shipped binary, and
only a reviewer would have caught it. Work item #1240's wiring-readiness bullet
asks for a compile-time boundary and negative controls instead, so this pass
makes the compiler enforce it:

- [`PeerOmemoCapabilities`], its `impl` and the peer-side post-quantum
  namespace constants ([`PEER_PQ_NAMESPACE`], [`PEER_PQ_DIAGNOSTIC_FEATURES`])
  are each `#[cfg(test)]`. A production build cannot name any of them, so
  wiring a peer's features into a send or receive decision fails to compile
  rather than failing a review.
- **Negative control, own definitions.** `the_peer_reader_is_compiled_only_under_cfg_test`
  reads this module's source and requires each gated definition to carry
  `#[cfg(test)]` in its own contiguous attribute block, so moving or
  reformatting a definition cannot quietly ungate it. It scans only the
  production region — everything before this module's own `#[cfg(test)] mod
  tests` block — because the needles and prose that state the boundary live in
  the test module and must not satisfy it. A third test,
  `the_gate_check_fails_for_an_ungated_definition`, checks the checker itself
  against an ungated definition and against a gate borrowed from an unrelated
  item above, so the control cannot pass vacuously.
- **Negative control, other modules.** `no_module_outside_this_one_names_the_peer_reader`
  walks other `.rs` files under `ic/src` and checks that it read more than
  a hundred files. It shares its text matcher with
  `the_outside_reference_scan_covers_trailing_comments_and_skips_whole_lines`.
  After trimming leading whitespace, the matcher skips empty lines and lines
  starting with `//` (including `///` and `//!`). It checks the entire text of
  every other line for the reader and constant names, including occurrences in
  trailing `//` comments, block comments and string literals.

Nothing about the rule itself changed: the seven tests that state and check the
downgrade rule still run, and they now run in the test build only — which is
where they already ran, since nothing else called them. `OFFERS_POST_QUANTUM`
is unchanged, the production profile-transition list is still empty, and no PQ
wire code exists.

[`PEER_PQ_NAMESPACE`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`PEER_PQ_DIAGNOSTIC_FEATURES`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`route_encrypted_namespace`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`EncryptedRoute::Unsupported`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`PeerOmemoCapabilities`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`PeerOmemoCapabilities::from_features`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`PeerOmemoCapabilities::downgrade_verdict`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`WIRE_NAMESPACE`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`advertised_omemo_features`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`advertises_namespace`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`advertises_post_quantum_omemo`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`ADVERTISED_NAMESPACES`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`PQ_CAPABILITY_FEATURE`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OFFERS_POST_QUANTUM`]: ../../ic/src/channels/xmpp/omemo/pq.rs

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
   (`omemo/store.rs:1146–1152,1242–1263`).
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

**Points 1–3 as a checked harness (2026-12-26, nineteenth pass).**

Points 1, 2 and 3 above were written design until this pass; they are now
exercised by a test-only harness, `stack_selection`, at the end of `store.rs`.
It is deliberately **not** a second stack: the second one is
`SecondStackTestDouble`, which reuses the classical record format at its own
root and is labelled as a double in its own documentation. It cannot discharge
G2 or G7. The source scan permits references outside `pq.rs` only inside the
`#[cfg(test)]` harness. Two `line!()` markers inside that module delimit its
body, so a function after the closing brace cannot inherit the module's gate.

- **The selection is a stored property of the conversation** (point 3).
  `pq::ConversationStack` names the two values a record may hold; the choice is
  persisted per conversation in `legacy/conversation-stacks.json`, outside
  both `v2` trees, so a profile migration cannot retire or rewrite it.
  `selected_stack` reads the record and nothing else — a session staged in
  either store never decides which stack serves a conversation. A missing
  file or an unlisted conversation in a valid map selects legacy. A present
  file must be an object with `version` and `selections`. Missing, misspelled
  or extra fields, an unsupported version or an unknown label invalidate the
  entire record for reads and updates. Reopening an account never provisions a
  store. A missing selected root or identity returns `StoreUnavailable`.
- **Everything is separate** (points 1 and 2). The two stores have distinct
  roots, identities, device IDs, device lists, bundle caches, prekey pools and
  PEP node names — the legacy `eu.siacs.conversations.axolotl.devicelist` /
  `.bundles` against the peer's §4.2 `urn:monocles:omemo-pq:1:devices` /
  `:bundles`. One peer address is reused across both stores so a cross-store
  lookup would surface: each store serves only its own session record and pin,
  and a peer that exists only in the second store is invisible to the legacy
  stack. Switching a conversation away leaves the legacy session and pins
  byte-identical, and switching back cannot consume a second-store record.
- **The new persistence step is restart-safe.** The record is published by an
  `fsync`ed sibling rename, so an interruption at any of three windows leaves
  the previous committed record, is never served as a selection, and permits a
  retry once the uncommitted sibling is discarded. The test exports the
  `legacy` and `second` roots together, verifies refusal to overwrite a live
  account, then removes the source account before restoring to a fresh path.
  On each of two reopens it resolves both conversations and compares identities,
  sessions, pins, caches and prekeys byte for byte before and after building
  bundles. The selection file must also match the original.
  The existing invalid-device-ID and interrupted-migration regressions still
  hold beside a persisted selection.

**Point 4 on the classical store (2026-12-23, twelfth pass).**

- `IdentityDisk.profile_tag` records [`pq::PROFILE_TAG`] (`legacy-omemo-0.3.0`).
  [`pq::serves_profile`] compares it exactly. The compile-time checks cover
  that literal and the rejected example `omemo-pq-1`. A unit test pins the
  storage label and wire namespace together; each is declared separately.
- An omitted field identifies a pre-tag store. The next normal write adds
  the current tag. Explicit null, non-string values, empty strings and unknown
  names fail the open before envelope repair or key replacement. The warning
  for unsupported names contains a fixed reason and the local profile only.
- `pq::can_migrate_profile` requires an explicit source and destination pair.
  The production list is empty. A test-only classical predecessor exercises
  replacement without authorising any foreign profile in deployed builds.
- Under the account lock, `OmemoStore::migrate_profile` stages a new signed
  prekey and a full one-time pool. It moves old sessions, caches and prekeys
  aside, installs the new keys and renames the identity file last. The device
  ID, identity key pair and `trusted_identities` peer pins survive. A failed
  install reverses the moves. If rollback itself fails, the store reports an
  error and keeps the `.profile-` directory for recovery. This handles I/O
  errors during the operation; the journal described below covers an
  interrupted process.
- [`ProfileTagState`] (`absent` / `current` / `purged`) describes one open.
  `OmemoDiagnostics` reflects the latest metadata applied to that manager.
  A session lookup leaves it unchanged; rebuilding a bundle can replace
  `purged` with `current`. The bridge response omits the field.

**Crash recovery (2026-12-24, thirteenth pass).**

[Note 36641](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_36641)
approved the twelfth pass and asked for recovery after an interrupted process
to be defined and verified across restart *before* any real profile
transition is authorised. The in-process rollback above answers a failed
`rename`; it does not answer a process that is killed between two of them,
because nothing on disk then says which moves completed.

- **A durable journal precedes every step.** `migrate_profile` appends a
  `JournalStep` (`Backup`, `Install`, `StageIdentity`, `BackupIdentity`,
  `CommitIdentity`) to `journal` inside the staging directory and `fsync`s it
  *before* the corresponding rename is applied. An entry therefore means
  "this move may have happened", never "this move happened after the record
  was lost".
- **The journal is replaced atomically.** Each new state is written and
  `fsync`ed to a sibling snapshot and only then renamed over the journal, so
  the previous complete journal survives until its replacement is durable. An
  interruption during publication therefore never leaves the zero-byte
  journal that made two later opens fail with `JournalUnreadable`.
- **The identity is backed up, not overwritten.** The live `identity.json`
  is renamed into the staging directory before the staged identity replaces
  it, so the original is recoverable even after the commit step has run.
- **Recovery runs between configuration and stored ID validation.**
  After checking the requested ID, `open_signal_state` calls
  `recover_interrupted_migration`. It scans `v2` for `.profile-*` directories,
  finishes cleanup for completed migrations and reverses unfinished ones.
  Only then does the store read the effective identity and validate its ID.
  A step that was journalled but never applied, or that a previous open has
  already reversed, is a no-op, so the replay is idempotent. A store is
  therefore never served from a half-installed profile, and the original tag
  and records come back intact — including after a kill *following* the
  commit, where the store would otherwise look complete while carrying the
  replacement identity.
- **Rollback progress is durable, and completion is recorded.** Each
  reversed step is written back to the journal before the next one is
  attempted, so a rollback interrupted a second time resumes from that
  progress instead of replaying a move whose record is already back in place.
  The forward run records completion before its staging directory is
  discarded, so a later open can tell a finished migration whose cleanup was
  interrupted from an unfinished rollback, and cleans up rather than undoing.
- **The inline undo shares that accounting (2026-12-24, fourteenth pass).** A
  failed rename inside `migrate_profile` used to reverse an in-memory move
  list and never touch the journal, so an interruption during that reversal
  left every forward step outstanding and the next open replayed the commit.
  The error path now runs the same `rollback_journal` loop recovery uses.
- **An already reversed commit is recognised by its retired copy.** Reversing
  `CommitIdentity` and `BackupIdentity` puts the original identity back and
  takes `identity.tmp` away, which is exactly the shape an applied commit
  leaves behind. `undo_step` therefore treats a commit as outstanding only
  while `identity.retired` is still held in staging; without it the restored
  identity is never moved back out of the live store.
- **A rollback that cannot be verified is refused, not trusted.** The
  verification also requires the staged replacement to be back in staging
  whenever the journal staged one, so a skipped step is refused instead of
  served with the replacement identity live. A refused rollback keeps its
  staging directory and forgets its recorded progress, so a later open
  re-derives every step from the journal rather than trusting a count that
  describes a reversal which never finished.
- **The completion record outlives the records it describes (2026-12-24,
  fourteenth pass).** Cleanup now removes the retired copies first and the
  journal last, on a successful run and in recovery alike. Leaving cleanup to
  `TempDir` drop could delete the journal first, after which a staging
  directory still holding retired material was read as an ambiguous backup
  and both opens were refused with the migrated records intact. On a cleanup
  failure the marker and the remaining backups are retained.
- **Recovery never guesses.** A staging directory whose journal is
  unreadable, or whose journal is missing while it still holds retired live
  material, is retained and reported as `InterruptedMigration` /
  `JournalUnreadable`; the open fails instead of discarding material whose
  provenance is unknown. A rollback that cannot put every retired record back
  is retained and refused for the same reason: a record that has disappeared
  is never reported as a successful recovery. Only a staging directory
  holding neither a journal nor retired records — a run that died before its
  first step — is removed.
- **Still not a multi-file transaction.** The journal makes an interrupted
  migration recoverable; it does not make the migration atomic to an
  external observer, and the production migration list remains empty.

[`pq::PROFILE_TAG`]: ../../ic/src/channels/xmpp/omemo/pq.rs#L103
[`pq::serves_profile`]: ../../ic/src/channels/xmpp/omemo/pq.rs#L106
[`ProfileTagState`]: ../../ic/src/channels/xmpp/omemo/store.rs#L49

Two further constraints the peer's revision 0.0.16 places on any implementation,
recorded here because both are requirements a future design has to satisfy and
neither is implied by the five points above:

6. **Session access must be serialised (§7.7, a MUST).** libsignal does not lock
   a session record: each `SessionBuilder.process()`, `SessionCipher.encrypt()`
   and `SessionCipher.decrypt()` loads the record, advances the ratchet and
   stores it again. Two interleaved calls can lose a ratchet step and cause
   decryption to fail. The peer notes this
   "shows only under fast traffic in both directions, such as WebXDC realtime
   data, so it is easily missed in testing". Implementations MUST serialise all
   bundle processing, encryption and decryption **per account**, and deleting a
   session record MUST take the same lock — otherwise an encryption running at
   that moment stores back the record it loaded after the delete. The lock SHOULD
   be the innermost one, so nothing reached while it is held waits on another.
   The peer adds that "the legacy v0.3 library serialises internally, but
   libsignal does not", so a LunarWing PQ stack cannot inherit this property from
   the shipped path.

   **Corrected on 2026-12-22 (tenth pass).** An earlier draft of this point
   concluded that "this is a property of a stack LunarWing does not have, so it
   is a design input rather than a finding against the shipped code". That
   conclusion was wrong on both halves. LunarWing does have a persisted session
   stack, and the peer's premise that "the legacy v0.3 library serialises
   internally" does not hold here: `libsignal-protocol-c` takes its lock on the
   `signal_context`, and `OmemoStore::open_signal_state` builds a fresh
   `Context` per operation, so no two operations ever shared a lock. Every
   store operation also ran on its own blocking task. The shipped path was
   therefore not serialised, and a lost ratchet step was reachable on the
   legacy stack.

   `OmemoManager` now resolves one `Arc<tokio::sync::Mutex<()>>` per canonical
   `v2` directory from a process-wide registry and takes it inside the blocking
   closure of every state operation — initialisation, bundle build, session
   probe, encrypt, decrypt, and the two remote-cache writes. This satisfies the
   peer's requirements: it is per account, it is the innermost lock, and a
   session-record delete reached through `FileSessionStore` happens inside an
   operation that already holds it.
   `concurrent_encrypts_on_one_session_all_decrypt` covers it, and fails when
   the lock is removed. A future PQ stack still needs its own lock, because
   this one belongs to the legacy manager.

   **Ownership corrected on 2026-12-23 (eleventh pass).** The tenth pass
   allocated the lock inside `OmemoManager::with_kex_policy`, which made it a
   property of the manager *value* rather than of the account. That was not
   sufficient: `XmppChannel::new` builds one manager per channel, and the
   bridge drops its configuration read guard before awaiting construction and
   startup, so two initial callers can both construct a channel for one account
   before either publishes its configuration. Two independently constructed
   managers over one store directory resolved the same device ID and carried
   two different mutexes, so the §7.7 failure the lock exists to prevent was
   still reachable across them.

   `OmemoStore::new` creates missing directories and resolves the configured
   root and its `v2` directory before reading any state. The root locates the
   legacy `identity_key.json` for migration. `account_session_lock` and all
   current state I/O use the same canonical `v2` path. A sibling's `..` or a
   symlink to the root or `v2` therefore leads to the same lock. Repointing
   the symlink leaves an open manager on its original path. Initialisation
   runs under that lock, including migration and any first identity write.
   This serialisation is local to one process.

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

**Published examples checked on 2026-12-20.**
[`ic/scripts/verify-omemo-pq-transcripts.py`](../../ic/scripts/verify-omemo-pq-transcripts.py)
encodes the transcript definitions above and compares its results with
embedded expected digests. The three examples agree with the peer's
[revision 0.0.16][monocles-spec]:

| Vector | Expected (peer) | Verifier result |
|---|---|---|
| Bundle identity transcript (§4.9.1) | `51006cbe…fd621a` | match |
| KEM binding (§4.9.1) | `7f93e762…c8c98f2` | match |
| Handshake transcript (§4.9.7) | `281cdeaf…9859248` | match |

Run `python3 -I ic/scripts/verify-omemo-pq-transcripts.py` from the repository
root. The script reads neither Markdown file. When the plan or peer specification
changes, compare the inputs, encodings and expected digests again. The verifier
does not exercise LunarWing's session code or contact a peer. G7 stays
**Open, blocked**.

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

Take sort order, resource stripping and document order from the specification
and include fixtures that exercise each rule in the real-client tests.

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

The 2026-12-20 pass made **no runtime changes**. It added the standalone G7
fixture verifier and documented the peer's payload layer (§§5.4–5.5), session
serialisation (§7.7) and receiver rules, checked the dependency inventory and
distinguished device-ID generation from the fork's accepted range. G4 remains
the sole completed gate.

The 2026-12-20 fourth pass made one runtime change: [`route_encrypted_namespace`]
and the receive-path refusal above. G4 remains the sole completed gate.

The 2026-12-21 sixth pass made one runtime change, inside G4 rather than
towards an open gate: the four send-path plaintext-DM fallback sites now refuse
under `hybrid-required` via [`OmemoKexPolicy::permits_plaintext_fallback`].
Before it, that policy value could be bypassed by
`XMPP_ALLOW_PLAINTEXT_FALLBACK=1` on any path that failed before `encrypt` was
reached. **No gate moved**: G4 was already Discharged, and this pass corrected
an overstatement of what that discharge covered.

The 2026-12-21 seventh pass made one refactor and no behavioural change to the
send path: the empty-recipient-list branch moved into
[`no_recipients_plaintext_dm`] so the branch the sixth pass claimed to cover is
the one its tests actually call, and the record above is narrowed to outbound
OMEMO DMs. **No gate moved**, and G4 remains the sole completed gate.

The 2026-12-22 tenth pass made one runtime change, inside G5 rather than towards
an open gate: every store operation now takes a per-account lock, because the
shipped legacy path did not satisfy the peer's §7.7 serialisation MUST either.
**No gate moved**, and G4 remains the sole completed gate.

The 2026-12-23 eleventh pass addressed the
[ownership review](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3484#note_36386).
Concurrent constructors and replacement managers now use the same lock for
the same canonical `v2` directory from the first state read onward.
**No gate moved**: G4 remains the sole completed
gate, G3 stays partial, G5 stays Design written, and G1/G6 remain deferred per
[the maintainer's direction](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555).
G2 and G7 still require a compatible session stack and a real client exchange.

The 2026-12-23 twelfth pass added profile validation to the classical store.
Only explicitly supported migrations may replace retained key material. The
test fixture verifies rollback, refill and preservation of peer trust pins.
**No gate moved**: G5 stays Design written, G4 remains the sole completed gate,
G3 stays partial, and G1/G6 remain deferred.

The 2026-12-24 thirteenth pass defined and implemented recovery after an
interrupted profile migration, which
[note 36641](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_36641)
required before a real transition could be authorised. Every migration step
is journalled and `fsync`ed before it is applied, the live identity is backed
up rather than overwritten, and the next open replays an abandoned journal
backwards before reading any account state. A staging directory whose
provenance cannot be established is retained and reported rather than
discarded. **No gate moved**: G5 stays Design written, G4 remains the sole
completed gate, G3 stays partial, and G1/G6 remain deferred.

The 2026-12-27 twentieth pass closed the two G5 test findings from
[!3533](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3533#note_37185)
and named the G2/G7 interface gap above. A selection record that names one
conversation twice is now refused on read, routing and update alike, with the
original bytes left unchanged, and explicit selection is exercised in both
directions through a fresh restore and two reopens with no cross-store session
or trust consumption. **No gate moved**: G4 remains the sole completed gate,
G3 and G5 stay partial, G1/G6 remain deferred, and G2/G7 stay blocked.

[`OmemoKexPolicy`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoKexPolicy::permits_plaintext_fallback`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoKexPolicy::permits_failed_negotiation_fallback`]: ../../ic/src/channels/xmpp/omemo/pq.rs#L594
[`no_recipients_plaintext_dm`]: ../../ic/src/channels/xmpp/mod.rs
[`OmemoKexVerdict`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`classify_omemo_kex`]: ../../ic/src/channels/xmpp/omemo/pq.rs
[`OmemoManager::enforce_kex_policy`]: ../../ic/src/channels/xmpp/omemo/mod.rs#L244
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
   [`OmemoKexStartup::resolve`](../../ic/src/channels/xmpp/omemo/pq.rs#L651)
   for unset, blank, configured and invalid inputs. Invalid names and, on
   Unix, non-Unicode bytes keep `hybrid-first`. Tests capture the warning
   and check that neither it nor the Debug output includes the rejected marker.
7. **Check the namespace refusal.** Four `xmpp::tests` cases cover it:
   `foreign_namespace_omemo_payload_is_refused_and_never_falls_back` (DM,
   fallback on), `foreign_namespace_payload_is_refused_with_plaintext_fallback_disabled`
   (DM, fallback off — the refusal is independent of that setting),
   `foreign_namespace_payload_is_refused_even_with_a_legacy_payload_present`
   (mixed container, refused outright) and
   `foreign_namespace_payload_is_refused_in_an_unencrypted_groupchat` (the
   branch that took the old ungated plaintext path).
   `payload_finders_separate_legacy_from_foreign_namespaces` pins the two
   finders directly. All of these assert a *refusal*; none observes a
   negotiated session, and none can — there is no PQ stack to negotiate with.
8. **Check the per-account session lock (G5's §7.7 MUST).**
   `omemo::tests::concurrent_encrypts_on_one_session_all_decrypt` bootstraps one
   session, then sends six messages from six concurrent tasks and requires
   every one to decrypt on the receiver. It is a real regression test: with the
   lock removed from `run_blocking`, the same test fails — the receiver cannot
   decrypt the messages that were produced while two calls interleaved on one
   session record. It covers clones of a single manager.
9. **Check the lock's ownership across managers.** The `omemo::tests` cases
   exercise the manager constructor directly:
   - `independently_built_managers_over_one_store_share_the_lock` opens a
     missing directory twice concurrently, then again for a replacement. All
     three managers see the same device ID and contend on the same lock.
   - `two_managers_over_one_store_serialise_concurrent_sends` opens a fresh
     store concurrently through a direct path and `sibling/../store`. It checks
     lock identity and requires all six alternating sends to decrypt.
   - On Unix, `symlinked_stores_keep_the_original_lock_and_data_directory`
     checks aliases of the root and `v2`, then repoints each link and verifies
     that rebuilding a bundle still uses the original store.
   - `unrelated_store_directories_keep_independent_locks` acquires both locks
     at once for distinct stores configured with the same JID.
   - `a_failed_initialisation_still_permits_a_later_retry` recovers from an
     unusable directory and a failed identity read under the lock.
10. **Check profile validation and migration (G5's point 4).**
    `omemo::store::tests` compares store files before and after rejecting
    unknown and malformed tags, captures the warning and checks that the
    rejected value is absent. The supported fixture verifies key replacement,
    refill, peer pins and a stable second open. Blocking `identity.tmp` forces
    rollback; removing the blocker permits retry. The untagged case checks
    that the original records survive. `omemo::pq::tests` pins the namespace
    and label and rejects near-misses.
11. **Check recovery after an interrupted migration (G5's point 4).**
    `omemo::store::tests` applies a real migration plan against a synthetic
    staging tree and abandons it as a killed process would, then reopens the
    store:
    - `an_interrupted_migration_is_undone_and_the_original_store_survives`
      stops after the four live directories were retired.
    - `an_interrupted_migration_after_the_commit_restores_the_original_identity`
      stops after the identity commit, where the store looks complete but
      carries the replacement identity; the original tag and records return.
    - `an_interrupted_journal_publication_keeps_a_complete_journal` stops
      while the next journal state is staged on updates 1, 2, 5 and 9, and
      requires two successive opens to recover.
    - `an_interrupted_rollback_resumes_instead_of_replaying_restored_records`
      stops a rollback after it put the original identity back and requires
      two successive opens to complete.
    - `an_interrupted_cleanup_of_a_completed_migration_is_not_rolled_back`
      covers a finished migration whose staging directory survived; the
      migrated records stay and the retired copies are discarded.
    - `an_unreadable_migration_journal_retains_staging_and_refuses_the_open`
      and
      `a_journalless_staging_directory_holding_retired_material_is_retained`
      require the staging tree to survive and the open to fail.
    - `a_rollback_with_a_missing_retired_record_is_retained_and_refused`
      requires a refused open when a retired backup has disappeared.
    - `a_staging_directory_without_journal_or_records_is_discarded` covers a
      run that died before its first step.
    - `every_forward_and_recovery_interruption_recovers_and_permits_a_retry`
      sweeps 36 forward stops — each of the nine journalled steps from four
      windows: before the entry, while its snapshot is staged, after
      publication, and after the rename — and 27 recovery stops, one per
      reversal at each of three points (before progress is written, while it
      is staged, and after it replaces the journal), then retries the
      test-only transition.
    - `an_interrupted_inline_undo_resumes_from_its_recorded_progress` fails the
      ninth rename after its journal entry reached disk and interrupts the
      inline undo after reverse moves 2 to 8.
    - `a_missing_retired_record_is_refused_across_every_interruption_point`
      covers the five missing-backup refusals.
    - `a_rollback_that_cannot_restore_a_record_retains_staging` and
      `an_unverifiable_rollback_forgets_its_progress_and_is_refused` cover a
      reversal that fails and one that skips a step.
    - `an_interrupted_cleanup_keeps_the_migrated_tree_and_never_loses_the_marker`
      stops cleanup while `sessions` remains and again after the last retired
      record is removed; `a_completed_cleanup_that_lost_its_journal_first_is_still_refused`
      keeps the refusal for a genuinely ambiguous backup.
    **The two comparisons are different.** A rollback case asserts the whole
    `v2` tree is byte-identical to the *pre-migration* snapshot, and that no
    restored identity was moved back to `identity.tmp`. A completed-cleanup
    case asserts the *migrated* tree survives: recovery serves the migrated
    records, the retired copies stay gone, and the second open changes
    nothing. That case is deliberately excluded from the original-tree
    comparison claim. The refusal cases assert only the error, the retained
    staging directory, and that a second open changes the live tree no
    further.
12. **Check upgrades from earlier stores.** The store tests reproduce the
    fresh-store write path from `8ff1a0551`. Opening a store with ID `2147483649`
    must fail for requests `0` and `42`, preserving the live files. In-range
    IDs survive a different request. The completed-migration test builds a
    bundle after reopening and compares every one-time prekey record with
    the retired pool regardless of filename.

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
