# OMEMO post-quantum interop runbook (gates G2/G7)

**Tracker:** [#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240)
· **Plan:** [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md)

This runbook is the operator half of the independent-client harness. It states
what a live two-way exchange between LunarWing and the pinned client requires,
how to preflight it, what evidence an interop run must produce, and — because
none of the prerequisites exist yet — how to report an explicit **blocked**
result instead of an implied pass.

**Nothing in this runbook discharges G2 or G7.** Fixtures, test doubles and a
LunarWing-to-LunarWing loopback cannot: the gate names a real second
implementation for exactly that reason.

## 1. The pinned peer

| What | Pin |
|---|---|
| Client | monocles chat **v2.3.2**, release commit `f2bfba88dbf229b6d65f490d9aba8c7a41efe590` (2026-12-07), F-Droid version code `20804` |
| Session implementation | [`monocles/pq-omemo-2`](https://codeberg.org/monocles/pq-omemo-2), a libsignal fork; the `deps/libsignal` submodule of the same client commit |
| proto-XEP revision | **0.0.16** (`docs/proto-xep-omemo-pqxdh.md`) |
| PEP nodes | device list `urn:monocles:omemo-pq:1:devices` (item id `current`); per-device bundle `urn:monocles:omemo-pq:1:bundles` (item id = device ID) |

The client version and the proto-XEP revision are different things: the release
is `v2.3.2`, while `0.0.16` is the revision the profile's wire format is at. A
later release can carry the same revision.

## 2. Preflight

```bash
python3 ic/scripts/omemo-pq-interop-preflight.py \
    --client-path /path/to/monocles-chat-v2.3.2.apk
```

The preflight reports **three claims separately**, because conflating them is
how an unverifiable pass gets recorded:

1. **Fixtures** — the three published transcript vectors, via
   `ic/scripts/verify-omemo-pq-transcripts.py`. Matching fixtures exercise no
   LunarWing session code and contact no peer.
2. **Peer availability** — the pinned client build on an authorized
   device/emulator, and a disposable XMPP server.
3. **Session implementation** — whether LunarWing's vendored session library
   can produce and consume the peer's bundle. This is a source check, not a
   capability claim.

Exit codes: `0` every checkable prerequisite is present; `2` **blocked** (the
expected result today); `1` a check could not be evaluated.

Run it before every attempt and paste its output into the work item. An
exchange result is reported by the operator running the runbook — the
preflight never reports one.

## 3. Prerequisites

1. **A compatible session implementation.** LunarWing's session establishment
   is `libsignal-protocol` 0.1.0 over `libsignal-protocol-c`, vendored under
   `ic/vendor/libsignal-protocol{,-sys}`. It has no PQXDH, no KEM, no
   post-quantum ratchet and no hybrid identity, so LunarWing can neither
   produce the §4.3 bundle nor consume one. Adopting `monocles/pq-omemo-2`
   means a second session stack with its own store, PEP nodes and device-id
   list — G5's design, not a library bump.
2. **An authorized device or emulator** running the exact pinned build against
   a disposable XMPP server, or a desktop build of the same commit. The client
   repository documents a Linux/macOS/Windows desktop build as buildable from
   source; it is not a released artifact, so it is not pinned here.
3. **The G1/G6 decisions.** Even with a compatible stack, a bundle LunarWing
   publishes is a namespace choice (G1) and an authentication choice (G6), and
   both are deferred maintainer decisions
   ([note 35555](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555)).

While any of the three is missing, the correct result is **blocked**, with the
missing prerequisite named. Record that; do not record a partial pass.

## 4. Running the exchange

Only after the preflight reports every prerequisite present:

1. Start the disposable XMPP server. Do not point the harness at a production
   or tenant server.
2. Register two accounts: one for the pinned client, one for LunarWing.
3. On the client, enable the post-quantum OMEMO profile and publish the PQ
   device list and bundles.
4. On LunarWing, keep **production publishing disabled**: `OFFERS_POST_QUANTUM`
   stays `false`, and no PQ feature and no PQ PEP node may be advertised.
5. Exchange one message in each direction, then one deliberate refusal case
   (see §5).

## 5. What an interop run must produce

Report these as separate results — never as one merged "interop passed":

- **Bundle and transcript agreement.** Both sides publish and fetch
  `urn:monocles:omemo-pq:1:bundles`; LunarWing publishes nothing under
  `eu.siacs.conversations.axolotl` for that account's PQ identity. Both sides
  recompute the §4.9.1 identity transcript over the *same* bytes and verify
  **both** `<pq-sig>` and `<ik-sig>`; a bundle missing either is refused and is
  never downgraded to classical-only. Both sides recompute `KEM-BINDING` over
  the same `<kem-pk>` set in the same document order, so substituting the
  last-resort key or any one-time key fails both signature checks. A
  `<pq-auth>` handshake transcript is verified over the same sender bare JID,
  `sid`, identity keys and sorted `kex='true'` entries, **before** the
  `PreKeySignalMessage` is processed.
- **A successful exchange.** One message each way, decrypted by the receiver.
- **A refusal.** A bundle that fails either signature check, or a missing
  hybrid identity, must be refused by LunarWing. Report the refusal, not just
  its absence of ciphertext.
- **Negotiated algorithm names only.** Never key material, never private
  session data, never message contents. The transcript labels to report are
  `monocles:omemo2:pq-bundle:v4`, `monocles:omemo2:kem-binding:v2` and
  `monocles:omemo2:kex-auth:v1`, with the FIPS 204 signing context
  `monocles:omemo2:pqid:v1`.

## 6. Reporting a blocked run

When the preflight exits `2`, post into
[#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240):

- the preflight output verbatim, including its three groups;
- the tested SHA and the commands run;
- which prerequisite is missing, named precisely (session library, device, or a
  deferred G1/G6 decision);
- the statement that **no exchange was attempted**, and that G2 and G7 remain
  open.

A blocked result is a complete, correct answer for this run. G2 and G7 stay
open until an independent client parses LunarWing's classical and PQ bundle
fields in a live exchange.

## 7. What is *not* evidence

- The three transcript vectors reproducing.
- The in-process selection, isolation and recovery harness in
  `ic/src/channels/xmpp/omemo/store.rs` (`mod stack_selection`), which uses a
  clearly labelled test double for the second stack.
- A LunarWing-to-LunarWing loopback.
