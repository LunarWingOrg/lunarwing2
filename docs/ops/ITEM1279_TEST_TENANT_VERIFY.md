# WI#1279 — Live prompt-execution verification on a disposable test tenant

> Run 2026-12-28 by SweetieBot (autonomous).
> Branch `sweetiebot/kimi-wi1279-20261228-0005`.
> [Work item #1279](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279) ·
> [SweetieBot's results and cleanup record](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279#note_37731)

## What was verified

SweetieBot tested prompt execution at `0c0ca46ff` on `aragents/kimil00p/v2.2.6.0`.
In the original incident at `d4691a185`, Kimi passed its liveness checks
but failed **3/3** prompt jobs. OpenCode v1 passed its control job and
Pebble failed both jobs after warmup.

A **fresh, disposable tenant** was provisioned through
`ic/scripts/lunarwing-mt-admin.sh` and driven with real end-to-end prompt
jobs. Every job went through the real path: gateway chat → agent LLM loop →
`create_job` → external worker → live model provider → daemon result. No
mocks, no direct CLI calls, no readiness-only evidence.

## Reported result: 6/6 passed on this tenant

The failure did not reproduce on the disposable tenant. The table records
the author's observations for 2026-12-28 UTC. `status=success` is the
worker outcome; the daemon records a successful job as `completed`. The
first four marker checks still need [confirmation](#evidence-behind-the-marker-checks).

| Job ID | UTC created | UTC completed | Worker | Duration | Terminal status | Reported marker check |
|---|---|---|---|---|---|---|
| `337e2ebb-17d1-493b-9304-89bfbe6fc143` | 00:39:15 | 00:41:41 | opencode (control) | 145.4 s | `completed` / `status=success` | PASS — `WI1279-OPENCODE-CTRL-OK` |
| `d9aa0844-0598-40c5-a362-b38e3efaceb1` | 00:41:56 | 00:42:02 | kimi | 5.8 s | `completed` / `status=success` | PASS — `WI1279-KIMI-1-OK` |
| `2a93d78f-a90b-48eb-bfbd-aaa9fabc1a16` | 00:42:04 | 00:42:14 | kimi | 10.0 s | `completed` / `status=success` | PASS — `WI1279-KIMI-2-OK` |
| `cbfeffdd-a5aa-4a3f-8855-c895646c1b9a` | 00:42:17 | 00:42:21 | kimi | 3.7 s | `completed` / `status=success` | PASS — `WI1279-KIMI-3-OK` |
| `52626a25-c7d8-4792-9697-fed7e56e6dd7` | 00:42:42 | 00:43:14 | pebble | 31.8 s | `completed` / `status=success` | PASS — `WI1279-PEBBLE-1-OK` |
| `6fd1e5a5-ed2b-41f4-98e2-46834e2cafbd` | 00:43:20 | 00:43:50 | pebble | 29.4 s | `completed` / `status=success` | PASS — `WI1279-PEBBLE-2-OK` |

### Evidence behind the marker checks

The author reported checking the daemon's `result` events for the six
markers. The OpenCode control and three Kimi jobs finished by 00:42:21,
before commit `eaa29190b` at 00:42:38 restricted the automated search to
result events. The earlier check could match the prompt itself. Both
Pebble jobs started after that commit. Even the revised check pooled
results, so an earlier result or partial output could supply a marker.

Commit times alone cannot establish which version ran for each job. The
[question for the author](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1279#note_37746)
is whether they separately checked the first four successful terminal
results for their markers. The author reported a task UID of `10002`
followed by the marker for Kimi job 1 and a write/read round trip for
Kimi job 2. These observations support tool execution but leave that
question open.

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
  early connection refusals to a ~15-minute post-swap warmup. This tenant
  was already reachable when the jobs were dispatched.

## Failure and retry correlation

**Kimi — 3/3 completed.**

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

**Pebble — 2/2 completed.**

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

**OpenCode v1 control — 1/1 completed.**

- Bridge log: `task 337e2ebb…: success (145405ms, delegated)`. The bridge
  also logged a later `agent disconnected: 1006 WebSocket timed out from
  inactivity` after the job had already completed; that is idle-connection
  reaping, not a job failure.

No skipped or blocked attempts. All six planned jobs ran on the same tenant
and the same boot.

## Differences from the original incident environment

The environments differed in several ways. This run cannot isolate the
cause of the `d4691a185` incident.

1. **Revision.** The tested revision, `0c0ca46ff`, includes `b75ac5054`
   (!3548). It is 76 commits ahead of the incident revision `d4691a185`
   and 39 commits ahead of `ee7bd75af`, the previous host image revision.
   Comparing each baseline to `0c0ca46ff`, `kimicode4lunarwing/` changed;
   `pebble4lunarwing/`, `opencode4lunarwing/` and `ic/src/orchestrator/`
   were unchanged. This comparison covers only those four directories.
2. **Freshly built worker images.** All three images were built at
   `0c0ca46ff` during this run (slim profile). The incident ran images built
   at `d4691a185`. The host's previous `:latest` Kimi image at `ee7bd75af`
   already carried `kimi_result.ts` but predated the !3548 diagnostics.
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

## Cleanup and shared images

The author reported that `stop-tenant` and `remove-tenant --purge` both
exited 0. The registry entry, home directory, egress state and PostgreSQL
volume for `wi1279-verify` were removed. The build also replaced the host's
Kimi, Pebble and OpenCode v1 `:latest` tags at `ee7bd75af` with images at
`0c0ca46ff`. Removing the tenant left those shared tags in place.

## Remaining work before closure

Keep #1279 open for maintainer review.

- The author has yet to confirm how the first four markers were checked.
- The historical cause of the three Kimi failures at `d4691a185` remains
  unknown. The reported successes apply to the fresh tenant at `0c0ca46ff`.
- The kimi-side `!3548` diagnostics (`b75ac5054`) were **not exercised**,
  because no kimi job failed. Their behaviour on a real failed turn remains
  verified only by CI (tests 238/239 at release `0c0ca46ff`), not by a live
  failing turn.
- The run did not reproduce the original Pebble post-swap warmup conditions.
- The original suggestion to surface the worker-side log tail in the
  `create_job` tool error is unchanged by this run.

## Reproduction with operator supervision

**Before provisioning or building, use an isolated build host or obtain the
host operator's agreement.** By default, `build-tenant` updates host-wide
`lunarwing-worker-<lane>:latest` tags. Running containers retain their image
IDs, but a later [tenant start or restart](WORKER-CONTAINERS.md#rebuilt-image-rollout-image-id-contract)
can recreate another tenant's workers using the new images. Tenant removal
does not roll back the tags. Leave any host image changes to the operator.

Use `ic/scripts/lunarwing-mt-admin.sh` for all tenant operations below.
Keep local results and logs in an operator-only directory (mode `0700`,
files `0600`). Keep credentials, private endpoints, prompts and raw logs
out of the shared report.

1. **Provision.** Choose an unused tenant name. From the target checkout,
   use `add-tenant <name> --no-health --no-ssh --no-weechat-bootstrap
   --with-pebble --with-opencode --with-kimi` with the approved test endpoints.
   Have the operator provision provider access, including the Pebble backend,
   through an approved private channel. Never put keys in command arguments
   or copy the tenant environment. If private provisioning is unavailable,
   record the blocker and stop.
2. **Build and check readiness.** Confirm the tenant checkout revision, then
   run `build-tenant <name> --with-pebble --with-opencode --with-kimi` and
   `start-tenant <name>`. Record the daemon revision and running image IDs
   and revisions. Confirm the Kimi image includes !3548. After warmup,
   record `worker-readiness <name>` separately.
3. **Dispatch.** On the same boot, use the authenticated gateway chat to
   request one `create_job` per fresh thread with `wait=false`: one
   `opencode` control, three `kimi` jobs and two `pebble` jobs. Give each
   harmless task a distinct, nonempty expected marker. The operator must
   inspect each approval request, approve only the intended action once,
   and stop on any unexpected request. Never grant persistent approval.
4. **Identify each job.** Record `job_id` and `worker` from that dispatch's
   `create_job` response. Verify that `worker` matches the requested lane
   and `GET /api/jobs/{id}` reports the same ID and `job_mode=external:<lane>`.
   Treat missing, duplicate or ambiguous IDs and lane mismatches as
   incomplete. Never infer a match from job order or timestamps.
5. **Check the outcome.** Poll that job's `state` until it reaches a
   terminal state or the verification deadline expires. Read
   `GET /api/jobs/{id}/events` starting with the newest page. Follow
   `next_before` as `before` if older pages are needed. Use only the
   `event_type=result` row with the highest numeric `id` for that job.
   - **Pass:** `state=completed`, `data.status=completed`, `data.success=true`
     and the expected marker in that row's `data.content` are all required.
   - **Fail:** `failed`, `cancelled` or `timed_out` in the job or latest
     result, `data.success=false`, or a completed result with the wrong
     output. Ignore markers in prompt echoes, partial output or older results.
   - **Incomplete:** a missing result or required field, an interrupted read
     or an expired polling deadline without a known failure. Report the run
     as successful only if all six jobs pass.
6. **Correlate and clean up.** Record each ID, lane, UTC times, duration,
   terminal state and expected-result check. For failures, compare retries
   and terminal errors with `worker-failure-log <name> <lane> 80` locally.
   Report each lane separately, retaining failures and any retests. Even
   after a blocked run, confirm the name belongs to this disposable tenant
   before `stop-tenant <name>` and `remove-tenant <name> --purge`. Verify
   removal and report any remaining host-level changes to the operator.
