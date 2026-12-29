#!/usr/bin/env bash
#
# test-worker-selection-unknown.sh — WI#1293 regression harness.
#
# `tenant_worker_enabled` had two implementations with divergent failure
# semantics. The canonical gate fails CLOSED with a three-state contract
# (0 selected / 1 unselected / 2 unknown); a verbatim copy in the standalone
# port-drift preflight collapsed unknown into "not selected", and three call
# sites skipped lanes on any non-zero status. A registry nobody could confirm
# therefore read as "nothing selected": the drift preflight reported a clean
# tenant, the worker-container refresh silently skipped the WI#796 image
# refresh, and `build-worker-candidates --enabled` built zero lanes — all green.
#
# Rows:
#   1. the canonical gate reads 0/1/2 for the shapes fe5ae1304 pinned
#   2. exactly one production definition of the gate exists (no verbatim copies)
#   3. drift preflight: unknown shapes report "cannot confirm", never "clean"
#   4. drift preflight: boolean true/false rows unchanged
#   5. refresh-worker-containers: rc=2 refuses the pass, touches no container
#   6. build-worker-candidates --enabled: a mixed lane set refuses the build
#   7. the direct upgrade path refuses before stop
#   8. worker-failure-log reports unknown, not "enabled: false"
#   9. build, refresh and direct upgrade consume each checked decision once
#  10. OpenRC pauses, cleanup and wrapper stop refusals use confirmed state
#
# shellcheck disable=SC2034  # fixture state is consumed by sourced helpers.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
GATE_LIB="$SCRIPTS_DIR/mt-admin-lib/00-worker-selection.sh"
PREFLIGHT="$SCRIPTS_DIR/lunarwing-port-drift-preflight.sh"
MT_ADMIN="$SCRIPTS_DIR/lunarwing-mt-admin.sh"

