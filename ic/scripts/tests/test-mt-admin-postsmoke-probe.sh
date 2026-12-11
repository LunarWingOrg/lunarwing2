#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
set -euo pipefail

# Harness for the WI#1134 `postsmoke-probe` gate
# (postsmoke_probe in mt-admin-lib/19-postsmoke-probe.sh).
#
# The gap this closes: the integration-test harness probed the tenant agent
# gateway once, BEFORE the browser and external-worker smokes, and reported
# `agent liveness: ALIVE` from that stale pre-smoke result — so a tenant that
# came up healthy and was wedged BY the smoke traffic still produced SUCCESS.
# The post-smoke probe must therefore:
#
#  1. re-probe the gateway AFTER the smokes and fail on a regression;
#  2. probe each worker lane's health endpoint FROM INSIDE its container
#     (WI#1120 pinned opencode/opencode2/kimicode health servers to 127.0.0.1
#     inside the container, after which a host-side curl gets an accepted
#     connection with an EMPTY body while podman still reports `healthy` and
#     `ss -ltn` still shows the host port LISTENING — so "listening" and
#     "podman says healthy" are both insufficient);
#  3. never treat an unselected lane as a failure, and never silently skip an
#     inspect failure.
#
# Everything is stubbed after sourcing: no registry, runtime, container or
# tenant account is touched, and no network request is made (curl is replaced
# by a PATH shim for the gateway cases).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
cleanup() { rm -rf "$fixture"; }
trap cleanup EXIT

failures=0
pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

# ── Stubs ────────────────────────────────────────────────────────────────────
sanitize_name() { printf '%s' "$1"; }
tenant_exists_in_registry() { return 0; }
ensure_container_runtime() { return 0; }
require_cmd() { return 0; }

GATEWAY_PORT=20000
ports_get() {  # <tenant> <slot>
  [[ "$2" == "gateway" ]] || return 1
  printf '%s' "$GATEWAY_PORT"
}

declare -A FIXTURE_ENABLED=()
tenant_worker_enabled() { [[ -n "${FIXTURE_ENABLED[$2]:-}" ]]; }

# _ctr_inspect <tenant> -f '{{.State.Running}}' <container>
declare -A FIXTURE_STATE=()
declare -A FIXTURE_EXEC_RC=()
declare -A FIXTURE_EXEC_OUT=()
_ctr_inspect() {  # <tenant> -f <fmt> <container>
  local container="$4" state
  state="${FIXTURE_STATE[$container]:-absent}"
  case "$state" in
    absent) printf 'Error: no such container %s\n' "$container" >&2; return 1 ;;
    inspect-error) printf 'sudo: connection refused\n' >&2; return 1 ;;
    *) printf '%s\n' "$state" ;;
  esac
  return 0
}

# _ctr <tenant> exec <container> curl ... — records the in-container probe.
EXEC_LOG="$fixture/exec.log"
: > "$EXEC_LOG"
_ctr() {  # <tenant> exec <container> curl -sf --max-time N <url>
  local container="$3"
  shift 3   # drop tenant/exec/container -> curl and its arguments
  printf '%s %s\n' "$container" "$*" >> "$EXEC_LOG"
  printf '%s' "${FIXTURE_EXEC_OUT[$container]:-}"
  return "${FIXTURE_EXEC_RC[$container]:-0}"
}

reset_fixtures() {
  FIXTURE_ENABLED=()
  FIXTURE_STATE=()
  FIXTURE_EXEC_RC=()
  FIXTURE_EXEC_OUT=()
  : > "$EXEC_LOG"
}

# A curl shim for the HOST-side gateway probe, driven by GATEWAY_MODE.
GATEWAY_MODE=healthy
curl_bin="$fixture/bin"
mkdir -p "$curl_bin"
cat > "$curl_bin/curl" <<'SH'
#!/usr/bin/env bash
# Host-side gateway probe shim. The real call is:
#   curl -s --connect-timeout N --max-time N -o /dev/stdout -w '\n%{http_code}' URL
url=""
for arg in "$@"; do
  case "$arg" in http://*) url="$arg" ;; esac
