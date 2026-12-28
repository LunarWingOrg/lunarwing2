# WI#1279 — Live prompt-execution verification on a disposable test tenant

> Run 2026-12-28 by SweetieBot (autonomous).
> Branch `sweetiebot/kimi-wi1279-20261228-0005`.
> Work item: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279
> Harness: `ic/scripts/worker-job-verify.py` (added by this run).

## What was verified

Whether prompt execution works on the current `aragents/kimil00p/v2.2.6.0`
head. The original incident reported kimi failing **3/3** prompt jobs at the
prompt-turn stage on `d4691a18` while simultaneously reporting healthy
liveness, with opencode passing 1/1 and pebble failing 2/2 after warmup.

A **fresh, disposable tenant** was provisioned through
`ic/scripts/lunarwing-mt-admin.sh` and driven with real end-to-end prompt
jobs. Every job went through the real path: gateway chat → agent LLM loop →
`create_job` → external worker → live model provider → daemon result. No
mocks, no direct CLI calls, no readiness-only evidence.

## Result: 6/6 jobs passed. The failure did not reproduce.

| Job ID | UTC created | UTC completed | Worker | Duration | Terminal status | Expected-result check |
|---|---|---|---|---|---|---|
| `337e2ebb-17d1-493b-9304-89bfbe6fc143` | 00:39:15 | 00:41:41 | opencode (control) | 145.4 s | `completed` / `status=success` | PASS — `WI1279-OPENCODE-CTRL-OK` |
| `d9aa0844-0598-40c5-a362-b38e3efaceb1` | 00:41:56 | 00:42:02 | kimi | 5.8 s | `completed` / `status=success` | PASS — `WI1279-KIMI-1-OK` |
| `2a93d78f-a90b-48eb-bfbd-aaa9fabc1a16` | 00:42:04 | 00:42:14 | kimi | 10.0 s | `completed` / `status=success` | PASS — `WI1279-KIMI-2-OK` |
| `cbfeffdd-a5aa-4a3f-8855-c895646c1b9a` | 00:42:17 | 00:42:21 | kimi | 3.7 s | `completed` / `status=success` | PASS — `WI1279-KIMI-3-OK` |
| `52626a25-c7d8-4792-9697-fed7e56e6dd7` | 00:42:42 | 00:43:14 | pebble | 31.8 s | `completed` / `status=success` | PASS — `WI1279-PEBBLE-1-OK` |
| `6fd1e5a5-ed2b-41f4-98e2-46834e2cafbd` | 00:43:20 | 00:43:50 | pebble | 29.4 s | `completed` / `status=success` | PASS — `WI1279-PEBBLE-2-OK` |

All timestamps are 2026-12-28 UTC. A pass counted only when the requested
worker completed the turn **and** the daemon returned the expected result:
the check reads each job's terminal `result` event, not the echoed prompt
(the expected marker is part of the stored job description, so scanning all
events would also match the instruction). Real worker tool execution was
confirmed independently — kimi job 1's events carry `[tool result] 10002`
(the kimi task uid) followed by the marker, and kimi job 2 shows an actual
`[Write]`/`[Read]` round trip.

## Environment

| Item | Value |
|---|---|
| Tenant | `wi1279-verify` (fresh, disposable, base port 10040) |
| Tenant checkout | `0c0ca46ff05a4cac0aea5eb6a3c706d7123d25ca` (`aragents/kimil00p/v2.2.6.0`) |
| **Running daemon commit** | **`0c0ca46ff`** — daemon binary built 2026-12-28 00:24; gateway reports `server_version 2.2.6`, `engine v2`; xmpp bridge verified `commit=0c0ca46f` |
| **Contains `b75ac5054` (!3548)?** | **YES** — `git merge-base --is-ancestor b75ac5054 HEAD` on the tenant clone |
| Kimi worker image | `df822aeee459`, label `revision=0c0ca46ff`, built 2026-12-28 00:36. **Contains the !3548 diagnostics**: `composeKimiFailure` and the `configured endpoint` string are present in `/app/scripts/kimi_result.js` |
| Pebble worker image | `b265d7654d63`, label `revision=0c0ca46ff` |
| OpenCode v1 worker image | `c56a0df723b7`, label `revision=0c0ca46ff` |
| Image profile | slim (no toolchains) for all three lanes |
| Init system | OpenRC (host PID 1 = `init`, `/run/openrc/softlevel` present) |
| Container runtime | podman, rootless per-tenant stores |
| Worker egress | enforced per lane; `nano-gpt.com:443` derived into the allowlist for pebble |
| Lanes enabled | pebble, opencode, kimi |
| Lanes not selected | opencode2, lunardepth, darkirc, proxy, ssh, weechat bootstrap, study mcp, voice |