failures=0
total=0
pass() { total=$((total + 1)); printf 'PASS: %s\n' "$1"; }
fail() { total=$((total + 1)); printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

fixture="$(mktemp -d)"
trap 'command rm -rf "$fixture"' EXIT

# ── 1. the canonical gate keeps its three-state contract ─────────────────────
# shellcheck source=../mt-admin-lib/00-worker-selection.sh
gate_rc() { # <registry-file> <lane>
  local rc=0
  ( set -euo pipefail
    PORTS_REGISTRY="$1"
    # shellcheck source=/dev/null
    source "$GATE_LIB"
    tenant_worker_enabled drifty "$2" ) || rc=$?
  printf '%s' "$rc"
}

printf '{"tenants":{"drifty":{"workers":{"pebble":true,"kimi":false}}}}\n' >"$fixture/ok.json"
printf '{"tenants":{"drifty":{"workers":{"pebble":"true","kimi":true}}}}\n' >"$fixture/string.json"
printf '{"tenants":{"drifty":{"workers":{"pebble":null,"kimi":true}}}}\n' >"$fixture/null.json"
printf '{"tenants":[]}\n' >"$fixture/array.json"
printf '{"tenants":{"drifty":' >"$fixture/corrupt.json"
printf '{"tenants":{"drifty":{"workers":{"pebble":true}}}}\n{"tenants":{"drifty":{"workers":{"pebble":true}}}}\n' \
  >"$fixture/multidoc.json"

[[ "$(gate_rc "$fixture/ok.json" pebble)" == 0 ]] \
  && pass 'canonical gate: boolean true reads selected' \
  || fail 'canonical gate: boolean true did not read selected'
[[ "$(gate_rc "$fixture/ok.json" kimi)" == 1 ]] \
  && pass 'canonical gate: boolean false reads unselected' \
  || fail 'canonical gate: boolean false did not read unselected'
[[ "$(gate_rc "$fixture/ok.json" opencode)" == 1 ]] \
  && pass 'canonical gate: absent key reads unselected' \
  || fail 'canonical gate: absent key did not read unselected'
for shape in string null array corrupt multidoc; do
  if [[ "$(gate_rc "$fixture/$shape.json" pebble)" == 2 ]]; then
    pass "canonical gate: $shape registry reads unknown (rc=2)"
  else
    fail "canonical gate: $shape registry did NOT read unknown (got rc=$(gate_rc "$fixture/$shape.json" pebble))"
  fi
done

# An unknown lane must invalidate the entire result, including earlier choices.
# shellcheck source=../mt-admin-lib/00-worker-selection.sh
source "$GATE_LIB"
declare -A choices=()
reason=""
PORTS_REGISTRY="$fixture/ok.json"
if tenant_worker_selection drifty choices reason && [[ "${choices[pebble]}" == true &&
     "${choices[kimi]}" == false && "${choices[opencode]}" == false ]]; then
  pass 'confirmed choices include selected, unselected and absent flags'
else
  fail 'confirmed choices did not preserve the boolean flags'
fi
PORTS_REGISTRY="$fixture/string.json"
selection_rc=0
tenant_worker_selection drifty choices reason || selection_rc=$?
if [[ "$selection_rc" == 2 && "${#choices[@]}" == 0 && "$reason" == *pebble* && "$reason" != *kimi* ]]; then
  pass 'mixed lanes: only pebble is named and no partial choices are returned'
else
  fail 'mixed lanes: unknown pebble failed to invalidate the choices'
fi

# ── 2. one definition, reachable by every gating call site ───────────────────
copies="$(grep -rlE '^[[:space:]]*tenant_worker_enabled[[:space:]]*\(\)' \
  "$SCRIPTS_DIR" --include='*.sh' 2>/dev/null \
  | grep -v '/tests/' || true)"
if [[ "$copies" == "$GATE_LIB" ]]; then
  pass 'exactly one production definition of tenant_worker_enabled exists'
else
  fail "more than one production tenant_worker_enabled definition: $copies"
fi
# The preflight sources it directly; mt-admin reaches it through 00-common.sh,
# which every mt-admin-lib call site already has loaded.
for consumer in "$PREFLIGHT" "$SCRIPTS_DIR/mt-admin-lib/00-common.sh"; do
  if grep -q '00-worker-selection.sh' "$consumer"; then
    pass "$(basename "$consumer") sources the canonical gate module"
  else
    fail "$(basename "$consumer") does not source the canonical gate module"
  fi
done

# ── 3 + 4. drift preflight ───────────────────────────────────────────────────
preflight_run() { # <registry-file> -> prints output, sets PREFLIGHT_RC
  PREFLIGHT_RC=0
  LUNARWING_PORTS_REGISTRY="$1" \
  LUNARWING_TENANT_HOME_BASE="$fixture/home" \
  LUNARWING_MT_OPENRC_INITD_DIR="$fixture/init.d" \
    bash "$PREFLIGHT" >"$fixture/preflight.out" 2>&1 || PREFLIGHT_RC=$?
}

# A minimal registry: only the pg quadlet and one worker lane carry ports, so a
# clean run exercises the worker gate without unrelated drift.
write_preflight_registry() { # <workers-json>
  jq -nc --argjson workers "$1" '{
    tenants: { drifty: {
      workers: $workers,
      ports: { gateway: 10000, http: 10001, bridge: 10002, postgres: 10003 },
      extended_ports: { coord_admin: 20009, pebble_wss: 10008, pebble_health: 10009 }
    } }
  }' >"$fixture/preflight-registry.json"
}

mkdir -p "$fixture/home/drifty/lunarwing/env" "$fixture/init.d"
printf 'GATEWAY_PORT=10000\nHTTP_PORT=10001\nXMPP_BRIDGE_BIND=127.0.0.1:10002\n' \
  >"$fixture/home/drifty/lunarwing/env/lunarwing.env"
printf 'XMPP_BRIDGE_BIND=127.0.0.1:10002\n' \
  >"$fixture/home/drifty/lunarwing/env/xmpp-bridge.env"

write_preflight_registry '{"pebble":true}'
preflight_run "$fixture/preflight-registry.json"
if grep -q 'worker selection' "$fixture/preflight.out"; then
  fail 'preflight: a boolean-true selection was reported as unconfirmable'
