#!/usr/bin/env bash
# WI#1280: state/darkirc must stay exactly 0700 on both init systems.
#
# Two cases, kept separate on purpose (the acceptance note asks for it):
#   1. Restart with an existing configuration. OpenRC re-asserts the mode in
#      start_pre; the systemd unit must do the same before the daemon starts,
#      because UMask only governs what the daemon creates.
#   2. The pre-upgrade readiness check. It runs before patch-env regenerates
#      the configuration, so a legacy mode must be repaired there rather than
#      refusing the upgrade from inside the key helper.
#
# Offline only: no host service manager, no tenant account, no key helper.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ADMIN_SCRIPT="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

FIXTURE="$(mktemp -d)"
trap 'rm -rf "$FIXTURE"' EXIT
TENANT="mode-fixture"
CONFIG_DIR="$FIXTURE/state/darkirc"

# Keep mt-admin's own host state inside the fixture; the renderer writes
# container-hash sidecars there and a non-root run must not touch /var/lib.
export LUNARWING_MT_CONTAINER_HASH_DIR="$FIXTURE/container-hashes"

# shellcheck source=../lunarwing-mt-admin.sh
source "$ADMIN_SCRIPT"

failures=0
pass() { printf '  PASS: %s\n' "$1"; }
fail() { printf '  FAIL: %s\n' "$1"; failures=$((failures + 1)); }

assert_contains() {  # <label> <file> <needle>
  grep -qF -- "$3" "$2" && pass "$1" || fail "$1"
}

assert_not_contains() {  # <label> <file> <needle>
  if grep -qF -- "$3" "$2"; then fail "$1"; else pass "$1"; fi
}

# Overrides consumed by the sourced renderers.
# shellcheck disable=SC2034
TENANT_LIFECYCLE_LOCK_DIR="$FIXTURE/locks"
# shellcheck disable=SC2034
PORTS_REGISTRY="$FIXTURE/ports.json"
OPENRC_INITD_DIR="$FIXTURE/openrc/init.d"
# shellcheck disable=SC2034
OPENRC_CONFD_DIR="$FIXTURE/openrc/conf.d"
# shellcheck disable=SC2034
OPENRC_RUNLEVELS_DIR="$FIXTURE/openrc/runlevels"
# shellcheck disable=SC2034
OPENRC_ENV_EXEC="$FIXTURE/openrc/lunarwing-openrc-env-exec"

mkdir -p "$OPENRC_INITD_DIR" "$OPENRC_CONFD_DIR" "$OPENRC_RUNLEVELS_DIR/default" \
  "$CONFIG_DIR"

tenant_home() { printf '%s/tenant\n' "$FIXTURE"; }
tenant_repo() { printf '%s/tenant/lunarwing/ic\n' "$FIXTURE"; }
tenant_env_dir() { printf '%s/tenant/lunarwing/env\n' "$FIXTURE"; }
tenant_state_dir() { printf '%s/state\n' "$FIXTURE"; }
tenant_run_dir() { printf '%s/tenant/lunarwing/run\n' "$FIXTURE"; }
tenant_log_dir() { printf '%s/tenant/lunarwing/logs\n' "$FIXTURE"; }
tenant_lw_root() { printf '%s/tenant/lunarwing\n' "$FIXTURE"; }
ports_get() { printf '21000'; }
tenant_proxy_enabled() { return 1; }
tenant_weechat_enabled() { return 1; }
tenant_darkirc_enabled() { return 0; }
podman_supports_quadlet() { return 1; }
install_openrc_env_exec() { :; }
install_darkirc_config_exec() { :; }
prepare_relay_start_barrier() { :; }
render_container_babysitter_unit() { :; }
ensure_container_runtime() {
  # Globals consumed by the sourced renderers.
  # shellcheck disable=SC2034
  CONTAINER_RT="/bin/true"
  # shellcheck disable=SC2034
  MT_ROOTLESS=false
}
chown() { :; }
# The fixture tenant is not a real account; map the tenant-side drop onto the
# invoking user, which owns every fixture path.
sudo() {
  [[ "${1:-}" == "-u" ]] || return 1
  shift 2
  "$@"
}

