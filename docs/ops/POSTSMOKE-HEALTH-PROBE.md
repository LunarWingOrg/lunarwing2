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
| `0`  | every probed surface healthy | report a clean pass |
| `1`  | at least one surface degraded/unreachable | **fail the run**: "passed readiness then degraded" |
| `2`  | the probe could not run (bad usage, unknown tenant, no container runtime, no `jq`) | report an inconclusive run — do not claim a clean pass |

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
  probed. An unselected lane has no container and is not a failure.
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
    echo "post-smoke probe could not run — inconclusive, not a clean pass"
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
the host side fails four assertions rather than passing vacuously.