else
  pass 'preflight: a boolean-true selection raises no worker-selection refusal'
fi

write_preflight_registry '{"pebble":false}'
preflight_run "$fixture/preflight-registry.json"
if grep -q 'worker selection' "$fixture/preflight.out"; then
  fail 'preflight: a boolean-false selection was reported as unconfirmable'
else
  pass 'preflight: a boolean-false selection is skipped, not refused'
fi

# Unknown shapes that still pass the preflight's top-level registry check must
# FAIL at the gate; the two shapes its own header already rejects must never
# read as a clean tenant.
for shape in string null multidoc; do
  case "$shape" in
    string)    write_preflight_registry '{"pebble":"true","kimi":true}' ;;
    null)      write_preflight_registry '{"pebble":null,"kimi":true}' ;;
    multidoc)  printf '{"tenants":{"drifty":{"workers":{"pebble":true},"ports":{"postgres":10003}}}}\n{"tenants":{"drifty":{"workers":{"pebble":true},"ports":{"postgres":10003}}}}\n' \
                 >"$fixture/preflight-registry.json" ;;
  esac
  preflight_run "$fixture/preflight-registry.json"
  if grep -q 'cannot confirm whether pebble is selected' "$fixture/preflight.out" \
     && [[ "$PREFLIGHT_RC" -ne 0 ]]; then
    pass "preflight: $shape registry reports 'cannot confirm' (exit $PREFLIGHT_RC)"
  else
    fail "preflight: $shape registry did NOT report 'cannot confirm' (exit $PREFLIGHT_RC): $(cat "$fixture/preflight.out")"
  fi
  # A confirmable neighbour must not launder the indeterminate lane. In the
  # single-document shapes kimi reads clean, so the pass must still fail on
  # pebble alone. A multi-document registry is refused whole: no lane in it can
  # be trusted, so kimi must read unknown too.
  if [[ "$shape" == multidoc ]]; then
    if grep -q 'cannot confirm whether kimi is selected' "$fixture/preflight.out"; then
      pass 'preflight: a multi-document registry reports every lane unconfirmable'
    else
      fail 'preflight: a multi-document registry trusted one lane of a refused registry'
    fi
  elif grep -q 'cannot confirm whether kimi is selected' "$fixture/preflight.out"; then
    fail "preflight: $shape registry misreported the confirmable kimi lane"
  else
    pass "preflight: $shape mixed lanes fail on pebble while kimi reads clean"
  fi
done

for shape in corrupt array; do
  cp "$fixture/$shape.json" "$fixture/preflight-registry.json"
  preflight_run "$fixture/preflight-registry.json"
  if [[ "$PREFLIGHT_RC" -eq 0 ]]; then
    fail "preflight: $shape registry reported a clean tenant (exit 0)"
  else
    pass "preflight: $shape registry does not report a clean tenant (exit $PREFLIGHT_RC)"
  fi
done

# ── 5-8. mt-admin call sites ─────────────────────────────────────────────────
# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"
INIT_SYSTEM=systemd
BUILD_LOCK="$fixture/build.lock"
TENANT_LIFECYCLE_LOCK_DIR="$fixture"
LUNARWING_MT_STOP_PHASE_FILE="$fixture/stop-phase"
LUNARWING_MT_STOP_ATTEMPT="fixture-attempt"

say() { printf '%s\n' "$*" >>"$fixture/say.log"; }
ensure_container_runtime() { :; }
ensure_init_system() { :; }
openrc_dispatch_preflight() { :; }
render_all_openrc_proxy_units() { :; }
_ensure_tenant_image() { printf 'distribute:%s\n' "$2" >>"$fixture/calls"; return 0; }
_ctr() { printf 'ctr:%s\n' "$*" >>"$fixture/calls"; return 0; }
_ctr_inspect() { printf 'inspect:%s\n' "$*" >>"$fixture/calls"; return 0; }
worker_image_ref() { printf 'lunarwing-worker-%s:latest\n' "$1"; }

