#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 19-postsmoke-probe.sh — part of the lunarwing-mt-admin library.
#
# WI#1134: the post-smoke health probe contract.
#
# The integration-test harness used to probe a tenant's agent gateway once,
# BEFORE the browser smoke and the external-worker smoke, and then reported
# `agent liveness: ALIVE` from that stale pre-smoke result. A tenant that came
# up healthy and was wedged BY the smoke traffic still produced a SUCCESS run.
# This module is the shippable in-repo half of the fix: a read-only command the
# harness (or an operator) runs AFTER the smokes, whose verdict distinguishes
# "passed readiness then degraded" from a clean pass.
#
# Read-only by construction: nothing here starts, stops, restarts or rewrites a
# container, unit, registry entry or file. Every observation is bounded.
#
# Two probe directions, deliberately:
#
#   1. Gateway — host side, `curl http://127.0.0.1:<gateway>/api/health`. The
#      gateway is a host process listening on the tenant's registry `gateway`
#      port, so the host-side direction is the real one. `/api/health` is a
#      PUBLIC route (ic/src/channels/web/server.rs), so no bearer token is read,
#      held or logged. The body must be JSON whose `.status` is `healthy`.
#
#   2. Worker lanes — INSIDE the container, `exec <container> curl -sf
#      http://127.0.0.1:8443/health`. This is the trap WI#1120 exposed: after
#      opencode/opencode2/kimicode pinned their health servers to 127.0.0.1
#      inside the container, three host-side signals disagree —
#        - host `curl http://127.0.0.1:<published-port>/health` accepts and
#          returns an EMPTY response (`http_code=000`);
#        - `podman inspect .State.Health.Status` still says `healthy`, because
#          the image HEALTHCHECK runs in the container netns;
#        - `ss -ltn` still shows the host port LISTENING.
#      So "the port is listening" and "podman says healthy" are both
#      insufficient evidence that the endpoint answers from the host. The
#      in-container probe is also exactly what the image HEALTHCHECK and the
#      Quadlet HealthCmd do, so it matches production instead of inventing a
#      new path — and it is bind-agnostic, so it survives any future loopback
#      tightening (see #1131 for the residual 0.0.0.0 binds on pebble and
#      lunardepth; that item is about the bind, this one about probe direction).
#
# Task containers are NOT probed: the bridge container is the lane's health
# surface (`curl :8443/health`); the task container's contract is a runner
# socket healthcheck, not an HTTP endpoint.
#
# Exit codes (the harness gates on these):
#   0  every probed surface healthy, and every worker lane's selection confirmed
#   1  at least one surface degraded/unreachable (post-smoke regression)
#   2  the probe could not run (unknown tenant, no runtime, no jq), or worker
#      coverage was inconclusive because a lane's selection could not be
#      confirmed (WI#1316)
#
# Bad usage is NOT a 2: a missing or empty tenant argument is refused by the
# dispatcher with exit 1 before the probe runs, and so is an OpenRC preflight
# refusal. A caller must read the command's own status.
#
# Precedence: 1 beats 2 beats 0. A measured regression outranks inconclusive
# coverage; a run that verified only part of the tenant must never read as a
# clean pass. A missing prerequisite outranks everything: it is reported and
# exits 2 before any surface is probed (WI#1328).

POSTSMOKE_LANES=(pebble opencode opencode2 kimi lunardepth)
POSTSMOKE_WORKER_HEALTH_PORT="${LUNARWING_MT_POSTSMOKE_WORKER_HEALTH_PORT:-8443}"
POSTSMOKE_GATEWAY_TIMEOUT="${LUNARWING_MT_POSTSMOKE_GATEWAY_TIMEOUT:-5}"
POSTSMOKE_WORKER_TIMEOUT="${LUNARWING_MT_POSTSMOKE_WORKER_TIMEOUT:-5}"