done
case "${GATEWAY_MODE:-healthy}" in
  healthy)      printf '{"status":"healthy","channel":"gateway"}\n200' ;;
  not-json)     printf 'gateway is up\n200' ;;
  empty)        printf '\n200' ;;
  http-500)     printf 'boom\n500' ;;
  status-error) printf '{"status":"degraded"}\n200' ;;
  refused)      exit 7 ;;   # connection refused: no body, no -w output
  timeout)      exit 28 ;;
esac
SH
chmod +x "$curl_bin/curl"
export PATH="$curl_bin:$PATH"
export GATEWAY_MODE

# ── 1. Gateway probe: healthy body ───────────────────────────────────────────
reset_fixtures
GATEWAY_MODE=healthy
out="$(postsmoke_probe_gateway "$GATEWAY_PORT")"
if [[ "$out" == HEALTHY:* && "$out" == *'"status":"healthy"'* ]]; then
  pass "gateway probe reports HEALTHY with the response body"
else
  fail "gateway probe reports HEALTHY with the response body (got: $out)"
fi

# ── 2. Gateway probe: every unhealthy shape is UNHEALTHY ─────────────────────
for mode in not-json empty http-500 status-error refused timeout; do
  GATEWAY_MODE="$mode"
  out="$(postsmoke_probe_gateway "$GATEWAY_PORT" || true)"
  if [[ "$out" == UNHEALTHY:* ]]; then
    pass "gateway probe reports UNHEALTHY for '$mode'"
  else
    fail "gateway probe reports UNHEALTHY for '$mode' (got: $out)"
  fi
done
GATEWAY_MODE=healthy

# ── 3. Gateway probe: no allocated port is a finding, never a pass ───────────
out="$(postsmoke_probe_gateway "" || true)"
if [[ "$out" == UNHEALTHY:* ]]; then
  pass "gateway probe reports UNHEALTHY when no gateway port is allocated"
else
  fail "gateway probe reports UNHEALTHY when no gateway port is allocated (got: $out)"
fi

# ── 4. Worker probe direction: INSIDE the container, loopback, /health ───────
reset_fixtures
FIXTURE_ENABLED[opencode]=1
FIXTURE_STATE["lunarwing-opencode-acorn"]=true
FIXTURE_EXEC_OUT["lunarwing-opencode-acorn"]='{"status":"ok"}'
out="$(postsmoke_probe_workers acorn)"
log="$(cat "$EXEC_LOG")"
if [[ "$out" == *"HEALTHY:lunarwing-opencode-acorn"* \
      && "$log" == *"lunarwing-opencode-acorn curl -sf"* \
      && "$log" == *"http://127.0.0.1:8443/health"* ]]; then
  pass "worker lane is probed from inside the container at 127.0.0.1:8443/health"
else
  fail "worker lane is probed from inside the container at 127.0.0.1:8443/health (out: $out; log: $log)"
fi

# ── 5. The WI#1120 trap: a lane whose in-container endpoint stopped answering
#       is a regression, even though the container is still running. This is
#       the "passed readiness then degraded under smoke traffic" signal.
reset_fixtures
FIXTURE_ENABLED[opencode2]=1
FIXTURE_STATE["lunarwing-opencode2-acorn"]=true
FIXTURE_EXEC_RC["lunarwing-opencode2-acorn"]=7   # curl exit 7: connection refused
FIXTURE_EXEC_OUT["lunarwing-opencode2-acorn"]=""
rc=0
out="$(postsmoke_probe_workers acorn)" || rc=$?
if ((rc == 1)) && [[ "$out" == UNHEALTHY:lunarwing-opencode2-acorn:* ]]; then
  pass "a running lane whose in-container health endpoint refuses is a regression"
else
  fail "a running lane whose in-container health endpoint refuses is a regression (rc=$rc, out: $out)"
fi

# ── 6. Unselected lanes are skipped, never failures ──────────────────────────
reset_fixtures
FIXTURE_ENABLED[pebble]=1
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
rc=0
out="$(postsmoke_probe_workers acorn)" || rc=$?
lanes_probed="$(wc -l < "$EXEC_LOG")"
if ((rc == 0)) && [[ "$lanes_probed" -eq 1 ]] \
    && [[ "$out" == *"HEALTHY:lunarwing-pebble-acorn"* ]] \
    && [[ "$out" != *opencode* ]]; then
  pass "only enabled lanes are probed; an unselected lane is not a failure"
else
  fail "only enabled lanes are probed; an unselected lane is not a failure (rc=$rc, probed=$lanes_probed, out: $out)"
