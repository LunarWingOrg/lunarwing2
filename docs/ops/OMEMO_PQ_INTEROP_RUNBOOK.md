# OMEMO post-quantum interop runbook (gates G2/G7)

**Tracker:** [#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240)
· **Plan:** [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md)

The offline preflight inventories local inputs. The operator verifies the
live prerequisites and records any exchange separately. On this tree G2 and
G7 remain **blocked**: LunarWing lacks a compatible session implementation.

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

Run the preflight before preparing a test environment. Omitting `--client-path`
records the candidate file as missing. The report has four sections:

1. **Fixtures** — the three published transcript vectors, via
   `ic/scripts/verify-omemo-pq-transcripts.py`. Matching fixtures exercise no
   LunarWing session code and contact no peer.
2. **Local peer inputs** — a nonempty regular file and any of `prosodyctl`,
   `ejabberdctl`, `podman` or `docker` found on `PATH`. A directory or empty
   file is invalid. The script does not authenticate the build, execute these
   tools, contact a device or check a server.
3. **Vendored session sources** — case-insensitive text matches in the Rust
   files under `ic/vendor/libsignal-protocol`. Comments count. Even a match
   for every term leaves bundle production and consumption unverified.
4. **Session interface gap (optional)** — text hints in
   `ic/vendor/libsignal-protocol-sys/bindings.rs` alongside the required
   interfaces. Comments and substrings count: `kem_pk` alone matches `kem`.
   The report lists suffixes matching `session_pre_key_bundle_get_…` and
   checks three names individually: `kem_pk`, `pq_sig` and `ik_sig`. Even
   three matches leave the operations and coverage of the seven §4.3 elements
   unverified. If the bindings are missing or unreadable, the report says
   `interface gap not evaluated` and the exit code stays the same.

| Exit | Meaning | Action |
|---|---|---|
| `1` | A required check failed, such as a fixture mismatch, a client file inspection error or an incomplete source scan in section 3. | Correct the failure and rerun. |
| `2` | Required checks completed, even if section 4 could not run. The exchange is **blocked** pending independent verification. | Check §3 and report outstanding prerequisites under §6. |

There is no offline ready result. An operator can establish prerequisites
independently of this report. To test the inventory without live services:

```bash
python3 -B -m unittest discover -s ic/scripts/tests -p 'test_omemo_pq_interop_preflight.py'
```

## 3. Prerequisites

1. **A compatible session implementation.** LunarWing's session establishment
   is `libsignal-protocol` 0.1.0 over `libsignal-protocol-c`, vendored under
   `ic/vendor/libsignal-protocol{,-sys}`. It has no PQXDH, no KEM, no
   post-quantum ratchet and no hybrid identity, so LunarWing can neither
   produce the §4.3 bundle nor consume one. Before proceeding, require
   evidence that the test build's session implementation produces and
   consumes that bundle with its own store, PEP nodes and device list.

   **Bundle half: done, test-only.** `ic/src/channels/xmpp/omemo/pq_bundle.rs`
   produces and consumes the §4.3 bundle in an isolated test build, with real
   ML-KEM-1024 and ML-DSA-87 material, and reproduces the peer's §4.9.1 and
   §4.9.3 vectors. **Handshake half: still absent.** That module performs no
   PQXDH key agreement, no post-quantum ratchet step and no session
   establishment, and the vendored `PreKeyBundle` still cannot carry KEM
   material, so `SessionBuilder::process_pre_key_bundle` cannot be handed a
   §4.3 bundle by any code in this tree. A compatible *session* stack — not a
   bundle encoder — is what this prerequisite still needs. Verify it directly
   rather than by scanning text: §4 of the preflight cannot establish it.

   On this tree the fourth section reports no text hints for any of the six
   interfaces. It lists eight classical accessor names and no match for the
   three tracked names. Verify the implementation directly: the vendored
   `PreKeyBundle` type has no field for post-quantum material, and
   `SessionBuilder::process_pre_key_bundle` takes that type. A change in the
   scan results alone cannot satisfy this prerequisite.
2. **An authorized device or emulator** running the exact pinned build, or
   an authorized desktop running a build of the same commit. Verify the
   installed version and build provenance against §1. The client
   repository documents a Linux/macOS/Windows desktop build as buildable from
   source; it is not a released artifact, so it is not pinned here.
3. **The G1/G6 decisions.** Even with a compatible stack, a bundle LunarWing
   publishes is a namespace choice (G1) and an authentication choice (G6), and
   both are deferred maintainer decisions
   ([note 35555](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240#note_35555)).

If any prerequisite is missing or unverified, record it under §6 and stop.

## 4. Running the exchange

After independently confirming §3, use an isolated test environment:

1. Start a disposable XMPP server. Never use a production or tenant server.
2. Register separate test accounts for the pinned client and LunarWing.
   Verify both can connect and authenticate before recording server
   availability. If either cannot, stop and report the block.
3. On the client, enable the post-quantum OMEMO profile and publish the PQ
   device list and bundles.
4. Use the approved test implementation for the LunarWing test account.
   Keep **production publishing disabled**: `OFFERS_POST_QUANTUM` stays
   `false` and production advertises no PQ feature or PQ PEP node.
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

If prerequisites remain outstanding, post into
[#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240):

- all four preflight sections, including any unevaluated result, with private
  local paths redacted;
- the tested SHA and the commands run;
- which prerequisites are missing and which are unverified (session library,
  client build, device authorization, server availability or G1/G6 decisions);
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
- The test-only §4.3 producer/consumer in
  `ic/src/channels/xmpp/omemo/pq_bundle.rs`. It matches the peer's published
  vectors and enforces the peer's refusal rules, which makes it evidence about
  the *format*, not about interoperability: it runs no handshake, establishes
  no session and contacts no peer.
- A LunarWing-to-LunarWing loopback.
