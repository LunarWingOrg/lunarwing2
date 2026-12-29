#!/usr/bin/env bash
# WI#1034: the bridge and task Quadlets are one atomic pair. A failed task
# render must never leave the bridge committed (the bridge unit Requires= the
# task unit and fails instantly without it), and a stale bridge-without-task
# pair must be repairable without going through the lane starter.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"
# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
failures=0

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

tenant_env_dir() { printf '%s/env\n' "$fixture"; }
tenant_state_dir() { printf '%s/state\n' "$fixture"; }
tenant_lw_root() { printf '%s/home/lunarwing\n' "$fixture"; }
tenant_home() { printf '%s/home\n' "$fixture"; }
tenant_quadlet_dir() { printf '%s/quadlets\n' "$fixture"; }
tenant_run_dir() { printf '%s/run\n' "$fixture"; }
# shellcheck disable=SC2034  # read by the sourced _hash_dir
CONTAINER_HASH_DIR="$fixture/container-hashes"
tenant_exists_in_registry() { return 0; }
ports_get() {
  case "$2" in
    opencode_wss) printf '11001\n' ;;
    opencode_health) printf '11002\n' ;;
    pebble_wss) printf '14001\n' ;;
    pebble_health) printf '14002\n' ;;
  esac
}
say() { :; }
_ctr() { return 1; }
chown() { :; }
sudo() {
  [[ "${1:-}" == -u && "${2:-}" == root ]] || return 1
  shift 2
  "$@"
}
ensure_container_runtime() {
  # shellcheck disable=SC2034  # read by the sourced lane helpers
  CONTAINER_RT=podman
}
ensure_init_system() {
  # shellcheck disable=SC2034  # read by the sourced lane helpers
  INIT_SYSTEM=systemd
}
_systemctl_user() {
  printf '%s\n' "$*" >>"$fixture/systemctl-calls"
  # is-active: report the bridge as inactive unless the test says otherwise.
  [[ "${2:-}" != "is-active" || "${bridge_active:-false}" == "true" ]]
}

mkdir -p "$fixture/env" "$fixture/state" "$fixture/home/lunarwing" \
  "$fixture/quadlets" "$fixture/run" "$fixture/egress"
chmod 700 "$fixture/env"
chmod 600 "$fixture/systemctl-calls" 2>/dev/null || :

# WI#424 control 1: render_worker_quadlet requires prepared egress state.
# shellcheck disable=SC2034  # read by the sourced egress helpers
WORKER_EGRESS_DIR="$fixture/egress"
printf 'SUBNET=10.89.10.0/24\n' >"$WORKER_EGRESS_DIR/root.conf"
: >"$WORKER_EGRESS_DIR/root.hosts"

cat >"$fixture/env/lunarwing.env" <<'EOF'
LLM_API_KEY=test-key
OPENCODE_MODEL=test-model
OPENCODE_BASE_URL=https://example.invalid/v1
EOF
chmod 600 "$fixture/env/lunarwing.env"

bridge="$fixture/quadlets/lunarwing-opencode-root.container"
task="$fixture/quadlets/lunarwing-opencode-task-root.container"

# ── Happy path: both files are committed ────────────────────────────────────
# shellcheck disable=SC2034  # read by the sourced lane helpers
MT_ROOTLESS=true
render_worker_quadlet root opencode 8443
if [[ -f "$bridge" && -f "$task" ]]; then
  pass 'render commits both the bridge and task Quadlets'
else
  fail 'render did not commit the Quadlet pair'
fi

# ── Ordering: the task file is committed before the bridge file ─────────────
rm -f "$bridge" "$task"
record="$fixture/write-order"
: >"$record"
saved_writer="$(declare -f write_tenant_file_atomic)"
eval "${saved_writer/write_tenant_file_atomic/real_write_tenant_file_atomic}"
write_tenant_file_atomic() {
  printf '%s\n' "${2##*/}" >>"$record"
  real_write_tenant_file_atomic "$@"
}
render_worker_quadlet root opencode 8443
unset -f write_tenant_file_atomic real_write_tenant_file_atomic
eval "$saved_writer"
if [[ "$(sed -n '1p' "$record")" == "lunarwing-opencode-task-root.container" \
    && "$(sed -n '2p' "$record")" == "lunarwing-opencode-root.container" ]]; then
  pass 'task Quadlet is committed before the bridge Quadlet'
