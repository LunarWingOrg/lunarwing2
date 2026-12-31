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
# The real setup and selection helpers use fixture files. Runtime and gateway
# calls are stubbed; no host registry, container, tenant or network is needed.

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

# Rows 1-12 stub the whole setup surface, so they must not depend on the host's
# container runtime: the gate now resolves a runtime and checks that its
# executable exists before probing (WI#1328). Without these two stubs a dev box
# with neither docker nor podman would read as a setup failure and turn every
# control row red. Section 13 runs the real helpers in a child shell with its
# own PATH, so the gate itself is still exercised end to end.
postsmoke_resolve_runtime() { printf 'podman'; }
postsmoke_has_executable() { return 0; }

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

# ── 13. WI#1328: a missing prerequisite is exit 2 BEFORE any surface is probed.
#
#        Rows 1-12 drive the probe through stubs for `tenant_exists_in_registry`,
#        `ensure_container_runtime` and `require_cmd`. Those stubs are exactly
#        what hid the bug: the shipped `tenant_exists_in_registry` calls
#        `require_cmd jq`, whose `die` exits 1 (the REGRESSION code) before the
#        probe reports anything, and the shipped runtime detection `die`s inside
#        a command substitution, which only ends the substitution — so
#        `ensure_container_runtime` returned success with an EMPTY runtime and
#        the probe went on to inspect and print a verdict.
#
#        These rows run the shipped command (`main postsmoke-probe acorn`) with
#        the REAL setup helpers and nothing stubbed: the registry, the
#        saved-runtime file, health.env, the init marker and the OpenRC init.d
#        directory are all fixture paths, and the command PATH holds only the
#        tools the row needs. The container runtime and curl are recorders, so a
#        row can assert that NOTHING was probed.
#
#        Failure cases assert the command's own exit status, the prerequisite
#        line on stderr, zero gateway calls, zero container calls and no verdict.

# Tools the shipped code paths need; a row's PATH is this directory plus its own
# bin/, so "jq missing" really means jq is not reachable.
TOOLS_DIR="$fixture/tools"
mkdir -p "$TOOLS_DIR"
for _tool in awk cat chmod dirname find head mkdir mktemp mv nproc readlink rm sed stat tr wc; do
  [[ -x "/usr/bin/$_tool" ]] || { printf 'FAIL: /usr/bin/%s not found\n' "$_tool" >&2; exit 1; }
  ln -sf "/usr/bin/$_tool" "$TOOLS_DIR/$_tool"
done
[[ -x /usr/bin/bash ]] || { printf 'FAIL: /usr/bin/bash not found\n' >&2; exit 1; }

# The child: source the shipped root, apply the fixture paths the modules
# hardcode at source time, and dispatch. No helper is stubbed.
cat > "$fixture/real-gate.sh" <<'CHILD'
#!/usr/bin/env bash
# shellcheck source=/dev/null
source "$MT_ADMIN"
PORTS_REGISTRY="$REAL_PORTS_REGISTRY"
RUNTIME_STATE_FILE="$REAL_RUNTIME_STATE"
HEALTH_ENV_FILE="$REAL_HEALTH_ENV"
# The OpenRC proxy unit contract is a host-level write guard whose source-tree
# check wants root ownership no fixture can provide. Clearing the refusal keeps
# the dispatch preflight itself real (its unit scan still runs, over a fixture
# init.d that holds no proxy units).
MT_ADMIN_OPENRC_CONTRACT_REFUSAL=""
main postsmoke-probe "$@"
CHILD
chmod +x "$fixture/real-gate.sh"