# 5. refresh-worker-containers refuses the whole pass on rc=2.
: >"$fixture/calls"; : >"$fixture/say.log"
PORTS_REGISTRY="$fixture/string.json"
refresh_rc=0
upgrade_refresh_worker_containers drifty || refresh_rc=$?
if [[ "$refresh_rc" -eq 0 ]]; then
  fail 'refresh: an unconfirmable selection reported success'
elif [[ -s "$fixture/calls" ]]; then
  fail "refresh: an unconfirmable selection still touched containers: $(cat "$fixture/calls")"
elif ! grep -q 'REFUSED' "$fixture/say.log"; then
  fail 'refresh: the refusal was not named in the log'
else
  pass 'refresh: rc=2 refuses the pass with a named refusal and touches no container'
fi

: >"$fixture/calls"; : >"$fixture/say.log"
PORTS_REGISTRY="$fixture/ok.json"
refresh_rc=0
upgrade_refresh_worker_containers drifty || refresh_rc=$?
if [[ "$refresh_rc" -ne 0 ]]; then
  fail 'refresh: a fully confirmable selection was refused'
elif ! grep -q 'distribute:lunarwing-worker-pebble:latest' "$fixture/calls"; then
  fail 'refresh: a selected lane was not refreshed'
else
  pass 'refresh: a confirmable selection still refreshes the selected lanes'
fi

# 6. build-worker-candidates --enabled refuses before building anything.
require_root() { :; }
ports_registry_init() { :; }
with_tenant_upgrade_lock() { shift; "$@"; }
build_candidate_workers() { printf 'build:%s %s %s %s %s %s\n' "$1" "$2" "$3" "$4" "$5" "$8" >>"$fixture/calls"; }

: >"$fixture/calls"
PORTS_REGISTRY="$fixture/null.json"
cand_rc=0
( main build-worker-candidates drifty --enabled ) >"$fixture/cand.out" 2>&1 || cand_rc=$?
if [[ "$cand_rc" -eq 0 ]]; then
  fail 'candidates: --enabled reported success on an unconfirmable registry'
elif [[ -s "$fixture/calls" ]]; then
  fail "candidates: --enabled still built lanes: $(cat "$fixture/calls")"
elif ! grep -q 'cannot confirm' "$fixture/cand.out"; then
  fail "candidates: the refusal did not name the unconfirmable read: $(cat "$fixture/cand.out")"
else
  pass 'candidates: a mixed lane set refuses the build and builds nothing'
fi

: >"$fixture/calls"
PORTS_REGISTRY="$fixture/ok.json"
cand_rc=0
( main build-worker-candidates drifty --enabled --with-opencode ) >"$fixture/cand.out" 2>&1 || cand_rc=$?
if [[ "$cand_rc" -ne 0 ]] || ! grep -qx 'build:drifty false false false true false' "$fixture/calls"; then
  fail "candidates: a confirmable selection did not build (rc=$cand_rc): $(cat "$fixture/cand.out")"
else
  pass 'candidates: --enabled still uses the registry over individual flags'
fi
: >"$fixture/calls"
if ( main build-worker-candidates drifty --with-kimi --with-lunardepth ) &&
   grep -qx 'build:drifty false true false false true' "$fixture/calls"; then
  pass 'candidates: explicit flags work independently of --enabled'
else
  fail 'candidates: explicit worker flags did not reach the builder'
fi

