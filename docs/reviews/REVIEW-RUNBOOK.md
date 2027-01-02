# Open-MR adversarial review: runbook

This is the harness-agnostic description of the recurring review loop for `lunarwing/lunarwing2`. Any agent (a Claude Code, opencode or kimi session, a cron job, a person) should be able to run one iteration from this file, the two tools in `docs/reviews/tools/`, a shell, git and a GitLab token. Nothing here depends on a particular model, MCP server, scratch directory or memory system; everything a run needs to know from earlier runs is in the state file and the reports.

The loop was run 458 times between 2026-10-03 and 2026-11-17 before this version of the runbook was written; the rules below are the ones that survived.

**Work is handed out through work items.** Until 2026-11-16 it was handed out through a goals document (`docs/ops/AGENT_GOALS_<ver>.md`), and MRs were titled "Item #N". That document is retired. An MR is now titled "WI #N: …", its author is the work item's assignee, and the work item is the specification a review reads. §12 says what the old words meant, for the MRs, notes and reports that still use them.

## 0. Conventions used below

The shell snippets use four variables. Set them once per session; the defaults are the operator's host.

| Variable | Default | Meaning |
|---|---|---|
| `REVIEW_CHECKOUT` | `/var/lib/paseo/wt` | the shared checkout (usually on the target branch, often dirty; read-only for a review) |
| `REVIEW_SCRATCH` | `/var/lib/paseo/.paseo/tmp` | where per-run working files go (`$REVIEW_SCRATCH/run<N>/`); any private, writable directory works |
| `REVIEW_TARGET` | `aragents/kimil00p/v2.2.7.0` | the release branch under review (also `review.py --target`); the default moves at each release (§4.5) |
| `GITLAB_TOKEN_FILE` | (none) | a file holding an `api`-scope token (`GITLAB_TOKEN` in the environment also works) |

"Background" means whatever the harness offers: a background job of the harness, `tmux new-session -d`, or `nohup … &`. Record the PID of anything started in the background so it can be stopped by PID. "The operator" is the maintainer who runs the agent; "the agents" are the autonomous authors of the MRs (Applejack, Rarity and SweetieBot when this was written; the maintainer adds and pauses agents).

## 1. What a run is

One run = one bounded pass over the open merge requests that target the current release branch, with:

- a full adversarial review and one posted GitLab note for every MR that is **new** or whose **head moved** since its last review;
- a one-line "skipped" row for every MR whose head is unchanged (no re-review, no note, even if the target moved);
- a 20-minute watch for pushes that arrive during the run;
- a bounded idle-time phase while the queue is empty and the run waits (§4.7), on every model;
- a report file and an updated state file at the end.

Scope: non-draft MRs whose `target_branch` is the review target. MRs against `master` are out of scope: SweetieBot's `sweetiebot/test-*` inttest MRs, the maintainer's `wip:` branches, the old drafts. The target moves at each release (`v2.1.5.0` → `v2.1.6.0` → `v2.1.7.0` → `v2.1.8.0` → `v2.1.9.0` → `v2.2.0.0` → `v2.2.1.0` → `v2.2.2.0` → `v2.2.3.0` → `v2.2.4.0` → `v2.2.5.0` → `v2.2.6.0` → `v2.2.7.0`); the review prefix sequence continues across releases.

The deliverable the maintainer reads is the GitLab note. The report and state file are for the next run, whoever runs it.

## 2. Files

| Path | Tracked? | Purpose |
|---|---|---|
| `docs/reviews/open-mr-review-state.json` | no (never commit; listed in `.gitignore`) | the state file (§7): per-MR reviewed head, prefix, verdict, note ids; per-run entries; `last_run`, `next_prefix`, `target_heads` |
| `docs/reviews/OPEN-MR-ADVERSARIAL-REVIEW-<date>-run<N>.md` | no | the run report (§6) |
| `docs/reviews/tools/review.py` | yes | GitLab + state-file helper (`init`, `status`, `jobs`, `post`, `note-id`, `merge-state`, `prefix`, `idle`); its tests are `.gitlab/tests/test_review_tool.py` |
| `docs/reviews/tools/watch-refs.sh` | yes | bounded ref watcher |
| `$REVIEW_SCRATCH/run<N>/` | no | per-run working set: `start.txt`, `cutoff.txt`, `baseline.txt`, `watch.log`, `diff<iid>.patch`, `note<iid>.md`, `fragment.json` |

`review.py` finds the state file next to itself (`docs/reviews/open-mr-review-state.json`); the global option `review.py --state <path> <subcommand> …` overrides it (global options go before the subcommand). The state file is **merged, never overwritten**: another session may have written it since you read it. Delete exported trees, tarballs and cargo targets at the end of the run (the operator wants the scratch area small); keep the small files (notes, fragment, baseline) until the state file is merged.

All `review.py` writers use the same advisory lock, `<state path>.lock`, while reading, updating and replacing the state file. GitLab requests happen outside the lock. Leave the empty lock file in place: closing it releases the lock, and deleting it could let two writers lock different files. Make hand edits only when no session is writing.

## 3. Prerequisites

- A checkout of the repo at `$REVIEW_CHECKOUT`. It is the operator's: **never check out an MR head in it, never `stash`, `reset` or revert anything in it, and `git pull` only when the operator says so.** Read MR heads with `git show <sha>:<path>`, `git diff <base> <sha>`, `git grep -n <pat> <sha> -- <path>`, or `git archive <sha> <paths> | tar -x -C <scratch>` (an export; it has no `.git`, see §9).
- A GitLab token with `api` scope, in `GITLAB_TOKEN` or in a file named by `GITLAB_TOKEN_FILE`. Let the tool read the file; never `cat` the token into a command line (some harnesses block that, and it lands in logs). If the harness has its own token file for an MCP server, give the scripts their own copy under another name.
- `git`, `bash`, `python3` (Unix standard library, including `fcntl.flock`). `curl` is not needed. `bun` is not installed on the operator's host, so TypeScript suites are verified through CI only.
- Cargo rules of the host (`AGENTS.md`): `taskset -c 0-11`, `-j12`, `cargo check` and targeted `cargo test` only, no debug builds, never build under `/tmp`, **one cargo process on the host at a time** (the operator builds too). Most reviews need no cargo at all; CI's job logs are the compile evidence.

## 4. A run, step by step

### 4.1 Open

A fresh checkout has no state file, because the file is never committed. `docs/reviews/tools/review.py init` creates an empty one (`last_run` 0, `next_prefix` `AA`) and refuses when one exists. If an earlier session's state file is still on another host or in a backup, copy that one in instead: the reviewed heads, the prefixes and the note ids of every review are in it, and a run started from an empty state reviews every open MR again.

