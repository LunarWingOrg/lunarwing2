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

| Code | Meaning | Harness action |
|------|---------|----------------|
| `0`  | every probed surface healthy **and every worker lane's selection was confirmed** | report a clean pass |
| `1`  | at least one surface degraded/unreachable | **fail the run**: "passed readiness then degraded" |
| `2`  | the probe could not run (unknown tenant, no container runtime, no `jq`) **or worker coverage was inconclusive** | report an inconclusive run — do not claim a clean pass |

Bad usage is **not** a `2`: a missing or empty tenant argument is refused at
dispatch and exits `1` before the probe runs, and so does an OpenRC preflight
refusal. A caller must distinguish a dispatch error from a measured verdict —
read the exit code of the command itself, not of a wrapper.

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

The probe resolves its prerequisites **before** it reads the registry or
touches a surface, and every missing one is an exit `2` with a line on stderr
naming it. Nothing is probed, so a setup failure can never print a `HEALTHY`
or `REGRESSED` verdict that was never measured:

| Check | Reported as |
|-------|-------------|
| `jq` on `PATH` | `post-smoke probe could not run: jq is unavailable` |
| a runtime choice can be resolved (auto-detect, saved `/etc/lunarwing/container-runtime`, or `LUNARWING_CONTAINER_RUNTIME`) | `post-smoke probe could not run: no container runtime available (docker/podman could not be resolved)` |
| the resolved runtime **has an executable on `PATH`** | `post-smoke probe could not run: container runtime '<rt>' has no executable on PATH` |
| the tenant is in the ports registry | `post-smoke probe could not run: tenant '<name>' not found in registry` |

The order matters. `jq` is checked first because the registry reader calls
`require_cmd jq`, whose `die` exits `1` — the *regression* code — so reading
the registry without `jq` reported a regression that was never measured. The
runtime is resolved second, and a saved or explicitly selected name is treated
as a name rather than a proof: `detect_container_runtime` returns it without
checking the binary, so a removed executable used to reach `inspect`/`exec`
and turn a setup failure into an inspect failure (`1`) or, with no lane
selected, a clean pass (`0`). Runtime detection itself can fail inside a
command substitution, which only ends the substitution; that failure is now
read as "no runtime" instead of continuing with an empty one.

Both checks are independent of worker selection: they hold whether or not a
lane is selected, and whether or not the host init is systemd or OpenRC.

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
- The command is **read-only**: it starts, stops, restarts and rewrites nothing.
  Every observation is bounded by a timeout.

## Suggested harness wiring

```bash
# after the browser smoke AND the external-worker smoke
if ! sudo ic/scripts/lunarwing-mt-admin.sh postsmoke-probe "$tenant"; then
  rc=$?
  VERIFY_OK=false
  if (( rc == 2 )); then
    echo "post-smoke probe inconclusive — could not run, or a worker lane's selection could not be confirmed; not a clean pass"
  else
    echo "post-smoke regression: tenant degraded under smoke traffic"
  fi
fi
```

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

Fully stubbed: no registry, runtime, container, tenant account or network
request. The probe direction is mutation-checked — flipping the worker probe to
the host side fails four assertions rather than passing vacuously. The WI#1316
rows assert the final command output and exit status for a valid on/off
selection, a malformed selection, a malformed worker map, mixed
healthy/unknown and degraded/unknown, and drive the real
`mt-admin-lib/00-worker-selection.sh` gate over real registry documents; they
fail against the pre-fix library.

The WI#1328 rows run the **real** setup helpers — `tenant_exists_in_registry`,
`detect_container_runtime`, `ensure_container_runtime` and `require_cmd` — with
no stub over them, in a fixture whose `PATH` holds only the tools the row
needs. They assert exit `2`, the prerequisite message, **zero** gateway calls
and **zero** container calls for: `jq` missing; neither runtime present; a
saved or explicitly selected runtime whose executable is missing; and a present
`podman` with no `docker` (auto-detect still resolves). Each is repeated with
and without a selected worker lane, and no row may print a `HEALTHY` or
`REGRESSED` verdict. The rows are mutation-checked too: reverting
`postsmoke_setup_gate` to the pre-fix ordering fails them.