else
  fail "Quadlet commit order wrong: $(paste -sd, - <"$record")"
fi

# ── A failed task render leaves no bridge behind ────────────────────────────
rm -f "$bridge" "$task"
mapping_calls="$fixture/mapping-calls"
: >"$mapping_calls"
worker_egress_host_mappings() {
  local count
  count="$(wc -l <"$mapping_calls")"
  printf 'x\n' >>"$mapping_calls"
  # First call renders the bridge body; the second (task body) refuses.
  [[ "$count" -eq 0 ]] || return 1
  return 0
}
if ( render_worker_quadlet root opencode 8443 ) >/dev/null 2>&1; then
  fail 'task body failure did not propagate'
else
  pass 'task body failure propagates out of render_worker_quadlet'
fi
if [[ ! -e "$bridge" && ! -e "$task" ]]; then
  pass 'failed task render left neither Quadlet committed'
else
  fail 'failed task render left a partial Quadlet pair on disk'
fi
unset -f worker_egress_host_mappings

# ── A refused task write leaves no bridge behind ────────────────────────────
rm -f "$bridge" "$task"
write_tenant_file_atomic() {
  [[ "$2" != *-task-* ]] || return 1
  local target="$2"
  cat >"$target"
  chmod "${3:-600}" "$target"
}
if ( render_worker_quadlet root opencode 8443 ) >/dev/null 2>&1; then
  fail 'refused task write did not fail the render'
else
  pass 'refused task write fails the render'
fi
if [[ ! -e "$bridge" ]]; then
  pass 'refused task write left no bridge Quadlet'
else
  fail 'refused task write committed the bridge Quadlet'
fi
unset -f write_tenant_file_atomic

# ── Repair: orphan bridges are removed, complete pairs are kept ─────────────
rm -f "$fixture/quadlets"/*.container
: >"$fixture/systemctl-calls"
# shellcheck disable=SC2034  # read by the sourced repair guard
INIT_SYSTEM=systemd
printf 'orphan\n' >"$fixture/quadlets/lunarwing-kimi-root.container"
printf 'pair\n' >"$bridge"
printf 'pair\n' >"$task"
repair_orphan_worker_bridge_quadlets root
if [[ ! -e "$fixture/quadlets/lunarwing-kimi-root.container" && -f "$bridge" && -f "$task" ]]; then
  pass 'repair removes only the bridge whose task Quadlet is absent'
else
  fail 'repair removed or kept the wrong Quadlets'
fi
if grep -Fq 'daemon-reload' "$fixture/systemctl-calls"; then
  pass 'repair daemon-reloads after removing an orphan bridge'
else
  fail 'repair did not reload the user manager'
fi

# ── Repair never unlinks an actively running bridge ─────────────────────────
rm -f "$fixture/quadlets"/*.container
INIT_SYSTEM=systemd
bridge_active=true
printf 'orphan\n' >"$fixture/quadlets/lunarwing-kimi-root.container"
repair_orphan_worker_bridge_quadlets root
if [[ -f "$fixture/quadlets/lunarwing-kimi-root.container" ]]; then
  pass 'repair leaves a running bridge Quadlet in place'
else
  fail 'repair unlinked a running bridge Quadlet'
fi
bridge_active=false
rm -f "$fixture/quadlets"/*.container

# ── Repair is a no-op off systemd ───────────────────────────────────────────
rm -f "$fixture/quadlets"/*.container
printf 'orphan\n' >"$bridge"
# shellcheck disable=SC2034  # read by the sourced repair guard
INIT_SYSTEM=openrc
repair_orphan_worker_bridge_quadlets root
if [[ -f "$bridge" ]]; then
  pass 'repair leaves Quadlets alone when the host is not systemd'
else
  fail 'repair touched a Quadlet on a non-systemd host'
fi

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d worker Quadlet pair test(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'RESULT: all worker Quadlet pair tests passed\n'
