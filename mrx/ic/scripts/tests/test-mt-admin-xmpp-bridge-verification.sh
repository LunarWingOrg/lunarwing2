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
failures=0
pass() { printf 'PASS: %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*"; failures=$((failures + 1)); }
# shellcheck disable=SC2218  # exercise the real helper, not a fixture stub
isolated_record="$(tenant_xmpp_bridge_build_file fixture)"
if [[ "$isolated_record" == "$fixture/xmpp-bridge-builds/fixture-xmpp-bridge-build" ]]; then
  pass 'the bridge build record resolves inside the harness fixture'
else
  fail "bridge build record resolved to '$isolated_record', not the fixture"
fi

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
  # WI#1091: the real /proc cases run this function with REAL_PROC_STAT=true.
  if [[ "${REAL_PROC_STAT:-false}" == true ]]; then
    command stat "$@"
    return
  fi
  case "$*" in
    *%d:%i*)
      # Model stat -Lc '%d:%i' on /proc/<pid>/exe: the inode of the binary that
      # was exec'd. After a rebuild-and-mv the on-disk path has a different
      # inode, which is exactly what the old path-string comparison missed.
      if [[ "$*" =~ /proc/([0-9]+)/exe ]]; then
        [[ "${FAIL_PROC_STAT:-false}" != true ]] || return 1
        local _pid="${BASH_REMATCH[1]}" _exe
        _exe="$(readlink -- "/proc/$_pid/exe" 2>/dev/null)" || return 1
        if [[ "$_exe" == "$OLD_EXE" ]]; then
          printf '%s\n' "$OLD_INODE"
        else
          printf '%s\n' "$EXPECTED_INODE"
        fi
        return 0
      fi
      if [[ "$*" == *"$EXPECTED_EXE"* ]]; then
        printf '%s\n' "$EXPECTED_INODE"
      else
        printf '1:1\n'
      fi
      ;;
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

# ── WI#1014: a tenant-owned bearer must stay inside one header line ─────────
# The real _tenant_xmpp_status is exercised against a raw socket that records
# the exact bytes curl puts on the wire. The tenant can rewrite its own
# xmpp-bridge.env, so each case writes the token line a tenant could produce
# and asserts one request, one Authorization line, and no injected header.
# The helper is also checked statically: every -K header site in the library
# must write the shared escaped value, never the raw credential.
unescaped_sites="$(command grep -rnE -- '-K <\(printf .header = ' "$SCRIPT_DIR/../../mt-admin-lib" \
  | command grep -v 'auth_config' || true)"
if [[ -z "$unescaped_sites" ]]; then
  pass 'every curl -K header site writes the shared escaped value'
else
  fail "curl -K site bypasses curl_config_escape: $unescaped_sites"
fi

if command -v python3 >/dev/null 2>&1 && command -v curl >/dev/null 2>&1; then
  mkdir -p "$fixture/env"
  chmod 700 "$fixture/env"
  cat >"$fixture/raw-listener.py" <<'PY'
import socket
import sys

wire_path, port_path, expect = sys.argv[1], sys.argv[2], sys.argv[3]
listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("127.0.0.1", 0))
listener.listen(1)
with open(port_path, "w", encoding="utf-8") as handle:
    handle.write(str(listener.getsockname()[1]))
listener.settimeout(5)
try:
    conn, _ = listener.accept()
except socket.timeout:
    open(wire_path, "wb").close()
    listener.close()
    sys.exit(0)
conn.settimeout(2)
data = b""
try:
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(65536)
        if not chunk:
            break
        data += chunk
except socket.timeout:
    pass
with open(wire_path, "wb") as handle:
    handle.write(data)
if expect.encode("utf-8") in data:
    conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