# Does a tenant gateway answer `/api/health` with a healthy JSON body?
# Prints `HEALTHY:<body>` or `UNHEALTHY:<reason>`; never touches a token.
postsmoke_probe_gateway() {  # <port>
  local port="${1:-}" body code
  if [[ ! "$port" =~ ^[0-9]+$ ]]; then
    printf 'UNHEALTHY:no gateway port allocated\n'
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1; then
    printf 'UNHEALTHY:curl is unavailable on the host\n'
    return 1
  fi
  # One request, status code and body kept apart. `--max-time` bounds both the
  # connect and the transfer, so a wedged gateway cannot hang the harness.
  body="$(curl -s --connect-timeout "$POSTSMOKE_GATEWAY_TIMEOUT" \
    --max-time "$POSTSMOKE_GATEWAY_TIMEOUT" \
    -o /dev/stdout -w '\n%{http_code}' \
    "http://127.0.0.1:${port}/api/health" 2>/dev/null)" || true
  code="${body##*$'\n'}"
  body="${body%$'\n'*}"
  if [[ "$code" != "200" ]]; then
    printf 'UNHEALTHY:gateway /api/health returned http_code=%s\n' "${code:-000}"
    return 1
  fi
  if [[ -z "$body" ]]; then
    printf 'UNHEALTHY:gateway /api/health returned an empty body\n'
    return 1
  fi
  if ! jq -e . >/dev/null 2>&1 <<<"$body"; then
    printf 'UNHEALTHY:gateway /api/health body is not JSON\n'
    return 1
  fi
  if [[ "$(jq -r '.status // empty' <<<"$body" 2>/dev/null)" != "healthy" ]]; then
    printf 'UNHEALTHY:gateway /api/health reported status=%s\n' \
      "$(jq -r '.status // "absent"' <<<"$body" 2>/dev/null || echo absent)"
    return 1
  fi
  printf 'HEALTHY:%s\n' "$(tr -d '\n' <<<"$body")"
  return 0
}

# Probe one worker container's health endpoint from INSIDE it.
# Prints `HEALTHY:<container>` or `UNHEALTHY:<container>:<reason>`.
postsmoke_probe_worker_container() {  # <tenant> <lane> <container>
  local name="$1" lane="$2" container="$3" out rc=0
  # Same path the image HEALTHCHECK and the Quadlet HealthCmd take.
  out="$(_ctr "$name" exec "$container" curl -sf \
    --max-time "$POSTSMOKE_WORKER_TIMEOUT" \
    "http://127.0.0.1:${POSTSMOKE_WORKER_HEALTH_PORT}/health" 2>&1)" || rc=$?
  if ((rc == 0)); then
    printf 'HEALTHY:%s\n' "$container"
    return 0
  fi
  # `curl -sf` prints nothing on a failed transfer, so the exit code is the
  # signal; keep the first line of whatever the runtime said for the operator.
  out="$(head -n 1 <<<"$out" | tr -d '\r')"
  printf 'UNHEALTHY:%s:lane %s health endpoint did not answer inside the container (curl exit %d)%s\n' \
    "$container" "$lane" "$rc" "${out:+ — $out}"
  return 1
}

# Probe one selected worker lane from inside its container.
# Prints one `HEALTHY:` / `SKIPPED:` / `UNHEALTHY:` line and returns 1 when the
# lane is degraded. The absent/stopped/inspect-failure policy is unchanged from
# the loop this was split out of.
#
# Split out of postsmoke_probe_workers (WI#1316) so the three-state selection
# gate can be resolved before any lane is touched and each function stays
# inside the size budget.
postsmoke_probe_worker_lane() {  # <tenant> <lane>
  local name="$1" lane="$2" container state inspected=0
  container="lunarwing-${lane}-${name}"
  state="$(_ctr_inspect "$name" -f '{{.State.Running}}' "$container" 2>&1)" || inspected=$?
  if ((inspected != 0)); then
    # An absent container is a lane that is not running, not a degraded one;
    # anything else (inspect failure, missing account) is reported, never
    # silently skipped — the same rule worker_listeners follows.
    if _worker_inspect_absent "$container" "$state"; then
      printf 'SKIPPED:%s:lane %s container is not present\n' "$container" "$lane"
      return 0
    fi
    printf 'UNHEALTHY:%s:lane %s container inspect failed: %s\n' \
      "$container" "$lane" "$(head -n 1 <<<"$state" | tr -d '\r')"
    return 1
  fi
  if [[ "$(tr -d '[:space:]' <<<"$state")" != "true" ]]; then
    printf 'SKIPPED:%s:lane %s container is not running\n' "$container" "$lane"
    return 0
  fi
  postsmoke_probe_worker_container "$name" "$lane" "$container"
}

