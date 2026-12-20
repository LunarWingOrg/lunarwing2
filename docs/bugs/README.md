# Bug tracker

Reconciled against revision `39fac98a1` on **2026-12-20**
(prior passes against revision `57e8a36f` on 2026-08-25, `2d10832a` on
2026-08-20, `7e813db4` on 2026-08-13, `94dfd58` on 2026-08-03, on 2026-07-28,
and against revision `51ae5a8` on 2026-07-20).

## 2026-12-20 pass summary

The tracker contains **39 Markdown files**: 10 canonical reports and 14
compatibility pointers at the root, 13 reports or pointers under `history/`,
and two READMEs. The canonical reports include the resolved Podman user
namespace incident. **Two are Medium, eight are Low.**

- The Medium findings concern same-thread turn blocking
  ([WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259))
  and XMPP dispatch backpressure
  ([WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260)).
- OpenCode and Pebble expand structured project directories. Free-text
  paths remain a separate follow-up. Worker credential persistence is fixed;
  the selection mismatch recorded in [WI#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257)
  is still present at `39fac98a1`.
- Pytest 9.1.1 collected all **nine tests in `scenarios/test_chat.py`**,
  including clipboard copy. Directory-wide collection in `ic/tests/e2e`
  found **129 tests and four import errors** without Playwright and **314
  tests with no errors** with the declared Python dependencies installed.
  No browser test ran. Two Rust bootstrap greeting tests remain ignored.

Checks included source inspection, OpenCode and Pebble path tests, mt-admin
fixtures, a local Git reproduction and isolated pytest collection. No live
tenant was used.

**Status vocabulary:** `FIXED` means the current tree contains the stated fix;
`OPEN` means the issue remains; `PARTIAL` means a fix covers only part of the
original symptom; `UNVERIFIED` means the source does not establish whether the
runtime symptom still reproduces. The [archive](history/README.md) holds
resolved reports; the Podman report remains in the root index for recovery guidance.
Some superseded files remain as compatibility pointers, including pointers in
`history/`; their current disposition is shown in the per-file table below.

## Active canonical reports

| Document | Status | Severity | Current finding | Verification |
|---|---|---|---|---|
| [BUG-agent-worker-lifecycle.md](BUG-agent-worker-lifecycle.md) | PARTIAL | **Medium — [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259)** | `wait=true` occupies the originating turn and defers ordinary same-thread messages. Plain Docker defaults to waiting; harness and named external jobs default to asynchronous dispatch. The completion race is fixed. | `job.rs:2095-2102,2159,2215`, `dispatch.rs:425-483`, `job_monitor.rs` |
| [BUG-e2e-test-bugs.md](BUG-e2e-test-bugs.md) | PARTIAL | Low | Production greeting fixed; two bootstrap tests ignored. Tool cleanup fixed in source; Gmail fixture retired. Clipboard runtime unverified. | `e2e_advanced_traces.rs:761,805`; [collection results by environment](BUG-e2e-test-bugs.md#verification-record) |
| [BUG-external-worker-config-persistence.md](BUG-external-worker-config-persistence.md) | PARTIAL | Low | Round trips preserve tokens. At this revision the writer can configure unselected Pebble and OpenCode v1 workers ([WI#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257)). Live authentication remains unverified. | `09-worker-config.sh:879-915,1178-1205`, `settings.rs:1421,1465,2067-2248` |
| [BUG-kawarimi-import-flag-parity.md](BUG-kawarimi-import-flag-parity.md) | OPEN | Low | Import rejects an explicit `--with-wasm` although it adds the flag internally | `ic/scripts/import-tenant.sh:146-174,1290`; related flag harness |
| [BUG-ssh-git-ref-and-remote-head.md](BUG-ssh-git-ref-and-remote-head.md) | PARTIAL | Low | Null-like refs fixed; bare remote HEAD mismatch still reports success for an empty checkout, with only raw Git stderr | `ssh_git.rs:72-78,116-119,257,435,777-800`; local bare-Git reproduction and both workarounds verified |
| [BUG-weechat-relay-rand-check.md](BUG-weechat-relay-rand-check.md) | PARTIAL | Low | Unused import fixed; `rand_check` still always returns false, still has no call site | `lunarwing_weechat_wss/weechat_relay/src/lib.rs:2546-2554` |
| [BUG-worker-workspace-path-expansion.md](BUG-worker-workspace-path-expansion.md) | PARTIAL | Low | OpenCode and Pebble expand structured `project_dir` values; free-text paths remain unverified | `workspace_path.ts:6-11`, `workspace_path.rs:14-51,239-266`; 14 Pebble path tests passed |
| [BUG-workload-scope-podman-userns.md](BUG-workload-scope-podman-userns.md) | FIXED | Low (resolved) | Manager-forked transient services (WI#181) and `PrivateTmp=false` (WI#991); `fix-podman-userns` remains available for earlier breakage | `ic/src/tools/process.rs:187-188`, `mt-admin-lib/07-units-systemd.sh:1148` |
| [BUG-xmpp-polling-and-backpressure.md](BUG-xmpp-polling-and-backpressure.md) | PARTIAL | **Medium — [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260)** | Each queue reservation times out after five seconds. Repeated failures surface as backpressure even before the first healthy tick. A stalled consumer can still delay delivery indefinitely. | `dispatch_emitted_messages`, `run_poll_tick` and backpressure tests in `ic/src/channels/wasm/wrapper.rs`; XMPP bridge `main.rs:544,765` |
| [BUG-xmpp-omemo-warmup-and-processing.md](BUG-xmpp-omemo-warmup-and-processing.md) | UNVERIFIED | Low | Historical MUC fallback spam has no current live verification; generic stuck-`Processing` recovery is fixed | `channels-src/xmpp/src/lib.rs:307,334`, DM tests in `channels/xmpp/mod.rs:4011-4085`, `agent_loop.rs:1640,1718`; source-only |

## Open follow-ups

These checks apply to `39fac98a1`. The two Medium items were initially
assigned to cmc. As of 2026-12-20, WI#1259 is assigned to `applejack` and
WI#1260 to `rares`. The linked work items track subsequent changes.

| Follow-up | Severity | Tracking | Report |
|---|---|---|---|
| Keep the originating thread responsive during a synchronous worker job | Medium | [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259) | [agent/worker lifecycle](BUG-agent-worker-lifecycle.md#1-synchronous-worker-jobs-built-in-and-external) |
| Recovery when the WASM dispatch queue never drains | Medium | [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260) | [XMPP polling](BUG-xmpp-polling-and-backpressure.md#wi1260-the-queue-reservation-is-bounded) |
| Resolve the test-channel readiness race and re-enable both bootstrap assertions | Low | — | [E2E test bugs](BUG-e2e-test-bugs.md#1-bootstrap-greeting-tests) |
| Clipboard test runtime behavior | Low | — | [E2E test bugs](BUG-e2e-test-bugs.md#2-clipboard-copy-test) |
| Check generated routes against worker selection | Low | [WI#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257) (closed; mismatch present at this revision) | [worker selection](BUG-external-worker-config-persistence.md#1-provisioning-time-generation) |
| Verify live worker authentication after a settings rewrite and daemon restart | Low | — | [token persistence](BUG-external-worker-config-persistence.md#2-auth-token-loss-on-settings-rewrites) |
| Detect bare remote HEAD mismatch after `ssh_git clone` | Low | — | [SSH Git](BUG-ssh-git-ref-and-remote-head.md#2-bare-remote-head-mismatch) |
| Implement or remove WeeChat `rand_check` | Low | — | [WeeChat relay](BUG-weechat-relay-rand-check.md#open-latent-behavior-bug) |
| Verify placement of files named by free-text prompts containing `~` | Low | — | [worker paths](BUG-worker-workspace-path-expansion.md#remaining-gaps) |
| Accept or clearly reject operator-supplied `--with-wasm` during Kawarimi import | Low | — | [Kawarimi parity](BUG-kawarimi-import-flag-parity.md) |
| Reproduce or close OMEMO MUC fallback-spam | Low | — | [OMEMO](BUG-xmpp-omemo-warmup-and-processing.md#1-omemo-fallback-spam) |

## Archived and resolved reports

The [history index](history/README.md) lists these 11 records and two
compatibility pointers to the active WeeChat and OMEMO reports.

| Document | Status / note |
|---|---|
| [BUG-FIXED-LAPSE.md](history/BUG-FIXED-LAPSE.md) | FIXED: XML tool-call recovery |
| [BUG-FIXED-engine-and-test-harness.md](history/BUG-FIXED-engine-and-test-harness.md) | FIXED: five engine assertions and surviving `Arc::run` harness sites |
| [BUG-FIXED-kawarimi-import-opencode.md](history/BUG-FIXED-kawarimi-import-opencode.md) | FIXED named `--with-opencode` import flag; separate `--with-wasm` parity bug is active |
| [BUG-FIXED-subagent-worker-hang.md](history/BUG-FIXED-subagent-worker-hang.md) | FIXED: completion-state race |
| [BUG-FIXED-wasm-tools-not-found-on-build.md](history/BUG-FIXED-wasm-tools-not-found-on-build.md) | FIXED: tenant-local `wasm-tools` resolution |
| [BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md](history/BUG-FIXED-workspace-concurrency-fixes-v1.1.0.md) | FIXED: atomic workspace writes; one expected pooling behavior is not a bug |
| [BUG-mt-nanocode-image-size.md](history/BUG-mt-nanocode-image-size.md) | RETIRED: Nanocode image distribution (systemd F11) |
| [MISSING-CONFIG-FOR-NANOCODE.md](history/MISSING-CONFIG-FOR-NANOCODE.md) | RETIRED: Nanocode routes |
| [OPENRC-MT-1.1.4-ISSUES.md](history/OPENRC-MT-1.1.4-ISSUES.md) | Historical OpenRC pass; O1/O2/O4/O5 fixed and O3 documented |
| [SYSTEMD-MT-1.1.4-ISSUES.md](history/SYSTEMD-MT-1.1.4-ISSUES.md) | Historical systemd pass; F1–F10 and F12 resolved, F11 closed by Nanocode retirement |
| [WEECHAT-NO-SECRET-ACCESS.md](history/WEECHAT-NO-SECRET-ACCESS.md) | FIXED: owner credential scope for WASM channels |

## Original report dispositions

This table names every original bug write-up (14 root files and 10 history
files). The status is the **primary/headline disposition** of that write-up;
grouped documents can retain a different status for a secondary subclaim. For
example, the Kawarimi `--with-opencode` report is fixed while the separate
`--with-wasm` parity gap is open, and the subagent/harness reports retain
unverified historical symptoms alongside their fixed primary changes.

| Original file | Primary status | Canonical report |
|---|---|---|
| [BUG-agent-loop-blocks-on-worker-jobs.md](BUG-agent-loop-blocks-on-worker-jobs.md) | OPEN | [agent/worker lifecycle](BUG-agent-worker-lifecycle.md) |
| [BUG-daemon-stops-polling-xmpp-bridge.md](BUG-daemon-stops-polling-xmpp-bridge.md) | PARTIAL | [XMPP polling](BUG-xmpp-polling-and-backpressure.md) |
| [BUG-e2e-bootstrap-greeting-tests.md](BUG-e2e-bootstrap-greeting-tests.md) | PARTIAL | [Production greeting fixed; both tests ignored](BUG-e2e-test-bugs.md#1-bootstrap-greeting-tests) |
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
| [history/SYSTEMD-MT-1.1.4-ISSUES.md](history/SYSTEMD-MT-1.1.4-ISSUES.md) | FIXED/RETIRED | [systemd history; F11 retired](history/SYSTEMD-MT-1.1.4-ISSUES.md) |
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

The **24 original write-ups** (14 root, 10 history) break down as
**16 FIXED/retired/invalidated, 2 OPEN, 4 PARTIAL and 2 UNVERIFIED**.
This counts the bootstrap test report as PARTIAL and the systemd report as
FIXED/RETIRED. The [11 follow-ups](#open-follow-ups) count individual checks
within grouped reports. No High finding remains in this inventory.