else:
    conn.sendall(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
conn.close()
listener.close()
PY

  # <value> is the text between the quotes in the env file, exactly as the
  # tenant would write it; the real reader's unescape runs on the way out.
  write_bridge_env() {
    printf 'XMPP_BRIDGE_TOKEN="%s"\n' "$1" >"$fixture/env/xmpp-bridge.env"
    chmod 600 "$fixture/env/xmpp-bridge.env"
  }

  WIRE="" STATUS_RC=0
  run_status_wire() {  # <expected Authorization header value>; sets WIRE, STATUS_RC
    local expect="$1" port_file="$fixture/bridge-port" wire="$fixture/bridge-wire" listener_pid bridge_port
    rm -f "$port_file" "$wire"
    python3 "$fixture/raw-listener.py" "$wire" "$port_file" "Authorization: Bearer ${expect}" &
    listener_pid=$!
    for _ in $(seq 1 50); do
      [[ -s "$port_file" ]] && break
      sleep 0.1
    done
    bridge_port="$(cat -- "$port_file" 2>/dev/null || true)"
    ports_get() { printf '%s\n' "$bridge_port"; }
    set +e
    _tenant_xmpp_status fixture >/dev/null 2>&1
    STATUS_RC=$?
    set -e
    wait "$listener_pid" 2>/dev/null || true
    WIRE="$(cat -- "$wire" 2>/dev/null || true)"
  }

  # A second (smuggled) request would start a line of its own; literal text
  # inside the header value stays mid-line.
  count_requests() { printf '%s' "$1" | command grep -cE $'^(GET|POST|PUT|DELETE|HEAD|PATCH) ' || true; }

  write_bridge_env 'abc123'
  run_status_wire 'abc123'
  if [[ "$STATUS_RC" -eq 0 && "$WIRE" == *$'Authorization: Bearer abc123\r\n'* \
      && "$(count_requests "$WIRE")" == 1 ]]; then
    pass 'control: a plain token is sent as one header line'
  else
    fail "control token (rc=$STATUS_RC): $(printf '%s' "$WIRE" | od -An -c | head -6)"
  fi

  # File-level `\\r` / `\\n` (two backslashes) is the config escape that curl
  # used to expand into a real CRLF and an injected header.
  write_bridge_env 'abc\\r\\nX-Injected: yes'
  run_status_wire 'abc\r\nX-Injected: yes'
  if [[ "$STATUS_RC" -eq 0 && "$WIRE" == *$'Authorization: Bearer abc\\r\\nX-Injected: yes\r\n'* \
      && "$WIRE" != *$'\r\nX-Injected:'* && "$(count_requests "$WIRE")" == 1 ]]; then
    pass 'an escaped-CRLF token cannot add a header or a second request'
  else
    fail "CRLF token (rc=$STATUS_RC): $(printf '%s' "$WIRE" | od -An -c | head -6)"
  fi

  # The WI#1014 full exploit shape: a smuggled Content-Length plus a second
  # request. With the value escaped it stays one Authorization line.
  write_bridge_env 'abc\\r\\nContent-Length: 0\\r\\n\\r\\nGET //admin HTTP/1.1\\r\\nHost: x'
  run_status_wire 'abc\r\nContent-Length: 0\r\n\r\nGET //admin HTTP/1.1\r\nHost: x'
  if [[ "$STATUS_RC" -eq 0 && "$WIRE" != *$'\r\nContent-Length: 0\r\n\r\nGET /'* \
      && "$(count_requests "$WIRE")" == 1 ]]; then
    pass 'a smuggled Content-Length plus second request stays inside the header'
  else
    fail "smuggling token (rc=$STATUS_RC): $(printf '%s' "$WIRE" | od -An -c | head -8)"
  fi

  write_bridge_env 'abc\\'
  run_status_wire 'abc\'
  if [[ "$STATUS_RC" -eq 0 && "$WIRE" == *$'Authorization: Bearer abc\\\r\n'* \
      && "$(count_requests "$WIRE")" == 1 ]]; then
    pass 'a trailing backslash stays inside the header value'
  else
    fail "trailing-backslash token (rc=$STATUS_RC): $(printf '%s' "$WIRE" | od -An -c | head -6)"
  fi

  # Negative control: escaping must not reject or alter a token that carries a
  # quote a real bridge would compare byte for byte.
  write_bridge_env 'ab\"cd'
  run_status_wire 'ab"cd'
  if [[ "$STATUS_RC" -eq 0 && "$WIRE" == *$'Authorization: Bearer ab"cd\r\n'* \
      && "$(count_requests "$WIRE")" == 1 ]]; then
    pass 'a token with an embedded quote still authenticates'
  else
    fail "embedded-quote token (rc=$STATUS_RC): $(printf '%s' "$WIRE" | od -An -c | head -6)"
  fi

  if curl_config_escape $'abc\rdef' >/dev/null 2>&1; then
    fail 'a real CR is not refused by curl_config_escape'
  else
    pass 'a real CR is refused rather than escaped'
  fi
  if header_value_is_single_line $'abc\ndef'; then
    fail 'a real LF is not refused by header_value_is_single_line'
  else
    pass 'a real LF is refused for argv/stdin header text'
  fi
else
  printf 'SKIP: python3/curl unavailable; WI#1014 wire cases not exercised\n'
fi

LISTENER_PID=4101
MANAGED_PID=4202
REPORTED_COMMIT=abc12345
IDENTITY_SUPPORT=yes
EXPECTED_EXE="$fixture/new-xmpp-bridge"
OLD_EXE="$fixture/old-xmpp-bridge (deleted)"
EXPECTED_INODE=1:7001
OLD_INODE=1:6001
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
# WI#1091: model unit restart. A real restart execs the on-disk binary, so with
# RESTART_REPLACES_BRIDGE=true the managed child becomes the new build; with it
# false the stale child survives (a foreign/failed restart) and must still fail.

BRIDGE_RESTARTS="$fixture/bridge-restarts"
STACK_STARTS="$fixture/stack-starts"
: >"$BRIDGE_RESTARTS"
: >"$STACK_STARTS"
# WI#1091: a repair the restart did not actually perform must stay detectable.
# The restart exit code is deliberately not trusted by the production code, so
# the fixture records the unit, may fail, and may leave the stale child behind.
_record_bridge_restart() {

  printf '%s\n' "$1" >>"$BRIDGE_RESTARTS"
  if [[ "${RESTART_REPLACES_BRIDGE:-false}" == true ]]; then
    LISTENER_EXE="$EXPECTED_EXE"
  fi
  [[ "${RESTART_RC:-0}" -eq 0 ]]
}
_record_stack_start() { printf '%s\n' "$1" >>"$STACK_STARTS"; }
_systemctl_user() {
  case "${2:-}" in
    restart) _record_bridge_restart "$3" ;;
    *) return 1 ;;
  esac
}
_openrc_service() {
  case "${2:-}" in
    restart) _record_bridge_restart "$1" ;;
    *) return 1 ;;
  esac
}
readlink() {
  if [[ "${REAL_PROC_STAT:-false}" == true ]]; then
    command readlink "$@"
    return
  fi
  local path="${!#}"
  case "$path" in
    "/proc/$LISTENER_PID/exe")
      if [[ "$LISTENER_PID" == "$MANAGED_PID" ]]; then
        printf '%s\n' "$LISTENER_EXE"
      else
        printf '%s\n' "$OLD_EXE"
      fi
      ;;
    "/proc/$MANAGED_PID/exe")
      if [[ "$MANAGED_PID" == "$LISTENER_PID" ]]; then
        printf '%s\n' "$LISTENER_EXE"
      else
        printf '%s\n' "$EXPECTED_EXE"
      fi
      ;;
    *) return 1 ;;
  esac
}
sleep() { :; }
start_tenant_systemd() { _record_stack_start systemd; }
start_tenant_openrc() { _record_stack_start openrc; }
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
  RESTART_REPLACES_BRIDGE=false
  : >"$BRIDGE_RESTARTS"
  LISTENER_PID=4101 MANAGED_PID=4202 LISTENER_EXE="$EXPECTED_EXE"
  run_start
  if [[ "$START_RC" -ne 0 && "$START_OUTPUT" == *"listener pid=4101"* \
      && "$START_OUTPUT" == *"$OLD_EXE"* && ! -s "$BRIDGE_RESTARTS" ]]; then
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

  # The managed child is the sole listener and holds a deleted executable, so
  # the repair runs; with RESTART_REPLACES_BRIDGE=false it cannot replace the
  # child, and the start must be refused before the stack comes up.
  : >"$STACK_STARTS"
  LISTENER_PID=4202 MANAGED_PID=4202 LISTENER_EXE="$OLD_EXE"
  run_start
  if [[ "$START_RC" -ne 0 && ! -s "$STACK_STARTS" \
      && "$START_OUTPUT" == *'still running a stale executable'* ]]; then
    pass "$INIT_SYSTEM start rejects a deleted managed executable"
  else
    fail "$INIT_SYSTEM deleted-exe start (rc=$START_RC): $START_OUTPUT"
  fi

  : >"$BRIDGE_RESTARTS"
  FAIL_PROC_STAT=true
  run_start
  if [[ "$START_RC" -ne 0 && ! -s "$BRIDGE_RESTARTS" ]]; then
    pass "$INIT_SYSTEM unreadable identity fails verification without restarting"
  else
    fail "$INIT_SYSTEM unreadable identity authorized a restart or passed verification"
  fi
  FAIL_PROC_STAT=false

  # WI#1091: the exact upgrade failure. The managed child outlived a rebuild,
  # so its inode is stale; the repair must replace it before the daemon is
  # started, and start must converge instead of stopping a healthy tenant.
  : >"$DAEMON_STOPS"
  : >"$BRIDGE_RESTARTS"
  : >"$STACK_STARTS"
  LISTENER_PID=4202 MANAGED_PID=4202 LISTENER_EXE="$OLD_EXE"
  RESTART_REPLACES_BRIDGE=true RESTART_RC=0
  run_start
  expected_unit=xmpp-bridge-fixture
  [[ "$INIT_SYSTEM" != systemd ]] || expected_unit+=.service
  if [[ "$START_RC" -eq 0 && "$(cat "$BRIDGE_RESTARTS")" == "$expected_unit" \
      && "$START_OUTPUT" == *'running a stale executable'* \
      && "$START_OUTPUT" == *'commit=abc12345'* ]]; then
    pass "$INIT_SYSTEM start replaces a stale bridge after a rebuild and verifies the new build"
  else
    fail "$INIT_SYSTEM stale-bridge restart (rc=$START_RC, restarts=$(wc -l <"$BRIDGE_RESTARTS")): $START_OUTPUT"
  fi
  if [[ ! -s "$DAEMON_STOPS" ]]; then
    pass "$INIT_SYSTEM converged start leaves the daemon running"
  else
    fail "$INIT_SYSTEM converged start still stopped the daemon: $(cat "$DAEMON_STOPS")"
  fi
  # The repair must land before the daemon starts, or the daemon polls the
  # superseded build for the whole start window. Compare mtimes with real stat:
  # the fixture's own stat stub answers the identity probes.
  restart_mtime="$(command stat -c %Y -- "$BRIDGE_RESTARTS" 2>/dev/null || echo 0)"
  start_mtime="$(command stat -c %Y -- "$STACK_STARTS" 2>/dev/null || echo 0)"
  if [[ -s "$BRIDGE_RESTARTS" && -s "$STACK_STARTS" && "$restart_mtime" -le "$start_mtime" \
      && "$(cat "$BRIDGE_RESTARTS")" == "$expected_unit" ]]; then
    pass "$INIT_SYSTEM repairs the stale bridge before the stack starts"
  else
    fail "$INIT_SYSTEM repair ordering: restarts=$(cat "$BRIDGE_RESTARTS" 2>/dev/null) starts=$(cat "$STACK_STARTS" 2>/dev/null)"
  fi
  RESTART_REPLACES_BRIDGE=false
  : >"$DAEMON_STOPS"

  # WI#1091: the enforcement case. A restart that reports success but leaves the
  # stale child in place must not be trusted, and the stack must not be started
  # against it: verification can still pass on the old build (one without
  # identity fields, or one whose reported commit matches), so only measured
  # identity may authorize the start.
  : >"$BRIDGE_RESTARTS"
  : >"$STACK_STARTS"
  LISTENER_PID=4202 MANAGED_PID=4202 LISTENER_EXE="$OLD_EXE"
  RESTART_REPLACES_BRIDGE=false RESTART_RC=0
  IDENTITY_SUPPORT=no STATUS_FIELDS=no
  run_start
  if [[ "$START_RC" -ne 0 && -s "$DAEMON_STOPS" && ! -s "$STACK_STARTS" \
      && "$START_OUTPUT" == *'still running a stale executable'* ]]; then
    pass "$INIT_SYSTEM refuses to start the stack when the repair did not replace the bridge"
  else
    fail "$INIT_SYSTEM unconfirmed repair (rc=$START_RC, stops=$(cat "$DAEMON_STOPS")): $START_OUTPUT"
  fi
  # The refused start must not claim the repair succeeded.
  if [[ "$START_OUTPUT" != *'the repair replaced the stale executable'* ]]; then
    pass "$INIT_SYSTEM an unconfirmed repair does not report a replaced bridge"
  else
    fail "$INIT_SYSTEM unconfirmed repair reported success: $START_OUTPUT"
  fi
  # Same shape with a restart that fails outright: the warning path must still
  # end in a refused start rather than a running daemon.
  : >"$BRIDGE_RESTARTS"
  : >"$STACK_STARTS"
  : >"$DAEMON_STOPS"
  RESTART_REPLACES_BRIDGE=false RESTART_RC=1
  run_start
  if [[ "$START_RC" -ne 0 && -s "$DAEMON_STOPS" && ! -s "$STACK_STARTS" \
      && "$START_OUTPUT" == *'could not restart xmpp-bridge-fixture'* ]]; then
    pass "$INIT_SYSTEM a failed restart still refuses to start the stack"
  else
    fail "$INIT_SYSTEM failed restart (rc=$START_RC, stops=$(cat "$DAEMON_STOPS")): $START_OUTPUT"
  fi
  IDENTITY_SUPPORT=yes STATUS_FIELDS=yes RESTART_RC=0
  : >"$DAEMON_STOPS"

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

  # A same-inode, different-path bridge must be ACCEPTED: the inode proves it
  # is the file now on disk, while a path-string comparison would reject it
  # (the shape a hardlink or bind-mount presents). A path-only fix therefore
  # cannot pass this case.
  STATUS_COMMIT=abc12345
  LISTENER_PID=4202 MANAGED_PID=4202 LISTENER_EXE="$fixture/hardlinked-xmpp-bridge"
  run_start
  if [[ "$START_RC" -eq 0 ]]; then
    pass "$INIT_SYSTEM accepts a same-inode bridge reached through another path"
  else
    fail "$INIT_SYSTEM same-inode/different-path (rc=$START_RC): $START_OUTPUT"
  fi
  LISTENER_EXE="$EXPECTED_EXE"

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

