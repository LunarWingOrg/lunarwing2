#!/usr/bin/env bash
# WI#970: a surviving old XMPP bridge must fail start and upgrade on both inits.
# shellcheck disable=SC2034  # fixture globals are consumed by sourced helpers.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=tests/lib/harness-state.sh
source "$SCRIPT_DIR/lib/harness-state.sh"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
# Isolate the root-owned bridge build record before any check reads it: a
# previous harness in the same CI job must not seed this one (MR !2941 review
# ARZ-6).
harness_isolate_mt_state "$fixture"
# WI#970 (MR !2941 review ARZ-6): this harness runs as root in CI. Prove the
# configured record lands in the fixture and snapshot the real host directory
# so the run can be shown to leave it untouched.
production_record_dir="${XMPP_BRIDGE_BUILD_DIR:-/var/lib/lunarwing/xmpp-bridge-builds}"
production_before="$(command ls -A -- "$production_record_dir" 2>/dev/null || true)"
# shellcheck disable=SC2218  # exercise the real helper, not a fixture stub
isolated_record="$(tenant_xmpp_bridge_build_file fixture)"
if [[ "$isolated_record" == "$fixture/xmpp-bridge-builds/fixture-xmpp-bridge-build" ]]; then
  pass 'the bridge build record resolves inside the harness fixture'
else
  fail "bridge build record resolved to '$isolated_record', not the fixture"
fi
failures=0
pass() { printf 'PASS: %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*"; failures=$((failures + 1)); }

mkdir -p "$fixture/repo/ic/migrations" "$fixture/repo/kimicode4lunarwing"
git -C "$fixture" init -q repo
printf 'fixture migration\n' >"$fixture/repo/ic/migrations/V1.sql"
printf 'FROM scratch\n' >"$fixture/repo/kimicode4lunarwing/Dockerfile"
git -C "$fixture/repo" add .
git -C "$fixture/repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -qm 'Initial fixture'
source_rev="$(git -C "$fixture/repo" rev-parse HEAD)"
git clone -q --bare "$fixture/repo" "$fixture/origin.git"
git -C "$fixture/repo" remote add origin "$fixture/origin.git"
printf 'target\n' >"$fixture/repo/target.txt"
git -C "$fixture/repo" add target.txt
git -C "$fixture/repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -qm 'Target fixture'
target="$(git -C "$fixture/repo" rev-parse HEAD)"
git -C "$fixture/repo" push -q origin HEAD:refs/heads/master
git -C "$fixture/repo" reset -q --hard "$source_rev"
git clone -q "$fixture/origin.git" "$fixture/operator"
LUNARWING_ROOT="$fixture/operator"

export BUILD_LOCK="$fixture/build.lock"
export TENANT_LIFECYCLE_LOCK_DIR="$fixture/locks"
export LUNARWING_MT_XMPP_VERIFY_ATTEMPTS=1
mkdir -p "$TENANT_LIFECYCLE_LOCK_DIR"
install() { command mkdir -p "${!#}"; }
stat() {
  if [[ "$*" == *"/proc/$$"* ]]; then
    command stat "$@"
    return
  fi
  case "$*" in
    *%d:%i*) printf '1:1\n' ;;
    *%u:%a*) printf '0:700\n' ;;
    *%a*) printf '700\n' ;;
    *%u*) printf '0\n' ;;
    *%h*) printf '1\n' ;;
    *) command stat "$@" ;;
  esac
}
sudo() {
  case "${1:-}" in
    -u) shift 2; "$@" ;;
    -n) [[ "${2:-}" == "-u" ]] || return 64; shift 3; "$@" ;;
    *) return 64 ;;
  esac
}
# tenant_read_regular_file_bounded runs under `timeout`, which execs an external
# `sudo`, not the shell function above; give it a real shim on PATH.
mkdir -p "$fixture/bin"
cat >"$fixture/bin/sudo" <<'SHIM'
#!/usr/bin/env bash
case "${1:-}" in
  -u) shift 2; exec "$@" ;;
  -n) [[ "${2:-}" == "-u" ]] || exit 64; shift 3; exec "$@" ;;
  *) exit 64 ;;
esac
SHIM
chmod +x "$fixture/bin/sudo"
PATH="$fixture/bin:$PATH"
export PATH
tenant_lw_root() { printf '%s/repo\n' "$fixture"; }
tenant_repo() { printf '%s/repo/ic\n' "$fixture"; }
tenant_env_dir() { printf '%s/env\n' "$fixture"; }
tenant_exists_in_registry() { return 0; }
prepare_tenant_checkout() { :; }
backfill_tenant_worker_base_urls() { :; }
tenant_proxy_enabled() { return 1; }
tenant_worker_enabled() { return 1; }
backup_tenant_postgres() { :; }
stop_tenant() { :; }
build_tenant() { :; }
upgrade_build_candidates_prestop() { :; }
promote_candidate_workers() { :; }
upgrade_refresh_worker_containers() { :; }
render_tenant_units() { :; }
patch_tenant_env() { :; }
render_all_openrc_proxy_units() { :; }
refresh_deployed_health_pipeline() { :; }
refresh_deployed_knowledge_sync_scheduler() { :; }
report_retained_sandbox_image() { :; }
recover_failed_tenant_checkout() { :; }

