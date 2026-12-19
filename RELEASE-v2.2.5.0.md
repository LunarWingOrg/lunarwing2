# Release Notes for LunarWing v2.2.5.0

## Codename: Kagaribi (篝火) — "Watchfire"

> Coals beside the gate.<br>
> The watchman records the knock,<br>
> never the password. 篝火

*A watchfire lights the gate without giving away the countersign.*

Kagaribi is the fire kept burning beside a gate so the watchman can see who
arrives. The maintainer proposed and chose the name, which is recorded with
its accompanying text in [`docs/ops/v2.2.5.0_CODENAME.md`](docs/ops/v2.2.5.0_CODENAME.md).

**Release date:** 2026-12-19

## Highlights

- **Conversation history is deterministically ordered.** PostgreSQL gains a
  `write_order` identity column and a unique composite index
  (`ic/migrations/V29__conversation_message_order.sql`); libSQL indexes the
  existing order. Full reads and cursor windows now use `(created_at,
  write_order)` on PostgreSQL and `(created_at, rowid)` on libSQL, so equal
  timestamps no longer make a page boundary ambiguous.
- **Mission notices no longer displace an answer.** A server-generated UUID is
  allocated before a notice is broadcast and retained as the message id, so
  newly delivered notices appear as their own history entry instead of taking
  the place of the answer to a nearby question. This is a claim about *new
  writes* read together with the turn; existing `assistant` rows remain
  ambiguous.
- **Mission restart and retry are bounded.** A mission attempt is stamped on
  the spawned thread at birth and compared against policy before scheduling,
  and a missing or failed attempt read stops retry instead of reopening
  attempt 1. This covers the restart-replay and ordinary retry-budget cases
  separately.
- **Engine V2 terminal and recovery paths report honestly.** Forced-final-text,
  terminal persistence, failed Running/Waiting saves and restart recovery pass
  reviewed tests and gate cases; a completed explanation no longer becomes a
  persistent authentication prompt, and a failed recovery is no longer reported
  as a completed one.
- **OpenCode 2 Console policy is now measured.** With the corrected evaluator,
  all five control sessions observed the Console instruction and all six
  managed sessions withheld it, on five measured images. The earlier
  inconclusive result was an evaluator-ordering issue, not a worker leak. The
  managed sessions still requested the instruction list: the policy withheld
  the content, not the request.
- **Dependency security.** Wasmtime and `wasmtime-wasi` move to `48.0.12` after
  the advisory database flagged `48.0.11` for RUSTSEC-2026-0691, -0692 and
  -0693. The `[bans]` floors in `ic/deny.toml` moved with them. The crate sweep
  added no advisory acceptance.
- **Pairing diagnostics no longer carry the code.** XMPP, Signal, DarkIRC and
  WeeChat pairing paths log the sender and whether the request was newly
  created, without recording the code. The code still reaches the requester in
  the pairing reply and the operator through `lunarwing pairing list <channel>`,
  which needs the operator's own access.

## Security and reliability

- The v2.2.5.0 crate sweep bumped owned packages and updated external crates.
  See [`docs/ops/v2.2.5.0_CARGO_DENY_AUDIT.md`](docs/ops/v2.2.5.0_CARGO_DENY_AUDIT.md)
  for the follow-up audit. The upgrade to Wasmtime `48.0.12` supersedes the
  audit's Wasmtime paragraph.
- `ic/deny.toml` carries **15 distinct standing advisory IDs** at the pinned
  head. Since `v2.2.4.0`, the `chrono` version listed in the explanation for
  an existing advisory exception was corrected from `0.4.45` to `0.4.46`.
  The exception already covered that version by advisory ID. The
  correction introduced no additional dependency upgrade or advisory acceptance.
- Both worker bridges (Kimi and LunarDepth) and the separately deployed
  LunarDepth application pin `ws` to `8.23.2`. Wingtip is the desktop client
  and is tracked separately.
- OMEMO work in this cycle is an interoperability plan, an inventory
  correction and regression tests. **The production wire protocol is still
  classical**; no negotiated post-quantum option was added, and the two
  interoperability gates still require a second implementation.
- DM pairing codes stay out of relay diagnostic events. The 12-byte scrubber
  threshold did not change. This release also updates how paired allowlists
  are published. Relay diagnostics record the pairing request without the code.
- The WASM channel host no longer drops the guest's own log records, and
  declared setup settings stay consistent across startup.
- Worker job events are scoped to the job owner with private errors kept out
  of the broadcast, and `GET /api/jobs/{id}/events` is bound to one cursor
  page.
- Multica channel HTTP error bodies no longer reach poll logs and reply
  errors, and the WeeChat `on_broadcast` 401 loop is fixed.

## Tools and workers

- Kimi Code stays at **2.9.0** by maintainer decision. The lane's
  source-commit pin and in-image verification were corrected without changing
  the installed package.
- OpenCode 1 is **v1.19.6**; OpenCode 2 is **v2.5.1**.
- Worker input manifests now record the previously unrecorded copied files.
  That widened the *recorded* input set without adding runtime files.