echo "=== case 1: restart with an existing configuration ==="

render_tenant_systemd_units "$TENANT" >/dev/null
SYSTEMD_UNIT="$(tenant_home "$TENANT")/.config/systemd/user/lunarwing-darkirc-${TENANT}.service"
[[ -f "$SYSTEMD_UNIT" ]] || { printf 'FAIL: systemd DarkIRC unit was not rendered\n' >&2; exit 1; }
assert_contains "systemd unit still starts through the configuration launcher" \
  "$SYSTEMD_UNIT" \
  "ExecStart=$DARKIRC_CONFIG_EXEC $DARKIRC_RELEASE_DAEMON --config $CONFIG_DIR/darkirc_config.toml"
assert_contains "systemd unit refuses a symlinked state directory before start" \
  "$SYSTEMD_UNIT" "ExecStartPre=/usr/bin/test ! -L $CONFIG_DIR"
assert_contains "systemd unit re-asserts mode 0700 before start" \
  "$SYSTEMD_UNIT" "ExecStartPre=/usr/bin/install -d -m 0700 $CONFIG_DIR"
assert_contains "systemd unit keeps its creation umask" "$SYSTEMD_UNIT" "UMask=0077"
# The mode restore must not widen anything else: no ownership change and no
# recursive walk may reach the managed key-exchange subtree from the unit.
assert_not_contains "systemd unit does not change ownership" "$SYSTEMD_UNIT" "chown"
assert_not_contains "systemd unit does not walk the subtree" "$SYSTEMD_UNIT" "chmod -R"

render_tenant_openrc_units "$TENANT" >/dev/null
OPENRC_UNIT="$OPENRC_INITD_DIR/lunarwing-darkirc-${TENANT}"
[[ -f "$OPENRC_UNIT" ]] || { printf 'FAIL: OpenRC DarkIRC unit was not rendered\n' >&2; exit 1; }
assert_contains "OpenRC start_pre still re-asserts mode 0700" \
  "$OPENRC_UNIT" 'checkpath -d -m 0700 -o "${darkirc_user}:${darkirc_group}" "${darkirc_state_dir}/darkirc"'

# Both init systems must produce the same end state on an existing directory
# that started wider, and must leave an already-correct directory alone.
for start_mode in 0700 0750 0755; do
  chmod "$start_mode" "$CONFIG_DIR"
  for pre in "/usr/bin/test ! -L $CONFIG_DIR" "/usr/bin/install -d -m 0700 $CONFIG_DIR"; do
    # shellcheck disable=SC2086  # the unit line is deliberately word-split
    $pre || fail "rendered pre-start command refused a plain directory: $pre"
  done
  if [[ "$(stat -c '%a' "$CONFIG_DIR")" == 700 ]]; then
    pass "pre-start leaves $start_mode state/darkirc at 0700"
  else
    fail "pre-start left $start_mode state/darkirc at $(stat -c '%a' "$CONFIG_DIR")"
  fi
done

# A symlinked path must be refused rather than silently chmod'ed through.
ln -sfn "$FIXTURE/elsewhere" "$FIXTURE/state/darkirc-link"
mkdir -p "$FIXTURE/elsewhere"
chmod 0755 "$FIXTURE/elsewhere"
if /usr/bin/test ! -L "$FIXTURE/state/darkirc-link"; then
  fail "rendered symlink guard accepted a link"
else
  pass "rendered symlink guard refuses a link"
fi
if [[ "$(stat -c '%a' "$FIXTURE/elsewhere")" == 755 ]]; then
  pass "a refused link leaves the link target untouched"
else
  fail "a refused link still changed its target"
fi

echo "=== case 2: pre-upgrade readiness check ==="

# 2a. A legacy mode is repaired in place before the readiness check runs.
chmod 0750 "$CONFIG_DIR"
output="$(darkirc_restore_config_dir_mode "$TENANT" 2>&1)" || fail "legacy mode was not repaired"
assert_mode_700() {  # <label> <dir>
  if [[ "$(stat -c '%a' "$2")" == 700 ]]; then pass "$1"; else fail "$1"; fi
}
assert_mode_700 "legacy 0750 mode repaired to 0700" "$CONFIG_DIR"
[[ "$output" == *"restored mode 0700"* ]] \
  && pass "repair is reported" || fail "repair was silent"