# WI#1091: the stubbed cases above assert the comparison logic; this one proves
# the /proc behaviour that produces " (deleted)". A real ELF is executed, then
# replaced by an mv over the same path, and the identity helpers must report the
# running process as deleted and as NOT the file at that path.
live_binary="$(type -P sleep || printf '/bin/sleep')"
if [[ -x "$live_binary" ]]; then
  REAL_PROC_STAT=true
  cp "$live_binary" "$fixture/live-bridge"
  "$fixture/live-bridge" 30 &
  live_pid=$!
  # Do not race the child's exec: /proc/<pid>/exe still names the parent shell
  # until the binary is actually executed (MR !3109 review AWE-3).
  for _ in $(seq 1 100); do
    [[ "$(command readlink -- "/proc/$live_pid/exe" 2>/dev/null)" == "$fixture/live-bridge" ]] && break
    command sleep 0.01
  done
  if _exe_matches_path "$live_pid" "$fixture/live-bridge"; then
    pass 'inode identity holds for the binary actually running'
  else
    fail 'inode identity missed the binary actually running'
  fi
  cp "$live_binary" "$fixture/live-bridge.new"
  command mv -f "$fixture/live-bridge.new" "$fixture/live-bridge"
  if _exe_is_deleted "$live_pid" \
      && ! _exe_matches_path "$live_pid" "$fixture/live-bridge"; then
    pass 'a replaced binary is detected as a deleted inode, not matched by path'
  else
    fail "replaced binary: exe=$(command readlink -- "/proc/$live_pid/exe" 2>/dev/null)"
  fi
  command kill "$live_pid" 2>/dev/null || true
  wait "$live_pid" 2>/dev/null || true
  REAL_PROC_STAT=false
else
  printf 'SKIP: no sleep binary to copy; real /proc inode case not exercised\n'
fi

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