```bash
cd "${REVIEW_CHECKOUT:-/var/lib/paseo/wt}"
N=$(( $(python3 -c "import json;print(json.load(open('docs/reviews/open-mr-review-state.json'))['last_run'])") + 1 ))
S="${REVIEW_SCRATCH:-/var/lib/paseo/.paseo/tmp}/run$N" && mkdir -p "$S"
start=$(date +%s)
date -u -d "@$start" +%FT%TZ | tee "$S/start.txt"
REVIEW_CUTOFF=$(date -u -d "@$((start + 20 * 60))" +%FT%TZ)
export REVIEW_CUTOFF
printf '%s\n' "$REVIEW_CUTOFF" > "$S/cutoff.txt"
docs/reviews/tools/watch-refs.sh -m 20 "$S/baseline.txt" > "$S/watch.log" 2>&1 &
watch_pid=$!
git fetch -q origin && git ls-remote origin "refs/heads/${REVIEW_TARGET:-aragents/kimil00p/v2.2.7.0}" refs/heads/master
docs/reviews/tools/review.py --cutoff "$REVIEW_CUTOFF" status
```

The caller owns the timer to this absolute UTC cutoff, measured from the **run start**. The example uses GNU `date`. In each new shell for this run, restore `S`, read the cutoff with `REVIEW_CUTOFF=$(cat "$S/cutoff.txt")` and `export REVIEW_CUTOFF` before running `status` or `idle`. Stop if the cutoff is empty or unreadable. Keep the selected ledger and GitLab settings throughout the run. The watcher only reports ref changes and timeout; the caller must also arrange the wakes in §4.7.

Read every `WARNING:` line before going on. A sibling target, a target seven or more days behind master, or a missing ledger blocks an idle check. Resolve these even when `status` says "to review: none". An expired phase is a separate `NOTICE:`. Follow the `next action:` or `wait until` instruction in §4.7.

Record the run start, the target and master heads, the baseline time and ref count (first line of `watch.log`), and the to-review list. The watcher's exit code tells the story: 0 = change (the moved refs are printed), 124 = quiet window, 2 = error. Since the watcher's polls happen in the background, do not sleep waiting for it: review, draft and verify meanwhile, and read `watch.log` when the harness reports the process finished (or when the window's end time has passed).

If a previous run left posting-ready notes or an unmerged fragment (§7), finish that **before** opening the new run. If a CI addendum was deferred (a pipeline still running at the last close), post it first (§4.3).

### 4.2 Review each NEW or CHANGED MR

One prefix per MR **per review**: two letters up to `ZZ`, then three (`AAA`, `AAB`, …), and so on (`review.py prefix 3` shows the next three; they are consumed when the fragment is merged). A re-review of a moved head is a new review with the next prefix. Findings are numbered `<prefix>-<n>`.

For every MR:

1. **Context.** `git fetch origin refs/merge-requests/<iid>/head:refs/mr/<iid>` (or the source branch), `git merge-base origin/<target> <head>`, export `git diff <mb> <head> > $S/diff<iid>.patch`, read the commit list. Then **read the work item** the MR names ("WI #N: …"): its description, its acceptance boxes and every note (`GET /issues/<wi>`, `GET /issues/<wi>/notes`). The work item is the specification. Judge the MR against its required outcome and against each acceptance box, and say in the note which boxes the MR meets and which it cannot meet (a box that needs evidence from a host, a tenant or a master pipeline stays open after the merge).
   - **Assignment.** The author is normally the work item's assignee; on 2026-11-17 that held for 68 of 68 sampled branches (WI#741, note 18376). A mismatch, or an MR for an item nobody is assigned to, is an Info line for the maintainer and not a defect of the change. A missing goals item, tick or trail is not a finding.
   - **Closing words.** The release branch is not the project's default branch, so "Closes #N" in a description closes nothing at the merge (`GET /merge_requests/<iid>/closes_issues` is empty for such an MR). When the item must stay open after the merge, ask for "Relates to #N" so that the record is true; do not present it as a risk of the item closing by accident.
   - **Credit.** A description or note that credits the wrong agent for the work is an Info finding.
   - An MR from before 2026-11-16 may still be titled "Item #N": see §12.
2. **Re-attempts and moved heads.** A re-attempt usually arrives under a **new work item that replaces the old one**: the maintainer closes the MR unmerged and its item with it, and the new item quotes the old description and sends the author to the closed MR's comments (WI#724 for WI#695, WI#732 for WI#724, WI#745 for WI#665). If the MR re-implements a closed MR, find the closed MR's review note and its addenda and disposition every prior finding ID: FIXED / PARTIAL / UNADDRESSED, each with `file:line`. Scope the work with a head-to-head diff: `git diff <old-mr-head> <new-mr-head> -- ic/ docs/` lists exactly the files that changed since the reviewed code; everything else is byte-identical to what was already verified and needs only a light re-check. Compare per commit with `git patch-id --stable` when the description or a note claims a replay. The same applies to a head that moved during a run: review the delta since the reviewed head, then disposition the previous prefix's findings.
3. **Read the whole diff**, then the surrounding code at the head. Trace trust boundaries end to end (config precedence, first-run paths, auth gates before side effects, lock ordering, generation/ownership keys). When a change claims behaviour of another component ("the TUI replaces the text", "XMPP never sees this"), read that component at the head: every `match` on the changed enum, every consumer of the changed event, the client's reducer. Severity scale: Blocker, High, Medium, Low, Info.
4. **Verify claims independently.** Pins via `git ls-remote <upstream>` and the registry's referrers API for signatures (a Sigstore bundle's certificate names the signing workflow; no cosign needed); lock-file integrity against the registry; CI claims via the job log, not the MR description; "every pipeline since X is green" via the pipelines list; conflicts via `git merge-tree --write-tree --merge-base=<target> <a> <b>` pairwise with every other open MR. Before the merge order says anything about shared files, compute it: `git diff --name-only <target>...<head>` for every open MR, look for duplicates, and simulate the merges in the order you propose (a clean `merge-tree` is not a build: when two MRs share a file, read the merged file). A suggested regex or classifier is tested against a real job log before it is posted (BuildKit escapes the inner quotes of a `RUN` command as `\"` in its trace; a naive `[^"]*` never matches).
5. **Re-verify before posting** every High or Blocker claim and every "this defect does not exist" claim against the tree, with `file:line`. If a subagent did the reading, re-verify its claims yourself; findings without a file:line anchor do not get posted.
6. **CI.** `review.py jobs <pipeline>` for the head pipeline; it prints only the non-success jobs and truncates the list, so when its counts exceed its rows, list the jobs through the API (`/pipelines/<id>/jobs?per_page=100&include_retried=true`) and read the log of **every** failed job. Infrastructure failures are named as such and never attributed to the MR: `snapshot.debian.org` apt stalls (a worker-image `RUN` killed with "exit code: 137" or "124"), GitHub release downloads answering 504 (`curl: (22)` right after `$ bash .gitlab/scripts/bootstrap-sccache.sh`, which fails three jobs at once and skips the tests behind `rust-check-libsql`), a RustSec advisory that reds `satellite-advisory-sweep` on every pipeline after its publication time. The check that settles it: the same job passed on the target's and master's latest pipelines, and the MR did not touch the relevant inputs. Suggest a retry; retrying is the operator's click.
7. **Recurring checks** that have produced findings more than once: a new tenant env knob needs a `_env_existing` preservation line in `ic/scripts/mt-admin-lib/06-env-generation.sh` plus lines in `docs/ops/TENANT-CONFIGURATION.md` and `ic/.env.example` (the renderer regenerates `lunarwing.env` and drops unlisted keys); every relative link and `#anchor` in changed Markdown resolves at the head; release-notes claims are checked against the merged tree **and** against the approved-but-unmerged MRs (a "known limitation" that an approved MR removes must be sequenced after that MR); an MR description or a work-item note that reports cargo runs with more than `taskset -c 0-11 -j12` is an Info finding (`AGENTS.md`).
8. **Draft the note** as `$S/note<iid>.md` in the format of §5, with `date -u` taken right before posting for any timestamp in it.