# 2b. An already-correct directory is left alone and stays quiet.
output="$(darkirc_restore_config_dir_mode "$TENANT" 2>&1)" || fail "correct mode was refused"
assert_mode_700 "already-0700 directory preserved" "$CONFIG_DIR"
[[ -z "$output" ]] && pass "correct mode is not reported as a change" \
  || fail "correct mode produced output: $output"

# 2c. A missing directory is not this helper's business: generation owns it.
rmdir "$CONFIG_DIR"
output="$(darkirc_restore_config_dir_mode "$TENANT" 2>&1)" || fail "absent directory was refused"
[[ -z "$output" ]] && pass "absent directory is left to config generation" \
  || fail "absent directory produced output: $output"

# 2d. An unsafe path refuses with a recovery message instead of chmod'ing.
ln -sfn "$FIXTURE/elsewhere" "$CONFIG_DIR"
if output="$(darkirc_restore_config_dir_mode "$TENANT" 2>&1)"; then
  fail "a symlinked state directory was accepted"
else
  pass "a symlinked state directory is refused"
fi
[[ "$output" == *"patch-env $TENANT"* ]] \
  && pass "refusal names the recovery command" \
  || fail "refusal omitted the recovery command: $output"
if [[ "$(stat -c '%a' "$FIXTURE/elsewhere")" == 755 ]]; then
  pass "refused link target is unchanged"
else
  fail "refused link target was modified"
fi

# 2e. An unowned directory cannot be repaired and must say so.
rm -rf "$CONFIG_DIR"
mkdir -p "$CONFIG_DIR"
chmod 0750 "$CONFIG_DIR"
sudo() { return 1; }
if output="$(darkirc_restore_config_dir_mode "$TENANT" 2>&1)"; then
  fail "an unrepairable mode was reported as success"
else
  pass "an unrepairable mode refuses the upgrade"
fi
[[ "$output" == *"patch-env $TENANT"* ]] \
  && pass "unrepairable refusal names the recovery command" \
  || fail "unrepairable refusal omitted the recovery command: $output"

# 2f. Both readiness boundaries must repair before they ask the key helper,
#     which requires exact 0700 and fails closed otherwise.
sudo() {
  [[ "${1:-}" == "-u" ]] || return 1
  shift 2
  "$@"
}
rm -rf "$CONFIG_DIR"
mkdir -p "$CONFIG_DIR"
chmod 0750 "$CONFIG_DIR"

CALLS="$FIXTURE/calls"
: >"$CALLS"
darkirc_scope_id() { printf '00112233445566778899aabbccddeeff\n'; }
validate_darkirc_scope_id() { return 0; }
run_darkirc_key_helper() {
  printf 'helper %s\n' "$(stat -c '%a' "$CONFIG_DIR")" >>"$CALLS"
}
upgrade_tenant_locked() { printf 'upgrade\n' >>"$CALLS"; }
stop_tenant() { printf 'stop\n' >>"$CALLS"; }
tenant_exists_in_registry() { return 0; }
tenant_worker_enabled() { return 1; }
# shellcheck disable=SC2034  # read by the sourced lifecycle helper
DARKIRC_WRITER_LOCK_HELD=true

upgrade_tenant_darkirc_locked "$TENANT" "$TENANT" master true true
[[ "$(<"$CALLS")" == "helper 700"$'\n'"upgrade" ]] \
  && pass "upgrade repairs the mode before the readiness check" \
  || fail "upgrade order was: $(tr '\n' ' ' <"$CALLS")"

: >"$CALLS"
chmod 0750 "$CONFIG_DIR"
stop_tenant_for_upgrade "$TENANT"
[[ "$(<"$CALLS")" == "helper 700"$'\n'"stop" ]] \
  && pass "stop-for-upgrade repairs the mode before the readiness check" \
  || fail "stop-for-upgrade order was: $(tr '\n' ' ' <"$CALLS")"

echo ""
if ((failures == 0)); then
  echo "ALL TESTS PASSED"
  exit 0
fi

echo "$failures TEST(S) FAILED"
exit 1