fi

# ── 7. An absent container is a skip; an inspect FAILURE is a finding ────────
reset_fixtures
FIXTURE_ENABLED[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=absent
rc=0
out="$(postsmoke_probe_workers acorn)" || rc=$?
if ((rc == 0)) && [[ "$out" == SKIPPED:lunarwing-kimi-acorn:* ]]; then
  pass "an absent worker container is skipped, not counted as a regression"
else
  fail "an absent worker container is skipped, not counted as a regression (rc=$rc, out: $out)"
fi

reset_fixtures
FIXTURE_ENABLED[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=inspect-error
rc=0
out="$(postsmoke_probe_workers acorn)" || rc=$?
if ((rc == 1)) && [[ "$out" == UNHEALTHY:lunarwing-kimi-acorn:* ]]; then
  pass "an inspect failure is a finding, never a silent skip"
else
  fail "an inspect failure is a finding, never a silent skip (rc=$rc, out: $out)"
fi

# ── 8. A stopped container is skipped (not a post-smoke regression) ──────────
reset_fixtures
FIXTURE_ENABLED[lunardepth]=1
FIXTURE_STATE["lunarwing-lunardepth-acorn"]=false
rc=0
out="$(postsmoke_probe_workers acorn)" || rc=$?
if ((rc == 0)) && [[ "$out" == SKIPPED:lunarwing-lunardepth-acorn:* ]]; then
  pass "a stopped worker container is skipped, not counted as a regression"
else
  fail "a stopped worker container is skipped, not counted as a regression (rc=$rc, out: $out)"
fi

# ── 9. Whole-gate verdict: clean pass vs post-smoke regression ───────────────
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[opencode]=1
FIXTURE_STATE["lunarwing-opencode-acorn"]=true
rc=0
out="$(postsmoke_probe acorn)" || rc=$?
if ((rc == 0)) && [[ "$out" == *"post-smoke verdict: HEALTHY"* ]]; then
  pass "gate returns 0 and reports HEALTHY when every surface is healthy"
else
  fail "gate returns 0 and reports HEALTHY when every surface is healthy (rc=$rc, out: $out)"
fi

# The regression the item is about: gateway was healthy before the smokes and
# is wedged after them. The gate must fail the run.
reset_fixtures
GATEWAY_MODE=http-500
FIXTURE_ENABLED[opencode]=1
FIXTURE_STATE["lunarwing-opencode-acorn"]=true
rc=0
out="$(postsmoke_probe acorn)" || rc=$?
if ((rc == 1)) && [[ "$out" == *"post-smoke verdict: REGRESSED"* ]]; then
  pass "gate returns 1 and reports REGRESSED when the gateway degraded after the smokes"
else
  fail "gate returns 1 and reports REGRESSED when the gateway degraded after the smokes (rc=$rc, out: $out)"
fi

# A worker lane that degrades alone also fails the run.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[opencode]=1
FIXTURE_STATE["lunarwing-opencode-acorn"]=true
FIXTURE_EXEC_RC["lunarwing-opencode-acorn"]=28   # curl timeout inside the container
rc=0
out="$(postsmoke_probe acorn)" || rc=$?
if ((rc == 1)) && [[ "$out" == *"post-smoke verdict: REGRESSED"* ]] \
    && [[ "$out" == *UNHEALTHY:lunarwing-opencode-acorn* ]]; then
  pass "gate returns 1 when a worker lane alone degrades after the smokes"
else
  fail "gate returns 1 when a worker lane alone degrades after the smokes (rc=$rc, out: $out)"
fi

# ── 10. An inconclusive probe is exit 2, never a clean pass and never a
#        regression: the harness must be able to tell "could not run" apart
#        from "degraded under smoke traffic".
reset_fixtures
GATEWAY_MODE=healthy
tenant_exists_in_registry() { return 1; }
rc=0
out="$(postsmoke_probe acorn 2>&1)" || rc=$?
if ((rc == 2)) && [[ "$out" == *"could not run"* ]]; then
  pass "an unknown tenant returns exit 2 (inconclusive), not 0 or 1"
else
  fail "an unknown tenant returns exit 2 (inconclusive), not 0 or 1 (rc=$rc, out: $out)"
fi
tenant_exists_in_registry() { return 0; }

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
