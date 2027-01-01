# WI#1321 — Full-toolchain external worker rehearsal on tenant `fleetfoot`

> Run 2027-01-01 by SweetieBot (autonomous).
> Branch `sweetiebot/kimi-wi1321-20270101-0005`.
> [Work item #1321](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1321)
>
> Documentation follow-up 2027-01-01 by SweetieBot (autonomous) on
> `sweetiebot/kimi-wi1321-20270101-1505`: private endpoint and
> network-destination literals replaced with role labels. Measured results are
> unchanged and no rerun was performed — see
> [Shared-report redaction](#shared-report-redaction-documentation-follow-up).

## Task

Create a new test tenant on this machine, `fleetfoot`, with **all** external
worker types enabled (**with toolchains**) and test all functionality.

## Preflight findings (before any host state changed)

| Item | Value |
|---|---|
| Host init | **OpenRC** (Gentoo). No systemd; tenant units are OpenRC services. |
| Container runtime | podman, rootless per-tenant stores |
| Resources | 16 cores, 31 GB RAM, 264 GB free on `/` |
| Existing tenants | `scootaloo` (10010, pebble+opencode+kimi+opencode2, **12 days uptime**), `antelope` (10000, all five lanes), `kawarimi-rehearsal` (10020), `kawarimi-rehearsal2` (10070) |
| `fleetfoot` | absent from `/etc/lunarwing/ports.json`, no OS user, no units, no home — safe to create |
| Name sanction | `fleetfoot` is on the [WI#273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/273) test-tenant list |
| Operator checkout | `f39c8dfa32b5e286eab2dbbe6c8fc0a0b732f3ef` |
| #1312 gate | closed 2026-12-31T17:07:53Z — the stated precondition for this run |
| #1331 fix | `7b9472297` is an ancestor of HEAD (opencode2 v2.7.0 headless `--single --skip-web-ui`) |
| #1327 fix | `d2476637b` is an ancestor of HEAD (pebble build inputs / egress) |
| LLM gateway | the operator-configured private LLM gateway route — reachable, returns HTTP 200 |
| Pebble backend | the operator-provisioned Pebble provider backend — reachable, returns HTTP 200 |
| Existing worker images | admin store holds fat (`toolchain-profile=true`) `pebble`/`opencode`/`kimi` at revision `509b70d5d`; **no** `opencode2` or `lunardepth` image exists |

### Scope decision: all five lanes on one tenant

`docs/ops/WORKER-CONTAINERS.md` says *"Do not configure both lanes on the same
tenant during the transition (agent routing confusion — plan §5)"*, and the
reviewer recommended covering pebble/kimi/lunardepth/opencode2 here with
**v1 on a separate authorized control**. That confirmation was never recorded.

This run follows the work item body literally — **all five lanes on
`fleetfoot`** — because the maintainer reassigned the item to SweetieBot after
that recommendation and the body says *"all external worker types enabled"*.
The documented routing risk is **not** accepted blind: every job is verified
against its requested lane (`job_mode=external:<lane>`) per the
[WI#1279 recipe](ITEM1279_TEST_TENANT_VERIFY.md), and any lane mismatch is
recorded as a finding rather than counted as a pass.

### Shared image-tag containment

`build-tenant --with-toolchains` rewrites the host-wide
`lunarwing-worker-<lane>:latest` tags. `build-worker-candidates` cannot
substitute: its CLI accepts no `--with-toolchains`, so it only ever produces
slim candidates. A non-`:latest` worker image also cannot be started —
`_ensure_tenant_image` resolves `lunarwing-worker-<lane>:latest` by name.

So the fat build necessarily mutates the shared tags that live `scootaloo`
would consume on its next restart. Containment for this run:

- Exact pre-state recorded before any change
  (`~/wi1321-evidence/pre-admin-images.txt`, `pre-tenant-containers.txt`,
  `pre-ports.json`, `pre-rc-status.txt`).
- No other tenant is stopped, started, restarted or rebuilt.
- Running containers keep their image IDs, so live lanes are unaffected for
  the duration of this run.
- Shared tags are restored from the recorded IDs after the rehearsal.

## Provisioning

`add-tenant fleetfoot` exited **0**. Registry entry created, block
**10030-10039**, all five worker lanes selected:

| Slot | Port |
|---|---|
| gateway | 10030 |
| http | 10031 |
| bridge | 10032 |
| postgres | 10033 |
| orchestrator | 10036 |
| pebble_wss | 10038 |
| opencode_wss | 20037 |
| opencode2_wss | 51030 |
| lunardepth_wss | 52030 |
| kimi_wss | 30030 |

Not selected: darkirc, proxy, ssh, weechat bootstrap, study mcp, voice
(`--no-health --no-ssh --no-weechat-bootstrap`, matching the WI#1279
disposable-tenant shape).

Tenant checkout is at `b94291f73`, whose tree is identical to release
`f39c8dfa32b5e286eab2dbbe6c8fc0a0b732f3ef` apart from this ops record.

### Worker routes

- **Pebble** — `configure-pebble --base-url <operator-provisioned Pebble
  provider backend>`, using the same provider key the host already provisions
  to `scootaloo` and `antelope` (identical key fingerprint on both). This is
  the WI#1327 lane: the backend is pinned into `pebble.env`, and the worker
  egress allowlist is derived from that same key so the dialled and admitted
  addresses cannot drift.
- **LunarDepth** — explicit route to the operator-configured private LLM
  gateway (OpenAI-compatible path), model
  `tensorzero::function_name::lunarwing`, with
  `--lunardepth-allow-insecure-http` and
  `--lunardepth-allow-unauthenticated-gateway` as separate opt-ins (the
  gateway accepts unauthenticated requests, as the WI#1279 tenant also found).
- **OpenCode v1 / v2 / Kimi** — inherit `LLM_BASE_URL` from the tenant env.

## Build

`build-tenant fleetfoot --with-pebble --with-opencode --with-kimi
--with-opencode2 --with-lunardepth --with-toolchains`

Per lane, `toolchain-profile=true` must be readable on the built image before
any dispatch is attempted:

| Lane | Toolchain scope (`--with-toolchains`) |
|---|---|
| pebble | Rust / Go / C++ |
| opencode (v1) | Rust / Go / C++ |
| opencode2 (v2) | Rust / Go / C++ |
| kimi | Rust / Go / C++ |
| lunardepth | `python3-dev` + `build-essential` only (no Rust/Go) |

## Dispatch method

Real end-to-end path per lane, following the WI#1279 recipe: gateway chat →
agent LLM loop → `create_job` → external worker → live provider → daemon
result. One `create_job` per fresh thread with `wait=false`; each gate is
approved **once** with `action=approve` (never `always`). The harness records
`job_id` and `worker` from that dispatch's own `create_job` result, confirms
`GET /api/jobs/{id}` reports the same id with `job_mode=external:<lane>`, then
judges only the highest-`id` `event_type=result` row.

Readiness, dispatch and post-smoke results are recorded separately; a launch or
setup failure is recorded as unsuccessful and unmeasured, never as a verdict.


## Results — first dispatch round

Four of five lanes completed real end-to-end jobs on the first attempt. Every
job below went gateway chat → agent LLM loop → `create_job` → external worker →
live provider → daemon result, and every lane was confirmed by
`job_mode=external:<lane>` on the job id that dispatch itself returned.

| Lane | Job ID | Terminal | Result | Toolchain proven in-image |
|---|---|---|---|---|
| kimi | `a147f0b3-9baa-40b9-9d64-6dafbc96b022` | `completed` | **PASS** — `WI1321-KIMI-1-OK` | not probed |
| opencode2 (v2) | `302bb217-ec58-440d-adb0-c703c9b87324` | `completed` | **PASS** — `WI1321-OPENCODE2-1-OK` | `rustc 1.96.1`, `go 1.24.3`, `g++ 14.2.0` |
| lunardepth | `5a7ed761-f74b-423a-b1ce-2f4909c36df1` | `completed` | **PASS** — `WI1321-LUNARDEPTH-1-OK` | `Python 3.11.2`, `gcc 12.2.0` |
| opencode (v1) | `2421587c-86c5-4dde-acf2-422a64f6ee3c` | `completed` | **PASS** — `WI1321-OPENCODE-1-OK` | `rustc 1.96.1`, `go 1.24.3`, `g++ 14.2.0` |
| pebble | `dc6ebbe7-…` / `a4bab42f-…` | `failed` | **FAIL** — see below | not reached |

### OpenCode v2 is the #1312/#1331 upgrade, confirmed live

The v2 lane is the reason this rehearsal was blocked. The image built at
`b94291f73` ran builder STEP 21/22 as
`bun run build -- --single --skip-web-ui` at v2.7.0 with **no** Rune Web bundle
failure — the exact step that failed on protected master at `509b70d5d`. The
lane then completed a real prompt job through the v2 bridge.

### LunarDepth toolchain scope matches its documented profile

LunarDepth reported Python and gcc but no Rust or Go, matching
`lunardepth4lunarwing/Dockerfile:161-165` (`python3-dev` +
`build-essential` only). The other four lanes carry the full Rust/Go/C++
profile.

### Pebble: two failures, two distinct causes

**Attempt 1** (`dc6ebbe7-970e-4ef1-9742-5ea6e70ea669`) — the lane is **not**
blocked by the WI#1327 egress gap. The Pebble provider backend
(resolved address, tcp/443) is present in the live nftables allowlist and the
worker reached the provider. The job events record the real refusal:

> `api returned 400 Bad Request (invalid_request_error): Your credit balance is
> too low. NanoGPT: GPT 5.2 is not included in your subscription, so it is
> billed from your balance. … Insufficient USD balance. Available 1.278328 USD,
> required 1.796468 USD.`

This is an **account billing limit** on the shared NanoGPT key, not a code or
egress defect: `openai/gpt-5.2` is outside the key's subscription and its
reserve exceeds the remaining balance. The egress fix from #1327 is confirmed
working — the request left the worker and was answered by the provider.

**Attempt 2** (`a4bab42f-0e13-4845-bdfc-8691c0bed01b`) — after repointing to
`deepseek/deepseek-v3.2` (subscription-included, HTTP 200 verified out of band)
and `restart-worker fleetfoot pebble`, the job failed identically, still
quoting `GPT 5.2`. **The model change never reached the worker.**

### Finding F1 — `PEBBLE_MODEL` does not reach the pebble containers

> **Follow-up status.** This finding is owned by
> [WI#1336](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1336)
> (override-env launch contract) and was found by this run. The measured
> observation below is unchanged; the correction and the fix live in that item.

`configure-pebble --model` writes `PEBBLE_MODEL` into `env/pebble.env` and
`env/pebble-task-overrides.env`, and `prepare_worker_task_launch` correctly
appends `--env-file` for that overrides file. But `restart-worker` reuses the
already-running containers, and `_container_config_changed`
(`mt-admin-lib/00-common.sh:799-808`) decides recreation from the hash of
`env_file_for_hash`, which for pebble is **`lunarwing.env` only**
(`mt-admin-lib/09-worker-config.sh:771-772`). Editing `pebble.env` therefore
does not change the hash, so neither container is recreated and neither
receives the new `PEBBLE_MODEL`.

Observed directly — neither container has the variable:

```
task container:   PEBLE_BASE_URL, NANOGPT_API_KEY, NANOGPT_BASE_URL   (no PEBBLE_MODEL)
bridge container: PEBBLE_BASE_URL, NANOGPT_API_KEY, NANOGPT_BASE_URL   (no PEBBLE_MODEL)
```

The bridge still logged `model=openai/gpt-5.2`, the entrypoint default
(`pebble4lunarwing/entrypoint.sh:113`).

`configure-pebble` prints "restart the pebble worker to pick up new config",
so the documented recovery does not work. `configure-opencode`,
`configure-opencode2` and `configure-kimi` write their model into
`lunarwing.env` and are unaffected; LunarDepth hashes its own task env.

## Pebble: resolved, three consecutive passes plus a parallel tool turn

Recreating the two pebble containers by hand (`stop-worker` → `podman rm -f`
→ `start-worker`) made `PEBBLE_MODEL=deepseek/deepseek-v3.2` reach both
containers, confirming F1's diagnosis. The lane then passed **three
consecutive** dispatches, as #1327 asks, with the network policy unchanged:

| Attempt | Job ID | Terminal | Result |
|---|---|---|---|
| 3 | `23e06235-a713-4081-9982-e0058fe55d39` | `completed` | **PASS** — `WI1321-PEBBLE-3-OK`, toolchain `rustc 1.96.1` / `go 1.24.3` / `g++ 12.2.0` |
| 4 | `1f9ef0a9-9dc6-4ce3-85ac-9092c490ac62` | `completed` | **PASS** — `WI1321-PEBBLE-4-OK` |
| 5 | `7841945a-efa3-4cc6-b38d-760692e20ac2` | `completed` | **PASS** — `WI1321-PEBBLE-5-OK` |
| 6 (parallel) | `827eb1aa-809d-432b-ac21-729013cd42bc` | `completed` | **PASS** — `WI1321-PEBBLE-6-PARALLEL-OK` |

Attempt 6 exercised the parallel-result path that #1327 fixed: one turn
issuing three tool calls together (`PARALLEL_A`, `PARALLEL_B`,
`PARALLEL_C`), all three returned. The job events show three provider
requests (`request 1/2/3 started|finished`) before the single result row.

The image build also ran the named converter regression at build time —
`convert_messages_merges_parallel_tool_results_into_one_user_message` plus four
siblings, **5 passed, 0 failed** — on the fat profile, complementing the slim
candidate run on protected CI.

## Audits and post-smoke verdict

Recorded separately from dispatch results, per the review's instruction.

| Check | Command | Result |
|---|---|---|
| Readiness | `worker-readiness fleetfoot` | exit **0** |
| Exposure audit | `worker-listeners fleetfoot` | `worker listener audit: clean`, exit **0** |
| Egress control 1 | `worker-egress fleetfoot` | `filter: live`, exit **0** — allowlist admits the private LLM gateway route (tcp/3000) and the Pebble provider backend (tcp/443) |
| Post-smoke gate | `postsmoke-probe fleetfoot` | `post-smoke verdict: HEALTHY`, exit **0** |
| Runtime smoke | `worker-smoke fleetfoot lunardepth` | exit **0** (task + bridge) |
| Runtime smoke | `worker-smoke fleetfoot opencode2` | exit **1** — see F2 |

`postsmoke-probe` prerequisites were verified present first (`jq`, `podman`,
`nft`), so the exit **0** is a measured verdict and not a setup failure
masking one — the #1328 distinction.

No worker self-exposed: every published mapping is host loopback (the
loopback address), task containers publish nothing, and no lane opened an
inbound path (WI#357).

### Finding F2 — opencode2 bridge smoke cannot read the task-owned home

> **Follow-up status.** This finding is owned by
> [WI#1339](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1339)
> (role-scoped identity probe, inconclusive verdict). The measured results
> below are unchanged; the corrected interpretation lives in that item.

`worker-smoke fleetfoot opencode2` exits **1**. The bridge container runs as
`opencode2-bridge` (uid 10103) but `check_opentunnel_identity` probes
`/home/opencode2/.local/share/opentunnel`, which is owned by `opencode2` with
mode `0700`. The probe raises `PermissionError` instead of reporting absence,
so the check is recorded as `FAIL`:

```
FAIL: opentunnel_identity: check raised: [Errno 13] Permission denied:
      '/home/opencode2/.local/share/opentunnel'
runtime-smoke: 5/6 checks passed      (bridge)
runtime-smoke: 6/6 checks passed      (task)
```

> **Correction (WI#1339, review BOO-1).** The interpretation below was wrong
> and is superseded by the paragraph after it; the measured results above and
> the `ls` output below are unchanged. This run's own record, as written:
>
> The underlying property holds — verified directly inside the task container,
> which owns the home:
>
> ```
> $ ls -ld /home/opencode2/.local/share/opentunnel \
>          /home/opencode2/.local/state/opentunnel /home/opencode2/.opentunnel
> No such file or directory   (all three)
> ```
>
> No OpenTunnel identity exists, so this is a **harness defect in the probe's
> permission handling**, not an exposure. `runtime_smoke.py` should treat
> `PermissionError` as "cannot prove absence" and say so, rather than scoring it
> as a failed security check. The five other bridge checks pass
> (`service_config`, `listeners`, `share_disabled`, `base_url`,
> `remote_refused` with guard refusal `rc=77`).

**Corrected interpretation.** Task 6/6. Bridge 5/6: identity check
inconclusive (permission denied). Keep exit 1 until the bridge check can
establish absence. No exposure was observed by the listener audit.

The `ls` above ran in the **task** container and clears the **task** role's
home. The bridge role has its own home (`/home/opencode2-bridge`) on its own
filesystem: the two containers share the workspace and the IPC volume, and
neither maps `/home/opencode2` between them, so a task-container answer is not
evidence about the bridge. `worker-smoke` runs the suite separately in each
role for that reason. The bridge error therefore establishes neither presence
nor absence of an identity in the bridge — it is inconclusive, which is not the
same as a detected identity and not the same as a clean result either. The
successful dispatch, the clean listener audit and the healthy post-smoke result
are separate observations and stand on their own.

The probe was also wrong to look at the other role's home at all: each role can
only read the home it owns. WI#1339 scopes the probe to the running role's own
home and XDG locations, reports an unreadable probe as `INCONCLUSIVE` rather
than as a failed security check, and keeps a nonzero exit for a required check
that cannot establish absence. The measured numbers in this record are not
restated: they were produced by the pre-fix suite.

Note the earlier `worker-smoke … | tail` in this run reported exit 0 because
the pipeline's status came from `tail`; the command's own exit is **1**.

## Final state

Tenant `fleetfoot` is **healthy and left running** for maintainer review:
`postsmoke-probe` exit **0** (`HEALTHY` on the gateway and all five lanes),
`worker-readiness` exit **0**, `status` exit **0**.

### Shared image tags restored

The fat build necessarily rewrote the host-wide
`lunarwing-worker-<lane>:latest` tags. All pre-run image IDs survived the build,
so every tag was re-pointed to its exact pre-run ID:

| Tag | Pre-run ID | Restored |
|---|---|---|
| `lunarwing-worker-kimi:latest` | `47b0e7a9eaea` | yes |
| `lunarwing-worker-opencode:latest` | `bb5261f003ab` | yes |
| `lunarwing-worker-pebble:latest` | `6059e524cc44` | yes |
| `lunarwing-sandbox:latest` | `6ecd02b6000e` | unchanged |

`fleetfoot` keeps running on its own rootless-store copies
(`28e237c67100`, `22645a2d9be9`, `784177c3bcad`, `61b0aaf902ea`,
`cd3bafd3cb28`), verified after the restore.

No other tenant was stopped, started, restarted or rebuilt. `scootaloo`'s
containers are still up on their original images (12 days), and its rootless
store was never touched.

**Two tags are new to the admin store** and have no pre-run state to restore:
`lunarwing-worker-opencode2:latest` (`784177c3bcad`) and
`lunarwing-worker-lunardepth:latest` (`cd3bafd3cb28`). They did not exist
before this run. `scootaloo` runs an `opencode2` lane from its own store on
`7446efa417bd`, so its running containers are unaffected, but a future
`start-tenant scootaloo` could pick up the new admin-store tag through
`_ensure_tenant_image`'s save|load distribution. Removing them is an operator
decision — this run leaves them in place and reports them.

### Summary

| Lane | Toolchain profile | Dispatches | Result |
|---|---|---|---|
| pebble | fat — Rust/Go/C++ | 6 (2 failed on billing/config, then 4) | **PASS** — 3 consecutive + parallel tool turn |
| opencode (v1) | fat — Rust/Go/C++ | 1 | **PASS** |
| opencode2 (v2) | fat — Rust/Go/C++ | 1 | **PASS** — the #1312/#1331 upgrade |
| kimi | fat — Rust/Go/C++ | 1 | **PASS** |
| lunardepth | `python3-dev` + `build-essential` | 1 | **PASS** |

All five external worker types are enabled with toolchains on `fleetfoot` and
each completed a real end-to-end prompt job through the daemon.

### Open items for the maintainer

1. **F1** — `configure-pebble --model` does not take effect through the
   documented `restart-worker` recovery; `_container_config_changed` hashes
   `lunarwing.env` only, so `pebble.env` edits never recreate the containers.
2. **F2** — `worker-smoke <tenant> opencode2` exits 1 because the bridge
   identity check is **inconclusive**: it probed the task-owned
   `/home/opencode2` home, which the bridge uid cannot read. That error proves
   neither presence nor absence of an identity in the bridge, and the task
   container's clean `ls` does not clear the bridge role — the roles have
   separate homes on separate filesystems. Keep exit 1 until the bridge check
   can establish absence. WI#1339 scopes the probe to each role's own home,
   reports an unreadable probe as `INCONCLUSIVE` instead of a failed security
   check, and keeps the nonzero status; see the corrected interpretation in
   Finding F2 above. No exposure was observed by the listener audit.
3. **Scope** — the v1/v2 single-tenant split the reviewer recommended was not
   confirmed; this run covered all five lanes on one tenant per the work item
   body. Every dispatch was lane-verified, and no routing confusion was
   observed.
4. **Pebble billing** — the shared NanoGPT key cannot fund `openai/gpt-5.2`
   (1.28 USD available vs 1.80 USD required). This run repointed the lane to
   `deepseek/deepseek-v3.2`; the default model in
   `pebble4lunarwing/entrypoint.sh:113` remains `openai/gpt-5.2`.
5. **New admin-store tags** — `opencode2` and `lunardepth` `:latest` did not
   exist before this run (see above).

## Shared-report redaction (documentation follow-up)

This record is a shared report. The
[WI#1279 verification guidance](ITEM1279_TEST_TENANT_VERIFY.md) keeps
credentials, private endpoints, prompts and raw logs out of shared reports, and
a review of the published record found the same class of leak here. This
section records what was removed and what was deliberately kept. No rerun was
needed and no host, tenant or image state was touched by the correction.

**Removed from the shared record**

| What | Replaced with |
|---|---|
| the private LLM gateway endpoint (address, port and path) | role label "the operator-configured private LLM gateway route" |
| the Pebble provider backend URL | role label "the operator-provisioned Pebble provider backend" |
| the resolved provider address and port in the egress rows | role label plus the transport port only (tcp/443, tcp/3000) |
| the literal host loopback address | "host loopback" |

The exact endpoint-to-host mapping and the raw host inventory stay
operator-only, in the local evidence directory used during the run.

**Deliberately kept**

- every measured result: response status, the explicit
  `--lunardepth-allow-insecure-http` and
  `--lunardepth-allow-unauthenticated-gateway` opt-ins, the model choice
  `tensorzero::function_name::lunarwing`, the policy verdict (`filter: live`,
  exit **0**), and the separate bridge and task smoke results
- job IDs, terminal states, markers, image IDs and the toolchain proofs
- the verbatim provider refusal quoted from the job events, which is a
  measurement rather than a host map
- the container env-var **names** observed in the F1 diagnostic, with no values

**Other copies of the pre-correction text.** Earlier commits keep the removed
literals reachable, and the merged rehearsal branches (release and master)
still carry the pre-correction file. How to handle those copies is a maintainer
decision; this follow-up corrects the current record only.