# 7. the direct upgrade path refuses before stop.
: >"$fixture/events"
stop_tenant() { printf 'stop\n' >>"$fixture/events"; return 1; }
tenant_lw_root() { printf '%s/clone\n' "$fixture"; }
tenant_repo() { printf '%s/clone/ic\n' "$fixture"; }
mkdir -p "$fixture/clone/.git" "$fixture/clone/ic/migrations" "$fixture/clone/env"
printf 'LLM_BASE_URL=https://fixture.invalid/v1\n' >"$fixture/clone/env/lunarwing.env"
tenant_cat() { cat "$2"; }
_tenant_env_append() { cat >>"$2"; }
sudo() { [[ "${1:-}" == "-u" ]] || return 64; shift 2; "$@"; }
prepare_tenant_checkout() { :; }
_upgrade_checkout() { :; }
tenant_proxy_enabled() { return 1; }
tenant_darkirc_enabled() { return 1; }
backup_tenant_postgres() { :; }
opencode2_builder_supported() { printf 'opencode2\n' >>"$fixture/events"; }
lunardepth_preflight() { printf 'lunardepth\n' >>"$fixture/events"; }
_resolve_operator_upgrade_target() {
  OPERATOR_UPGRADE_TARGET_REF=refs/heads/moving
  OPERATOR_UPGRADE_TARGET_COMMIT=0000000000000000000000000000000000000000
}

git_stub() {
  case "$*" in
    *"cat-file -e"*) return 0 ;;
    *"cat-file -t"*) printf 'tree\n' ;;
    *"rev-parse --verify HEAD"*) printf '0000000000000000000000000000000000000000\n' ;;
    *"describe"*) printf 'fixture\n' ;;
    *"fetch"*) return 0 ;;
    *) return 0 ;;
  esac
}

PORTS_REGISTRY="$fixture/string.json"
upgrade_rc=0
(
  # The tenant git wrapper is a `sudo -u <name> git ...` array; answer it here.
  git() { git_stub "$@"; }
  upgrade_tenant_locked drifty moving '' false false
) >"$fixture/upgrade.out" 2>&1 || upgrade_rc=$?
if [[ "$upgrade_rc" -eq 0 ]]; then
  fail 'direct upgrade: an unconfirmable selection reported success'
elif [[ -s "$fixture/events" || -e "$BUILD_LOCK" ]]; then
  fail "direct upgrade: reached the build lock or stop on an unknown selection: $(cat "$fixture/events")"
elif ! grep -q 'cannot confirm' "$fixture/upgrade.out"; then
  fail "direct upgrade: the refusal was not named: $(cat "$fixture/upgrade.out")"
else
  pass 'direct upgrade: rc=2 refuses with a named refusal before stop'
fi

# 8. the failure-log header must not print "enabled: false" for rc=2.
: >"$fixture/say.log"
PORTS_REGISTRY="$fixture/string.json"
_worker_init_failure_evidence() { :; }
_ctr_inspect_probe() { return 1; }
worker_task_container_name() { printf 'lunarwing-%s-task-%s\n' "$1" "$2"; }
_worker_log_redact() { cat; }
_worker_log_display() { cat; }
worker_failure_log drifty pebble 1 >"$fixture/faillog.out" 2>&1 || true
if grep -q 'enabled: unknown' "$fixture/say.log"; then
  pass 'worker-failure-log: an unconfirmable selection prints unknown'
elif grep -q 'enabled: false' "$fixture/say.log"; then
  fail 'worker-failure-log: an unconfirmable selection still printed "enabled: false"'
else
  fail "worker-failure-log: no selection line at all: $(cat "$fixture/say.log")"
fi

: >"$fixture/say.log"
PORTS_REGISTRY="$fixture/ok.json"
worker_failure_log drifty pebble 1 >"$fixture/faillog.out" 2>&1 || true
grep -q 'enabled: true' "$fixture/say.log" \
  && pass 'worker-failure-log: a selected lane still prints enabled: true' \
  || fail "worker-failure-log: a selected lane did not print enabled: true: $(cat "$fixture/say.log")"