What no review does: check out the head in the shared checkout; run a full debug build; trust a "verified" claim in an MR description or a work-item note without the artifact it names; edit `AGENT_GOALS_*.md` (retired; kept as history); tick a work item's boxes, close an item or change its assignee; click the GitLab approve button; retry a pipeline; close or merge anything. §11 says what changes when the operator orders direct work.

Local verification that is cheap and safe: `python3 -s -m unittest discover -s .gitlab/tests -p '<file>.py'` from an export (six `test_main_*` cases of `test_goal1_ci.py` need a real git checkout and fail in any export, on the target too); mt-admin harnesses (`ic/scripts/tests/test-*.sh`) from an export of `ic/scripts` **and** `ic-infrastructure-health-check` (the OpenRC library sources `$HEALTH_SRC_DIR/openrc-proxy-unit-contract.sh`); `bash -n`, `shellcheck -S warning`, `python3 -m py_compile`, `validate_config.py`, `verify_release_version.py --self-test`, `git diff --check`. `git archive` aborts the whole export when any listed path does not exist at that commit.

### 4.3 Post

```bash
date -u +%FT%TZ
docs/reviews/tools/review.py post <iid> "$S/note<iid>.md" --head <sha-reviewed> --record
```

`--head` refuses to post if the MR moved since the review (agent pairs often push a fix minutes after opening; re-review the new head instead). `--record` writes the note id **and the reviewed head** into the state file at once, so a crashed session loses nothing and the next `status` shows the MR as UNCHANGED. The GitLab approve button is **not** clicked; the verdict lives in the note text. When a pipeline was still running at posting time and the result matters, post a short **CI addendum** note once it finishes (same prefix, `--any-head`, which leaves the recorded head alone), and record it with `--record` too. If the pipeline is still running at the run's close, the addendum is the first thing the next run posts.

### 4.4 Watcher alerts

When `watch-refs.sh` exits 0 inside the window:

- a new `refs/merge-requests/<iid>/head` or a moved one: run `review.py status`, review it (§4.2), post (§4.3);
- a branch-only change: still re-run `status`; the MR ref can lag the branch push and hide in the new baseline;
- out-of-scope changes (inttest MRs, maintainer wip branches, `testing/*` build branches): note them in the report, no review.

An alert preempts an idle check immediately (§4.7). After handling the change, re-arm the watcher on a **fresh baseline file** for the remaining time (`-m` takes whole minutes; round up and keep the absolute timer). Alerts never reset the window.

**When the operator extends or shortens this run**, the caller updates the exported `REVIEW_CUTOFF` to the new UTC end and replaces `$S/cutoff.txt` with that value. Replace the timer and discard cached offers: a printed `--cutoff` overrides the environment. Start the replacement watcher on the **same** baseline for the remaining minutes, then stop the old watcher by PID. Run `status` again with the updated cutoff and reschedule the next wake.

An extension never lengthens an already issued check. On shortening, the caller stops the active check by the earlier of its recorded deadline and the new cutoff (`idle.stop_at`), immediately if already reached. If the new cutoff interrupts the check, record `interrupted: run cutoff shortened` with the dispatched phase ID. Stop the watcher at the cutoff. Never reopen a finished run.

### 4.5 Close

1. Final `review.py --cutoff "$REVIEW_CUTOFF" status` (heads can move while the report is being written). Use the printed `close:` command with the original `--phase ID` for any outstanding check (§4.7). Record the run's own outcome before merging the fragment.
2. CI on the target and master: latest pipeline on each, the tenant build branch `testing/t/build/<n>/tenants/<ver>` if one exists, standing advisory reds, open CI work items. Jobs that run only on protected master or tags (the `worker-*-scan` Trivy jobs) are checked on the first master pipeline after a merge that changes them.
3. Write the report (§6) to `docs/reviews/OPEN-MR-ADVERSARIAL-REVIEW-<date>-run<N>.md`.
4. Write the fragment `$S/fragment.json` (§7) and merge it: `review.py merge-state $S/fragment.json` (`--dry-run` first).
5. Delete the heavy scratch; keep the notes and fragment until the merge is confirmed.
6. Tell the operator: what was reviewed, verdicts and note ids, what was skipped, the merge order, and anything unusual (a tool that failed, a window that was unwatched, an addendum deferred).

