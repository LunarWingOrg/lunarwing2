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
declare -A FIXTURE_UNKNOWN=()
# WI#1316: the canonical gate is three-state (0 selected / 1 unselected /
# 2 unknown). A lane listed in FIXTURE_UNKNOWN reads as unconfirmable, exactly
# like a malformed or unreadable ports registry entry.
tenant_worker_enabled() {
  if [[ -n "${FIXTURE_UNKNOWN[$2]:-}" ]]; then return 2; fi
  [[ -n "${FIXTURE_ENABLED[$2]:-}" ]]
}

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
  FIXTURE_UNKNOWN=()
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

# ── 11. WI#1316: an unconfirmable worker selection must never read as a
#        clean pass. The gate is three-state; `tenant_worker_enabled ... ||
#        continue` used to collapse rc=2 into "skip this lane", so an unreadable
#        or malformed ports registry probed ZERO lanes and the command still
#        printed `post-smoke verdict: HEALTHY` and exited 0.
#
# Every row below asserts the FINAL command output and exit status, so the exit
# code is captured in THIS shell (a command substitution would lose it).
GATE_RC=0
gate_run() {  # <tenant> -> writes $fixture/gate.out, sets GATE_RC
  GATE_RC=0
  postsmoke_probe "$1" >"$fixture/gate.out" 2>&1 || GATE_RC=$?
}

# 11a. A malformed selection: every lane is unconfirmable. Zero worker probes,
#      an UNKNOWN line per lane, and an inconclusive exit — never a clean pass.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_UNKNOWN[pebble]=1
FIXTURE_UNKNOWN[opencode]=1
FIXTURE_UNKNOWN[opencode2]=1
FIXTURE_UNKNOWN[kimi]=1
FIXTURE_UNKNOWN[lunardepth]=1
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
gate_run acorn
out="$(cat "$fixture/gate.out")"
probed="$(wc -l < "$EXEC_LOG")"
if ((GATE_RC == 2)) && ((probed == 0)) \
    && [[ "$out" == *"post-smoke verdict: INCONCLUSIVE"* ]] \
    && [[ "$out" != *"post-smoke verdict: HEALTHY"* ]] \
    && [[ "$out" == *"UNKNOWN:lunarwing-pebble-acorn:lane pebble selection could not be confirmed"* ]] \
    && [[ "$out" == *"UNKNOWN:lunarwing-kimi-acorn:lane kimi selection could not be confirmed"* ]]; then
  pass "a malformed worker map probes no lane, names every unknown lane and exits 2"
else
  fail "a malformed worker map probes no lane, names every unknown lane and exits 2 (rc=$GATE_RC, probed=$probed, out: $out)"
fi

# 11b. A malformed worker map that still hides a healthy-looking tenant: the
#      gateway answers healthy, so the only signal is the worker coverage.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_UNKNOWN[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=true
gate_run acorn
out="$(cat "$fixture/gate.out")"
if ((GATE_RC == 2)) && [[ "$out" == *"post-smoke verdict: INCONCLUSIVE"* ]] \
    && [[ "$out" == *"1 lane(s) NOT probed"* ]]; then
  pass "a healthy gateway cannot launder an unconfirmed lane into a clean pass"
else
  fail "a healthy gateway cannot launder an unconfirmed lane into a clean pass (rc=$GATE_RC, out: $out)"
fi

