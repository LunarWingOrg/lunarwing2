# Release Notes for LunarWing v2.2.6.0

## Codename: Yamabiko (山彦) — "Mountain echo."

> A call through the pines.<br>
> The path bends around the ridge.<br>
> My own voice comes home. 山彦

*The path turns. The answer still finds the caller.*

Yamabiko is the mountain echo: the voice that comes back after the path has
turned. The maintainer chose the name on
[WI#1232](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1232#note_35552)
(2026-12-21). The name and this verse are new text; they appear in no earlier
release note.

**This is a first draft, not a release and not a declaration that protected
release gates passed.** The release date is not set. Every claim below was
checked against one development head, named in *What this draft is pinned to*;
a claim that has not been rechecked against the head that is finally tagged is
not a verified claim.

**Release date:** not set

## What this draft is pinned to

Checked against **`aa277cb32d25442e57868a0767db4eec7875e87c`** (2026-12-29,
`Merge branch 'master' into 'aragents/kimil00p/v2.2.6.0'`), the head of the
release branch `aragents/kimil00p/v2.2.6.0` when this draft was re-pinned. The
release branch and `master` (`04adf1572`) share tree `c525c1205`; the two
histories differ by one commit (752 against 751). The cycle covers changes
reachable since the `v2.2.5.1` tag (`bee7c73b4`, 2026-12-19): **752 commits**.
Since the crate audit point `effa8d933`: **619 commits**, **72 changed
non-vendor `.rs` paths** and **30 changed `ic/vendor/` directories**.

This draft was first pinned to `93c788f09` (293 commits), then to `b9caf071d`
(639), to `b1e7517ea` (658) and to `0c0ca46ff` (696). Every count, attribution
and behavioural claim below has been re-measured at the current head rather than
carried forward. `aa277cb32` is **56 commits** beyond the previous pin
`0c0ca46ff`; no Cargo manifest, lockfile or `ic/vendor/` path changed across
that window, so both dependency comparisons below are unchanged from the
previous pin.

Nothing re-pins this automatically. The v2.2.4.0 draft went stale three times
in one cycle because the tree moved under it. If the head has moved, re-run
every check in *Before tagging* against the new head and re-pin this section.

## Highlights

- **A long worker job no longer holds the conversation.** A routed
  `wait=true` worker job reserves reply capacity before dispatch, releases the
  originating turn, and delivers one retained deferred result to the owner's
  original thread — including across gateway thread switches. The reservation
  and turn release apply to a plain `wait=true` job; an explicit write-back
  policy keeps its wait inline. The result arrives as a live notice on the
  original thread; chat history keeps the original turn and has **no separate
  row** for it.
  ([WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259),
  [!3439](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3439).)
- **XMPP poll backpressure is bounded rather than unbounded.** The dispatch
  queue reservation now waits at most five seconds and reports explicit
  backpressure health after repeated failures. The poll loop retains the served
  page and its pending cursor writes across timeouts and retries instead of
  re-invoking the guest or spending the emit budget. Durable recovery across a
  process restart is still not provided.
  ([WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260),
  [!3438](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3438).)
- **Engine V2 skill re-import is keyed by name, not by prompt hash.** A
  declaration-only change (budget or exclusions) now refreshes the existing
  skill in place, and replacing a body leaves one active copy instead of two.
  Identical replays write nothing. Locally edited, archived and demoted records
  are preserved rather than silently overwritten.
  ([WI#1261](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1261),
  [!3450](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3450).)
- **The 54-voice LunarVoice map is measured live.** All 54 shipped
  `kokoro-multi-lang-v1_0` names returned decoded, playable, non-silent WAV
  audio with a matching echoed voice on a running tenant; omitted and empty
  `voice` resolve to `af_heart`, confirmed as speaker 3 from audio content
  (envelope correlation), not from byte length. An unknown voice name now
  returns HTTP 400 `unknown_voice` instead of `bad_request`.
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
- **The GitLab WASM tool can assign, and can search.** `update_issue` accepts
  `assignee_ids`, and `search_blobs` no longer fails a whole page when a hit
  carries a string where a numeric field is expected.
  ([WI#1241](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1241),
  [!3402](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3402);
  [WI#1242](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1242),
  [!3406](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3406).)
- **DarkIRC Stage A has settled terminal ledger states, and export now asks
  the manager instead of guessing.** A verified `Installed` Stage A record
  no longer blocks upgrade, export, baseline rewrite or adoption on its own.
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

- **OMEMO gained refusal rules, not a post-quantum protocol.** The production
  wire protocol is still classical at every layer: the session library offers no
  post-quantum key establishment, so every session is a classical one.
  `hybrid-first` is the default *policy* — offer post-quantum first, accept
  classical as a documented fallback — not a post-quantum wire result. What
  landed is gate G4 (under `hybrid-required`, a failed post-quantum negotiation
  is refused rather than silently reinterpreted as success) and the routing half
  of G3 (foreign-namespace encrypted payloads are refused on the receive path).
  Discovery now advertises the classical namespace on both sides and reads a
  peer's advertised features, but the inbound reader is compiled only under
  `cfg(test)`, so no production build can name it; G3 stays partial. G5's
  conversation selection, isolation and restore run against a labelled test
  double, and its preflight reports offline inventory only — exit 2 still means
  the exchange is blocked, including when the bindings are unavailable. The
  test-only bundle codec checks XML and verifies prekey and identity signatures
  offline. Separate store tests check device IDs across upgrades and explicit
  conversation choices after restore. G1 (namespace) and G6 (authentication)
  await maintainer decisions. G2 and G7 remain blocked on a compatible session
  stack and a live exchange with an independent client. G4 is the only
  discharged gate.
  ([WI#1240](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1240),
  [plan](docs/plans/OMEMO_PQ_EXTENSION_PLAN.md),
  [inventory](docs/security/crypto-inventory.md).)
- **The crate graph is clean at the audited head, and the Linux secret-service
  stack moved under WI#1282.** The v2.2.6.0 crate security audit re-verified all
  **15** standing advisory acceptances against RustSec `c5d0516f4`, found no
  unaccepted reachable vulnerability, unsound finding or yanked pin, and removed
  none. The WI#1226 sweep added no advisory acceptance; `ic/deny.toml` is
  byte-identical across the cycle delta `ae394c0f4..effa8d933` and still carries
  the same **15** IDs at this head. Wasmtime and `wasmtime-wasi` stay at
  `48.0.12` with the matching `[bans]` floors. The audit's coverage point stays
  `effa8d933` at its original date and scope; the pinned head of this draft is
  **619** commits later, over **72** changed non-vendor `.rs` paths and **30**
  changed `ic/vendor/` directories.
  `ic/Cargo.toml` is the only changed non-vendor Cargo manifest. It adds the
  private-mount `darkirc_stage_c_helper` test executable and five direct dev
  dependencies, drops a dead direct `zbus` requirement, and moves the Linux
  secret-service dependency to `secret-service 6.0.0` on `zbus 6.9.0` for
  RUSTSEC-2026-0724 (the 4.x and 5.x lines carry no fix).
  **The locked package set did change**: `ic/Cargo.lock` and
  `ic/bridges/xmpp-bridge/Cargo.lock` each add seven package versions and remove
  26, moving from 941 / 861 to **922 / 842** locked packages and retiring the
  whole `zvariant` 4 / `zbus_names` 3 family. Across the 27 lock roots the
  registry records fall from 4,091 to **4,053** (1,145 → **1,127** distinct
  name-version pairs, 834 → **817** names), and 63 — not 62 — names now appear
  in only one root.
  ([WI#1227](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1227),
  [WI#1282](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1282),
  [audit](docs/ops/v2.2.6.0_CARGO_DENY_AUDIT.md).)
- **The blocking secret-history gate is retired; a non-blocking advisory scan
  replaces it.** v2.2.5.1 retired the blocking history gate and its
  commit-bound baseline. v2.2.6.0 adds an optional, non-blocking history scan
  (`secret-history-advisory`) and an MR regression job that exercises the
  scanner on synthetic fixtures. Both are `allow_failure`. The advisory job runs
  only on a pipeline schedule, the project still has zero schedules, so no
  history scan of the project has run; creating a schedule is a project-operator
  action. Current-tree secret detection is unaffected.
  ([WI#1233](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1233),
  [WI#1238](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1238).)
- **Kawarimi's pickle reader no longer rejects honest data.** Every
  single-element list in a pickled Mem0 or Enfold store hit an APPEND arm that
  read the value as the container; single and nested lists, single tags and the
  bulk-list control now round-trip, and malformed streams still raise
  `UnsafePickleError`.
  ([WI#1247](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1247),
  [!3424](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3424).)
- **Self-repair no longer calls a healthy tool broken.** An autonomous policy
  refusal is raised before the tool runs, so those rows are excluded from the
  broken-tool set — including historical refusal-only rows — while an execution
  error that merely quotes another tool's refusal is still counted. Per-owner
  isolation is preserved. A successful lightweight-routine tool execution now
  clears that tool's failure count and repair attempts on a best-effort basis,
  off the delivery path; a refusal, timeout, tool error or unexecuted call
  leaves the incident visible to its owner. A repaired tool can trigger a new
  incident after five fresh failures, with its own repair budget. Interactive
  chat clearing unexecuted tool calls, and a DarkIRC Stage B cancellation
  rewrite, were closed as unreproduced with no production change.
  ([WI#1266](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1266),
  [WI#1267](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1267),
  [WI#1273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1273),
  [WI#1275](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1275),
  [WI#1276](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1276).)
- **Imported assistant prose is neutralized on replay.** Kawarimi imports keep
  the original assistant text; on replay LunarWing escapes chat-template role
  markers in that text before sending it back to the model, so a
  `<||>`-style role injection at the assistant position cannot survive the
  round trip. No re-import is needed.
  ([WI#1272](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1272),
  [!3483](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3483).)
- **A worker candidate is not failed by a post-push socket loss.** A rootless
  buildkitd death after the image was fully built and pushed no longer fails a
  worker candidate that already carries its pushed digest.
  ([WI#1235](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1235),
  [!3416](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3416).)
- **A recurring Engine V2 test flake was settled.**
  `deferred_queue_overflow_gets_one_explicit_busy_response` failed on two
  pipelines and passed on retry; the item is closed, not merely retried.
  ([WI#1239](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1239),
  [!3417](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3417).)

## Tools and workers

- **All three worker lanes hold.** No pin moved this cycle. The merged
  re-evaluation in
  [!3566](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3566)
  checked these exact candidates: **kimi-code 2.11.1**, **OpenCode 2 v2.6.7**
  and **OpenCode v1 v1.19.6**. kimi-code stays at **2.9.0** — 2.10.0, 2.11.0 and
  2.11.1 all declare an `engines.node` floor of `>=24.15.0`, shared with the
  LunarDepth lane on the pinned Node 22.23.4 base, and the lane sets no
  `engine-strict`, so this is an upstream-declared unsupported combination
  rather than a demonstrated install failure; no install was attempted. The
  2.11.1 bundle also has no reviewed `reviewedBundles` entry, so the image build
  would fail closed. OpenCode 2 stays at **v2.5.1** — against the exact v2.6.7
  tag the registry moved from 22 to 26 keys, removing **four** worker controls
  (`env_secrets`, `identities`, `litellm`, `mcp_skills`) and adding eight, which
  is wider than the three-control difference recorded for v2.6.4/v2.6.5. The
  repository's own flag-pin gate was run unmodified against a v2.6.7 checkout
  and fails closed. OpenCode v1 stays at **v1.19.6**, still the newest `v1.*`
  tag. No candidate image was built or approved for a bump.
  ([WI#1231](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1231),
  [WI#1244](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1244),
  [WI#1292](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1292),
  [!3400](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3400),
  [!3415](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3415),
  [worker record](docs/ops/WORKER-CONTAINERS.md).)
- **The shared Debian snapshot is `20261219T084158Z`** for the five worker
  Dockerfiles, the sandbox and CI. The refresh was verified against
  `snapshot.debian.org` and the config validator. The protected worker
  candidate builds and scans ran on master pipeline
  [10429](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10429) at
  `11389e5a7` using this snapshot: all five candidates built and pushed
  successfully. That revision shares tree `f304a295c` with this draft's
  original pin `93c788f09`; the five worker Dockerfiles and the snapshot pins
  are unchanged at this head. A host
  sandbox build against the new snapshot was waived by the maintainer at
  closure and remains unverified.
  ([WI#1234](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1234),
  [!3403](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3403).)
- **Worker exposure controls are unchanged and remain detection, not a
  boundary.** They are safeguards against a compromised agent; per-tenant
  egress and credentials are governed separately by mt-admin.
- **WASM tools were patch-bumped** by the crate sweep; the GitLab tool also
  moved for its two fixes. See the Compatibility table for the checked-in
  registry pins.

## Documentation and testing

- **The documentation refresh revalidated the current tree.** At the integrated
  revision all 409 relative links and 67 rendered anchors resolved across 268
  Markdown pages, and all 227 distinct script and module paths named in current
  pages exist. The refresh corrected the latest-migration claim to V29 and the
  ports-registry guides to v19.
  ([WI#1230](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1230),
  [!3414](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3414),
  [!3422](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3422).)
- **Two independent live feature-test passes ran on the release tree**, on
  disposable tenants that were kept alive: one covering 13 checks including a
  gateway API sweep, WASM extension verification (12/12 against 2.2.6),
  xmpp-bridge tests (25 pass) and gitlab-tool tests (88 pass), the other
  covering Kawarimi volume export/import, the voice map and the GitLab tool.
  One pass could not reach its LLM upstream, so no completed chat turn with a
  reply is recorded there.
  ([WI#1243](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1243),
  [WI#1248](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1248),
  [evidence](docs/ops/wi-1243-evidence/README.md),
  [report](docs/ops/WI1248_FEATURE_TEST.md).)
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
| Held dependencies | rig-core `0.40.0`, html-to-markdown-rs `3.19.1` |
| Kimi Code / OpenCode 1 / OpenCode 2 | `2.9.0` / `v1.19.6` / `v2.5.1` |
| Shared Debian snapshot | `20261219T084158Z` |
| Ports registry | v19 |
| Database schema | Unchanged since `v2.2.5.0`; V29 remains the latest migration (PostgreSQL and libSQL) |
| Standing advisory acceptances | 15 IDs in `ic/deny.toml` |

All eleven manifests the tag guard checks are at `2.2.6`, including Multica.
These are checked-in versions, not confirmation of deployed worker images or
final publication gates.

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
4. **Expect a worker reply on the original thread, not in history.** With the
   `wait=true` turn release, the deferred result arrives as an independent live
   notice on the originating `thread_id` carrying neither `message_id` nor
   `client_turn_id`. Keep that response across view switches; chat history has
   no separate row for it. See
   [`docs/guides/GATEWAY_CHAT_API.md`](docs/guides/GATEWAY_CHAT_API.md).
5. **A sandbox job now records a single terminal outcome.** A deferred
   `wait=true` Docker sandbox job persists its terminal status: the callback, a
   cancellation and both waiters are guarded so the **first successful terminal
   write wins** in either order, and the first sandbox outcome survives chat
   cancellation, deadlines and eviction. That guarantee covers competing writers
   with working persistence; a storage error can still leave zero writes, which
   is logged rather than retried. Reaching the observation deadline alone
   leaves a running job active. Startup still marks leftover
   `running`/`creating` sandbox rows `interrupted` on both backends as a
   backstop. This is
   separate from the live reply: persisting job status adds no chat-history row.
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
11. **Kimi: a failed prompt turn now reports the model alias and endpoint.** The
   lane snapshots the guard's checked configuration before launch, so a config
   rewrite during a prompt can no longer change the destination reported on
   exit; invalid endpoints are skipped and both fields are bounded.
   [!3548](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3548)
   improves diagnostics only. These fields cannot establish whether a request
   reached the provider or why a turn failed. On a fresh tenant at `0c0ca46ff`,
   [SweetieBot reported six successful prompt jobs](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279#note_37731):
   three Kimi, two Pebble and one OpenCode v1 control. The original failure
   did not recur, so the run never exercised the new failure diagnostics;
   CI cases 238 and 239 cover them. WI#1279 was closed on that evidence by
   maintainer decision, and the historical cause stays recorded as unknown.

12. **An external worker that keeps refusing now reports every re-probe.** The
   daemon's five-minute periodic check previously logged only on a state change,
   so a lane that stayed unreachable went silent after the boot probe. It now
   records each periodic check while a refusal continues, and the daemon-side
   worker route is gated on the tenant's selection, so an unselected lane no
   longer leaves a stale entry behind; mt-admin reconciles those entries and
   never does so on an unconfirmable registry state. `worker-failure-log` also
   reports the split task-container state and the init-system evidence, and
   refuses to label a stale tail as current when the log exceeds its 1 MiB read
   limit.
   ([WI#1288](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1288),
   [!3564](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3564),
   [!3570](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3570).)
   These changes improve evidence collection; they do not establish why the
   earlier Sunburst boots failed.

## Known limitations

- **The OMEMO production protocol is still classical.** The namespace (G1) and
  authentication (G6) decisions are deferred. G2 and G7 still require a
  compatible stack and a live exchange with an independent client. G3 advertises
  only the classical namespace, and G5 tests conversation selection and restore
  with a test double. The offline §4.3 bundle codec (`#[cfg(test)]`) checks
  XML and verifies prekey and identity signatures against the pinned peer
  format. It stores no peer identities and publishes nothing. No post-quantum
  session has been established with any client.
- **A sandbox job that is swept at startup loses its original outcome.** The
  first-successful-terminal-write fixes cover the callback, cancellation,
  deadlines and eviction for competing writers with working persistence, but
  startup still marks leftover `running`/`creating` sandbox rows `interrupted`
  on both backends, which discards the original outcome, and a storage error
  can leave no terminal write at all. That is
  the residual backstop, not a live defect
  ([WI#1262](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1262),
  closed).
- **The live worker reply has no durable history row.** A client that drops the
  live `response` for the originating thread has no history entry to recover it
  from. Persisting the job's terminal status does not add one.
- **XMPP poll retention is in-memory.** A permanently stalled consumer can
  still delay delivery, and the retained page does not survive a process
  restart; durable recovery is separate.
- **The crate audit's coverage point is behind this draft's head.** The audit
  re-verified at `effa8d933`; **619** commits, **72** changed non-vendor `.rs`
  paths and **30** changed `ic/vendor/` directories landed after it.
  `ic/Cargo.toml` is the only changed non-vendor Cargo manifest. It adds one
  private-mount test executable and five direct dev dependencies, drops a dead
  direct `zbus` requirement and moves the Linux secret-service dependency to
  `secret-service 6.0.0` on `zbus 6.9.0` (WI#1282). Both `ic/Cargo.lock` and
  `ic/bridges/xmpp-bridge/Cargo.lock` add seven package versions and remove 26,
  so the locked package set is **not** unchanged at this head; `ic/deny.toml`
  still carries the same 15 advisory acceptances. The next audit must cover
  that window.
- **A host sandbox build against the new Debian snapshot was not recorded.**
  The maintainer waived that evidence at closure; the outcome remains
  unverified. The protected worker candidate builds and scans did run (master
  pipeline 10429 at `11389e5a7`).
- **Worker exposure and Console-policy checks are not a containment boundary.**
  They are detection and configuration safeguards against a compromised agent.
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
- **The cause of the Kimi prompt failure at `d4691a18` remains unknown.** All
  six jobs passed on [one fresh tenant at `0c0ca46ff`](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279#note_37731).
  That run did not reproduce the original failure or exercise the diagnostics
  added in !3548, so it establishes only that the failure did not recur there.
  [WI#1279](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279)
  is closed on that evidence by maintainer decision, with the historical cause
  recorded as unknown.
- **The Sunburst Pebble boot failure at `bee7c73b4` is likewise unexplained.**
  [WI#1288](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1288)
  is closed, and !3564 and !3570 improved re-probe reporting, worker-selection
  gating and startup evidence collection. Those changes do not establish why
  the earlier Sunburst boots could not reach Pebble at `loopback:10008`, and
  the host-side upgrade, image-revision and listener questions remain
  unanswered.
- **Kimi Code stays on 2.9.0** for this release; the Node `>=24.15.0` floor
  declared by 2.10.0, 2.11.0 and 2.11.1 is a shared maintainer decision, not a
  lane-local bump, and the 2.11.1 bundle has no reviewed entry.
- **Wingtip is the desktop client, not a third worker lane.** The mobile and
  desktop companion betas are tracked separately in
  [WI#465](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/465)
  and are outside this release.
- **The v2.2.5.1 release notes still describe a baseline refresh that never
  happened.** That text defect is tracked in
  [WI#1236](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1236)
  and is not corrected by this draft.

## Before tagging

1. Re-pin this document to the head that is actually tagged and re-run every
   check above against it.
2. Confirm the branch pipeline is green on that head. At this draft's pin
   `aa277cb32`, the release push
   [10760](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10760) on
   `aragents/kimil00p/v2.2.6.0` finished **43/43**. Its `shell-harnesses` job
   ([288653](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288653))
   ran all 122 shell harnesses and passed, including the Stage B loader,
   upgrade recovery and worker-failure-log tests; `cargo-deny`
   ([288658](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288658)),
   `satellite-advisory-sweep`
   ([288659](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288659)),
   `lockfile-only-advisory-guard`
   ([288660](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288660)),
   `default-graph-advisory-guard`
   ([288661](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288661))
   and `version-policy`
   ([288626](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/288626))
   all passed. [Master push 10758](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10758)
   passed **63/63** at `04adf1572`, the same tree `c525c1205` with a different
   SHA and one fewer commit in each range. That sweep ran against advisory
   database `488409539` (2026-12-28); its Pebble override `cargo-audit` check
   still reports one inconclusive yank lookup (`tinyvec_macros`), which was
   also present on earlier green pushes. **Cite a fresh successful release push
   for the exact head you tag, not this one** — the push above predates this
   draft's own text.
3. Re-read the Compatibility table against the real manifests and locks, and
   re-count the `ic/deny.toml` `[advisories].ignore` IDs — do not carry the
   number forward from this draft.
4. Confirm every relative link and `#anchor` in this file resolves at the tag
   head.
5. Run the tag guard:
   `CI_COMMIT_TAG=v2.2.6.0 CI_COMMIT_REF_PROTECTED=true python3
   .gitlab/scripts/verify_release_version.py` and expect exit 0. The
   `release-version` job runs only on `v*` tags, so a missing or stale draft
   reds the tag pipeline rather than the branch.

## Contributors

The `v2.2.5.1..0c0ca46ff` history records all 696 commits under nine author
names: **Applejack (autonomous), SweetieBot (autonomous), Rarity (autonomous),
lunarwingorg, Paseo Lunarwing, crucible, baud, volta** and **LunarWing** — a Git
attribution, not an independent count of people or a claim that every account
is human.

And several anonymous members of the LunarWing foundation.

*The path turns. The answer still finds the caller.*
