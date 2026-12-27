#!/usr/bin/env bash
# shellcheck disable=SC2154,SC2317 # sourced by both offline operator fixtures
# Exercise mt-admin's actual restart dispatch. Only the init endpoints, PID
# lookup and strict health are simulated. Never invoke a host service manager.
loader_wait() {
  for _ in {1..200}; do
    [[ -f "$TEST_LOADER_DIR/$1" ]] && return 0
    sleep 0.01
  done
  printf 'loader did not signal %s\n' "$1" >&2
  return 1
}

loader_stop() {
  [[ -f "$TEST_LOADER_DIR/ready" ]] || return 0
  : >"$TEST_LOADER_DIR/stop"
  loader_wait stopped || return 1
  rm -f "$TEST_LOADER_DIR"/{ready,close,closed,stop,stopped}
}

loader_close() {
  : >"$TEST_LOADER_DIR/close"
  loader_wait closed
}

loader_restart() {
  local unit="$1" config_path
  printf '%s\n' "$unit" >>"$TEST_LOADER_DIR/restarts"
  [[ "$unit" != "lunarwing-darkirc-adapter-$TEST_TENANT" ]] || return 0
  [[ "$unit" == "lunarwing-darkirc-$TEST_TENANT" ]] || return 1
  loader_stop || return 1
  config_path="$(tenant_state_dir "$TEST_TENANT")/darkirc/darkirc_config.toml"
  TEST_LOADER_DIR="$TEST_LOADER_DIR" TEST_LOADER_MODE="${TEST_LOADER_MODE:-early}" \
    "$DARKIRC_CONFIG_EXEC" "$DARKIRC_RELEASE_DAEMON" --config "$config_path" \
    </dev/null >/dev/null 2>&1 &
  loader_wait ready || return 1
  [[ "$(<"$TEST_LOADER_DIR/ready")" == "$!" ]] || return 1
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