# ── 9. A successful precheck cannot justify an unchecked second query. ───────
# Keep the real gate, including the endpoint preflight. Log across subshells
# and fail just the second Pebble selection query, even emitting plausible data.
printf '{"tenants":{"drifty":{"workers":{"pebble":true,"opencode":true,"kimi":true,"opencode2":true,"lunardepth":true}}}}\n' >"$fixture/all.json"
single_read_pass() (
  PORTS_REGISTRY="$fixture/all.json"
  : >"$fixture/reads"
  : >"$fixture/calls"
  : >"$fixture/events"
  jq() {
    if [[ "${FUNCNAME[1]:-}" == tenant_worker_enabled && " $* " =~ ' --arg worker '([a-z0-9]+)' ' ]]; then
      printf '%s\n' "${BASH_REMATCH[1]}" >>"$fixture/reads"
      if [[ "${BASH_REMATCH[1]}" == pebble && "$(grep -cx pebble "$fixture/reads")" == 2 ]]; then
        printf 'false\n'
        return 2
      fi
    fi
    command jq "$@"
  }
  case "$1" in
    candidates) main build-worker-candidates drifty --enabled || exit 1 ;;
    refresh) upgrade_refresh_worker_containers drifty || exit 1 ;;
    direct)
      git() { git_stub "$@"; }
      printf 'LLM_BASE_URL=https://fixture.invalid/v1\n' >"$fixture/clone/env/lunarwing.env"
      # Intercept the stop so no post-promotion refresh is part of this pass.
      ( upgrade_tenant_locked drifty moving '' false false ) && exit 1
      [[ "$(<"$fixture/events")" == $'opencode2\nlunardepth\nstop' ]] || exit 1
      grep -q '^OPENCODE2_BASE_URL=' "$fixture/clone/env/lunarwing.env" || exit 1
      ;;
  esac
  if [[ "$1" == refresh ]]; then
    [[ "$(grep -c '^distribute:' "$fixture/calls")" == 5 ]] || exit 1
    grep -qx 'distribute:lunarwing-worker-pebble:latest' "$fixture/calls" || exit 1
  else
    grep -qx 'build:drifty true true true true true' "$fixture/calls" || exit 1
  fi
  [[ "$(LC_ALL=C sort "$fixture/reads")" == $'kimi\nlunardepth\nopencode\nopencode2\npebble' ]]
)

for INIT_SYSTEM in systemd openrc; do
  for operation in candidates refresh direct; do
    if single_read_pass "$operation" >"$fixture/pass.out" 2>&1; then
      pass "$INIT_SYSTEM $operation: each selected lane is read once and used"
    else
      fail "$INIT_SYSTEM $operation: reads=$(xargs <"$fixture/reads") calls=$(xargs <"$fixture/calls") events=$(xargs <"$fixture/events") $(<"$fixture/pass.out")"
    fi
  done
done

# ── 10. Unknown OpenRC intent cannot authorize a pause or any distribution. ──
PORTS_REGISTRY="$fixture/runtime.json"
for intent in null '"false"' false; do
  jq --argjson intent "$intent" '.tenants.drifty.worker_runtime.lunardepth.desired_running = $intent' \
    "$fixture/all.json" >"$PORTS_REGISTRY"
  : >"$fixture/calls"
  : >"$fixture/say.log"
  refresh_rc=0
  upgrade_refresh_worker_containers drifty || refresh_rc=$?
  if [[ "$intent" == false ]]; then
    if [[ "$refresh_rc" == 0 && "$(grep -c '^distribute:' "$fixture/calls")" == 4 ]] &&
       ! grep -q 'lunardepth' "$fixture/calls" && grep -q 'lunardepth worker is intentionally stopped' "$fixture/say.log"; then
      pass 'OpenRC refresh honors a confirmed pause'
    else
      fail 'OpenRC refresh ignored or refused a confirmed pause'
    fi
  elif [[ "$refresh_rc" != 0 && ! -s "$fixture/calls" ]] &&
       grep -q 'REFUSED: .*lunardepth' "$fixture/say.log" && ! grep -q 'intentionally stopped' "$fixture/say.log"; then
    pass "OpenRC refresh refuses an invalid last-lane intent ($intent) before distribution"
  else
    fail "OpenRC refresh accepted or acted on invalid intent ($intent)"
  fi
done

# A malformed pause must not be reported as intentional during startup, or
# allow the strict readiness check to report success. Keep other lanes usable.
jq '.tenants.drifty.worker_runtime.pebble.desired_running = null |
    .tenants.drifty.workers.kimi = true' "$fixture/ok.json" >"$PORTS_REGISTRY"