expected_short="$(git -C "$fixture/repo" rev-parse --short=8 HEAD)"
# Exercise the real helper before replacing it with the fixture override below.
# shellcheck disable=SC2218
actual_expected="$(_tenant_xmpp_expected_build_commit fixture)"
if [[ "$actual_expected" == "$expected_short" ]]; then
  pass 'expected bridge identity uses the checkout short commit'
else
  fail "expected $expected_short, got $actual_expected"
fi

# WI#970 (MR !2908 review ARE-1): a checkout whose bridge has no identity
# fields at all must not be expected to report them.
# shellcheck disable=SC2218  # exercise the real helper, not a fixture stub
fallback_identity="$(_tenant_xmpp_expected_identity_support fixture)"
if [[ "$fallback_identity" == no ]]; then
  pass 'a checkout without identity fields is not required to report them'
else
  fail "checkout without identity fields read back as '$fallback_identity'"
fi

# WI#970 (MR !2908 review ARE-1/ARE-4): a recorded build identity wins over
# the checkout, and a checkout without the status fields is not required to
# report them.
record_file="$fixture/xmpp-bridge-build"
export LUNARWING_MT_XMPP_BRIDGE_BUILD_FILE="$record_file"
mkdir -p "$fixture/repo/ic/bridges/xmpp-bridge/src"
printf 'let commit = lunarwing::build_info::COMMIT;\n' >"$fixture/repo/ic/bridges/xmpp-bridge/src/main.rs"
printf '    build_commit: lunarwing::build_info::COMMIT.to_string(),\n' >>"$fixture/repo/ic/bridges/xmpp-bridge/src/main.rs"
# shellcheck disable=SC2218  # exercise the real recorder, not a fixture stub
_record_tenant_xmpp_bridge_build fixture
if grep -qx "commit=$expected_short" "$record_file" && grep -qx 'identity=yes' "$record_file"; then
  pass 'build_tenant records the commit and identity support it just built'
else
  fail "bridge build record is $(cat "$record_file" 2>/dev/null | paste -sd' ' -)"
fi
production_after="$(command ls -A -- "$production_record_dir" 2>/dev/null || true)"
if [[ "$production_after" == "$production_before" ]]; then
  pass 'a harness run leaves the production bridge build record directory untouched'
else
  fail "harness wrote the production record directory: before=[$production_before] after=[$production_after]"
fi
printf 'commit=abc12345\nidentity=yes\n' >"$record_file"
# shellcheck disable=SC2218
recorded_expected="$(_tenant_xmpp_expected_build_commit fixture)"
# shellcheck disable=SC2218
recorded_identity="$(_tenant_xmpp_expected_identity_support fixture)"
if [[ "$recorded_expected" == abc12345 && "$recorded_identity" == yes ]]; then
  pass 'the post-start check prefers the recorded build over the checkout HEAD'
else
  fail "recorded identity read back as '$recorded_expected/$recorded_identity'"
fi
rm -f "$fixture/repo/ic/bridges/xmpp-bridge/src/main.rs"
printf 'commit=abc12345\nidentity=no\n' >"$record_file"
# shellcheck disable=SC2218
recorded_identity="$(_tenant_xmpp_expected_identity_support fixture)"
if [[ "$recorded_identity" == no ]]; then
  pass 'a pre-WI#970 build is marked as not reporting identity'
else
  fail "pre-WI#970 build identity support read back as '$recorded_identity'"
fi

# WI#970 (MR !2926 review ARQ-2): the probe above keys on tokens in the
# bridge's own source. If main.rs stops carrying them, every future build is
# silently verified by the pid and executable checks only, so assert the
# repository source keeps the markers the probe looks for.
repo_bridge_source="$SCRIPT_DIR/../bridges/xmpp-bridge/src/main.rs"
if grep -q 'build_commit:' "$repo_bridge_source" 2>/dev/null \
    && grep -q 'build_info::COMMIT' "$repo_bridge_source" 2>/dev/null; then
  pass 'the repository bridge source still reports build identity'
else
  fail "the repository bridge source lost the identity markers: $repo_bridge_source"
fi

