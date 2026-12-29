# Release Notes for LunarWing v2.2.6.0

## Codename: Yamabiko (山彦) — "Mountain echo."

> A call through the pines.<br>
> The path bends around the ridge.<br>
> My own voice comes home. 山彦

*The path turns. The answer still finds the caller.*

Yamabiko is the mountain echo: the voice that comes back after the path has
turned.

**Release date:** 2026-12-29

## Highlights

- **Keep chatting while a worker runs.** A routed `wait=true` job reserves
  space for its reply before dispatch and releases the chat turn. The result
  arrives once, as a live notice on the original thread, even if you switch
  threads in the meantime. Chat history retains the original turn but has no
  separate entry for the result. Jobs with an explicit write-back policy
  still wait inline.
  ([WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259),
  [!3439](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3439).)
- **XMPP polls wait at most five seconds for a dispatch slot.** Repeated
  timeouts show up in channel health. The poll loop keeps the current page and
  pending cursor writes in memory across retries, so it can resume without
  calling the guest again or spending more of its emit budget.
  ([WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260),
  [!3438](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3438).)
- **Engine V2 matches skills by name on re-import.** Changing a budget or
  exclusion updates the existing skill in place. Replacing the body leaves
  one active copy. Identical imports write nothing, and locally edited,
  archived and demoted skills keep their changes.
  ([WI#1261](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1261),
  [!3450](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3450).)
- **LunarVoice supports 54 named voices.** All 54 `kokoro-multi-lang-v1_0`
  names produced playable, non-silent WAV audio on a live tenant. Omitting
  `voice` or passing an empty string selects `af_heart` (speaker 3), confirmed
  by comparing the audio. An unknown name now returns HTTP 400 with the
  specific error `unknown_voice`.
  ([WI#1252](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1252),
  [!3437](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3437),
  [evidence](docs/ops/WI1252_LIVE_VOICE_CHECKS.md).)
- **A Hermes agent migrates end to end.** A real Hermes installation was
  imported into a fresh disposable LunarWing PostgreSQL tenant over Engine V2
  and exercised after restart; the second run was against the repaired tree
  with the stock 4,000-token skill budget. Selected mounted volumes now export
  and restore, and a replaced workspace document no longer leaves stale search
  chunks behind.
  ([WI#252](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/252),
  [!3446](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3446),
  [WI#1249](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1249),
  [WI#1251](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1251),
  [WI#312](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/312),
  [live acceptance](docs/ops/ITEM252_KAWARIMI_LIVE_ACCEPTANCE.md),
  [rehearsal](docs/ops/ITEM1249_KAWARIMI_REHEARSAL.md).)
- **Tenant port allocation validates before it publishes.** mt-admin now
  rejects out-of-range and duplicate worker reservations before writing the
  registry, and both v18 migration paths use the effective ranges and preserve
  the original file on refusal. Existing affected fleets still need the
  documented manual recovery; this fix does not renumber tenants.
  ([WI#1250](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1250),
  [!3428](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3428).)
- **The GitLab WASM tool supports issue assignment and more reliable search.**
  `update_issue` accepts `assignee_ids`. A search hit with a string in a
  numeric field no longer causes `search_blobs` to drop the entire page.
  ([WI#1241](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1241),
  [!3402](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3402);
  [WI#1242](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1242),
  [!3406](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3406).)
- **DarkIRC export checks migration readiness with the key manager.**
  A verified `Installed` Stage A record no longer blocks upgrade, export,
  baseline rewrite or adoption on its own.
  A nonempty `key-exchange/pending` directory no longer rules out export.
  A real export calls `darkirc-contact migration-ready`; a dry run reports
  that it defers this check. Migration accepts five contact states:
  `legacy-active`, `legacy-noncompliant`, `Installed`, `LocallyActivated` and
  `PeerVerified`.
  An open activation or verification intent still blocks migration, even for
  an `Installed` contact mid-activation or a `LocallyActivated` contact
  mid-verification. Ledger validation accepts the deferred states `RolledBack`,
  `VerificationOverdue` and `VerificationFailed`, but those contacts cannot
  travel in a bundle. `Expired`, `Cancelled` and `Revoked` are invalid contact
  states. `Expired` and `Cancelled` are valid on tombstones for consumed
  exchanges. Pending exchange files and rollback snapshots stay on the source.
  The export includes installed contacts' local private keys
  (`my_dm_chacha_secret`) — protect it as an owner-only credential archive.
  mt-admin exposes Stage B through `activate`, `confirm-activation`,
  `resolve-activation` and `rollback-activation`; the
  four Stage C verbs refuse without `--enable-stage-c` and live operation is
  disabled, so the shipped key helper links no transport. Live-host acceptance
  of Stage A is still open.
  ([WI#1148](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1148),
  [!3399](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3399),
  [!3454](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3454),
  [status](docs/ops/DARKIRC-KEYEXCHANGE-STATUS.md).)

## Security and reliability

- **OMEMO enforces stricter refusal rules.** Production sessions remain
  classical. The default `hybrid-first` policy permits classical fallback,
  and the current session library offers no post-quantum key establishment.
  With `hybrid-required`, a failed post-quantum negotiation now stops the
  exchange. **G4 is the only completed gate.**
  The receive path rejects encrypted payloads from other namespaces. Discovery
  advertises the classical namespace, but reading a peer's advertised features
  is still limited to test builds (G3). Conversation selection, isolation and
  restore tests use a test double (G5). The preflight reports an offline
  inventory only. Exit code 2 means the exchange is blocked, including when
  the bindings are unavailable.
  ([WI#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240),
  [plan](docs/plans/OMEMO_PQ_EXTENSION_PLAN.md),
  [inventory](docs/security/crypto-inventory.md).)
- **Two dependency fixes followed the crate security audit.** The audit
  at `effa8d933` checked all **15** standing advisory acceptances against
  RustSec `c5d0516f4`. It found no unaccepted reachable vulnerability,
  unsoundness finding or yanked pin. Both subsequent fixes preserve the same
  15 acceptances in `ic/deny.toml`.
  ([WI#1227](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1227),
  [audit](docs/ops/v2.2.6.0_CARGO_DENY_AUDIT.md).)
  - **Linux credential storage (RUSTSEC-2026-0724).** LunarWing now uses
    `secret-service 6.0.0` with `zbus 6.9.0`. This removes the `zvariant` 4
    and `zbus_names` 3 dependency chains from the daemon and XMPP bridge.
    ([WI#1282](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1282).)
  - **Server-sent events (RUSTSEC-2026-0733).** A leading UTF-8 byte order
    mark could make the event parser panic. The daemon and XMPP bridge both
    use `eventsource-stream 0.2.3` with the upstream fix backported. Rig
    stays at `0.40.0`.
    ([WI#1301](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1301),
    [!3583](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3583),
    [patch details](ic/patches/eventsource-stream/LUNARWING-PATCH.md).)
- **Secret-history scanning is optional.** v2.2.5.1 retired the blocking
  history check and its commit-bound baseline. Operators can now schedule
  `secret-history-advisory` to scan project history. A separate merge request
  job tests the scanner on synthetic fixtures. Both jobs are non-blocking.
  Current-tree secret detection is unchanged.
  ([WI#1233](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1233),
  [WI#1238](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1238).)
- **Kawarimi imports single-element lists from Mem0 and Enfold.** The pickle
  reader now handles single tags, nested lists and bulk lists correctly.
  Malformed streams still raise `UnsafePickleError`.
  ([WI#1247](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1247),
  [!3424](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3424).)
- **Self-repair distinguishes policy refusals from tool failures.** A refusal
  before execution no longer counts against a tool, including in historical
  records. An execution error that quotes another tool's refusal still counts.
  When a lightweight routine runs a tool successfully, LunarWing clears that
  owner's failure count and repair attempts on a best-effort basis without
  delaying delivery. A refusal, timeout, tool error or unexecuted call leaves
  the incident visible. Five fresh failures can open a new incident with its
  own repair budget.
  ([WI#1266](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1266),
  [WI#1267](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1267),
  [WI#1273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1273).)
- **Imported assistant prose is neutralized on replay.** Kawarimi imports keep
  the original assistant text; on replay LunarWing escapes chat-template role
  markers in that text before sending it back to the model, so a
  `<||>`-style role injection at the assistant position cannot survive the
  round trip. No re-import is needed.
  ([WI#1272](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1272),
  [!3483](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3483).)
- **A completed worker image push survives a lost BuildKit connection.** Once
  the build records the pushed image digest, a subsequent rootless `buildkitd`
  shutdown no longer marks the candidate as failed.
  ([WI#1235](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1235),
  [!3416](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3416).)
- **Engine V2 tests handle slower runners more reliably.** The deferred queue
  test resets its wait after each delivery while keeping an overall time limit.
  It still checks for a single busy response when the queue overflows.
  ([WI#1239](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1239),
  [!3417](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3417).)

## Tools and workers

- **Kimi Code and both OpenCode versions keep their existing pins.**
  [The worker review](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3566)
  confirmed **Kimi Code 2.9.0**, **OpenCode v1.19.6** and **OpenCode v2.5.1**.
  Kimi Code 2.10.0, 2.11.0 and 2.11.1 require Node 24.15.0 or later. Kimi
  and LunarDepth share a Node 22.23.4 base. OpenCode v2.6.7 removed four
  worker controls (`env_secrets`, `identities`, `litellm`, `mcp_skills`),
  so the worker build's flag check rejects that version.
  ([WI#1231](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1231),
  [WI#1244](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1244),
  [WI#1292](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1292),
  [!3400](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3400),
  [!3415](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3415),
  [worker record](docs/ops/WORKER-CONTAINERS.md).)
- **The five worker images, sandbox and CI share Debian snapshot
  `20261219T084158Z`.** All five worker candidates built, pushed and passed
  their scans on [master pipeline 10790](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10790).
  ([WI#1234](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1234),
  [!3403](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3403).)
- **Worker selection now distinguishes an unselected worker from an unknown
  selection.** If mt-admin cannot confirm a tenant's choices in the ports
  registry, it reports the affected workers and refuses operations that
  depend on those choices, including route removal and container refresh.
  Writer checks report an unknown state. If a worker URL cannot be resolved,
  mt-admin must confirm that the worker is unselected before omitting its
  URL. Otherwise it stops before replacing the tenant's environment file.
  ([WI#1293](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1293),
  [WI#1300](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1300),
  [!3575](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3575),
  [!3582](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3582).)
- **WASM tools received patch updates.** The compatibility table lists the
  registry versions, including the GitLab assignment and search fixes.

## Documentation and testing

- **The operations guides now identify database migration V29 and ports
  registry v19.** At `39fac98a1`, the documentation check resolved 409 relative
  links and 67 rendered anchors across 268 Markdown pages. All 227 distinct
  script and module paths in the current guides existed at that revision.
  ([WI#1230](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1230),
  [!3414](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3414),
  [!3422](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3422).)
- **Two independent test runs exercised live tenants.** The first covered
  13 checks, including the gateway API, all 12 WASM extensions, 25 XMPP bridge
  tests and 88 GitLab tool tests. The second covered Kawarimi volume export
  and import, the LunarVoice map and the GitLab tool.
  ([WI#1243](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1243),
  [WI#1248](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1248),
  [evidence](docs/ops/wi-1243-evidence/README.md),
  [report](docs/ops/WI1248_FEATURE_TEST.md).)
- **Two reported issues could not be reproduced.** The checks covered
  [interactive chat clearing failures for unexecuted tools](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1275)
  and [DarkIRC Stage B cancellation after rollback](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1276).
  Neither investigation required a production change.
- **`docs/bugs` was reconciled against current source** and the findings filed
  as work items; two of them (WI#1259, WI#1260) are fixed in this cycle.
  ([WI#1253](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1253),
  [!3434](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3434).)
- **DarkIRC multi-tenant operations and OMEMO interop gained runbook coverage.**
  The multi-tenant guide documents the `lunarwing-darkirc-exec` startup
  selector, unit regeneration on upgrade or rollback, and the restart needed
  after an atomic configuration replacement; the local Stage B tests cover a
  parser closing the file during startup. The OMEMO PQ interop runbook adds an
  optional text inventory of the vendored session sources and the
  `bindings.rs` interface gap, reporting text hints only — even a match for
  every term leaves bundle production and consumption unverified, and missing
  bindings leave the exit code unchanged. Per-conversation selection tests stay
  separate from production support. The standalone Stage B tests find `python3`
  with `tomllib` on the caller's `PATH`. Before compilation, the Stage C runner
  checks that `python3 -I` can import `tomllib` in a cleared environment with
  `PATH=/usr/bin:/bin`. An interpreter available only under `/usr/local/bin`
  suffices for Stage B but fails the Stage C preflight.
  ([multi-tenant guide](docs/ops/DARKIRC-MULTITENANT.md),
  [interop runbook](docs/ops/OMEMO_PQ_INTEROP_RUNBOOK.md),
  [Stage C runbook](docs/ops/DARKIRC-STAGE-C-ROUNDTRIP-RUNBOOK.md).)

## Compatibility

| Component | Version / status |
|---|---|
| LunarWing packages | `2.2.6`; Rust MSRV `1.96.1` |
| WASM channel crates | `2.2.6` (XMPP, Multica, DarkIRC, WeeChat) |
| Channel capabilities metadata | XMPP `0.1.33`, Multica `0.1.31`, DarkIRC `0.1.24`, WeeChat `0.2.25` |
| Tool registry pins | cavepony `0.4.20`, gitlab `0.1.28`, gotify `0.1.12`, llm-context `0.1.18`, multica-bridge `0.1.20`, ssh `0.1.16`, vision-analyze `0.2.13`, voice-transcribe `0.1.17`, web-search `0.2.19` |
| Wasmtime / `wasmtime-wasi` | `48.0.12` |
| Wasmtime cache patch | `wasmtime-internal-cache` `48.0.12`; resolved `zstd` `0.14.5`, `zstd-safe` `8.4.0` (the patch's requirement floor stays `0.14.3`) |
| HTTP / TLS / SSH | reqwest `0.13.5` (patched), rustls `0.23.49` (a transitive `0.22.4` also resolves), russh `0.65.4` |
| Server-sent events | `eventsource-stream 0.2.3` with the RUSTSEC-2026-0733 fix in both the daemon and XMPP bridge |
| Linux credential storage | `secret-service 6.0.0` with `zbus 6.9.0` |
| Held dependencies | rig-core `0.40.0`, html-to-markdown-rs `3.19.1` |
| Kimi Code / OpenCode 1 / OpenCode 2 | `2.9.0` / `v1.19.6` / `v2.5.1` |
| Shared Debian snapshot | `20261219T084158Z` |
| Ports registry | v19 |
| Database schema | Unchanged since `v2.2.5.0`; V29 remains the latest migration (PostgreSQL and libSQL) |
| Standing advisory acceptances | 15 IDs in `ic/deny.toml` |

All eleven product manifests checked by the tag guard use `2.2.6`, including
Multica. For existing tenants, verify the deployed worker images during upgrade.

## Upgrade notes

1. **Back up before upgrading.** No SQL migration changed in this cycle, so the
   schema upgrade path is the v2.2.5.0 one (V29). A rollback to a v2.2.4.x
   binary still faces the V29 migration history.
2. **Rebuild the daemon, XMPP bridge and enabled WASM extensions.** Use
   `ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>` and
   `refresh-extensions <tenant>` as needed. A successful rollback does not mean
   the forward upgrade completed.
3. **Rebuild and verify worker images** through the protected candidate, scan
   and promotion process. The Debian snapshot moved to `20261219T084158Z`; a
   worker image built from an older base is not the released one.
4. **Keep deferred worker replies across view switches.** When a `wait=true`
   job releases the turn, the result arrives as a live notice on the original
   `thread_id` without a `message_id` or `client_turn_id`. Chat history has
   no separate row for that response. See
   [`docs/guides/GATEWAY_CHAT_API.md`](docs/guides/GATEWAY_CHAT_API.md).
5. **A sandbox job keeps its first recorded outcome.** For deferred `wait=true`
   Docker jobs, the first successful write of a terminal status wins. Later
   callbacks, cancellations and waiters cannot overwrite it. Reaching the
   observation deadline alone leaves a running job active. LunarWing logs
   storage errors without retrying the write. Persisting job status adds no
   chat-history row.
   ([WI#1262](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1262),
   [WI#1268](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1268),
   [WI#1270](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1270).)
6. **XMPP: back up the account store before upgrading.** Local OMEMO device IDs
   must be in `1..=2147483647`. An older `v2` identity persisted outside that
   range now fails validation before any profile or envelope rewrite and
   prevents XMPP startup. Changing `XMPP_OMEMO_DEVICE_ID` to `0` or to another
   valid number does **not** renumber the stored identity; preserve the
   original account files if this occurs. A zero setting still permits
   automatic selection for a new account. This affects existing classical OMEMO
   accounts independently of any future protocol work.
7. **DarkIRC: re-render tenant units on upgrade or rollback.** Both the
   systemd-user and OpenRC units now start the daemon through
   `lunarwing-darkirc-exec`, which opens the tenant configuration read-only on
   descriptor 3 and replaces itself with the selected executable using
   `--config /proc/self/fd/3`. mt-admin installs the matching helper and refuses
   to start a tenant whose unit is stale, telling you to run
   `render-units <tenant>`. Re-render the matching units when rolling the admin
   scripts back as well. The running process keeps the startup inode until it
   exits, so a restart is needed after an atomic configuration replacement to
   pick up the new inode. OpenRC also preserves mode `0700` on
   `state/darkirc` so the key helper can reopen it after a restart.
8. **DarkIRC: a pre-stop refusal leaves tenant services untouched.**
   If `stop-tenant-for-upgrade` fails, check the root-owned marker with
   `ic/scripts/lunarwing-mt-admin.sh last-stop-phase <tenant>`. Exit code 20
   or a marker of `start` or `refused` for this attempt confirms a **pre-stop
   refusal**. The wrapper discards this run's candidate worker images and
   restores the checkout and pre-upgrade stash. It leaves services and promoted
   images untouched. Check `mt-admin status <tenant>` before retrying.

   Otherwise, the wrapper treats the stop as **partial or uncertain**. This
   includes `started` and missing, unreadable, malformed or stale markers.
   Check the build stage with `mt-admin last-build-stage <tenant>`. The wrapper
   attempts an automatic restart only if the build stage is `none` and the
   previous checkout was restored. If the build stage is unknown, the wrapper
   skips the restart. Check `mt-admin status <tenant>` before manual rollback.

   This change does **not** repair a legacy `state/darkirc` mode on its own: the
   key helper still requires tenant ownership and exactly `0700` before upgrade
   readiness, and the systemd counterpart of the OpenRC hardening is still open
   ([WI#1280](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1280)).
   See the recovery guidance in
   [`docs/ops/WORKER-CONTAINERS.md`](docs/ops/WORKER-CONTAINERS.md)
   ([WI#1283](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1283)).
9. **Re-check port reservations on an existing fleet.** The allocator now
   refuses duplicate and out-of-range worker reservations, but it does not
   renumber tenants that already collided; those need the documented manual
   recovery.
10. **Review affected Kawarimi imports.** A replaced indexed document now
   retires its chunks and invalidates the index marker, and startup walks the
   repair backlog in 100-document pages. Follow the reconciliation guidance in
   [WI#1251](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1251)
   for imports made before the fix.
11. **Check the configured destination when a Kimi prompt fails.** The failure
   report now shows the model alias and endpoint captured before launch, even
   if the configuration changes during the turn. Both fields have length
   limits, and the report skips invalid endpoints. These details show where
   the worker intended to send the request. Check the provider logs to
   confirm receipt.
   ([!3548](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3548),
   [WI#1279 live checks](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279#note_37731).)
12. **Check for preserved worker routes after upgrading.** For an unselected
   worker, mt-admin removes a route only when it can identify a single
   generated entry with the reserved loopback endpoint and no extra settings.
   Saving settings in the daemon can preserve a route even with default values
   such as `endpoints = []`. Custom endpoints and ambiguous entries also stay
   in place. If mt-admin cannot confirm the selection, it cancels pending
   removals. Check the `Worker config:` lines in `mt-admin status <tenant>`
   even when the command succeeds. Inspect preserved entries in `config.toml`
   before removing any stale routes.
   ([WI#1288](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1288),
   [!3564](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3564),
   [!3570](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3570),
   [worker configuration guide](docs/ops/WORKER-CONTAINERS.md).)
13. **If worker selection is unknown, check the upgrade log before restarting.**
   Check the last completed stage and any rollback, then repair the named
   entries in the ports registry. If provisioning stopped early, finish it
   and verify any required database restore before starting the tenant.
   If startup completed and only the worker refresh
   failed, retry `refresh-worker-containers <tenant>`. After it succeeds,
   run `start-tenant <tenant>` to recreate the removed containers. See the
   [worker recovery instructions](docs/ops/WORKER-CONTAINERS.md#rebuilt-image-rollout-image-id-contract).
14. **For repeated connection refusals, check `worker-failure-log`.** The
   daemon logs each five-minute probe while refusals continue. The report
   includes task-container and service state, flags incomplete reads and
   continues to the remaining logs. When an OpenRC worker supervisor log
   exceeds the 1 MiB read limit, the report marks its tail unavailable.
   ([WI#1294](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1294),
   [!3576](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3576).)

## Known limitations

- **The OMEMO production protocol is still classical.** The namespace (G1) and
  authentication (G6) decisions are deferred. G2 and G7 still require a
  compatible stack and a live exchange with an independent client. G3 advertises
  only the classical namespace, and G5 tests conversation selection and restore
  with a test double. The offline §4.3 bundle codec (`#[cfg(test)]`) checks
  XML and verifies prekey and identity signatures against the pinned peer
  format. It stores no peer identities and publishes nothing. No post-quantum
  session has been established with any client.
- **Startup cannot recover an unrecorded sandbox outcome.** If storage fails
  before the terminal write, the job can remain `running` or `creating`.
  On startup both backends mark these leftover jobs `interrupted`.
  ([WI#1262](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1262).)
- **The live worker reply has no durable history row.** A client that drops the
  live `response` for the originating thread has no history entry to recover it
  from. Persisting the job's terminal status does not add one.
- **XMPP poll retention is in-memory.** A stalled consumer can still delay
  delivery, and the retained page does not survive a process restart.
- **Worker exposure and Console-policy checks provide detection and
  configuration safeguards.** Containment still depends on mt-admin's
  per-tenant egress controls.
- **DarkIRC live-host acceptance is still open.** The source and local
  validation are complete, but the OpenRC and systemd-user H3 runs have not been
  recorded, and Stage D and delivery remain disabled
  ([status](docs/ops/DARKIRC-KEYEXCHANGE-STATUS.md),
  [WI#1111](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1111)).
- **A legacy `state/darkirc` mode is not repaired automatically.** The OpenRC
  unit re-applies mode `0700`, but the systemd-user unit has no counterpart, so
  a legacy directory keeps its prior mode until the configuration is
  regenerated. The key helper still refuses to open the state unless it is
  tenant-owned and exactly `0700`, so upgrade readiness can fail on an existing
  tenant until an operator fixes it. The intended repair
  ([!3549](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3549))
  closed unmerged and the work is tracked in
  [WI#1280](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1280)
  for a later milestone.
- **Kimi Code upgrades require a shared Node update.** Moving beyond 2.9.0
  requires coordinating the base image with LunarDepth. The image build also
  requires a matching bundle entry for the selected version.
- **Wingtip is the desktop client.** The mobile and desktop companion betas
  are outside this release and tracked in
  [WI#465](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/465).

## Contributors

Git credits the following authors for changes since `v2.2.5.1`:
**Applejack (autonomous), SweetieBot (autonomous), Rarity (autonomous),
lunarwingorg, Paseo Lunarwing, crucible, baud, volta** and **LunarWing**.

Thank you also to the members of the LunarWing foundation who contributed
anonymously.

*The path turns. The answer still finds the caller.*
