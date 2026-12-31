# Post-Smoke Health Probe (WI#1134)

## Why this exists

The integration-test harness (`lunarwing-inttest.sh`, host-side and **not** in
this repository) probed a tenant's agent gateway `/api/health` exactly once, at
step 5b, **before** the browser smoke and the external-worker smoke. Step 6
("Verify") then reported `agent liveness: ALIVE` from that stale pre-smoke
result. Nothing re-checked the tenant after the smoke traffic hit it, so a
tenant that came up healthy and was wedged *by* the smoke run still produced a
`SUCCESS` MR body.

That is the exact failure class the WI#1109 / WI#1120 wave (Postgres readiness
reaping; worker `health_server` loopback binds) is most likely to introduce:
**passes readiness, degrades under load**. A pre-smoke-only probe cannot see it.

The harness script itself is an operator asset outside this tree, so the
in-repo deliverable is the **contract** it asserts against:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh postsmoke-probe <tenant>
```

Run it **after** both smokes. Gate the run's status on its exit code.

## Exit codes

These codes describe the probe after dispatch. An **OpenRC preflight refusal**
also exits `1`, before the probe runs. Only report a measured regression when
exit `1` comes with a `post-smoke verdict: REGRESSED (` line on stdout.

| Code | Meaning | Harness action |
|------|---------|----------------|
| `0`  | every probed surface healthy **and every worker lane's selection was confirmed** | report a clean pass |
| `1`  | at least one surface degraded/unreachable | **fail the run**: "passed readiness then degraded" |
| `2`  | a **valid invocation** could not be measured: unknown tenant, no container runtime, no `jq`, **or worker coverage was inconclusive** | report an inconclusive run — do not claim a clean pass |

### Dispatch exception: bad usage exits `1`, not `2` (WI#1323)

The table's `2` covers everything that happens **inside** `postsmoke_probe`
(`ic/scripts/mt-admin-lib/19-postsmoke-probe.sh`). A *missing or empty* tenant
argument never reaches it: the composition root's `postsmoke-probe` arm
(`ic/scripts/lunarwing-mt-admin.sh`) checks `[[ -n "${1:-}" ]]` and calls `die`,
and `die` (`mt-admin-lib/00-common.sh`) always exits `1`. So:

```
$ sudo ic/scripts/lunarwing-mt-admin.sh postsmoke-probe
error: usage: postsmoke-probe <name>      # exit 1
```

`1` from a **usage error** therefore means "you invoked the command wrong",
not "the tenant degraded" — no surface was probed at all. Guard the argument
before calling (the wiring below does), and never read that `1` as a measured
regression. Changing `die` would alter every mt-admin command's exit code, so
the distinction is documented rather than fixed.

**Precedence when both apply:** a measured regression wins. A run with a
degraded surface *and* an unconfirmable lane exits `1`, and the verdict line
names both outcomes:

```
post-smoke verdict: REGRESSED (1 surface(s) degraded; 1 lane(s) NOT probed — worker selection unconfirmed)
```

An otherwise healthy run with an unconfirmable lane exits `2`:

```
post-smoke verdict: INCONCLUSIVE (1 lane(s) NOT probed — worker selection unconfirmed)
```

## Prerequisites are checked before anything is probed (WI#1328)

Before reading the registry, the probe checks that `jq` and the selected
container runtime resolve to **executable regular files** on `PATH`. A file
without execute permission (for example, mode `0644`) fails the same check
as an absent file. Setup stops at the first failure, names it on stderr and
exits `2` without contacting the gateway or containers or printing a verdict.

| Check | Reported as |
|-------|-------------|
| `jq` has an executable on `PATH` | `post-smoke probe could not run: jq is unavailable` |
| a runtime choice can be resolved (auto-detect, saved `/etc/lunarwing/container-runtime`, or `LUNARWING_CONTAINER_RUNTIME`) | `post-smoke probe could not run: no container runtime available (docker/podman could not be resolved)` |
| the resolved runtime **has an executable on `PATH`** | `post-smoke probe could not run: container runtime '<rt>' has no executable on PATH` |
| the tenant is in the ports registry | `post-smoke probe could not run: tenant '<name>' not found in registry` |

The registry reader needs `jq`. Checking it first prevents a misleading
missing-tenant error. The probe then validates the runtime chosen by mt-admin
and keeps that choice for the whole run. This check applies on systemd and
OpenRC even when no workers are selected. It makes no daemon request.

## Unconfirmed worker selection (WI#1316)

The selection gate `tenant_worker_enabled` is three-state: `0` selected, `1`
unselected, `2` unknown (ports registry unreadable, or a `workers.<lane>` value
that is not a boolean). The probe used to read it as `... || continue`, so an
unconfirmable lane was skipped exactly like an unselected one: on a malformed
registry **zero** lanes were probed, no line was printed, and the command still
reported `post-smoke verdict: HEALTHY` and exited `0` — a clean pass over
coverage nobody had confirmed.

Now:

| Gate result | Lane behaviour | Effect on the verdict |
|-------------|----------------|-----------------------|
| `0` selected | probed from inside the container, as before | contributes `HEALTHY:` / `SKIPPED:` / `UNHEALTHY:` |
| `1` unselected | skipped silently — no container, not a failure | none |
| `2` unknown | **not probed**, named on an `UNKNOWN:` line | blocks a clean pass (exit `2`, or `1` if something else degraded) |

Confirmed lanes are still probed when a neighbour is unconfirmable, so a
partially readable registry still yields as much evidence as it can. The
`UNKNOWN:` line names the lane and the gate return code, e.g.

```
UNKNOWN:lunarwing-kimi-acorn:lane kimi selection could not be confirmed in the ports registry (gate rc=2); this lane was NOT probed
```

The probe stays read-only: an unknown lane is never inspected or executed
against.

## What it probes

### 1. Agent gateway — host side

`curl http://127.0.0.1:<registry gateway port>/api/health`

The gateway is a host process listening on the tenant's registry `gateway`
port, so the host-side direction is the real one. `/api/health` is a **public**
route (`ic/src/channels/web/server.rs`), so the probe reads, holds and logs no
bearer token. It requires HTTP 200, a JSON body, and `.status == "healthy"`.

### 2. Worker lanes — from INSIDE each container

`podman exec <container> curl -sf http://127.0.0.1:8443/health`, run as the
tenant account.

**This direction is not optional.** WI#1120 pinned the `opencode`, `opencode2`
and `kimicode` health servers to `127.0.0.1` *inside* the container. After that
change three host-side signals disagree:

| Host-side signal | What it says | Why it is not evidence |
|---|---|---|
| `curl http://127.0.0.1:<published-host-port>/health` | connection accepted, **empty response** (`http_code=000`) | the host forwarder accepts regardless of what is behind it |
| `podman inspect ... .State.Health.Status` | **`healthy`** | the image `HEALTHCHECK` runs in the container netns, so it still passes |
| `ss -ltn` | host port still **LISTENING** | the forwarder holds the port for as long as the container runs |

So "the port is listening" and "podman says healthy" are both **insufficient**
evidence that the endpoint answers from the host. The in-container probe is
also exactly what the image `HEALTHCHECK` and the Quadlet `HealthCmd` do, so it
matches production instead of inventing a new path — and it is bind-agnostic,
so it survives any future loopback tightening.

> Anyone adding a health assertion against a worker lane after WI#1120 should
> probe from inside. #1131 tracks the residual `0.0.0.0` binds on
> `pebble`/`lunardepth`; that item is about the **bind**, this one about the
> **probe direction**.

## Scope of the verdict

- Only lanes the tenant actually selected (`.tenants[<t>].workers[<lane>]`) are
  probed. An unselected lane has no container and is not a failure. A lane
  whose selection **cannot be confirmed** is reported and never probed, and it
  prevents a clean pass (see WI#1316 above).
- An **absent** or **stopped** container is `SKIPPED`, not a regression.
- An **inspect failure** is a finding, never a silent skip — the same rule
  `worker-listeners` follows.
- Task containers are not probed: the bridge container is the lane's health
  surface (`curl :8443/health`); the task container's contract is a runner
  socket healthcheck, not an HTTP endpoint.
- The probe is **read-only for tenants**. It leaves containers, units and the
  ports registry untouched. Before the probe checks prerequisites, the
  mt-admin dispatcher can save an explicit `LUNARWING_CONTAINER_RUNTIME`
  choice to `/etc/lunarwing/container-runtime` for the whole host. Leave
  the variable unset to avoid changing the saved choice.

## Suggested harness wiring

This example assumes `sudo` and the dispatch preflight succeeded. If either
can fail, retain stdout and check for the regression verdict as described
above. Treat a refusal or a launch error (including `126` or `127`) as a
failed invocation with no measurement.

```bash
# after the browser smoke AND the external-worker smoke
if [[ -z "${tenant:-}" ]]; then
  echo "post-smoke probe not run: no tenant name"   # dispatch would exit 1
  VERIFY_OK=false
  exit 1
fi

if sudo ic/scripts/lunarwing-mt-admin.sh postsmoke-probe "$tenant"; then
  rc=0
else
  rc=$?          # capture BEFORE any negation — see the trap below
fi

if (( rc == 0 )); then
  echo "post-smoke probe: healthy and fully covered"
elif (( rc == 2 )); then
  VERIFY_OK=false
  echo "post-smoke probe inconclusive — could not run, or a worker lane's selection could not be confirmed; not a clean pass"
else
  VERIFY_OK=false
  echo "post-smoke regression: tenant degraded under smoke traffic"
fi
```

**Guard the tenant name first.** An empty argument makes the composition root
`die` with exit `1` before any surface is probed (see the dispatch exception
above), and a bare `1` would otherwise land in the regression arm and claim a
degradation nobody measured. Exiting before the probe keeps "we did not run"
separate from "we measured a regression".

**Capture the exit code on the positive branch.** `if ! cmd; then rc=$?; fi`
records the status of the *negation*, which is always `0`, so every nonzero
verdict collapsed into the `else` arm and an inconclusive run printed
"regression" with `rc=0` — sending the operator after a degradation that was
never measured. Testing the command un-negated and reading `$?` first in the
`else` branch preserves all three outcomes. Both nonzero results still set
`VERIFY_OK=false`, so an inconclusive run never reads as a clean pass.

The MR body should then distinguish "passed readiness then degraded" from a
clean pass, rather than reporting `agent liveness: ALIVE` from a pre-smoke
result.

## Related, not covered here

The broader coverage gap — the harness never invokes the 26-script
`ic-infrastructure-health-check/` suite at all — is complementary to this item.
This probe is the fast, targeted gate; the suite is the broad, slow net. Two
constraints if the suite is ever wired in:

1. **Run it as root.** As an unprivileged user, `runtime`, `disk` and `openrc`
   read `critical`/`degraded` only because the per-tenant env files under
   `/etc/lunarwing/tenants/<tenant>/` are root-readable, so `env_value` returns
   empty and the token-less probe is rejected — three false reds per run.
2. **#1135 must land first.** `xmpp: critical` is a probe bug (`nc -z` missing;
   the reason string is lost to a subshell), not a tenant fault. Wiring the
   suite in before that fix carries a permanent red.

## Tests

```bash
bash ic/scripts/tests/test-mt-admin-postsmoke-probe.sh
```

The harness uses temporary registries and stubs gateway and runtime calls.
It needs no live container, tenant account or network connection.
The probe direction is mutation-checked — flipping the worker probe to
the host side fails four assertions rather than passing vacuously. The WI#1316
rows assert the final command output and exit status for a valid on/off
selection, a malformed selection, a malformed worker map, mixed
healthy/unknown and degraded/unknown, and drive the real
`mt-admin-lib/00-worker-selection.sh` gate over real registry documents; they
fail against the pre-fix library.

The WI#1328 cases run the real dispatcher and setup helpers with an isolated
`PATH`. On both systemd and OpenRC fixtures, with and without Kimi selected,
an absent or non-executable `jq` or runtime must produce exit `2`, a diagnostic
on stderr, zero gateway and container calls, and no verdict. The permission
cases cover Docker and Podman under automatic, saved and explicit selection.

Both systemd success controls exit `0` with `HEALTHY` and one gateway call:

- Podman alone on `PATH`, auto-detected, no workers selected: zero container calls.
- Saved Docker with Kimi selected: two container calls, `container inspect` and `exec`.