start_tenant_pebble() { printf 'pebble\n' >>"$fixture/events"; }
start_tenant_kimi() { printf 'kimi\n' >>"$fixture/events"; }
_worker_lane_start_age_secs() { return 1; }
_worker_lane_readiness() { printf '%s 10000 listening\n' "$2"; }
: >"$fixture/events"
: >"$fixture/say.log"
set +e
_start_tenant_workers drifty >"$fixture/start.out" 2>&1
start_rc=$?
set -e
if [[ "$start_rc" == 1 && "$(<"$fixture/events")" == kimi ]] &&
   grep -q 'cannot confirm.*pebble' "$fixture/start.out" && ! grep -q 'intentionally stopped' "$fixture/say.log"; then
  pass 'OpenRC startup reports unknown intent and continues with a confirmed worker'
else
  fail 'OpenRC startup misclassified unknown intent or skipped a confirmed worker'
fi
if check_tenant_worker_readiness drifty >"$fixture/ready.out" 2>&1 ||
   ! grep -q 'cannot confirm.*pebble' "$fixture/ready.out"; then
  fail 'OpenRC readiness did not flag unknown intent'
else
  pass 'OpenRC readiness reports unknown intent'
fi

require_safe_openrc_proxy_units() { :; }
_openrc_service() { :; }
_openrc_update() { :; }
tenant_weechat_enabled() { return 1; }
tenant_vision_local() { return 1; }
openrc_worker_stop_disable() { printf '%s\n' "$2" >>"$fixture/events"; }
for flag in null '"true"' true; do
  jq --argjson flag "$flag" '.tenants.drifty |= (.workers.pebble = $flag | .workers.kimi = false |
      .worker_runtime.opencode.desired_running = false)' "$fixture/all.json" >"$PORTS_REGISTRY"
  : >"$fixture/events"
  if start_tenant_openrc drifty && [[ "$(<"$fixture/events")" == $'opencode\nkimi' ]]; then
    pass "OpenRC startup leaves pebble ($flag) supervised and cleans only paused or unselected lanes"
  else
    fail "OpenRC startup with pebble=$flag disabled: $(xargs <"$fixture/events")"
  fi
done

# The wrapper uses a separate process after building candidates. Re-evaluate
# the registry here and record a refusal before any stop, including on rc=2.
ports_registry_init() { die 'registry initialization outside the stop-phase marker'; }
for INIT_SYSTEM in systemd openrc; do
  for lane in opencode2 lunardepth pebble corrupt; do
    if [[ "$lane" == corrupt ]]; then
      cp "$fixture/corrupt.json" "$PORTS_REGISTRY"
      expected_lane=pebble
    else
      jq --arg lane "$lane" '.tenants.drifty.workers[$lane] = null' "$fixture/all.json" >"$PORTS_REGISTRY"
      expected_lane="$lane"
    fi
    : >"$fixture/events"
    : >"$LUNARWING_MT_STOP_PHASE_FILE"
    stop_rc=0
    ( main stop-tenant-for-upgrade drifty ) >"$fixture/stop.out" 2>&1 || stop_rc=$?
    if [[ "$stop_rc" == 20 && "$(upgrade_last_stop_phase drifty)" == refused && ! -s "$fixture/events" ]] &&
       grep -q "cannot confirm.*$expected_lane" "$fixture/stop.out"; then
      pass "$INIT_SYSTEM wrapper stop: unknown $lane records refused and exits 20"
    else
      fail "$INIT_SYSTEM wrapper stop: $lane rc=$stop_rc phase=$(upgrade_last_stop_phase drifty) events=$(xargs <"$fixture/events")"
    fi
  done
done

printf '\nTests run: %d  Failures: %d\n' "$total" "$failures"
if [[ "$failures" -eq 0 ]]; then
  printf 'ALL TESTS PASSED\n'
  exit 0
fi
printf 'RESULT: %d test(s) failed\n' "$failures"
exit 1