# 11c. Mixed healthy/unknown: the confirmed selection is still probed (coverage
#      is not abandoned), the unknown lane is reported, and the verdict is
#      inconclusive rather than clean.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[pebble]=1
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
FIXTURE_EXEC_OUT["lunarwing-pebble-acorn"]='{"status":"ok"}'
FIXTURE_UNKNOWN[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=true
gate_run acorn
out="$(cat "$fixture/gate.out")"
log="$(cat "$EXEC_LOG")"
probed="$(wc -l < "$EXEC_LOG")"
if ((GATE_RC == 2)) && ((probed == 1)) \
    && [[ "$log" == *"lunarwing-pebble-acorn curl -sf"* ]] \
    && [[ "$out" == *"HEALTHY:lunarwing-pebble-acorn"* ]] \
    && [[ "$out" == *"UNKNOWN:lunarwing-kimi-acorn"* ]] \
    && [[ "$out" == *"post-smoke verdict: INCONCLUSIVE"* ]]; then
  pass "mixed healthy/unknown still probes the confirmed lane and exits 2"
else
  fail "mixed healthy/unknown still probes the confirmed lane and exits 2 (rc=$GATE_RC, probed=$probed, log: $log; out: $out)"
fi

# 11d. Degraded/unknown: a measured regression outranks inconclusive coverage,
#      so the run fails with 1 — and the verdict names the unprobed lanes too.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[pebble]=1
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
FIXTURE_EXEC_RC["lunarwing-pebble-acorn"]=7   # curl exit 7: connection refused
FIXTURE_UNKNOWN[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=true
gate_run acorn
out="$(cat "$fixture/gate.out")"
if ((GATE_RC == 1)) && [[ "$out" == *"post-smoke verdict: REGRESSED"* ]] \
    && [[ "$out" == *"UNHEALTHY:lunarwing-pebble-acorn"* ]] \
    && [[ "$out" == *"UNKNOWN:lunarwing-kimi-acorn"* ]] \
    && [[ "$out" == *"1 lane(s) NOT probed"* ]]; then
  pass "degraded/unknown returns 1 and names the unprobed lane"
else
  fail "degraded/unknown returns 1 and names the unprobed lane (rc=$GATE_RC, out: $out)"
fi

# 11e. Controls: valid boolean on/off selections are untouched. A confirmed
#      unselected lane must still skip silently (no UNKNOWN noise, no probe)
#      and an all-confirmed tenant must still exit 0.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[pebble]=1
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
FIXTURE_EXEC_OUT["lunarwing-pebble-acorn"]='{"status":"ok"}'
gate_run acorn
out="$(cat "$fixture/gate.out")"
probed="$(wc -l < "$EXEC_LOG")"
if ((GATE_RC == 0)) && ((probed == 1)) \
    && [[ "$out" == *"post-smoke verdict: HEALTHY"* ]] \
    && [[ "$out" != *"UNKNOWN:"* ]]; then
  pass "a confirmed on/off selection still exits 0 with no unknown-lane noise"
else
  fail "a confirmed on/off selection still exits 0 with no unknown-lane noise (rc=$GATE_RC, probed=$probed, out: $out)"
fi

# 11f. An unknown lane must NOT be probed: an unconfirmable selection means the
#      probe has no business touching that container.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_UNKNOWN[opencode]=1
FIXTURE_STATE["lunarwing-opencode-acorn"]=true
gate_run acorn
out="$(cat "$fixture/gate.out")"
log="$(cat "$EXEC_LOG")"
if ((GATE_RC == 2)) && [[ "$log" != *"lunarwing-opencode-acorn"* ]] \
    && [[ "$out" == *"UNKNOWN:lunarwing-opencode-acorn"* ]]; then
  pass "an unknown lane is reported, never probed"
else
  fail "an unknown lane is reported, never probed (rc=$GATE_RC, log: $log; out: $out)"
fi

# 11g. The absent/stopped policy is preserved for a CONFIRMED selection.
reset_fixtures
GATEWAY_MODE=healthy
FIXTURE_ENABLED[kimi]=1
FIXTURE_STATE["lunarwing-kimi-acorn"]=absent
FIXTURE_ENABLED[lunardepth]=1
FIXTURE_STATE["lunarwing-lunardepth-acorn"]=false
gate_run acorn
out="$(cat "$fixture/gate.out")"
if ((GATE_RC == 0)) && [[ "$out" == *"SKIPPED:lunarwing-kimi-acorn:lane kimi container is not present"* ]] \
    && [[ "$out" == *"SKIPPED:lunarwing-lunardepth-acorn:lane lunardepth container is not running"* ]] \
    && [[ "$out" == *"post-smoke verdict: HEALTHY"* ]]; then
  pass "absent and stopped containers of confirmed lanes are still skipped"
else
  fail "absent and stopped containers of confirmed lanes are still skipped (rc=$GATE_RC, out: $out)"
fi

# ── 12. The REAL canonical gate (mt-admin-lib/00-worker-selection.sh) against
#        the registry shapes the item reproduced. Rows 1-11 drive a three-state
#        stub; these drive the shipped gate over real registry documents, so the
#        contract is asserted at the command boundary rather than through a
#        harness that could drift from production.
#
#        `tenant_exists_in_registry` stays stubbed on purpose: a corrupt or
#        array-shaped registry would otherwise exit 2 as a SETUP failure and
#        never reach the coverage logic under test.
#
#        SCRIPT_DIR is re-assigned by the sourced mt-admin root, so the module
#        path is derived from MT_ADMIN instead.
MT_ADMIN_LIB_DIR="$(cd -- "$(dirname -- "$MT_ADMIN")" && pwd)/mt-admin-lib"
# shellcheck source=../mt-admin-lib/00-worker-selection.sh
source "$MT_ADMIN_LIB_DIR/00-worker-selection.sh"

write_registry() {  # <fixture-name> <json body> -> prints the path
  printf '%s\n' "$2" >"$fixture/$1.json"
  printf '%s' "$fixture/$1.json"
}

real_gate_run() {  # <registry-path> -> writes $fixture/gate.out, sets GATE_RC
  PORTS_REGISTRY="$1"
  reset_fixtures
  FIXTURE_STATE["lunarwing-pebble-acorn"]=true
  FIXTURE_EXEC_OUT["lunarwing-pebble-acorn"]='{"status":"ok"}'
  GATEWAY_MODE=healthy
  GATE_RC=0
  postsmoke_probe acorn >"$fixture/gate.out" 2>&1 || GATE_RC=$?
}

# 12a. Control: a boolean selection probes only the selected lane and exits 0.
real_gate_run "$(write_registry ok '{"tenants":{"acorn":{"workers":{"pebble":true}}}}')"
out="$(cat "$fixture/gate.out")"
probed="$(wc -l < "$EXEC_LOG")"
if ((GATE_RC == 0)) && ((probed == 1)) \
    && [[ "$out" == *"post-smoke verdict: HEALTHY"* ]] \
    && [[ "$out" != *"UNKNOWN:"* ]]; then
  pass "real gate: a boolean selection probes the selected lane and exits 0"
else
  fail "real gate: a boolean selection probes the selected lane and exits 0 (rc=$GATE_RC, probed=$probed, out: $out)"
fi

# 12b. The reproduction from the item: a string where a boolean belongs. The
#      confirmed neighbour is still probed, the malformed lane is not, and the
#      verdict is inconclusive — never HEALTHY / 0.
real_gate_run "$(write_registry string '{"tenants":{"acorn":{"workers":{"kimi":"true","pebble":true}}}}')"
out="$(cat "$fixture/gate.out")"
probed="$(wc -l < "$EXEC_LOG")"
if ((GATE_RC == 2)) && ((probed == 1)) \
    && [[ "$out" == *"UNKNOWN:lunarwing-kimi-acorn:lane kimi selection could not be confirmed"* ]] \
    && [[ "$out" == *"HEALTHY:lunarwing-pebble-acorn"* ]] \
    && [[ "$out" == *"post-smoke verdict: INCONCLUSIVE"* ]]; then
  pass "real gate: a string worker flag probes only the confirmed lane and exits 2"
else
  fail "real gate: a string worker flag probes only the confirmed lane and exits 2 (rc=$GATE_RC, probed=$probed, out: $out)"
fi

# 12c. The remaining unconfirmable registry shapes: no lane is probed at all and
#      none of them may read as a clean pass.
for shape in \
  "null:{\"tenants\":{\"acorn\":{\"workers\":{\"pebble\":null}}}}" \
  "array:{\"tenants\":[]}" \
  "corrupt:{\"tenants\":{\"acorn\":"; do
  label="${shape%%:*}"
  body="${shape#*:}"
  real_gate_run "$(write_registry "$label" "$body")"
  out="$(cat "$fixture/gate.out")"
  probed="$(wc -l < "$EXEC_LOG")"
  if ((GATE_RC == 2)) && ((probed == 0)) \
      && [[ "$out" == *"post-smoke verdict: INCONCLUSIVE"* ]] \
      && [[ "$out" != *"post-smoke verdict: HEALTHY"* ]]; then
    pass "real gate: a $label registry probes no lane and exits 2"
  else
    fail "real gate: a $label registry probes no lane and exits 2 (rc=$GATE_RC, probed=$probed, out: $out)"
  fi
done

# 12d. Degraded plus unknown through the real gate: the measured regression
#      still outranks the inconclusive coverage.
PORTS_REGISTRY="$(write_registry string '{"tenants":{"acorn":{"workers":{"kimi":"true","pebble":true}}}}')"
reset_fixtures
FIXTURE_STATE["lunarwing-pebble-acorn"]=true
FIXTURE_EXEC_RC["lunarwing-pebble-acorn"]=7
GATEWAY_MODE=healthy
GATE_RC=0
postsmoke_probe acorn >"$fixture/gate.out" 2>&1 || GATE_RC=$?
out="$(cat "$fixture/gate.out")"
if ((GATE_RC == 1)) && [[ "$out" == *"post-smoke verdict: REGRESSED"* ]] \
    && [[ "$out" == *"UNHEALTHY:lunarwing-pebble-acorn"* ]] \
    && [[ "$out" == *"1 lane(s) NOT probed"* ]]; then
  pass "real gate: a degraded lane plus an unconfirmed lane exits 1"
else
  fail "real gate: a degraded lane plus an unconfirmed lane exits 1 (rc=$GATE_RC, out: $out)"
fi

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