# WI#970 (MR !2926 review ARQ-3): the probe reads a tenant-writable file, so a
# symlink at the path must be refused rather than followed. No build record, so
# the checkout fallback is what gets exercised.
ln -s "$fixture/identity-bait" "$fixture/repo/ic/bridges/xmpp-bridge/src/main.rs"
printf 'build_commit: lunarwing::build_info::COMMIT\n' >"$fixture/identity-bait"
rm -f "$record_file"
# shellcheck disable=SC2218
symlinked_identity="$(_tenant_xmpp_expected_identity_support fixture)"
rm -f "$fixture/repo/ic/bridges/xmpp-bridge/src/main.rs" "$fixture/identity-bait"
printf 'commit=abc12345\nidentity=no\n' >"$record_file"
if [[ "$symlinked_identity" == no ]]; then
  pass 'a symlinked bridge source is not trusted for identity support'
else
  fail "a symlinked bridge source read back as '$symlinked_identity'"
fi

id() {
  if [[ "${1:-}" == "-u" && "${2:-}" == fixture ]]; then
    command id -u
  else
    command id "$@"
  fi
}
ensure_init_system() { :; }
INIT_SYSTEM=systemd
_systemctl_user() {
  [[ "$*" == 'fixture show xmpp-bridge-fixture.service -p MainPID --value' ]] || return 1
  printf '%s\n' "$$"
}
# Exercise the real init-specific PID readers before the fixture override below.
# shellcheck disable=SC2218
systemd_managed="$(_tenant_xmpp_managed_pid fixture)"
if [[ "$systemd_managed" == "$$" ]]; then
  pass 'systemd bridge identity uses the service MainPID'
else
  fail "systemd MainPID reader returned $systemd_managed instead of $$"
fi
INIT_SYSTEM=openrc
RC_SVCDIR="$fixture/openrc"
openrc_record="$RC_SVCDIR/options/xmpp-bridge-fixture/child_pid"
mkdir -p "$(dirname "$openrc_record")"
printf '%s' "$$" >"$openrc_record"
# shellcheck disable=SC2218
openrc_managed="$(_tenant_xmpp_managed_pid fixture)"
if [[ "$openrc_managed" == "$$" ]]; then
  pass 'OpenRC bridge identity uses the supervised child_pid'
else
  fail "OpenRC child_pid reader returned $openrc_managed instead of $$"
fi

if command -v python3 >/dev/null 2>&1; then
  port_file="$fixture/proc-listener-port"
  python3 - "$port_file" <<'PY' &
import socket
import sys
import time

listener = socket.socket()
listener.bind(("127.0.0.1", 0))
listener.listen()
with open(sys.argv[1], "w", encoding="utf-8") as handle:
    handle.write(str(listener.getsockname()[1]))
time.sleep(10)
PY
  proc_listener_pid=$!
  for _ in $(seq 1 50); do
    [[ -s "$port_file" ]] && break
    sleep 0.1
  done
  proc_port="$(cat -- "$port_file" 2>/dev/null || true)"
  # shellcheck disable=SC2218  # exercise the real fallback, not a fixture stub
  proc_listener_pids="$(_tenant_xmpp_listener_pids_from_proc "$proc_port" 2>/dev/null || true)"
  kill "$proc_listener_pid" 2>/dev/null || true
  wait "$proc_listener_pid" 2>/dev/null || true
  if [[ -n "$proc_port" && " $proc_listener_pids " == *" $proc_listener_pid "* ]]; then
    pass 'proc fallback finds the listener without ss'
  else
    fail "proc fallback returned '$proc_listener_pids' for pid $proc_listener_pid port $proc_port"
  fi
else
  printf 'SKIP: python3 unavailable; /proc listener fallback not exercised\n'
fi

LISTENER_PID=4101
MANAGED_PID=4202
REPORTED_COMMIT=abc12345
IDENTITY_SUPPORT=yes
EXPECTED_EXE="$fixture/new-xmpp-bridge"
OLD_EXE="$fixture/old-xmpp-bridge (deleted)"
_tenant_xmpp_expected_build_commit() { printf '%s\n' "$REPORTED_COMMIT"; }
_tenant_xmpp_expected_identity_support() { printf '%s\n' "$IDENTITY_SUPPORT"; }
_tenant_xmpp_listener_pids() { printf '%s\n' "$LISTENER_PID"; }
_tenant_xmpp_managed_pid() { printf '%s\n' "$MANAGED_PID"; }
_tenant_xmpp_status() {
  if [[ "${STATUS_FIELDS:-yes}" == no ]]; then
    printf '{}\n'
    return 0
  fi
  printf '{"version":"2.2.3","build_commit":"%s"}\n' "$STATUS_COMMIT"
}
DAEMON_STOPS="$fixture/daemon-stops"
: >"$DAEMON_STOPS"
_stop_tenant_daemon() { printf '%s\n' "$1" >>"$DAEMON_STOPS"; }
ports_get() { printf '18787\n'; }
realpath() { printf '%s\n' "$EXPECTED_EXE"; }
readlink() {
  local path="${!#}"
  case "$path" in
    "/proc/$LISTENER_PID/exe")
      if [[ "$LISTENER_PID" == "$MANAGED_PID" ]]; then
        printf '%s\n' "$LISTENER_EXE"
      else
        printf '%s\n' "$OLD_EXE"
      fi
      ;;
    "/proc/$MANAGED_PID/exe") printf '%s\n' "$EXPECTED_EXE" ;;
    *) return 1 ;;
  esac
}
sleep() { :; }
start_tenant_systemd() { :; }
start_tenant_openrc() { :; }
ensure_init_system() { :; }
start_tenant() { _start_tenant_init_services "$1"; }