# Probe every running worker lane of a tenant from inside its container.
# Prints one line per lane; returns non-zero if any lane is degraded.
#
# WI#1316: the selection gate is three-state (0 selected / 1 unselected /
# 2 unknown), and `tenant_worker_enabled ... || continue` used to collapse
# rc=2 into "skip this lane". On an unreadable or malformed ports registry
# every lane was skipped with zero output lines and the caller still printed
# `post-smoke verdict: HEALTHY` — a clean pass over worker coverage nobody
# confirmed. A CONFIRMED unselected lane (rc=1) still skips silently; an
# unconfirmable lane (rc=2) is named on an `UNKNOWN:` line and still blocks a
# clean verdict in postsmoke_probe. Confirmed selections are probed as before.
postsmoke_probe_workers() {  # <tenant>
  local name="$1" lane selection_rc=0 degraded=0
  for lane in "${POSTSMOKE_LANES[@]}"; do
    # Only lanes the tenant actually selected: an unselected lane has no
    # container and must not read as a failure.
    selection_rc=0
    tenant_worker_enabled "$name" "$lane" || selection_rc=$?
    if ((selection_rc == 1)); then
      continue
    fi
    if ((selection_rc != 0)); then
      printf 'UNKNOWN:%s:lane %s selection could not be confirmed in the ports registry (gate rc=%d); this lane was NOT probed\n' \
        "lunarwing-${lane}-${name}" "$lane" "$selection_rc"
      continue
    fi
    if ! postsmoke_probe_worker_lane "$name" "$lane"; then
      degraded=$((degraded + 1))
    fi
  done
  return "$((degraded > 0 ? 1 : 0))"
}

# Print the container runtime the probe would use, or nothing when the choice
# cannot be resolved.
#
# WI#1328: `detect_container_runtime` `die`s when the host has neither binary,
# and a `die` inside a command substitution only ends the substitution. The
# assignment used to succeed with an empty value, so an `if ! ensure_...`
# caller carried on through rootless setup and returned success with no runtime
# at all — the probe then inspected containers and could still print HEALTHY.
# An empty or failed result means "no runtime" here, never "carry on".
postsmoke_resolve_runtime() {
  local rt="$CONTAINER_RT"
  if [[ -z "$rt" ]]; then
    rt="$(detect_container_runtime)" || return 1
  fi
  [[ -n "$rt" ]] || return 1
  printf '%s' "$rt"
}

# True when the resolved runtime has an executable on PATH.
#
# A saved or explicitly selected choice is a NAME, not a proof:
# `detect_container_runtime` returns it without checking that the binary is
# still installed, so a removed executable used to reach inspect/exec and turn
# a setup failure into an inspect failure (exit 1) or a clean pass (exit 0).
postsmoke_runtime_available() {  # <runtime>
  [[ -n "${1:-}" ]] || return 1
  command -v "$1" >/dev/null 2>&1
}

