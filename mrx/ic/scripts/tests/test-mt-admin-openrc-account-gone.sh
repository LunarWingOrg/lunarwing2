#!/usr/bin/env bash
# Regression tests for work item #1146: WI#1142 contained the systemd sidecar
# renderers only, so three `&&`-chained `_ctr_inspect` predicates survived. A
# rootless tenant with no OS account makes `_ctr` die on `id -u`, and `die` is
# a bare `exit 1`: it ends the process instead of returning to the `if`
# condition that called it.
#
#   - render_vision_openrc_assets / render_voice_openrc_assets: `render-units`
#     died mid-render on the init system whose repair needs no tenant account.
#   - stop_tenant_vision: the account-gone guard sat BELOW the dying call, and
#     ports_migrate_v19 records vision.mode=disabled for exactly that tenant, so
#     the migration's own output short-circuited into the dying inspect and
#     `remove-tenant` died on its first lane.
#
# Every case asserts that the caller is REACHED: a sentinel written after the
# condition is the only way to tell "returned non-zero" from "exited 1".
#
# Sources the real mt-admin library modules and runs entirely against fixtures
# in a mktemp dir: no host registry, no host account, no container runtime and
# no real OpenRC tree is touched.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LIB_DIR="$SCRIPT_DIR/../mt-admin-lib"

# The composition root defines a few constants the modules read while being
# sourced (02-containers.sh expands $REPO_ROOT in a top-level assignment), and
# the test runs under `set -u` so an unset one would abort the whole harness
# before any case ran. Only the values sourced code touches are needed here.
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin library modules.
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
# 08-units-openrc.sh loads its proxy unit contract at source time and expands
# `${HEALTH_SRC_DIR:?}`; the loader's safety guard also reads HEALTH_LIB_DIR.
# Point both where the composition root does. Nothing under test reads the
# contract itself, only the sourcing has to resolve.
# shellcheck disable=SC2034  # Read while sourcing 08-units-openrc.sh.
HEALTH_SRC_DIR="$REPO_ROOT/ic-infrastructure-health-check"
# shellcheck disable=SC2034  # Read by the contract loader's safety guard.
HEALTH_LIB_DIR="/usr/local/lib/lunarwing-health"

for lib in 00-common 01-detect 02-containers 03-ports-registry 05-tenant-build 08-units-openrc; do
  # shellcheck source=/dev/null
  source "$LIB_DIR/$lib.sh"
done

ROOT="$(mktemp -d)"
trap 'command rm -rf "$ROOT"' EXIT
failures=0

fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
pass() { printf 'PASS: %s\n' "$1"; }
assert_eq() {  # <label> <actual> <expected>
  if [[ "$2" == "$3" ]]; then pass "$1"; else fail "$1 (expected [$3], got [$2])"; fi
}

# ── Fixture: one account-less tenant ────────────────────────────────────────

# The host's own account database is replaced by a fixture whose tenant is
# absent, so nothing here depends on which accounts the dev box has.
TENANT_PASSWD_FILE="$ROOT/passwd"
printf 'root:x:0:0:root:/root:/bin/bash\n' >"$TENANT_PASSWD_FILE"
id() {
  if [[ "${1:-}" == "-u" ]]; then
    [[ "${2:-}" != ghosttenant ]] || return 1
  fi
  builtin command id "$@"
}
# glibc's getent exits 2 when getpwnam finds nothing, which is how
# `tenant_account_state` tells "account gone" (2) from "cannot tell" (1).
getent() { return 2; }

OPENRC_INITD_DIR="$ROOT/init.d"
command mkdir -p "$OPENRC_INITD_DIR"
OPENRC_CONFD_DIR="$ROOT/conf.d"
command mkdir -p "$OPENRC_CONFD_DIR"
TENANT_IDENTITY_DIR="$ROOT/identity"
command mkdir -p "$TENANT_IDENTITY_DIR"
CONTAINER_HASH_DIR="$ROOT/hashes"
command mkdir -p "$CONTAINER_HASH_DIR"

# Rootless podman is the documented default and the only shape that resolves a
# tenant uid inside `_ctr`; the stub runtime never reaches a real store.
# shellcheck disable=SC2034  # Read by the sourced `_ctr` under test.
ensure_container_runtime() { CONTAINER_RT="$PROBE_RT"; MT_ROOTLESS="$PROBE_ROOTLESS"; }
PROBE_RT=podman
PROBE_ROOTLESS=true
detect_container_runtime() { printf 'podman'; }
podman() { return 0; }
sudo() { shift; "$@"; }

PORTS_REGISTRY="$ROOT/ports.json"
# Lock state is a composition-root constant; without it `set -u` would abort
# the harness inside `acquire_ports_lock` before any case ran.
# shellcheck disable=SC2034  # Read by the sourced lock helpers.
PORTS_LOCK_HELD=false
# shellcheck disable=SC2034  # Read by the sourced OpenRC unit helpers.
INIT_SYSTEM=openrc
tenant_home() { printf '%s/home/%s' "$ROOT" "$1"; }

# Sidecar mode comes from the registry, so the fixture writes the registry
# instead of stubbing the predicate: `tenant_vision_disabled` must be the real
# one, because the v19 migration's choice of mode is the input under test.
write_registry() {  # <vision mode> <voice enabled>
  cat >"$PORTS_REGISTRY" <<JSON
{
  "version": 19,
  "tenants": {
    "ghosttenant": {
      "vision": {"mode": "$1"},
      "enable_voice": $2,
      "extended_ports": {"vision_service": 20105, "vision_health": 20106}
    }
  }
}
JSON
}