**At a release.** When the maintainer opens the next release branch, change the default target in one commit: `TARGET_DEFAULT` in `review.py`, the table in §0, the shell in §4.1 and the list of targets in §1; no other place repeats the branch, because the examples in §7.2 and §10 name no version. Until that commit is on the target, export `REVIEW_TARGET` in every session. The default stayed at `v2.1.8.0` through two releases, until 2026-11-17; a session that ran the tool without the variable then saw "to review: none" while three MRs were open (measured on WI#741, note 18376).

**The standing items of a new cycle.** The target switch is not the whole job: a cycle has no work until its standing items exist. The loop does not create them (it files findings, not cycle scaffolding), so when a release branch opens, check that the set below exists and offer to file the missing ones. The maintainer confirmed this list on 2026-12-12 and named the crate sweep and the security audit as the main things; the rest is expected too.

| Item | v2.2.3.0 | v2.2.4.0 | Purpose |
|---|---|---|---|
| **Crate sweep** | #911 | #1026 | bump owned packages (2.2.x → 2.2.y), update external crates, vendor refresh |
| **Crate security audit** | #912 | #1027 | sweep follow-up, acceptances re-verified; report in `docs/ops/v<ver>_CARGO_DENY_AUDIT.md` |
| Standing master-pipeline check | #913 | #1028 | master pipeline green, or its failures triaged |
| Release notes first draft | #914 | #1029 | `RELEASE-v<ver>.md` at the **repo root** |
| Documentation refresh | #915 | #1030 | revalidate `docs/architecture` and `docs/ops` |
| Worker upstream upgrades | #916 | #1031 | kimi-code, opencode2 and opencode v1 pins |
| Release codename + artistic text | #919 | #1056 | kanji + English gloss + the verse block |
| Debian snapshot refresh | — | #1040 | sandbox and worker snapshot pins |

Labels: release-management items take `<version>` + `cluster-release-mgmt`; the codename item takes `<version>` + `cluster-feature-horizon` + `medium`; the security audit adds `security`; the release notes add `documentation` + `release`; the standing pipeline check adds `ci`.

**Retired in v2.2.5.1:** skip the pre-tag secret-history baseline refresh. The [decision to remove the blocking gate](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1233#note_34249) also retired its baseline tooling. The optional `secret-history-advisory` job (#1238) needs no baseline.

**Do not copy #1028's premise into a new cycle.** It assumes a standing `master-ci` cron schedule exists. It does not: `GET /pipeline_schedules` returns `[]` and no pipeline on either branch carries `source=schedule` across the last 100, so #1028's two acceptance boxes are unsatisfiable as written. Either create the schedule, or write the successor against master **push**-pipeline health, which is what actually runs.

**Name the audit-coverage point in the crate security audit's §2 (WI#1169).** The item asks for "the release branch's own code changes since the last audit", and two ranges answer two different questions. In the v2.2.5.0 cycle `463c5048b..7fc0b7cd0` (`v2.2.4.0` tag → audited head) held **no non-vendor `.rs` change at all** — 0 files, `ic/deny.toml` unchanged — because the sweep and the owned-package bumps carry no Rust source of their own. Name the range by its two revisions, not `v<prev>..HEAD`: `HEAD` is not a revision a later reader can resolve, and this very MR changes `ic/deny.toml` inside it. The window with no crate-graph audit coverage was `e52287fdf..463c5048b`: **759 commits**, **121** non-vendor `.rs` files (**65** under `ic/src` at +5,389/−653, **40** in `ic/patches/reqwest` vendor-copy churn, **16** elsewhere), and **+1** acceptance in `ic/deny.toml` (`RUSTSEC-2025-0134`, WI#1053). `e52287fdf` (2026-12-05) is the head the v2.2.4.0 audit's closing note names as where its conclusions were last re-verified — a **re-verification commit, not a tag** — so that commit-to-tag range is the uncovered one. Widening it to `e52287fdf..7fc0b7cd0` is 787 commits with an **identical** `.rs` file set, because this cycle adds no non-vendor Rust source. Keep the word **non-vendor** on that set: the sweep alone moved 728 `.rs` files under `ic/vendor/`. The v2.2.5.0 audit reviewed the wider window itself and found no defect, so that cycle was a **process** gap, not an unreviewed change — but the next item must not repeat the near-miss of reviewing an empty range. Write the successor's §2 to name **both** endpoints explicitly, the previous audit's re-verification head (the audit-coverage point) and the previous tag (where this cycle's own changes begin), and say which range answers which question. Do not write "since the `v<prev>` tag" alone.

**State the pre-1.0 counting method with the figure (WI#1169).** The v2.2.4.0 report's **83** was stated without a method; the v2.2.5.0 audit's first draft (`d6aa9a128`, superseded) could not reproduce it and reported 75/79/67/115 under four other methods instead. The historical figure *is* reproducible, and the method is: over every tracked **non-vendor** `Cargo.toml`, take each **top-level** `[dependencies]`, `[build-dependencies]` and `[dev-dependencies]` entry whose requirement is a literal string or a table `version` beginning `0.`; **exclude** `[target.*]` tables, inherited entries with no `version`, and `[workspace.dependencies]` catalogs; resolve a table's `package` field before deduplicating; deduplicate **package names** across manifests. That gives **83** at `9bd9e9cae` and at `5ea92c680`, and **87** at the `v2.2.4.0` tag (`463c5048b`) and at `7fc0b7cd0`. The four additions are `tokio-rustls` and `x509-cert` (`ic/Cargo.toml:64-65`) plus `futures-core` and `serde_urlencoded` (`ic/patches/reqwest/Cargo.toml:198,223`), all present at the tag and so predating the WI#1155 sweep. The six `ic` workspace members alone go **53 → 53 → 55 → 55** across those four revisions.

**Every other population answers a different question; label it, never compare it to 83/87.** The three distinctions that decide a number are *raw manifest key vs package name*, *literal `0.` prefix vs any requirement*, and *declaration vs lock resolution*. Measured at both `463c5048b` and `7fc0b7cd0`, over the same 48 manifests and 27 lock roots — the "any 0.x"/"all 0.x" columns additionally require at least one registry resolution, and "all 0.x" requires that no registry version across the locks is 1.x or above:

| Declarations | Distinct | Any 0.x | All 0.x |
|---|---:|---:|---:|
| Top level only, requirement starts `0.`, package names | 87 | 86 | 85 |
| Include targets, requirement starts `0.`, raw keys | 114 | 103 | 102 |
| Include targets, requirement starts `0.`, package names | **113** | 103 | 102 |
| Include targets, any requirement, package names | 197 | 110 | **103** |

Read the rows, not just the totals: the 114 → 113 drop is one alias (`zstd_crate` at `ic/patches/reqwest/Cargo.toml:499-501` declares `package = "zstd"`, and `ic/patches/wasmtime-internal-cache/Cargo.toml:72-73` already declares `zstd`); **85 starts from the 87 top-level names**, not from the target-inclusive set, and loses `libfuzzer-sys` (declared by the two fuzz manifests, which no tracked lock resolves) and `toml` (resolves at both `0.9.12` and `1.2.3`); and **103 starts from all requirements**, where `rustls-platform-verifier` (`>=0.6.0, <0.8.0`, `ic/patches/reqwest/Cargo.toml:399-400`, resolving only to `0.7.1`) is the single name the literal-prefix filter drops. Future audit items state which row they mean, the tables included, and **both** baseline revisions.

Release notes go at the **repo root**, not `docs/releases`: both #914 and the v2.2.4.0 draft landed there. `verify_release_version.py:94-99` accepts either location, so the convention is the only thing keeping it consistent.

### 4.6 Work items

The loop reads work items in every review (§4.2 step 1) and writes to them in three cases. The second bullet below is a rule for how an item is written, not a case.

**Standing rule (operator's order, 2026-12-11): at the end of every run, post a comment on each work item the run's findings bear on.** A finding recorded only in the run report does not reach the agent working the item. This is not limited to the three cases below: it covers anything a run learned that changes what an author should do — a newly proven acceptance box, a gap that is still live after a merged fix, a premise in the item that does not hold, a re-attempt's measured fix shape, a sibling MR that landed and changes the rebase. Write the comment for the author, not for the record: what was measured and on what, what it means for their next step, and what is still unproven. A note that only restates the report is not worth posting. Items the run learned nothing new about are not commented on.

- **A finding that no open MR owns.** File a work item when it is a defect of the product or of an operator's tool, a security or isolation weakness (a security check whose test passes when the check is removed counts), anything Medium or above, or a false statement in a document. Do not file test polish, such as a surviving mutant or a missing negative case: say it in the MR note. Before filing, measure the defect at the target's head, and search the open items for it.
- **How an item is written.** Where it is in the tree (`file:line` taken from the file, not from a diff), what can happen, what was measured and on what, the required outcome, acceptance boxes, references. State the outcome as a property ("a failed listing leaves the crontab as it was") and name its scope (which providers, which init systems, which tools). Name a mechanism only after checking that it works, and say so; an author who implements an unchecked suggestion to the letter ships the reviewer's mistake.
- **After a merge whose item stays open,** post on the item which boxes are met, with the evidence, and what is left and who can supply it. This is the operator's to order (§11); in a review-only run, say it in the MR note.
- **A correction.** When a statement the loop posted on an item turns out wrong, correct it there in a new note; do not leave it to the report.

Closing an item is the maintainer's, item by item and by name. The loop offers; it does not close. On request it does a **close-out audit**: a read-only pass over every open item (boxes, related MRs, newest notes, the tree where the item names code) that sorts them into "close now", "close if you agree", "one step from closing", "work left" and "later releases", written to `docs/reviews/WI-CLOSEOUT-AUDIT-<date>.md`. Re-verify every "close now" at the target's head before presenting it.

Items filed by others (the study lane, security hunters) are checked for validity when a run touches them, and the result goes into the report. A confidential item's text is never copied into a note, a report or another item.

### 4.7 Idle time

The ordinary window lasts 20 minutes. With extensions, a run can last 15–20 hours and spend much of that time waiting for new work. Every caller follows the same idle procedure while the queue is quiet (WI#1345).

**Before waiting**, run `status` with the current cutoff from §4.1. It is read-only. After a complete inventory, an empty queue with no inventory warnings gets its first check immediately. Subsequent checks follow the cadence below. `next action:` gives the command to open a due check, its question, starting reference and bounds. Run the printed command, do the check, close it and run `status` again. A NEW or CHANGED MR always takes priority.

```bash
docs/reviews/tools/review.py --cutoff "$REVIEW_CUTOFF" status
# Example with default ledger and queue. Copy the offered command for this run.
docs/reviews/tools/review.py --cutoff "$REVIEW_CUTOFF" idle --minutes 15 --scope tooling
# Example only: replace this ID with the one from the opening and report your actual result.
phase_id=idle-20270102T041416Z
docs/reviews/tools/review.py --cutoff "$REVIEW_CUTOFF" idle --phase "$phase_id" --close "quiet: checked the runbook's watcher instructions"
```

**Keep the context.** The printed commands include the script and ledger paths, GitLab base URL, project, target and active cutoff. Use a base URL without credentials, query or fragment; supply credentials separately (§3). For `status --json`, dispatch `next_action.argv` directly as an argument list. For an open phase use `idle.close_argv`, replacing the final `<outcome>` argument with the result. Retain the ID received on dispatch; never substitute the ID of a later phase. A null `next_action` means there is no check to open. A malformed cutoff is an argument error (exit 1).

**Opening.** `idle` repeats the inventory (§7.1). A failed page or disagreement between listings stops either command (exit 1). NEW or CHANGED work, an inventory warning, a live phase, an outstanding wait or a reached cutoff blocks opening (exit 3). Under the writer lock, `idle` reloads the state, preserves concurrent notes including CI addenda, and refuses if the run number, reviewed heads or idle history changed. Recheck `status` after a refusal.

**The task.** One bounded check, handed out by the tool in the same shape a review gets: a scope, a stop condition, an output channel.

- **Scope:** one of `tooling` (the review lane's own tools and this runbook), `docs` (a tracked document outside `docs/reviews`), `items` (a premise or an acceptance box of an open work item that no longer holds), `ci` (a standing red on the target or master that no open item owns). `--scope` picks one; without it the rotation follows the phases already recorded, so a long run does not prod the same thing twice in a row. Each scope comes with its concrete question and its starting reference.
- **Bounds:** use `--minutes` (15 by default) or `--until` with a deadline. `--until` accepts ISO 8601, converts offsets to UTC and treats a missing zone as UTC. The deadline must still be in the future after inventory, at whole-second precision, or `idle` refuses (exit 3). Stop at the **earliest** of the timebox, 30 minutes and the run's active cutoff (`--cutoff`, a global option, or `REVIEW_CUTOFF`). A watcher alert or a `status` showing NEW or CHANGED ends the phase immediately. Run one read-only check at a time: no MR checkout in the shared tree, cargo, merges, work item closures or acceptance ticks.
- **Done:** one finding measured at the target's head and written where it belongs, or a quiet check. A quiet check is an outcome, not a failure, and it belongs in the report.
- **Output channel:** what §4.6 already has — a comment on the existing work item (the standing rule), a new work item under the filing rules, or the run report when the check is quiet. No new artifact type.

**Closing.** Keep one caller responsible for dispatch, cancellation and close. `idle --phase ID --close "<outcome>" [--item N]` checks the dispatched ID under the writer lock. An absent or mismatched ID cannot close a keyed phase, even if only one is open. The sole migration exception is one open phase from an older ledger that has no ID; its printed command omits `--phase`. Drain pending work before rotating. Record each phase's scope, deadline and outcome in the run report.

Give a source (`file:line`, `#1345`, `pipeline 11067`, URL or `--item N`) or describe the quiet check (`quiet: checked the runbook's watcher instructions`). A bare `quiet` or year is insufficient. For an interruption give the cause, for example `interrupted: watcher alert on branch update`. The opening prints an `on watcher alert:` command for this case. An insufficient result leaves the phase open (exit 3).

**Expiry.** `status` reports a missed deadline as a recoverable `NOTICE:` (`idle_expired: true`), separate from inventory `warnings`. Use its `close:` command with `expired: nothing recorded` if no result arrived. If the phase remains unclosed, the next successful opening automatically records expiry at the deadline. A late result with the original ID can replace that automatic expiry once; it cannot replace an explicit close or close a newer phase.

**Cadence and wake-up.** The caller schedules a wake for the `wait until` timestamp (top-level `next_due` in JSON) or a watcher alert, whichever comes first. This timestamp is the last phase's **recorded deadline in this run plus 20 minutes**, capped at the current cutoff, even after an early close, interruption or expiry. `next_action.next_due` is only a projection if opened now. Re-read `status` after a restart and on every wake. At or after the due time a quiet queue can start a check, unless the cutoff has been reached. At cutoff finish the run (§4.5). A new run inherits the scope rotation and starts its own cadence.

**What the idle phase is not.** It is not an open-ended exploration, it does not review an MR (that is §4.2), and it does not widen the loop's powers: the filing rules and the read-only rules of §4.6 and §11 apply unchanged.

## 5. Note format

```
## Adversarial review (run <N>, prefix <PP>) — head `<sha9>`, target `<sha9>`

**Verdict: APPROVE | APPROVE WITH NOTES | APPROVE WITH NITS | REQUEST CHANGES (narrow) for PP-1 | REQUEST CHANGES | BLOCK.**
One paragraph: the one-line reason, the CI state, the merge condition.

Scope: commits, files, +/-; what the MR does; the work item and which of its acceptance boxes this MR meets; merge-tree result against the target and every open sibling.

### Verified            (for re-attempts and moved heads: disposition table of every prior finding ID first)
- bullets with file:line anchors

### Findings
**PP-1 (High): title.** evidence with file:line, consequence, concrete fix.
**PP-2 (Info): …**

**Security:** one line on listeners, auth, secrets, sandboxing, approvals, outbound HTTP (or "no change").
**Merge readiness:** condition, in one line.
```

CI addendum: `**CI addendum (run N, prefix PP) for head \`sha9\`.** pipeline, counts, the red jobs and whose they are, whether the verdict changes.`

Severities are strict by request of the operator: a Blocker is something that must not merge; High is a real defect on a reachable path; Medium is a defect with a workaround or a narrow path (an opt-in feature that does not work as documented on one of its intended clients is Medium); Low is a carried risk, an operational gap (a setting the tooling drops), or a cosmetic defect in a security-relevant place; Info is everything the author should know but need not act on. When a later run finds an earlier finding wrong, withdraw it explicitly in the new note, and correct it on the work item too if the finding was filed there.

## 6. Report format

Header line with run number, times, target and master heads. Then: scope paragraph (what changed since the last run, what is out of scope), next prefix, a summary table (MR, work item, author and branch, head and whether it changed, verdict with run and note ids, merge status, pipeline), one section per reviewed MR (scope, verified, disposition, findings, verdict, note id, time), one short section per skipped MR (head, standing verdict, pipeline change since), **merge order** (sequential, with conditions), CI on the target and master, work items (filed, marked, corrected; validity of items filed by others), the window (start, baseline time and count, alerts, exit code, final snapshot), the idle-time phases of the run (scope, deadline, outcome, items touched; §4.7), and whether any harness safety check fired. Quiet runs still get a report (runs 325, 327 and 334 are small examples; runs 324 and 330 are large ones).

## 7. The state file and the run fragment

### 7.1 Contract

`docs/reviews/open-mr-review-state.json` is one JSON object. Keys starting with `_` are ignored everywhere.

| Key | Written by | Meaning |
|---|---|---|
| `last_run` (int) | `merge-state` | the number of the last closed run; the next run is `last_run + 1` |
| `last_run_at`, `report` (str) | `merge-state` | close time (`YYYY-MM-DDTHH:MMZ`) and report path of that run |
| `next_prefix` (two or more capitals) | `merge-state` | the prefix the next review consumes; `AA`…`ZZ`, then `AAA`…, continuing across releases |
| `target_heads` (`{"run<N>": sha9}`) | `merge-state` | the target head at each run's close |
| `previous_reports` (list) | `merge-state` | every report path, oldest first |
| `mrs.<iid>.head_sha` (full sha) | `post --head --record`, `note-id --head`, fragment | **the head that was last fully reviewed**; `status` compares it with the MR's head: equal = UNCHANGED (skip), different = CHANGED (re-review), absent = NEW |
| `mrs.<iid>.prefix`, `.run`/`.posted_run`, `.verdict`, `.findings`, `.pipeline`/`.ci` | fragment | the last review's prefix, run, verdict line, one-line finding summary, pipeline summary |
| `mrs.<iid>.posted_note_ids` (list), `.posted_note_id`, `.posted_at` | `post --record`, `note-id`, fragment (unioned) | every note the loop posted on the MR, the first one, the last time |
| `mrs.<iid>.item`, `.title`, `.author`, `.source`/`.source_branch`, `.target` | fragment | identification; `item` is free text, `WI#741` today (entries from before 2026-11-16 hold a goals item number) |
| `mrs.<iid>.rebased`, `.merged`, `.closed` | fragment or hand edit | free text for what the operator did with the MR (who, when, which sha) |
| `runs[]` | `merge-state` (append) | one entry per run: `run`, `start`, `end`, `target`, `master`, `window`, `mrs_reviewed`, `mrs_skipped`, `open_mrs`, `out_of_scope`, `notes_posted`, `prefixes_used`, `verdicts`, `ci`, `merge_order`, `follow_ups`, `auto_mode_block` |
| `idle[]` | `idle`, `idle --phase ID --close` | one entry per idle-time phase (§4.7): `id`, `run`, `scope`, `start`, `deadline`, `cutoff` (when the run named one), then `closed_at`, `outcome`, `items` (and `late_minutes` when it ran past the deadline, `expired` for automatic expiry) |

Rules the tools enforce:

- `init` creates the state file once and never overwrites one. `status` on a missing file runs with an empty state and says so. Five subcommands refuse and name `init` when the file is missing: `prefix`, `merge-state`, `note-id`, `idle` and `post --record`, which checks that the state file is there before it posts because a posted note cannot be taken back. Three do not read the file: `jobs`, `post` without `--record`, and `post --record --dry-run` (the check runs only when a note would really be posted and recorded).
- `merge-state` refuses a fragment whose `last_run` is not exactly `state.last_run + 1` (double merge, or a missing run) unless `--force` is given; even with `--force` it refuses a second `runs` entry for the same run number. To add to an already-merged run, edit the state by hand (back it up first).
- `merge-state` merges `mrs.<iid>` **key by key** (a fragment entry with only `pipeline` and `notes` touches nothing else), unions `posted_note_ids`, appends `runs_entry`, sets the scalars that are present, and records `target_heads[run<N>]` from `target_head`.
- `post --head <sha> --record` sets `head_sha` to the MR's head (which `--head` has just verified equals the reviewed one). `post --any-head --record` records the note only. `note-id --head <sha>` sets `head_sha` too.
- `status` is read-only; `prefix` does not consume prefixes. `status` and `idle` list all open project MRs, up to 50 pages of 100 per pass (WI#1348). If the first page is full, both commands repeat the listing, even if page two was empty. A closure can move an unread MR onto an earlier page. The two passes must agree on MR IDs, targets, draft status and heads. A failed page, a missing end to the list or conflicting results stop the command before it reports a queue or opens a phase.

Hand edits are allowed when the tools cannot express a change; keep the JSON valid (`python3 -c 'import json;json.load(open(...))'`), keep a backup in the scratch directory, and say so in the report.

### 7.2 The fragment

The run's state changes are written to one JSON file and merged with `review.py merge-state`:

```json
{
  "_howto": "merged at run close",
  "last_run": 457, "last_run_at": "2026-11-16T23:02Z",
  "report": "docs/reviews/OPEN-MR-ADVERSARIAL-REVIEW-2026-11-16-run457.md",
  "next_prefix": "AER", "target_head": "4473ae365",
  "mrs": {
    "2503": {"item": "WI#576", "author": "rares", "source_branch": "rarity/kimi-wi576-20261116-2230",
             "head": "2b50a3141", "head_sha": "<full sha>", "prefix": "AEQ", "run": 457,
             "verdict": "APPROVE WITH NOTES", "notes": [18338], "pipeline": "8003 …", "findings": "AEQ-1 …"}
  },
  "runs_entry": {"run": 457, "start": "2026-11-16T20:42:58Z", "end": "2026-11-16T23:02Z",
                 "target": "<target> <sha9>", "master": "9f8201622", "window": "…",
                 "mrs_reviewed": [2503], "mrs_skipped": [], "open_mrs": 1, "out_of_scope": ["…"],
                 "notes_posted": {"2503": [18338]}, "prefixes_used": {"2503": "AEQ"},
                 "verdicts": {"2503": "APPROVE WITH NOTES"}, "ci": "…", "merge_order": ["…"], "follow_ups": ["…"],
                 "auto_mode_block": "did not fire"}
}
```

Write the fragment with placeholders early in the run and fill them at the close. If a session dies before the merge, the next session merges the fragment first (§4.1).

## 8. Standing positions of the maintainer

These were stated by the maintainer in review threads or to the operator; they decide severities and are not re-litigated per run.

- Release target branches are intentionally unprotected; direct agent commits on them are expected (not a finding).
- No RSA SSH keys are in use: RSA/Marvin-class advisories are Low or Info, never a blocker.
- Tenants are PostgreSQL; the libSQL remote-replica path is unused (findings there are Low/Info).
- Workers run under rootless podman; "docker group is root-equivalent" warnings are not required (WI#389).
- No worker container runs as root (2026-10-21); the split-container design replaced the root-bridge lanes.
- Workers must never self-expose (WI#357); only the egress allowlist is a boundary against a compromised agent (details in `AGENTS.md`).
- Root builds into the admin image store with save/load distribution are by design; only tenant-authored build inputs are a finding.
- opencode v1 stays (2026-11-01); do not review toward retiring it.
- `mt-admin` is root-only by design; root cron must never source operator-checkout paths.
- Commits authored "Paseo Lunarwing" are the operator's own agents; provenance is not a finding, and such a commit may land on another agent's branch.
- Work is handed out by assigning the work item (all agents since 2026-11-15; the goals document was retired on 2026-11-16). A missing goals item, tick or trail is not a finding.
- Closing a work item is the maintainer's, item by item.
- The opencode2 lane may be changed again (2026-11-13; it was hands-off before). A CI fix there is still proven only by a green protected pipeline on master.
- SweetieBot's account is an instance administrator by design (2026-11-16); not a finding. Role-based rules do not bound that account, so a review names the gate that does.
- Agents may create, play and delete temporary pipeline schedules to produce evidence; not a finding. The run they cite is still checked.
- Kimi's in-image `npm test` gate is known to be load-sensitive (`lunarwing_bridge_test.js`, NQ-3); a flake there is a retry, not an MR finding.

## 9. Hazards that cost runs

- **Harness safety classifiers.** Some harnesses have a content-triggered safety check that, once tripped, blocks tool calls for the rest of the session. In run 309 (three sessions in a row) it blocked the shell, then the GitLab tools (reads too), then file edits, each time after the review had read the opencode worker exposure/tunnel material; the identical post went through the moment the operator switched the harness's automatic mode off. So: do the shell and GitLab work early in a run, keep every draft on disk, write the fragment as you go, and when it fires ask the operator to change the harness setting rather than starting a fresh session (which re-trips as soon as it re-reads the material). Report in the run report whether it fired.
- **Two sessions on one run.** Check `ls -la docs/reviews/` timestamps before writing, use the run number in every filename, merge the state file.
- **Heads move right after an MR opens.** Agent pairs push fixes within minutes; `post --head` exists for this. A head that moves during the window gets the next prefix and a disposition table.
- **Descriptions and notes overclaim.** "Verified", "all green", "carries upstream commit X", "the TUI replaces the text", "already merged on master as X" are checked, not copied: in run 309 the "carries `61845b0`" claim was a content-equivalent backport, not an ancestor; in run 332 the TUI claim had no `tui/` change behind it; in run 457 a note on a work item said a test was on master under a commit that changes a README.
- **A stale default target.** See §4.1 and §4.5. The tool's default is only as new as its last edit; `status` warns, and the warning has to be read.
- **Infrastructure reds look like MR reds.** See §4.2 step 6. Three jobs failing at the same minute on `curl: (22)` is a download outage; a worker build killed at an apt step is the snapshot service. Name the cause, cite the passing sibling pipelines, suggest a retry.
- **Exports are not checkouts.** `git archive` output has no `.git`: tests that call `git` fail there (the six `test_main_*` cases of `test_goal1_ci.py`), and mt-admin harnesses need `ic-infrastructure-health-check` exported beside `ic/scripts`.
- **Cold cargo.** A full test run on a cold target dir takes 30-40 minutes and competes with the operator's builds; CI's logs plus targeted read-only gates (`check_no_panics.py`, boundaries grep, `rustfmt --check` on an exported module) usually suffice. Never two cargo processes at once.
- **Credential files.** The MCP token file is the harness's; give scripts their own `GITLAB_TOKEN_FILE` and never echo it. systemd unit environments are secret-bearing: redact them in anything user-facing.
- **Background processes.** Capture the PID of every background watcher; a harness's own task ids are not visible to the next harness. Do not `pkill` by name on the operator's host.

## 10. Tool reference

```
review.py init                             create an empty state file; refuses when one exists
review.py status [--json]                  open MRs vs state: NEW / CHANGED / UNCHANGED, merge status, head pipeline;
                                           inventory WARNINGs (`warnings`), open phase (`idle` with `close_argv`),
                                           expiry NOTICE (`idle_expired`), wait (`next_due`) or offer
                                           (`next_action` with `argv`, scope, question, start and deadline)
review.py jobs <pipeline>                  status counts + non-success jobs (truncated: use the API for the full list)
review.py post <iid> <file> --head <sha> [--record] [--dry-run]   new discussion thread; refuses a moved head;
                                                                  --record stores the note id and the reviewed head
review.py post <iid> <file> --any-head [--record]                 e.g. a CI addendum; --record stores the note id only
review.py note-id <iid> <note_id> [--at T] [--head SHA]           record an id posted by other means
review.py merge-state <fragment> [--dry-run] [--force]
review.py prefix [N]                       the next N prefixes (AA … ZZ, AAA …); does not consume them
review.py idle [--minutes N | --until T] [--scope S]             bounded idle-time phase (4.7); exit 3 for
                                                                NEW/CHANGED, an inventory warning, a live
                                                                phase, an active wait or a reached cutoff;
                                                                capped at 30 minutes and the active cutoff
review.py idle --phase ID --close "<outcome>" [--item N]         give evidence, a quiet description or a stop reason;
                                                                omit --phase only for a single legacy ID-less phase
watch-refs.sh [-m MIN] [-i SEC] [-r REPO] <baseline>              exit 0 change / 124 quiet / 2 error
```

`--state <path>`, `--url`, `--project`, `--target` and `--cutoff` are global options and go **before** the subcommand (`review.py --state s.json status`). Environment: `GITLAB_TOKEN` or `GITLAB_TOKEN_FILE`; optional `GITLAB_URL` (default `https://git.lunarwing.org`), `GITLAB_PROJECT` (default `lunarwing/lunarwing2`), `REVIEW_TARGET` (default `TARGET_DEFAULT` in `review.py`, moved at each release, §4.5), `REVIEW_CUTOFF` (the run's active cutoff, ISO 8601; the same value as `--cutoff`), `WATCH_IGNORE_REGEX` (a `grep -E` pattern over `<sha>\t<ref>` lines; the default ignores `testing/*`, the maintainer's `goal<N>cmc`, `cmcgoal<N>` and `vibetui*` branches and the wip MRs !1792/!1799; add `sweetiebot/test-` for the inttest MRs).

## 11. When the operator asks for direct work

The loop is review-only: it posts MR notes and, as §4.6 describes, files work items and corrects statements it made on them; the operator merges. The operator sometimes declares a bounded phase of direct work ("direct work mode", "rebase !NNNN for me", "merge these"). Rules that held across those phases:

- Only what was asked, on the branch that was named; the phase ends when the operator says so.
- Rebases happen in a private bare repository with alternates (never in the shared checkout): fetch the target to `refs/base/target` and the branch, `git worktree add`, `rebase`, verify the diff with `git patch-id --stable` before and after (a branch from before 2026-11-16 can still conflict in the goals file: resolve it item by item and keep the side that changed the item), run the `ci-config` gates on the result, push with `--force-with-lease=<ref>:<reviewed sha>`, post a short rebase note on the MR, and set `head_sha` in the state so the next run does not re-review an unchanged change.
- Merges go through the API with the `sha` pinned to the reviewed head, in the order the review gave; a merge right after a push can answer 405/409 while GitLab is "checking", so re-read and retry.
- Commits made by the agent carry the operator's chosen author identity and the trailers the harness prescribes.
- A fix on an agent's branch is written in a scratch work tree from the review note. A second reader looks at it before every push: a fresh agent for the reviewer's own fix, the reviewer for a helper's. The push carries a lease on the reviewed head, and the merge waits for a green pipeline at the pushed head. Say up front how long that takes (on 2026-11-17 a small fix with its second read and one pipeline took an hour to an hour and a quarter, a large one more than two hours), and do not make the push wait on a local run of the whole `.gitlab/tests` suite, which takes about an hour on the operator's host.
- After a merge, mark the work item at once: which boxes are met, with the evidence, and what is left. Close an item only when the operator names it, with a closing note first; then post a status note on the related items that stay open.
- A failed attempt is re-filed on the operator's order as a new work item. Close the MR unmerged with a note that lists what was pushed and what was and was not checked; close the old item with a note that points at the new one; and write the new item so that it stands alone: a "Read first" section that sends the author to the closed MR's comments, where the work stands (branch and head), what is left, the points that are the maintainer's to decide, the acceptance boxes, and the old description quoted in full. Keep the labels and the assignee unless told otherwise. (Before 2026-11-16 the same was done by a line in the goals file.)
- The review state records what happened (`rebased`, `merged`, `closed` on the MR entry) so the next run's summary can say it.

## 12. Before 2026-11-16: the goals era

Notes, reports and state entries from before 2026-11-16 use words that have no meaning any more. This is what they meant.

- **Goals document, goals item.** `docs/ops/AGENT_GOALS_<ver>.md` was a numbered checklist per release, and work was handed out by its items. The file for 2.2.0.0 is still in the tree; its last real item, 54, reads "no longer using goals file". Nothing is assigned through it, and the loop does not edit it.
- **"Item #N" MRs.** An MR implemented one goals item and usually one work item. Its title was "Item #N: …" and its branch carried the item number (`rarity/kimi-42-…`). Today the title is "WI #N: …" and the branch carries the work item's number (`rarity/kimi-wi576-…`).
- **Lane rule.** The goals item's number decided the author: item number mod 3, 1 = Rarity, 2 = Applejack, 0 = SweetieBot. It does not apply to work-item numbers: in the sample of 2026-11-17 (WI#741, note 18376) only 20 of 68 branches matched it, and 68 of 68 matched the item's assignee.
- **Trail.** The dated bullets an agent wrote under a goals item: what was done, on which branch, which gates passed. An MR's description and the notes on its work item have taken that place, and they are read with the same doubt.
- **Tick, untick, requeue.** The maintainer ticked a goals item when its MR was merged and reopened it for a re-attempt, sometimes with the line "last attempt was on `<MR>` but has some issues". Closing and re-filing a work item has taken that place (§11).
- **"The standing latest-master-pipeline item."** A goals item the maintainer kept open to track master's CI. It has no successor; master's pipelines are checked at every close (§4.5).