run_start() {
  set +e
  START_OUTPUT="$(_start_tenant_init_services fixture 2>&1)"
  START_RC=$?
  set -e
}

for INIT_SYSTEM in systemd openrc; do
  STATUS_COMMIT=abc12345 IDENTITY_SUPPORT=yes STATUS_FIELDS=yes
  LISTENER_PID=4101 MANAGED_PID=4202 LISTENER_EXE="$EXPECTED_EXE"
  run_start
  if [[ "$START_RC" -ne 0 && "$START_OUTPUT" == *"listener pid=4101"* \
      && "$START_OUTPUT" == *"$OLD_EXE"* ]]; then
    pass "$INIT_SYSTEM start rejects an old deleted bridge holding the port"
  else
    fail "$INIT_SYSTEM stale-listener start (rc=$START_RC): $START_OUTPUT"
  fi
  if [[ "$(cat "$DAEMON_STOPS")" == *fixture* ]]; then
    pass "$INIT_SYSTEM failed verification stops the daemon instead of letting it poll"
  else
    fail "$INIT_SYSTEM failed verification left the daemon polling: $(cat "$DAEMON_STOPS")"
  fi
  : >"$DAEMON_STOPS"

  LISTENER_PID=4202 MANAGED_PID=4202 LISTENER_EXE="$OLD_EXE"
  run_start
  if [[ "$START_RC" -ne 0 && "$START_OUTPUT" == *"$OLD_EXE"* ]]; then
    pass "$INIT_SYSTEM start rejects a deleted managed executable"
  else
    fail "$INIT_SYSTEM deleted-exe start (rc=$START_RC): $START_OUTPUT"
  fi

  LISTENER_EXE="$EXPECTED_EXE"
  run_start
  if [[ "$START_RC" -eq 0 && "$START_OUTPUT" == *'version=2.2.3, commit=abc12345'* ]]; then
    pass "$INIT_SYSTEM start accepts the managed listener with the expected build"
  else
    fail "$INIT_SYSTEM verified start (rc=$START_RC): $START_OUTPUT"
  fi

  # WI#970 (ARE-1): a bridge built before the status fields existed cannot
  # report them, and its start must not fail for that.
  IDENTITY_SUPPORT=no STATUS_FIELDS=no
  run_start
  if [[ "$START_RC" -eq 0 && "$START_OUTPUT" == *'reports no identity'* ]]; then
    pass "$INIT_SYSTEM start accepts a pre-WI#970 build without identity fields"
  else
    fail "$INIT_SYSTEM pre-WI#970 build start (rc=$START_RC): $START_OUTPUT"
  fi
  IDENTITY_SUPPORT=yes STATUS_FIELDS=yes

  STATUS_COMMIT=old00000
  run_start
  if [[ "$START_RC" -ne 0 && "$START_OUTPUT" == *'expected commit=abc12345, reported commit=old00000'* ]]; then
    pass "$INIT_SYSTEM start rejects a build-commit mismatch"
  else
    fail "$INIT_SYSTEM commit mismatch (rc=$START_RC): $START_OUTPUT"
  fi
  : >"$DAEMON_STOPS"
  LISTENER_PID=4101 MANAGED_PID=4202 STATUS_COMMIT=abc12345
  set +e
  UPGRADE_OUTPUT="$(upgrade_tenant_locked fixture "$target" '' false false 2>&1)"
  UPGRADE_RC=$?
  set -e
  if [[ "$UPGRADE_RC" -ne 0 && "$UPGRADE_OUTPUT" == *'startup failed'* \
      && "$UPGRADE_OUTPUT" == *'listener pid=4101'* && "$UPGRADE_OUTPUT" == *"$OLD_EXE"* ]]; then
    pass "$INIT_SYSTEM upgrade fails when the old bridge survives with the port"
  else
    fail "$INIT_SYSTEM stale-listener upgrade (rc=$UPGRADE_RC): $UPGRADE_OUTPUT"
  fi
  git -C "$fixture/repo" reset -q --hard "$source_rev"
done

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