# Report the first missing prerequisite on stderr and return 2. No gateway and
# no worker surface is touched, so a setup failure can never print a HEALTHY or
# REGRESSED verdict that was never measured (WI#1328).
#
# The order is deliberate: `tenant_exists_in_registry` and `ports_get` both call
# `require_cmd jq`, which `die`s — exit 1, the regression code — so jq is
# checked before the registry is read at all. The runtime is checked before the
# registry too, so an unusable runtime is reported as such instead of being
# masked by whatever the registry lookup answers.
postsmoke_setup_gate() {  # <tenant>
  local name="$1" rt=""
  if ! command -v jq >/dev/null 2>&1; then
    say "post-smoke probe could not run: jq is unavailable" >&2
    return 2
  fi
  if ! rt="$(postsmoke_resolve_runtime)"; then
    say "post-smoke probe could not run: no container runtime available (docker/podman could not be resolved)" >&2
    return 2
  fi
  if ! postsmoke_runtime_available "$rt"; then
    say "post-smoke probe could not run: container runtime '$rt' has no executable on PATH" >&2
    return 2
  fi
  # The runtime just proven is the one the probe uses: re-detecting inside
  # `ensure_container_runtime` could pick up a different saved choice if another
  # mt-admin run persisted one in between, and the executable check has to apply
  # to the runtime that actually runs. Nothing else changes — rootless
  # resolution stays where it was.
  CONTAINER_RT="$rt"
  if ! tenant_exists_in_registry "$name"; then
    say "post-smoke probe could not run: tenant '$name' not found in registry" >&2
    return 2
  fi
  if ! ensure_container_runtime; then
    say "post-smoke probe could not run: no container runtime available" >&2
    return 2
  fi
  return 0
}

# `postsmoke-probe <name>` — the harness-facing post-smoke gate.
#
# Setup failures (unknown tenant, no container runtime, no jq) return 2, the
# documented "probe could not run" code, so a harness can tell an inconclusive
# run from a real post-smoke regression. `die` is deliberately NOT used here:
# it exits 1, which would read as a regression.
#
# WI#1316: worker coverage is counted separately from degradation. A lane whose
# selection could not be confirmed is reported on an `UNKNOWN:` line, and an
# unresolved selection must never produce a clean verdict — a harness would
# otherwise accept a run that verified only part of the tenant. Precedence:
# confirmed degradation (1) beats inconclusive coverage (2), which beats a
# clean pass (0); the verdict line names both outcomes when they are mixed.
postsmoke_probe() {  # <tenant>
  local name="$1" gateway_port verdict line setup_rc=0 failures=0 unknown=0
  name="$(sanitize_name "$name")"
  postsmoke_setup_gate "$name" || setup_rc=$?
  if ((setup_rc != 0)); then
    return "$setup_rc"
  fi

  gateway_port="$(ports_get "$name" gateway 2>/dev/null || true)"
  say "post-smoke health probe for tenant $name"
  say "--- agent gateway (host side, /api/health) ---"
  verdict="$(postsmoke_probe_gateway "$gateway_port")" || failures=$((failures + 1))
  say "  ${verdict}"

  say "--- worker lanes (in-container, 127.0.0.1:${POSTSMOKE_WORKER_HEALTH_PORT}/health) ---"
  while IFS= read -r line; do
    [[ -n "$line" ]] || continue
    say "  $line"
    if [[ "$line" == UNHEALTHY:* ]]; then
      failures=$((failures + 1))
    elif [[ "$line" == UNKNOWN:* ]]; then
      unknown=$((unknown + 1))
    fi
  done < <(postsmoke_probe_workers "$name" && true)

  if ((failures > 0)); then
    if ((unknown > 0)); then
      say "post-smoke verdict: REGRESSED ($failures surface(s) degraded; $unknown lane(s) NOT probed — worker selection unconfirmed)"
    else
      say "post-smoke verdict: REGRESSED ($failures surface(s) degraded)"
    fi
    return 1
  fi
  if ((unknown > 0)); then
    say "post-smoke verdict: INCONCLUSIVE ($unknown lane(s) NOT probed — worker selection unconfirmed)"
    say "  re-run 'mt-admin postsmoke-probe $name' once the ports registry is readable to complete worker coverage" >&2
    return 2
  fi
  say "post-smoke verdict: HEALTHY"
  return 0
}