# <case> <jq> <docker> <podman> <saved: name or ->
#          <override: name or -> <selected worker: yes|no> [init: systemd|openrc]
# Each tool is executable (yes), absent (no) or a regular file with mode 0644 (nonexec).
# Runs `main postsmoke-probe acorn` against the real helpers and sets REAL_RC,
# REAL_OUT, REAL_ERR, GATEWAY_CALLS, CONTAINER_CALLS.
run_real_setup() {
  local row_case="$1"
  local -A tools=([jq]="$2" [docker]="$3" [podman]="$4")
  local saved="$5" override="$6" selected="$7" init="${8:-systemd}"
  local root="$fixture/real/$row_case" bin registry tool rt
  bin="$root/bin"
  registry="$root/ports.json"
  rm -rf "$root"
  mkdir -p "$bin" "$root/init" "$root/state"
  : > "$root/gateway.log"
  : > "$root/container.log"
  # Only the row's own init marker exists, so the dispatch really takes that
  # init's preflight path.
  : > "$root/init/$init-marker"

  # Create the non-executable files separately; never chmod the real jq symlink.
  for tool in jq docker podman; do
    if [[ "${tools[$tool]}" == nonexec ]]; then
      : > "$bin/$tool"
      chmod 0644 "$bin/$tool"
    fi
  done
  if [[ "${tools[jq]}" == yes ]]; then ln -s /usr/bin/jq "$bin/jq"; fi
  # An executable runtime is a recorder that answers a running container: reaching it
  # at all means a surface was probed, which a setup failure must never do.
  for rt in docker podman; do
    [[ "${tools[$rt]}" == yes ]] || continue
    { printf '#!/bin/sh\nprintf "%s %%s\\n" "$*" >> "%s"\n' "$rt" "$root/container.log"
      printf 'case "$*" in *inspect*) printf "true\\n" ;; esac\nexit 0\n'
    } > "$bin/$rt"
    chmod +x "$bin/$rt"
  done
  # Gateway recorder answering healthy, so a probe that leaks through would
  # print HEALTHY rather than failing by accident.
  { printf '#!/bin/sh\nprintf "curl %%s\\n" "$*" >> "%s"\n' "$root/gateway.log"
    # `printf %s\n` with no argument prints the format literally; the %s is the
    # shim's own argument and \n is the separator before the -w status code.
    printf 'printf "%%s\\n200\\n" %s\n' "'{\"status\":\"healthy\"}'"
  } > "$bin/curl"
  chmod +x "$bin/curl"

  if [[ "$selected" == yes ]]; then
    printf '%s\n' '{"tenants":{"acorn":{"ports":{"gateway":20000},"workers":{"kimi":true}}}}' > "$registry"
  else
    printf '%s\n' '{"tenants":{"acorn":{"ports":{"gateway":20000},"workers":{"kimi":false}}}}' > "$registry"
  fi
  if [[ "$saved" != "-" ]]; then printf '%s\n' "$saved" > "$root/state/container-runtime"; fi

  local -a env_args=(
    "PATH=$bin:$TOOLS_DIR"
    "LUNARWING_MT_BUILD_JOBS=1"
    "REAL_PORTS_REGISTRY=$registry"
    "REAL_RUNTIME_STATE=$root/state/container-runtime"
    "REAL_HEALTH_ENV=$root/health.env"
    "LUNARWING_MT_SYSTEMD_MARKER=$root/init/systemd-marker"
    "LUNARWING_MT_OPENRC_MARKER=$root/init/openrc-marker"
    "LUNARWING_MT_OPENRC_INITD_DIR=$root/init"
    "LUNARWING_MT_ROOTLESS=false"
    "MT_ADMIN=$MT_ADMIN"
  )
  if [[ "$override" != "-" ]]; then env_args+=("LUNARWING_CONTAINER_RUNTIME=$override"); fi

  REAL_RC=0
  REAL_OUT="$(env -i "${env_args[@]}" /usr/bin/bash "$fixture/real-gate.sh" acorn 2>"$root/stderr")" || REAL_RC=$?
  REAL_ERR="$(<"$root/stderr")"
  GATEWAY_CALLS="$(wc -l < "$root/gateway.log" | tr -d '[:space:]')"
  CONTAINER_CALLS="$(wc -l < "$root/container.log" | tr -d '[:space:]')"
}

# A setup failure must name the missing prerequisite, exit 2 and probe nothing.
assert_setup_failure() {  # <label> <expected stderr substring> <row>
  local label="$1" needle="$2" row="$3" output="$REAL_OUT$REAL_ERR"
  if ((REAL_RC == 2 && GATEWAY_CALLS == 0 && CONTAINER_CALLS == 0)) \
      && [[ "$REAL_ERR" == *"$needle"* ]] \
      && [[ "$output" != *"post-smoke verdict"* && "$output" != *HEALTHY* && "$output" != *REGRESSED* ]]; then
    pass "$label ($row)"
  else
    fail "$label ($row; rc=$REAL_RC, gateway=$GATEWAY_CALLS, container=$CONTAINER_CALLS, out: $REAL_OUT, err: $REAL_ERR)"
  fi
}

# 13a. jq missing: the registry reader's require_cmd used to die with 1, which
#      reads as a post-smoke regression.
for init in systemd openrc; do
  for selected in no yes; do
    run_real_setup "jq-missing-$init-$selected" no no no - - "$selected" "$init"
    assert_setup_failure "missing jq is exit 2 before any probe" \
      "post-smoke probe could not run: jq is unavailable" "$init, worker selected: $selected"
  done
done

# 13b. Neither runtime present and nothing saved: detection fails inside the
#      command substitution, and the gate used to carry on with an empty
#      runtime — HEALTHY with no worker selected, REGRESSED with one.
for init in systemd openrc; do
  for selected in no yes; do
    run_real_setup "no-runtime-$init-$selected" yes no no - - "$selected" "$init"
    assert_setup_failure "no container runtime is exit 2 before any probe" \
      "no container runtime available" "$init, worker selected: $selected"
  done
done

