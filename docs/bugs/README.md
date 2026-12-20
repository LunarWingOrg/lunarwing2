# Bug tracker

Reconciled against current source (revision `39fac98a1`) on **2026-12-20**
(prior passes against revision `57e8a36f` on 2026-08-25, `2d10832a` on
2026-08-20, `7e813db4` on 2026-08-13, `94dfd58` on 2026-08-03, on 2026-07-28,
and against revision `51ae5a8` on 2026-07-20).

## 2026-12-20 pass summary

Every active canonical report was re-verified against current source. **No
status changed** — all nine active reports hold the disposition they had on
2026-08-25. What changed:

- **Line references drifted widely.** `agent_loop.rs` (39 commits),
  `ssh_git.rs` (WI#818/#1052/#1070), `job.rs`, `import-tenant.sh` (lunardepth,
  opencode2, toolchains flags), `weechat_relay/src/lib.rs` (~300 lines of
  WI#929/#933/#1170/#1191 work) and `external_worker.rs` all moved. Every cited
  reference was re-confirmed and refreshed in place.
- **Verification basis improved for the E2E report.** Pytest is now importable
  in this environment, so `ic/tests/e2e` collection succeeds (**9 tests
  collected**) where prior passes could not begin collection. Playwright is
  still absent, so the clipboard item stays UNVERIFIED.
- **Severity was assigned to every active report** and two medium-severity
  findings were given tracking work items assigned to cmc:
  [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259)
  (`wait=true` turn blocking) and
  [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260)
  (XMPP dispatch-queue backpressure). The other seven reports are Low.
- **`BUG-workload-scope-podman-userns.md` was added to the index.** It was
  written after the 2026-08-25 pass and had never been listed here; it is
  STRUCTURALLY FIXED (WI#181, with the WI#991 `PrivateTmp` follow-up).

No source, script, test, or file outside `docs/bugs/**` was changed in this
pass, and no Cargo build, daemon run, container, or live host reproduction was
performed — verification was source inspection plus a pytest collection run. The 2026-08-25 pass re-verified every active
canonical report against code: no status changed. Line references were
refreshed where source drifted since 2026-08-20 — the work-item #73
self-repair changes inserted lines into `agent_loop.rs` (moving the deferred
FIFO loop, greeting broadcast, heartbeat/routine notification channels,
shutdown aborts, and `fail_turn` call sites) and `dispatcher.rs` (moving the
tool `JoinSet`); the work-item #65 port-collision work shifted the `patch-env`
retrofit calls and `add-tenant` `--with-*` parsing arms; XMPP bridge
attachment/upload growth moved `messages_handler`/`enqueue_message`; and
watchdog additions moved the deep channel-health check regions.
`import-tenant.sh`, `ssh_git.rs`, `weechat_relay/src/lib.rs`,
`opencode4lunarwing/`, `pebble4lunarwing/`, `external_worker.rs`, and all of
`ic/tests/` were unchanged, so their cited references still match exactly. All
38 Markdown documents in this tracker (36 report/pointer files plus two README
files) were checked against current source, scripts, tests, and reachable Git
history. Closely related reports remain grouped; their original filenames and
technical evidence are named in the canonical documents.

**Status vocabulary:** `FIXED` means the current tree contains the stated fix;
`OPEN` means the issue remains; `PARTIAL` means a fix covers only part of the
original symptom; `UNVERIFIED` means the source does not establish whether the
runtime symptom still reproduces. Resolved reports live under
[`history/`](history/README.md).
Some superseded files remain as compatibility pointers, including pointers in
`history/`; their current disposition is shown in the per-file table below.

## Active canonical reports

| Document | Status | Severity | Current finding | Verification |
|---|---|---|---|---|
| [BUG-agent-worker-lifecycle.md](BUG-agent-worker-lifecycle.md) | PARTIAL | **Medium — [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259)** | `wait=true` (sandbox default; external workers default to `wait=false`) still occupies the originating turn; priority interrupts are handled and ordinary messages are deferred in a bounded FIFO; the old completion race is fixed | `job.rs`, `agent_loop.rs`, `dispatch.rs`, `job_monitor.rs`, interrupt regressions; source-only |
| [BUG-e2e-test-bugs.md](BUG-e2e-test-bugs.md) | PARTIAL | Low | Bootstrap/tool tests fixed; Gmail OAuth fixture retired; bootstrap E2E tests are still `#[ignore]`'d (harness race); clipboard test now collects under pytest but remains unexecuted | `agent_loop.rs`, E2E scenarios; pytest collection succeeds (9 tests), Playwright still absent |
| [BUG-external-worker-config-persistence.md](BUG-external-worker-config-persistence.md) | FIXED* | Low | Provisioning (now five workers), in-memory merges, and `save_toml` token re-injection all work, with round-trip tests; *live daemon/worker auth re-check still pending | `scripts/mt-admin-lib/*` (modularized `lunarwing-mt-admin.sh`), `settings.rs`, `commands.rs`, `config/sandbox.rs` |
| [BUG-kawarimi-import-flag-parity.md](BUG-kawarimi-import-flag-parity.md) | OPEN | Low | Import rejects an explicit `--with-wasm` although it adds the flag internally | `ic/scripts/import-tenant.sh:146-174,1290`; related flag harness |
| [BUG-ssh-git-ref-and-remote-head.md](BUG-ssh-git-ref-and-remote-head.md) | PARTIAL | Low | Null-like refs fixed; bare remote HEAD mismatch still reports success for an empty checkout, with only raw Git stderr | `ssh_git.rs:72-78,116-119,257,435,777-800`; null-ref tests; local bare-Git reproduction (not re-run in this pass) |
| [BUG-weechat-relay-rand-check.md](BUG-weechat-relay-rand-check.md) | PARTIAL | Low | Unused import fixed; `rand_check` still always returns false, still has no call site | `lunarwing_weechat_wss/weechat_relay/src/lib.rs:2546-2554` |
| [BUG-worker-workspace-path-expansion.md](BUG-worker-workspace-path-expansion.md) | PARTIAL | Low | Structured OpenCode project paths expand `~`; prompt-generated paths and Pebble remain open | worker TypeScript/Rust files; `external_worker.rs:148-157`; Node self-check not re-run in this pass |
| [BUG-workload-scope-podman-userns.md](BUG-workload-scope-podman-userns.md) | FIXED | Low (resolved) | Structurally fixed by manager-forked transient services (WI#181); tenant daemons no longer run in an implied userns (WI#991 `PrivateTmp` off); `fix-podman-userns` remains the recovery path for pre-existing breakage | `ic/src/tools/process.rs:187-188`, `mt-admin-lib/06-env-generation.sh:474`; source-only |
| [BUG-xmpp-polling-and-backpressure.md](BUG-xmpp-polling-and-backpressure.md) | PARTIAL | **Medium — [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260)** | Poll-loop supervision/health is implemented; an unbounded `reserve_many` await on a full downstream queue remains a residual risk, now visible to the stall detector/watchdog | `ic/src/channels/wasm/wrapper.rs:2984-2990`, XMPP bridge `main.rs:544,765`; source-only |
| [BUG-xmpp-omemo-warmup-and-processing.md](BUG-xmpp-omemo-warmup-and-processing.md) | UNVERIFIED | Low | Historical MUC fallback-spam has no current live verification; generic stuck-`Processing` recovery is fixed | XMPP config/tests (`channels-src/xmpp/src/lib.rs:307`), release v1.0.7, agent timeout path (`agent_loop.rs:1640,1718`); source-only |

## Open follow-ups

These are the unresolved pieces inside grouped reports. Every active report now
carries an explicit severity; the two Medium items have tracking work items
assigned to cmc, opened in the 2026-12-20 pass.

| Follow-up | Severity | Tracking | Report |
|---|---|---|---|
| Concurrent ordinary-turn scheduling or an async/session registry for default `wait=true` calls | Medium | [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259) | [agent/worker lifecycle](BUG-agent-worker-lifecycle.md#1-synchronous-worker-jobs-built-in-and-external) |
| Detect/mitigate WASM queue backpressure | Medium | [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260) | [XMPP polling](BUG-xmpp-polling-and-backpressure.md#residual-backpressure-path) |
| Clipboard test runtime behavior | Low | — | [E2E test bugs](BUG-e2e-test-bugs.md#2-clipboard-copy-test) |
| Run a live daemon/worker token-auth re-check, then archive the report | Low | — | [external-worker config](BUG-external-worker-config-persistence.md#2-auth-token-loss-on-settings-rewrites) |
| Detect bare remote HEAD mismatch after `ssh_git clone` | Low | — | [SSH Git](BUG-ssh-git-ref-and-remote-head.md#2-bare-remote-head-mismatch) |
| Implement or remove WeeChat `rand_check` | Low | — | [WeeChat relay](BUG-weechat-relay-rand-check.md#open-latent-behavior-bug) |
| Normalize prompt-generated worker paths and Pebble `project_dir` | Low | — | [worker paths](BUG-worker-workspace-path-expansion.md#remaining-gaps) |
| Accept or clearly reject operator-supplied `--with-wasm` during Kawarimi import | Low | — | [Kawarimi parity](BUG-kawarimi-import-flag-parity.md) |
| Reproduce or close OMEMO MUC fallback-spam | Low | — | [OMEMO](BUG-xmpp-omemo-warmup-and-processing.md#1-omemo-fallback-spam) |

## Archived and resolved reports

| Document | Status / note |
|---|---|
| [BUG-FIXED-LAPSE.md](history/BUG-FIXED-LAPSE.md) | FIXED: XML tool-call recovery |
| [BUG-FIXED-engine-and-test-harness.md](history/BUG-FIXED-engine-and-test-harness.md) | FIXED: five engine assertions and surviving `Arc::run` harness sites |
| [BUG-FIXED-kawarimi-import-opencode.md](history/BUG-FIXED-kawarimi-import-opencode.md) | FIXED named `--with-opencode` import flag; separate `--with-wasm` parity bug is active |
| [BUG-FIXED-subagent-worker-hang.md](history/BUG-FIXED-subagent-worker-hang.md) | FIXED: completion-state race |
| [BUG-FIXED-wasm-tools-not-found-on-build.md](history/BUG-FIXED-wasm-tools-not-found-on-build.md) | FIXED: tenant-local `wasm-tools` resolution |
| [BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md](history/BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md) | FIXED: atomic workspace writes; one expected pooling behavior is not a bug |
| [OPENRC-MT-1.1.4-ISSUES.md](history/OPENRC-MT-1.1.4-ISSUES.md) | Historical OpenRC pass; O1/O2/O4/O5 fixed and O3 documented |
| [SYSTEMD-MT-1.1.4-ISSUES.md](history/SYSTEMD-MT-1.1.4-ISSUES.md) | Historical systemd pass; F1-F10/F12 fixed, F11 promoted to active report |
| [WEECHAT-NO-SECRET-ACCESS.md](history/WEECHAT-NO-SECRET-ACCESS.md) | FIXED: owner credential scope for WASM channels |

## Original report dispositions

This table names every original bug write-up (15 root files and 8 history
files). The status is the **primary/headline disposition** of that write-up;
grouped documents can retain a different status for a secondary subclaim. For
example, the Kawarimi `--with-opencode` report is fixed while the separate
`--with-wasm` parity gap is open, and the subagent/harness reports retain
unverified historical symptoms alongside their fixed primary changes.

| Original file | Primary status | Canonical report |
|---|---|---|
| [BUG-agent-loop-blocks-on-worker-jobs.md](BUG-agent-loop-blocks-on-worker-jobs.md) | OPEN | [agent/worker lifecycle](BUG-agent-worker-lifecycle.md) |
| [BUG-daemon-stops-polling-xmpp-bridge.md](BUG-daemon-stops-polling-xmpp-bridge.md) | PARTIAL | [XMPP polling](BUG-xmpp-polling-and-backpressure.md) |
| [BUG-e2e-bootstrap-greeting-tests.md](BUG-e2e-bootstrap-greeting-tests.md) | FIXED | [E2E tests](BUG-e2e-test-bugs.md#1-bootstrap-greeting-tests) |
| [BUG-e2e-clipboard-copy-test.md](BUG-e2e-clipboard-copy-test.md) | UNVERIFIED | [E2E tests](BUG-e2e-test-bugs.md#2-clipboard-copy-test) |
| [BUG-e2e-oauth-url-parameter-tests.md](BUG-e2e-oauth-url-parameter-tests.md) | FIXED/RETIRED | [E2E tests](BUG-e2e-test-bugs.md#3-gmail-oauth-url-parameter-fixture) |
| [BUG-e2e-tool-execution-timeout.md](BUG-e2e-tool-execution-timeout.md) | FIXED | [E2E tests](BUG-e2e-test-bugs.md#4-tool-execution-timeout) |
| [BUG-engine-crate-test-failures.md](BUG-engine-crate-test-failures.md) | FIXED/RETIRED | [engine/harness history](history/BUG-FIXED-engine-and-test-harness.md) |
| [BUG-kawarimi-import-no-opencode.md](BUG-kawarimi-import-no-opencode.md) | FIXED/RETIRED | [Kawarimi history](history/BUG-FIXED-kawarimi-import-opencode.md) |
| [BUG-opencode-worker-tilde-expansion.md](BUG-opencode-worker-tilde-expansion.md) | PARTIAL | [worker paths](BUG-worker-workspace-path-expansion.md) |
| [BUG-rust-integration-test-harness-failures.md](BUG-rust-integration-test-harness-failures.md) | FIXED/RETIRED | [engine/harness history](history/BUG-FIXED-engine-and-test-harness.md) |
| [BUG-ssh-git-bare-repo-head-mismatch.md](BUG-ssh-git-bare-repo-head-mismatch.md) | OPEN | [SSH Git](BUG-ssh-git-ref-and-remote-head.md#2-bare-remote-head-mismatch) |
| [BUG-ssh-git-null-ref-serialization.md](BUG-ssh-git-null-ref-serialization.md) | FIXED | [SSH Git](BUG-ssh-git-ref-and-remote-head.md#1-null-like-ref-values) |
| [BUG-subagent-worker-hang.md](BUG-subagent-worker-hang.md) | FIXED/RETIRED | [worker lifecycle](BUG-agent-worker-lifecycle.md#2-fire-and-forget-worker-completion-race) |
| [BUG-unbounded-mpsc-recv-in-spawned-tasks.md](BUG-unbounded-mpsc-recv-in-spawned-tasks.md) | FIXED/INVALIDATED | [worker lifecycle](BUG-agent-worker-lifecycle.md#3-notification-receiver-report) |
| [history/MISSING-CONFIG-FOR-NANOCODE.md](history/MISSING-CONFIG-FOR-NANOCODE.md) | RETIRED | Nanocode worker removed |
| [history/BUG-mt-nanocode-image-size.md](history/BUG-mt-nanocode-image-size.md) | RETIRED | Nanocode image build and distribution removed |
| [history/BUG-FIXED-LAPSE.md](history/BUG-FIXED-LAPSE.md) | FIXED | [LAPSE history](history/BUG-FIXED-LAPSE.md) |
| [history/BUG-FIXED-WEECHAT-WARNINGS.md](history/BUG-FIXED-WEECHAT-WARNINGS.md) | PARTIAL | [WeeChat rand check](BUG-weechat-relay-rand-check.md) |
| [history/BUG-FIXED-wasm-tools-not-found-on-build.md](history/BUG-FIXED-wasm-tools-not-found-on-build.md) | FIXED | [wasm-tools history](history/BUG-FIXED-wasm-tools-not-found-on-build.md) |
| [history/BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md](history/BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md) | FIXED | [workspace history](history/BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md) |
| [history/OPENRC-MT-1.1.4-ISSUES.md](history/OPENRC-MT-1.1.4-ISSUES.md) | FIXED/RETIRED | [OpenRC history](history/OPENRC-MT-1.1.4-ISSUES.md) |
| [history/SYSTEMD-MT-1.1.4-ISSUES.md](history/SYSTEMD-MT-1.1.4-ISSUES.md) | PARTIAL | [systemd history](history/SYSTEMD-MT-1.1.4-ISSUES.md) |
| [history/WEECHAT-NO-SECRET-ACCESS.md](history/WEECHAT-NO-SECRET-ACCESS.md) | FIXED | [WeeChat secret scope](history/WEECHAT-NO-SECRET-ACCESS.md) |
| [history/XMPP-OMEMO-BUG-TO-DO.md](history/XMPP-OMEMO-BUG-TO-DO.md) | UNVERIFIED | [OMEMO fallback](BUG-xmpp-omemo-warmup-and-processing.md) |

## Consolidation map

Superseded filenames remain as short compatibility pointers (so older release
and ops links do not break); their full content was folded into canonical
reports as follows:

- `BUG-agent-loop-blocks-on-worker-jobs.md`, `BUG-subagent-worker-hang.md`, and
  `BUG-unbounded-mpsc-recv-in-spawned-tasks.md` -> agent/worker lifecycle
- `BUG-e2e-bootstrap-greeting-tests.md`, `BUG-e2e-clipboard-copy-test.md`,
  `BUG-e2e-oauth-url-parameter-tests.md`, and
  `BUG-e2e-tool-execution-timeout.md` -> E2E test bugs
- `BUG-ssh-git-bare-repo-head-mismatch.md` and
  `BUG-ssh-git-null-ref-serialization.md` -> SSH Git ref and remote HEAD
- `BUG-opencode-worker-tilde-expansion.md` -> worker workspace paths
- `BUG-daemon-stops-polling-xmpp-bridge.md` -> XMPP polling/backpressure
- `BUG-engine-crate-test-failures.md` and
  `BUG-rust-integration-test-harness-failures.md` -> archived engine/harness
- `BUG-kawarimi-import-no-opencode.md` -> archived Kawarimi import
- `history/MISSING-CONFIG-FOR-NANOCODE.md` -> closed by Nanocode retirement
- `history/BUG-FIXED-WEECHAT-WARNINGS.md` -> active WeeChat `rand_check` report
- `history/XMPP-OMEMO-BUG-TO-DO.md` -> active OMEMO fallback/processing report

No source, script, test, or file outside `docs/bugs/**` was changed. The
`BUG-workload-scope-podman-userns.md` report was written after the 2026-08-25
pass and is consolidated only by reference here — it has no compatibility
pointer and no superseded original file.

## Reconciliation tally

Counting the 23 original bug write-ups (15 root reports plus 8 historical
reports, excluding both README files) by the primary/headline disposition in
the table above: **14 FIXED/retired/invalidated, 2 OPEN, 5 PARTIAL, and 2
UNVERIFIED**. Grouping exposes **9 current open follow-ups**, including the
OMEMO reproduction item; some live inside a `PARTIAL` canonical
document rather than having a separate file.

The 2026-12-20 pass changed no disposition, so this tally is unchanged from
2026-08-25. Severity across the 10 active canonical documents (the nine above
plus `BUG-workload-scope-podman-userns.md`, which is resolved): **2 Medium, both
tracked as work items assigned to cmc — WI#1259 and WI#1260 — and 8 Low.** No
high-severity open finding remains in this tracker.
