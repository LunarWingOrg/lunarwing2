#!/usr/bin/env bash
# shellcheck disable=SC2154,SC2317 # sourced by both offline operator fixtures
# Exercise mt-admin's actual restart dispatch. Only the init endpoints, PID
# lookup and strict health are simulated. Never invoke a host service manager.
#
# A loader that never signals readiness is ambiguous on its own: the child may
# have exited (missing interpreter, refused arguments, unparsable input) or it
# may still be running and simply slow. The two are separated here, and the
# child's own stderr is captured and sanitized instead of discarded.

# Bounded, printable, single-line excerpt. Never emits control bytes, newlines
# or unbounded output from a process the harness does not control.
loader_sanitize() {  # <text>
  local text="$1"
  text="$(printf '%s' "$text" | LC_ALL=C tr -c '[:print:]' ' ' | tr -s ' ')"
  printf '%.160s' "${text# }"
}

# True when <pid> is gone, including a zombie the shell has not reaped yet.
# An unreadable /proc entry is NOT treated as gone: that would report a live
# child as an exit and hide a real readiness timeout.
loader_child_gone() {  # <pid>
  local pid="$1" stat_line rest
  kill -0 "$pid" 2>/dev/null || return 0
  stat_line="$(<"/proc/$pid/stat")" || return 1
  rest="${stat_line##*) }"
  [[ "${rest%% *}" == Z ]]
}

# Report a child that exited before signalling <marker>, with its own reason.
loader_report_exit() {  # <pid> <marker>
  local pid="$1" marker="$2" status=0 reason=''
  wait "$pid" 2>/dev/null || status=$?
  [[ ! -s "$TEST_LOADER_DIR/stderr" ]] \
    || reason="$(loader_sanitize "$(head -n 1 "$TEST_LOADER_DIR/stderr")")"
  printf 'loader exited with status %s before signalling %s%s\n' \
    "$status" "$marker" "${reason:+: $reason}" >&2
}

loader_wait() {  # <marker> [pid]
  local marker="$1" pid="${2:-}" attempt
  for attempt in {1..200}; do
    [[ -f "$TEST_LOADER_DIR/$marker" ]] && return 0
    if [[ -n "$pid" ]] && loader_child_gone "$pid"; then
      loader_report_exit "$pid" "$marker"
      return 1
    fi
    sleep 0.01
  done
  printf 'loader did not signal %s in %s attempts (child %s still running)\n' \
    "$marker" 200 "${pid:-unknown}" >&2
  return 1
}

loader_stop() {
  [[ -f "$TEST_LOADER_DIR/ready" ]] || return 0
  : >"$TEST_LOADER_DIR/stop"
  loader_wait stopped || return 1
  rm -f "$TEST_LOADER_DIR"/{ready,close,closed,stop,stopped,stderr}
}

loader_close() {
  : >"$TEST_LOADER_DIR/close"
  loader_wait closed
}

loader_restart() {
  local unit="$1" config_path pid
  printf '%s\n' "$unit" >>"$TEST_LOADER_DIR/restarts"
  [[ "$unit" != "lunarwing-darkirc-adapter-$TEST_TENANT" ]] || return 0
  [[ "$unit" == "lunarwing-darkirc-$TEST_TENANT" ]] || return 1
  loader_stop || return 1
  config_path="$(tenant_state_dir "$TEST_TENANT")/darkirc/darkirc_config.toml"
  : >"$TEST_LOADER_DIR/stderr"
  TEST_LOADER_DIR="$TEST_LOADER_DIR" TEST_LOADER_MODE="${TEST_LOADER_MODE:-early}" \
    "$DARKIRC_CONFIG_EXEC" "$DARKIRC_RELEASE_DAEMON" --config "$config_path" \
    </dev/null >/dev/null 2>"$TEST_LOADER_DIR/stderr" &
  pid="$!"
  loader_wait ready "$pid" || return 1
  [[ "$(<"$TEST_LOADER_DIR/ready")" == "$pid" ]] || return 1
  if [[ "${TEST_LOADER_MODE:-early}" == late ]]; then
    [[ ! -e "$TEST_LOADER_DIR/closed" ]]
  else
    [[ -f "$TEST_LOADER_DIR/closed" ]]
  fi
}

_systemctl_user() {
  [[ "$INIT_SYSTEM" == systemd && "$1" == "$TEST_TENANT" && "$2" == restart ]] || return 1
  loader_restart "${3%.service}"
}
_openrc_service() {
  [[ "$INIT_SYSTEM" == openrc && "$2" == restart ]] || return 1
  loader_restart "$1"
}
darkirc_daemon_pid() {
  [[ "$1" == "$TEST_TENANT" && -s "$TEST_LOADER_DIR/ready" ]] || return 1
  cat "$TEST_LOADER_DIR/ready"
}
darkirc_health_strict() {
  [[ "$1" == "$TEST_TENANT" && -s "$TEST_LOADER_DIR/ready" ]] || return 1
  # Rollback captures and verifies in one command. Close a late reader at
  # its health check, after the observation and before the verdict.
  [[ -f "$TEST_LOADER_DIR/closed" ]] || loader_close
}