# Each case runs in its own subshell so a `die` inside the function under test
# ends only that case: the harness survives and reports the exit status. The
# REACHED sentinel is the only way to tell "returned non-zero" from "exited 1".
run_case() {  # <label> <expected rc> <expected sentinel> <function> [args...]
  local label="$1" want_rc="$2" want_reached="$3" fn="$4"
  shift 4
  local out rc
  out="$(
    "$fn" "$@" >/dev/null 2>&1
    printf 'REACHED'
  )" || rc=$?
  rc="${rc:-0}"
  assert_eq "$label: exit status" "$rc" "$want_rc"
  assert_eq "$label: caller reached after the condition" "$out" "$want_reached"
}

# ── Control: the predicate still answers "nothing to render" ────────────────

# A disabled sidecar is not a managed one, so the vision renderer drops any
# units a previous local configuration left behind and returns. No runtime is
# asked at all, which is why this case is the control for the two below.
write_registry disabled false
run_case "render_vision_openrc_assets: disabled mode returns" 0 "REACHED" \
  render_vision_openrc_assets ghosttenant

# ── The defect: a local sidecar with no units and no account ────────────────

# `[[ ! -e ... ]]` holds (no unit files), so the condition reaches the inspect.
# Before WI#1146 that inspect was a direct `_ctr_inspect`: `_ctr` died on
# `id -u` and the bare `exit 1` ended the process, so `render-units` died
# mid-render. The probe must answer "no container" and return 0.
write_registry local true
run_case "render_vision_openrc_assets: account gone returns instead of exiting" 0 "REACHED" \
  render_vision_openrc_assets ghosttenant

run_case "render_voice_openrc_assets: account gone returns instead of exiting" 0 "REACHED" \
  render_voice_openrc_assets ghosttenant

# ── stop_tenant_vision: the first lane of remove-tenant's stop loop ─────────

# v19 records vision.mode=disabled for the account-gone tenant, so the disabled
# check short-circuits straight into the inspect. Before WI#1146 the
# account-gone guard sat BELOW that inspect and was never reached, and `_ctr`
# died on `id -u` first.
#
# The idle proof itself (recorded uid, /proc visibility, cgroup trees, subuid
# ranges) is host state and is covered by the WI#1142 tests, so it is stubbed
# here. What this case pins is the ORDER: the guard must run before the first
# runtime call. Every `id -u ghosttenant` is recorded in the trace, so a
# runtime call ahead of the guard is visible even though it dies.
TRACE="$ROOT/trace"
command : >"$TRACE"
# shellcheck disable=SC2317  # Reached only through the function under test.
_tenant_stop_skips_missing_account() { printf 'GUARD\n' >>"$TRACE"; return 0; }
id() {
  if [[ "${1:-}" == "-u" && "${2:-}" == ghosttenant ]]; then
    printf 'RUNTIME\n' >>"$TRACE"
    return 1
  fi
  builtin command id "$@"
}

write_registry disabled false
run_case "stop_tenant_vision: account gone skips the lane" 0 "REACHED" \
  stop_tenant_vision ghosttenant
assert_eq "stop_tenant_vision: the guard runs before the first runtime call" \
  "$(tr '\n' ',' <"$TRACE")" "GUARD,"

# Control: a local sidecar with no account reaches the same guard, so the lane
# must return there too instead of dying on an inspect of an unreachable store.
command : >"$TRACE"
write_registry local false
run_case "stop_tenant_vision: local mode with the account gone skips" 0 "REACHED" \
  stop_tenant_vision ghosttenant
assert_eq "stop_tenant_vision: local mode asks no runtime before the guard" \
  "$(tr '\n' ',' <"$TRACE")" "GUARD,"

# Control: a tenant the guard does not cover must still take the normal path,
# and the predicate it reaches must return rather than end the process. This is
# the exact shape the v19 migration creates (vision.mode=disabled) with the
# account still present: before WI#1146 the disabled check's direct inspect
# ended the process here; the probe answers "no container" and the lane says
# there is nothing to stop.
command : >"$TRACE"
_tenant_stop_skips_missing_account() { printf 'GUARD\n' >>"$TRACE"; return 1; }
write_registry disabled false
run_case "stop_tenant_vision: a covered-account disabled tenant returns" 0 "REACHED" \
  stop_tenant_vision ghosttenant
assert_eq "stop_tenant_vision: the disabled check asks the runtime after the guard" \
  "$(tr '\n' ',' <"$TRACE")" "GUARD,RUNTIME,"

# Restore the real guard for the remaining cases.
unset -f _tenant_stop_skips_missing_account
# shellcheck source=/dev/null
source "$LIB_DIR/02-containers.sh"

# ── Negative control: a failing inspect is not an abort ─────────────────────

# A rootful runtime never resolves a uid, so the probe reaches the runtime
# itself. The inspect fails and the caller still continues, which is what
# proves the abort above was `die`'s exit and not the inspect failure.
printf '#!/bin/sh\nexit 1\n' >"$ROOT/failing-runtime"
chmod 0755 "$ROOT/failing-runtime"
PROBE_RT="$ROOT/failing-runtime"
PROBE_ROOTLESS=false
write_registry local true
out="$(
  render_vision_openrc_assets ghosttenant >/dev/null 2>&1
  printf 'REACHED'
)" || rc=$?
assert_eq "a failing inspect does not end the caller" "${out}" "REACHED"
PROBE_RT=podman
PROBE_ROOTLESS=true

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all WI#1146 account-less tenant tests passed\n'
