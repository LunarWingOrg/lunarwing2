# Implementation plans

This directory separates **remaining work** from **historical design and status
records**. File age alone does not make a plan obsolete; its verified completion
state and tracked follow-ups determine where it belongs.

## Active plans

| Plan | Status as of 2026-12-13 | Purpose and current authority |
|---|---|---|
| [Engine V2 channel-parity work items](ENGINE_V2_CHANNEL_PARITY_WORK_ITEMS_2026-07-18.md) | Partial; revalidation required | Implementation, acceptance criteria and evidence for CHPAR-001–012. CHPAR-001–011 are recorded complete. **CHPAR-012 remains unfinished in this record**: its WeeChat slice passed on 2026-07-19; DarkIRC, XMPP and tenant teardown were not recorded. No later completion was found during this reorganization. See the [live-validation record](../reviews/ENGINE_V2_CHANNEL_PARITY_LIVE_VALIDATION_2026-07-19.md). |
| [Runtime EMA estimation](WI191_PERFORMANCE_EMA_INTEGRATION.md) | Initial slice shipped; follow-ups planned | Explains the per-user tool-runtime estimates and opt-in approval hints shipped in v2.1.4.0. [#191](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/191) is closed. [#318](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/318) tracks diagnostics and tenant evaluation, then LLM, gate-wait and bounded job/mission-run estimates, with a durable cache only if justified. Current behavior is specified by [`ic/src/estimation/README.md`](../../ic/src/estimation/README.md). |
| [OMEMO post-quantum extension](OMEMO_PQ_EXTENSION_PLAN.md) | G4 discharged as code; G3 routing and discovery both enforced as code, classical only; G1, G2, G5, G6, G7 open | [#1154](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1154) tests the legacy libsignal-protocol-c baseline. [#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240) added the fail-closed `LUNARWING_OMEMO_KEX_POLICY` classification (G4). The 2026-12-20 pass added a standalone verifier for three monocles chat 0.0.16 examples and made no runtime changes. The later 2026-12-20 pass enforced the G3 routing rule: an inbound `<encrypted>` element in a foreign namespace is now refused rather than falling through and being delivered as plaintext. The 2026-12-21 pass corrected that account — the old plaintext branch was not gated by `allow_plaintext_fallback` and never extracted ciphertext from the foreign element — and added the fallback-disabled refusal test. No gate moved. The later 2026-12-21 pass found that G4's own guarantee was bypassable: four send-path sites emit a plaintext DM without calling `encrypt`, so `hybrid-required` never classified them, and `XMPP_ALLOW_PLAINTEXT_FALLBACK=1` sent cleartext anyway. All four now refuse under `hybrid-required` via `OmemoKexPolicy::permits_plaintext_fallback`. No gate moved; this corrected an overstatement of what G4's discharge covered. The later 2026-12-21 pass closed that pass's review: the empty-recipient-list branch became `no_recipients_plaintext_dm` so its tests call the real branch rather than labelling a lookup-failure call, and the record is narrowed to outbound OMEMO DMs (plaintext rooms are a separate setting). No gate moved. The latest 2026-12-21 pass implemented G3's **discovery** half, which every earlier pass recorded as open: `disco#info` and the caps hash now advertise `ADVERTISED_NAMESPACES`, derived from the same list the routing rule uses, with compile-time assertions refusing any namespace this path cannot process. The signal is classical only — no PQ feature and no PQ PEP node is published — so G3 stays partial and **no gate moved**. The [dependency inventory](OMEMO_PQ_EXTENSION_PLAN.md#what-a-lunarwing-stack-would-have-to-add) distinguishes vendored ML-KEM-1024, ML-DSA-87, SHA3-512 and KMAC256 source from enabled features and OMEMO integration. G2 and G7 still require a compatible session stack and a real client exchange. The 2026-12-22 pass closed the eighth pass's review: it added the missing `permits_failed_negotiation_fallback` link definition, corrected the link to `OmemoKexStartup::resolve`, and corrected two receive-gate comments that conflated an admitted ordinary plaintext DM with fallback after a failed encrypted payload. Comment and link fixes only — no behaviour, no test, and **no gate moved**; the `disco#info` IQ node omission is tracked separately as [#1271](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1271). The latest 2026-12-22 pass made one runtime change, inside G5 rather than towards an open gate: G5's point 6 had recorded the peer's §7.7 serialisation MUST as a property of a stack LunarWing does not have, and that was wrong. `OmemoStore::open_signal_state` builds a fresh libsignal `Context` per operation, so the library's `signal_lock` never spanned two calls and every store operation ran on its own blocking task — a lost ratchet step was reachable on the shipped legacy path. Every store operation now takes a per-account `Arc<tokio::sync::Mutex<()>>` inside the blocking closure, and `concurrent_encrypts_on_one_session_all_decrypt` covers it (it fails when the lock is removed). **No gate moved**: G5 stays Design written and G4 remains the sole discharged gate. The 2026-12-23 pass extended the lock to independently constructed managers. They use the same canonical `v2` directory for lock lookup and state I/O from the first read onward. Tests cover concurrent initialisation, `..` and symlink aliases, replacement managers, independent stores and retries. The latest 2026-12-23 pass added [G5 profile validation](OMEMO_PQ_EXTENSION_PLAN.md#g5-migration-of-existing-sessions-and-persisted-state). Unknown or malformed tags fail the open without changing records. No earlier tagged profile has shipped. A test-only transition exercises prekey replacement, rollback and retry while preserving the local identity, device ID and peer trust pins. The 2026-12-24 pass defined and implemented recovery after an interrupted profile migration, which the twelfth pass's approval required before a real transition could be authorised: every migration step is journalled and `fsync`ed before it is applied, the live identity is backed up rather than overwritten, and the next open replays an abandoned journal backwards before reading any account state. A staging directory whose provenance cannot be established is retained and the open fails. The latest 2026-12-24 pass closed that pass's review, which requested changes on two restart failures: the journal is now replaced by an `fsync`ed sibling snapshot rather than rewritten in place, so an interruption during publication keeps a complete journal, and rollback records durable progress per reversed step and distinguishes an outstanding move from one already reversed, so a rollback interrupted a second time resumes instead of moving a restored identity out of the live store again. Completion is recorded before cleanup, and a rollback that cannot put every retired record back is refused rather than reported as success. This is recovery, not a multi-file transaction, and the production migration list stays empty. G4 remains the sole completed gate, G3 and G5 have partial implementations, and G1/G6 remain deferred. |

## Historical records

[The history index](history/README.md) explains each archived plan. These records
preserve original proposals, dated implementation claims and test evidence; they
are not active task lists. Dated files have descriptive names rather than labels
such as `STATUSTODAYWED`.

- **Implemented:** OpenCode 2 worker exploration, WeeChat relay bootstrap, and
  self-improving skills B-2/B-3.
- **Completed validation and status snapshots:** Engine V2 local compatibility,
  skill-feedback live E2E, and the original B-1/B-2/B-3 status record.
- **Pre-existing archive:** Near/IronClaw naming-removal plan, whose original
  done marker was not accepted as completion evidence by its later audit.

## Maintenance rules

1. Keep a plan here while it has actionable, unshipped work. State its tracker,
   purpose, last verified status and remaining gates near the beginning.
2. Distinguish design intent, implementation and live validation. An old plan is
   not evidence that its checkboxes or claims still describe current source.
3. Move delivered plans and superseded status snapshots to `history/` with a
   banner linking to the current implementation, specification or successor work
   item. Preserve their historical text and evidence.
4. Name dated status records `SUBJECT_STATUS_YYYY-MM-DD.md`; give durable plans a
   subject-based name. Do not create undated `TODAY`, `WED`, `PHASEN` or opaque
   shorthand filenames.
5. Use GitLab work items for execution ownership and prioritization. Do not add
   placeholder plans; proposals for undecided work belong in `docs/proposals/`.
6. Update this index, [the documentation index](../README.md), inbound links and
   the archive index whenever a plan is added, moved or completed. Do not rewrite
   old release notes merely to relocate their historical references.

Superpowers retains its separately indexed plans in
[`docs/superpowers/plans/`](../superpowers/plans/). Subsystem contracts remain
beside their source; this directory does not replace those specifications.

Reorganized for [work item #794](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/794).