- The shared Debian snapshot for the five worker Dockerfiles, the sandbox and
  CI is **`20261213T145723Z`**.
- The OpenCode 2 Console-policy live comparison ran the unmodified evaluator
  in isolated non-root containers with networking disabled and a loopback mock
  Console. All 11 baselines and observers per image were healthy. Each session
  made one instruction-list request. These observations apply to the five
  measured images only — check any replacement digest separately.

## Compatibility

| Component | Version / status |
|---|---|
| LunarWing packages | `2.2.5`; Rust MSRV `1.96.1` |
| WASM channel crates | `2.2.5` (XMPP, Multica, DarkIRC, WeeChat) |
| Channel capabilities metadata | XMPP `0.1.32`, Multica `0.1.30`, DarkIRC `0.1.23`, WeeChat `0.2.24` |
| Wasmtime / `wasmtime-wasi` | `48.0.12` |
| Wasmtime cache patch | `wasmtime-internal-cache` `48.0.12`; resolved `zstd` `0.14.5`, `zstd-safe` `8.4.0` (the patch's requirement floor stays `0.14.3`) |
| HTTP / TLS / SSH | reqwest `0.13.5` (patched), rustls `0.23.49` (a transitive `0.22.4` also resolves), russh `0.65.4` |
| Kimi Code / OpenCode 1 / OpenCode 2 | `2.9.0` / `v1.19.6` / `v2.5.1` |
| Shared Debian snapshot | `20261213T145723Z` |
| Database schema | V29 added since `v2.2.4.0` (PostgreSQL and libSQL) |
| Standing advisory acceptances | 15 IDs in `ic/deny.toml` |

All eleven manifests the tag guard checks are at `2.2.5`, including Multica.
These are checked-in versions, not confirmation of deployed worker images or
final publication gates.

## Upgrade notes

1. **Back up before upgrading, and schedule the window.** PostgreSQL V29 adds
   an identity column and a composite index, which takes an exclusive lock and
   rewrites `conversation_messages`. Existing rows get a stable tie order
   during the rewrite; the original order of historical ties cannot be
   guaranteed. For details on V29 ordering, see
   [`ic/src/db/CLAUDE.md`](ic/src/db/CLAUDE.md).
2. **Plan the rollback before you start.** Keep V29 embedded in the rollback
   build or restore a compatible backup. A V28-only binary can reject the
   newer migration history at startup. libSQL V29 adds an index and leaves
   message rows unchanged.
3. **Upgrade writers and readers together** for the notice-history change. New
   mission notices get their own history entry. Existing `assistant` rows are
   ambiguous, an intervening notice can separate a tool from its answer, and
   recovery of old pairings is not promised.
4. **Rebuild the daemon, XMPP bridge and enabled WASM extensions.** Use
   `ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>` and
   `refresh-extensions <tenant>` as needed. A successful rollback does not mean
   the forward upgrade completed.
5. **Rebuild and verify worker images** through the protected candidate, scan
   and promotion process.
6. **Reconcile outstanding mission interruptions before any downgrade.** A
   downgrade can lose the per-thread interruption record introduced in this
   cycle.
7. **Keep the paired cursor fields together** when reading history. Older
   clients using only `before` still exclude the entire boundary timestamp.

## Known limitations

- **Pipelines on the pinned head are not all settled.** At the pinned head the
  branch pipeline is `pending` (10227); the previous branch run on `3528f70f6`
  passed 43/43 including all four advisory jobs. The head that is finally
  tagged must be green on its own.
- **Reconnect can still hide live progress in a narrow case.** A 429 refusal
  to a second send on a notices-only page can leave the earlier question's
  progress hidden.
- **Notice history claims are limited to new writes** read together with the
  turn. Older rows are not re-paired, and a turn is not guaranteed intact across
  every history boundary.
- **The OMEMO production protocol is still classical.** No negotiated
  post-quantum option exists, and the two interoperability gates still need a
  second implementation.
- **Worker exposure and Console-policy checks are not a containment boundary.**
  They are detection and configuration safeguards against a compromised agent.
  Tenant worker credentials and egress remain governed by separate policy.
- **Console-policy evidence covers five measured images only.** Any replacement
  digest must be evaluated separately.
- **Kimi Code stays on 2.9.0** for this release; reconsideration is optional in
  a later cycle.
- **Hermes skill import is preparation, not installation.** Extraction,
  translation and preview work; the loader write path is still future work
  (`hermes_kawarimi/README.md`).
- **Wingtip is the desktop client, not a third worker lane**, and is tracked
  separately from the worker `ws` pins.
- **The pre-tag secret-history baseline has yet to be refreshed.** The refresh
  takes place at tag time.

## Contributors

cmcsun, SweetieBot, Crucible, Tenpo, Paseo, Volta, AJ, Rares, Baud, and several anonymous members
of the LunarWing foundation.

*Coals beside the gate: enough light to see who arrives, and nothing given
away.*