# 13c. A saved or explicitly selected runtime whose executable is gone: the name
#      used to be trusted, so the probe inspected and returned 0 or 1. The
#      override rows seed the saved file with the same name so the choice needs
#      no persistence write outside the fixture.
for init in systemd openrc; do
  for selected in no yes; do
    run_real_setup "saved-missing-$init-$selected" yes no no docker - "$selected" "$init"
    assert_setup_failure "a saved runtime with no executable is exit 2 before any probe" \
      "container runtime 'docker' has no executable on PATH" "saved docker, $init, worker selected: $selected"
    run_real_setup "override-missing-$init-$selected" yes no no docker docker "$selected" "$init"
    assert_setup_failure "an explicitly selected runtime with no executable is exit 2 before any probe" \
      "container runtime 'docker' has no executable on PATH" "LUNARWING_CONTAINER_RUNTIME=docker, $init, worker selected: $selected"
  done
done

# 13d. Bash can resolve a mode-0644 file on PATH. Deny execute permission to
#      one prerequisite at a time, keeping the other usable. As in 13c, seed
#      the explicit choice to avoid any attempt to persist it on the host.
check_setup_permissions() {  # <runtime> <choice> <init> <selected>
  local rt="$1" choice="$2" init="$3" selected="$4" saved=- override=-
  local row="$choice-$rt-$init-$selected"
  local -A runtimes=([docker]=no [podman]=no)
  case "$choice" in
    saved) saved="$rt" ;;
    explicit) saved="$rt"; override="$rt" ;;
  esac

  runtimes[$rt]=yes
  run_real_setup "nonexec-jq-$row" nonexec "${runtimes[docker]}" "${runtimes[podman]}" \
    "$saved" "$override" "$selected" "$init"
  assert_setup_failure "non-executable jq is exit 2 before registry lookup" \
    "post-smoke probe could not run: jq is unavailable" "$row"

  runtimes[$rt]=nonexec
  run_real_setup "nonexec-runtime-$row" yes "${runtimes[docker]}" "${runtimes[podman]}" \
    "$saved" "$override" "$selected" "$init"
  assert_setup_failure "non-executable $rt is exit 2 before any probe" \
    "container runtime '$rt' has no executable on PATH" "$row"
}
for init in systemd openrc; do
  for selected in no yes; do
    for rt in docker podman; do
      for choice in auto saved explicit; do
        check_setup_permissions "$rt" "$choice" "$init" "$selected"
      done
    done
  done
done

# 13e. Controls: detection is untouched. A present podman with no docker still
#      auto-resolves, and a saved choice whose executable exists still probes the
#      selected lane, so the verdict is unchanged by this item.
run_real_setup "podman-present" yes no yes - - no systemd
if ((REAL_RC == 0)) && ((GATEWAY_CALLS == 1)) && ((CONTAINER_CALLS == 0)) \
    && [[ "$REAL_OUT" == *"post-smoke verdict: HEALTHY"* ]]; then
  pass "auto-detection still resolves a present podman and probes the gateway only"
else
  fail "auto-detection still resolves a present podman and probes the gateway only (rc=$REAL_RC, gateway=$GATEWAY_CALLS, container=$CONTAINER_CALLS, out: $REAL_OUT)"
fi

run_real_setup "saved-present" yes yes no docker - yes systemd
if ((REAL_RC == 0)) && ((GATEWAY_CALLS == 1)) && ((CONTAINER_CALLS == 2)) \
    && [[ "$REAL_OUT" == *"HEALTHY:lunarwing-kimi-acorn"* ]] \
    && [[ "$REAL_OUT" == *"post-smoke verdict: HEALTHY"* ]]; then
  pass "a saved runtime whose executable exists still probes the selected lane"
else
  fail "a saved runtime whose executable exists still probes the selected lane (rc=$REAL_RC, gateway=$GATEWAY_CALLS, container=$CONTAINER_CALLS, out: $REAL_OUT)"
fi

# 13f. The dispatch boundary is untouched: bad usage still exits 1, never 2.
run_real_setup "bad-usage" yes no yes - - no systemd
REAL_RC=0
REAL_OUT="$(env -i "PATH=$fixture/real/bad-usage/bin:$TOOLS_DIR" \
  "LUNARWING_MT_BUILD_JOBS=1" \
  "REAL_PORTS_REGISTRY=$fixture/real/bad-usage/ports.json" \
  "REAL_RUNTIME_STATE=$fixture/real/bad-usage/state/container-runtime" \
  "REAL_HEALTH_ENV=$fixture/real/bad-usage/health.env" \
  "LUNARWING_MT_SYSTEMD_MARKER=$fixture/real/bad-usage/init/systemd-marker" \
  "LUNARWING_MT_OPENRC_MARKER=$fixture/real/bad-usage/init/openrc-marker" \
  "LUNARWING_MT_OPENRC_INITD_DIR=$fixture/real/bad-usage/init" \
  "LUNARWING_MT_ROOTLESS=false" "MT_ADMIN=$MT_ADMIN" \
  /usr/bin/bash "$fixture/real-gate.sh" 2>&1)" || REAL_RC=$?
if ((REAL_RC == 1)) && [[ "$REAL_OUT" == *"usage: postsmoke-probe <name>"* ]]; then
  pass "bad usage still exits 1 at dispatch, never 2"
else
  fail "bad usage still exits 1 at dispatch, never 2 (rc=$REAL_RC, out: $REAL_OUT)"
fi

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