### Provider / model aliases (safe to share)

| Lane | Model alias | Endpoint |
|---|---|---|
| daemon (`LLM_MODEL`) | `tensorzero::function_name::lunarwing` | private OpenAI-compatible endpoint (redacted) |
| kimi | `tensorzero/FrontierCODEK` (baked `default_model`) | same private endpoint (redacted); task config logged `api_key=` empty |
| opencode v1 | baked default | same private endpoint (redacted) |
| pebble | `openai/gpt-5.2` (pebble binary default; `PEBBLE_MODEL` unset) | `https://nano-gpt.com/api` |

Provider access was confirmed live before dispatch (an authenticated chat
completion returned HTTP 200 against the daemon alias). Credentials, private
endpoint addresses, prompt contents and raw logs are deliberately kept out of
this report.

## Readiness (recorded separately from results)

Readiness was recorded separately and was **not** treated as evidence of
prompt execution.

- `mt-admin worker-readiness wi1279-verify` → exit 0.
- Daemon liveness probe: `External worker liveness probe: all 3 worker(s)
  reachable` at 00:38:54Z, after an initial warmup pass at 00:37:24Z that
  reported `1 reachable, 2 unreachable` (opencode and kimi refused, pebble
  reachable). Both recovered within the next probe interval.
- Per-lane connections at dispatch: opencode `connection=new`,
  kimi `connection=new` then `pooled` ×2, pebble `connection=new` then
  `pooled`.
- Pebble was dispatched ~6 minutes after tenant start, and the second pebble
  job ~7 minutes after start. The original incident attributed pebble's
  early connection refusals to a ~15-minute post-swap warmup; this run did
  not exercise that window.

## Failure and retry correlation

Reported separately for kimi and pebble, as requested.

**Kimi — 3/3 PASS, no failures to correlate.**

- Daemon log: `External worker 'kimi' ready` before each dispatch and
  `job … completed: status=success` for all three job IDs.
- Bridge container log: `task d9aa0844…: success (5761ms, delegated)`,
  `task 2a93d78f…: success (10025ms, delegated)`,
  `task cbfeffdd…: success (3710ms, delegated)`.
- Task container log: `Config generated with overrides (model=<default>,
  base_url=<redacted>, api_key=)`.
- Retained retry evidence: **none**. All three jobs' raw event streams were
  scanned for retry/transient patterns (`retry`, `retrying`, `transient`) —
  0 matches. No `turn.step.retrying`-shaped event was retained on any kimi
  job, and no terminal failure line exists.

**Pebble — 2/2 PASS, no failures to correlate.**

- Daemon log: `External worker 'pebble' ready` and `job … completed:
  status=success` for both job IDs.
- Task container log: both jobs `spawned pebble pid=…`, `stdout stream
  ended`, `stderr stream ended`, `result built, forwarding`.
- Job events show real provider traffic: `[stderr] [llm-request] request N
  started/finished` (2 requests for pebble-1, 3 for pebble-2).
- Retained retry evidence: **none** (0 matches).
- **Observation, not a job failure:** the pebble *bridge* container log
  contains four `connection error: WebSocket protocol error: Handshake not
  finished` entries during warmup, interleaved with successful
  `sent ready` handshakes. These precede the first job and did not affect
  either job's outcome. They are consistent with liveness-probe connections
  arriving before the bridge finished starting, not with a prompt-turn
  failure.

**OpenCode v1 control — 1/1 PASS.**

- Bridge log: `task 337e2ebb…: success (145405ms, delegated)`. The bridge
  also logged a later `agent disconnected: 1006 WebSocket timed out from
  inactivity` after the job had already completed; that is idle-connection
  reaping, not a job failure.

No skipped or blocked attempts. All six planned jobs ran on the same tenant
and the same boot.

## Differences from the original incident environment

A clean run alone cannot establish the historical cause. The following
differences separate this run from the `d4691a18` incident, and any of them
could explain why the failure did not reproduce:

1. **Revision.** The incident ran at `d4691a18`. This run is at `0c0ca46ff`,
   which includes `b75ac5054` (!3548) and is 39 commits ahead of `ee7bd75af`
   (the revision of the host's previously built worker images). Between the
   incident revision and this head, **only the kimi tree changed** —
   `pebble4lunarwing/` and `ic/src/orchestrator/` are byte-identical between
   `ee7bd75af` and `0c0ca46ff`, so the kimi-side change is the only
   source-level candidate for a kimi-specific behaviour difference.
2. **Freshly built worker images.** All three images were built at
   `0c0ca46ff` during this run (slim profile). The incident ran images built
   at `d4691a18`. The host's pre-existing `:latest` kimi image was at
   `ee7bd75af` — which already carried `kimi_result.ts` but predates the
   !3548 diagnostics — so the incident's image was not the one exercised
   here.
3. **Brand-new tenant.** `wi1279-verify` had no prior state: fresh OS user,
   fresh PostgreSQL, fresh kimi runtime config, fresh worker containers. The
   incident tenant `brightdawn` was a post-swap first contact on an existing
   tenant.
4. **Kimi API key empty.** This tenant's kimi task config logged `api_key=`
   empty against a gateway that accepts unauthenticated requests. If the
   incident tenant had a stale, over-limit or otherwise invalid credential,
   that would produce a prompt-turn failure after a healthy handshake — and
   this run cannot rule that in or out.
5. **Pebble backend pinned.** `configure-pebble` pinned
   `https://nano-gpt.com/api` with a working key, and the egress allowlist
   derived `nano-gpt.com:443`. An unpinned or unreachable pebble backend in
   the incident environment would explain `pebble exited with code 1` and is
   not excluded by this run.
6. **Warm boot.** Dispatch began after all three lanes were reachable. The
   incident's pebble failures were preceded by ~17 minutes of warmup
   masking.
7. **Task shape.** These jobs are short, single-purpose tasks (a shell
   command, a file write/read, an arithmetic answer). The incident jobs are
   not described in detail in the work item; a longer or differently-shaped
   task could behave differently.

## Remaining work before closure

The work item asks that this stay open for maintainer review, and this run
does not close it. Specifically outstanding:

- The historical cause of the `d4691a18` kimi 3/3 failure is **not**
  established. This run shows prompt execution works on `0c0ca46ff`; it does
  not show why it failed on `d4691a18`.
- The kimi-side `!3548` diagnostics (`b75ac5054`) were **not exercised**,
  because no kimi job failed. Their behaviour on a real failed turn remains
  verified only by CI (tests 238/239 at release `0c0ca46ff`), not by a live
  failing turn.
- The pebble warmup window (first ~15 minutes) was not exercised.
- The original suggestion to surface the worker-side log tail in the
  `create_job` tool error is unchanged by this run.

## Reproduction

```
# 1. provision (from the operator checkout at the target revision)
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant wi1279-verify \
  --no-health --no-ssh --no-weechat-bootstrap \
  --with-pebble --with-opencode --with-kimi \
  --llm-base-url <private-endpoint> \
  --kimi-base-url <private-endpoint> \
  --opencode-base-url <private-endpoint>

# 2. pin the pebble model backend (key never on argv in a shared shell)
sudo ic/scripts/lunarwing-mt-admin.sh configure-pebble wi1279-verify \
  --nanogpt-api-key <key> --base-url https://nano-gpt.com/api

# 3. build + start
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant wi1279-verify \
  --with-pebble --with-opencode --with-kimi
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant wi1279-verify

# 4. record readiness separately, then dispatch
sudo ic/scripts/lunarwing-mt-admin.sh worker-readiness wi1279-verify
python3 ic/scripts/worker-job-verify.py --tenant wi1279-verify \
  --env-file <root-staged readable copy of the tenant env> \
  --plan <job plan JSON> --out <results JSON>

# 5. correlate before teardown
sudo ic/scripts/lunarwing-mt-admin.sh worker-failure-log wi1279-verify kimi 80
sudo ic/scripts/lunarwing-mt-admin.sh worker-failure-log wi1279-verify pebble 80

# 6. clean up
sudo ic/scripts/lunarwing-mt-admin.sh stop-tenant wi1279-verify
sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant wi1279-verify --purge
```

## Harness

`ic/scripts/worker-job-verify.py` (added by this run) drives real
`create_job` prompt jobs through a tenant's daemon and records, per job:
job ID, UTC dispatch/finish, worker lane, duration, terminal state, the
terminal `result` event, the expected-result check, approvals issued,
retained retry evidence and a bounded terminal-error line. It creates a
fresh thread per job, approves engine gates via `/api/chat/pending-gates` +
`/api/chat/approval`, polls `/api/jobs/{id}` to a terminal state, and reads
`/api/jobs/{id}/events`. A pass requires the marker in the job's own
terminal `result` event — readiness, mocks and direct CLI calls cannot
produce one.
