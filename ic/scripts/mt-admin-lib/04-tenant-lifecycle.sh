#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 04-tenant-lifecycle.sh — part of the lunarwing-mt-admin library.
#
# High-level tenant verbs: add/remove/start/stop/restart/upgrade,
# status/list/tokens/doctor, unit-render dispatch, migration + upgrade
# boundary helpers, WeeChat enablement, and tenant writer (DarkIRC) lifecycle.
#
# Sourced by ic/scripts/lunarwing-mt-admin.sh; do not execute directly. The
# composition root defines all constants and `set -euo pipefail` before any
# library is sourced.
#
# Extracted from the v2.0.8.0 monolith (goals item #9), keeping the library
# structure of ref2/sunburst/mtadmin-refactor-v2.0.6.0 per
# docs/proposals/MT-ADMIN-DECOMPOSITION.md. Pure line-range move: no function
# body was rewritten.


cleanup_legacy_weechat() {
  local name="$1"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_init_system
  case "$INIT_SYSTEM" in
    systemd) cleanup_legacy_weechat_systemd "$name" ;;
    openrc) cleanup_legacy_weechat_openrc "$name" ;;
    *) die "unsupported init system: $INIT_SYSTEM" ;;
  esac
}

restart_weechat_adapter() {
  local name="$1"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_init_system
  case "$INIT_SYSTEM" in
    systemd)
      _systemctl_user "$name" restart "lunarwing-weechat-adapter-${name}.service"
      ;;
    openrc)
      _openrc_service "lunarwing-weechat-adapter-${name}" restart
      ;;
    *) die "unsupported init system: $INIT_SYSTEM" ;;
  esac
}

darkirc_service_uses_release_selector() {
  local name="$1" service_path expected command_prefix fragment drop_ins
  ensure_init_system
  darkirc_validate_root_executable "$DARKIRC_CONFIG_EXEC" || return 1
  cmp -s "$SCRIPT_DIR/lunarwing-darkirc-exec.sh" "$DARKIRC_CONFIG_EXEC" || return 1
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    service_path="$(tenant_home "$name")/.config/systemd/user/lunarwing-darkirc-${name}.service"
    expected="ExecStart=$DARKIRC_CONFIG_EXEC $DARKIRC_RELEASE_DAEMON --config $(tenant_state_dir "$name")/darkirc/darkirc_config.toml"
    command_prefix='ExecStart='
  else
    service_path="$OPENRC_INITD_DIR/lunarwing-darkirc-${name}"
    expected="darkirc_command=\"$DARKIRC_RELEASE_DAEMON\""
    command_prefix='darkirc_command='
  fi
  [[ -f "$service_path" && ! -L "$service_path" ]] || return 1
  [[ "$(grep -Fxc -- "$expected" "$service_path")" -eq 1 \
    && "$(grep -Fc -- "$command_prefix" "$service_path")" -eq 1 ]] || return 1
  if [[ "$INIT_SYSTEM" == openrc ]]; then
    [[ "$(grep -Fxc "command=\"$DARKIRC_CONFIG_EXEC\"" "$service_path")" == 1 &&
       "$(grep -c '^command=' "$service_path")" == 1 &&
       "$(grep -Fxc 'command_args="${darkirc_command} ${darkirc_args}"' "$service_path")" == 1 &&
       "$(grep -c '^command_args=' "$service_path")" == 1 ]] || return 1
  fi
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _systemctl_user "$name" daemon-reload >/dev/null || return 1
    fragment="$(_systemctl_user "$name" show --value -p FragmentPath \
      "lunarwing-darkirc-${name}.service" 2>/dev/null)" || return 1
    drop_ins="$(_systemctl_user "$name" show --value -p DropInPaths \
      "lunarwing-darkirc-${name}.service" 2>/dev/null)" || return 1
    # Ignore global admin drop-ins (/usr/lib/systemd/user/service.d/*.conf),
    # which apply to every user service on the host; only tenant/unit-specific
    # drop-ins make the unit stale or unsafe.
    local drop_in
    for drop_in in $drop_ins; do
      case "$drop_in" in
        /usr/lib/systemd/user/service.d/*.conf) ;;
        *) return 1 ;;
      esac
    done
    [[ "$fragment" == "$service_path" ]]
  fi
}

# ISSUE-006: enable_weechat is authoritative for lifecycle, not just health
# classification. disable-weechat stops the optional weechat units and removes
# their boot persistence (ending any systemd restart loop); enable-weechat
# re-enables and starts them. Both are idempotent and tolerate never-rendered
# or missing units on either init system.
weechat_lifecycle_stop_disable() {
  local name="$1"
  case "$INIT_SYSTEM" in
    systemd)
      if ! id -u "$name" >/dev/null 2>&1; then
        say "tenant user '$name' absent; cannot stop/disable WeeChat" >&2
        return 1
      fi
      local user_unit_dir
      user_unit_dir="$(tenant_home "$name")/.config/systemd/user"
      _systemctl_user "$name" show-environment >/dev/null || return 1
      local units=() unit load_state
      for unit in "lunarwing-weechat-adapter-${name}.service" "lunarwing-weechat-${name}.service"; do
        if ! load_state="$(_systemctl_user "$name" show --value -p LoadState "$unit" 2>/dev/null)"; then
          return 1
        fi
        if [[ -f "$user_unit_dir/$unit" || ( -n "$load_state" && "$load_state" != "not-found" ) ]]; then
          units+=("$unit")
        fi
      done
      if ((${#units[@]} > 0)); then
        _systemctl_user "$name" stop "${units[@]}" || return 1
        _systemctl_user "$name" disable "${units[@]}" || return 1
      fi
      say "stopped + disabled lunarwing-weechat{,-adapter}-${name}.service (systemd)"
      ;;
    openrc)
      local svc link runlevel
      for svc in "lunarwing-weechat-adapter-${name}" "lunarwing-weechat-${name}"; do
        if [[ -x "$OPENRC_INITD_DIR/$svc" ]]; then
          _openrc_service "$svc" stop || return 1
        fi
        for link in "$OPENRC_RUNLEVELS_DIR"/*/"$svc"; do
          [[ -e "$link" || -L "$link" ]] || continue
          runlevel="$(basename "$(dirname "$link")")"
          _openrc_update del "$svc" "$runlevel" || return 1
        done
      done
      say "stopped + removed from runlevels: lunarwing-weechat{,-adapter}-${name} (OpenRC)"
      ;;
    *)
      say "weechat lifecycle: unsupported INIT_SYSTEM=$INIT_SYSTEM" >&2
      return 1
      ;;
  esac
}

weechat_lifecycle_enable_start() {
  local name="$1"
  case "$INIT_SYSTEM" in
    systemd)
      if ! id -u "$name" >/dev/null 2>&1; then
        say "tenant user '$name' absent; cannot enable/start WeeChat" >&2
        return 1
      fi
      local user_unit_dir
      user_unit_dir="$(tenant_home "$name")/.config/systemd/user"
      if [[ ! -f "$user_unit_dir/lunarwing-weechat-${name}.service" \
        || ! -f "$user_unit_dir/lunarwing-weechat-adapter-${name}.service" ]]; then
        say "weechat units not rendered for '$name'" >&2
        return 1
      fi
      _systemctl_user "$name" daemon-reload || return 1
      _systemctl_user "$name" enable "lunarwing-weechat-${name}.service" "lunarwing-weechat-adapter-${name}.service" || return 1
      _systemctl_user "$name" start "lunarwing-weechat-${name}.service" || return 1
      _systemctl_user "$name" start "lunarwing-weechat-adapter-${name}.service" || return 1
      say "enabled + started lunarwing-weechat{,-adapter}-${name}.service (systemd)"
      ;;
    openrc)
      if [[ ! -x "$OPENRC_INITD_DIR/lunarwing-weechat-${name}" \
        || ! -x "$OPENRC_INITD_DIR/lunarwing-weechat-adapter-${name}" ]]; then
        say "weechat units not rendered for '$name'" >&2
        return 1
      fi
      _openrc_update add "lunarwing-weechat-${name}" default || return 1
      _openrc_update add "lunarwing-weechat-adapter-${name}" default || return 1
      _openrc_service "lunarwing-weechat-${name}" start || return 1
      _openrc_service "lunarwing-weechat-adapter-${name}" start || return 1
      say "enabled + started lunarwing-weechat{,-adapter}-${name} (OpenRC)"
      ;;
    *)
      say "weechat lifecycle: unsupported INIT_SYSTEM=$INIT_SYSTEM" >&2
      return 1
      ;;
  esac
}

weechat_reconcile_units() {
  local name="$1"
  case "$INIT_SYSTEM" in
    systemd)
      (render_tenant_systemd_units "$name") || return 1
      _systemctl_user "$name" daemon-reload || return 1
      ;;
    openrc)
      (render_tenant_openrc_units "$name") || return 1
      ;;
    *)
      say "weechat lifecycle: unsupported INIT_SYSTEM=$INIT_SYSTEM" >&2
      return 1
      ;;
  esac
}

set_tenant_weechat_enabled() {
  local name="$1" enabled="$2"
  with_tenant_lifecycle_lock "$name" _set_tenant_weechat_enabled_locked "$name" "$enabled"
}

_set_tenant_weechat_enabled_locked() {
  local name="$1" enabled="$2"
  case "$enabled" in true|false) ;; *) return 2 ;; esac

  ensure_init_system || return 1
  if [[ "$enabled" == "false" ]]; then
    # Stop first: health must not mask a unit until init confirms that its
    # process and boot persistence are gone.
    weechat_lifecycle_stop_disable "$name" || return 1
    ports_set_weechat "$name" false || return 1
    if ! weechat_reconcile_units "$name"; then
      # Reconciliation failed after the flag changed. Restore fail-loud health
      # semantics and make a best effort to restore the prior unit graph.
      say "disabled WeeChat unit reconciliation failed; restoring enabled flag" >&2
      ports_set_weechat "$name" true \
        || say "WARNING: failed to restore enable_weechat=true for '$name'" >&2
      weechat_reconcile_units "$name" \
        || say "WARNING: failed to restore enabled WeeChat units for '$name'" >&2
      return 1
    fi
    return 0
  fi

  # Enabled is fail-loud: health remains critical if rendering or startup fails.
  ports_set_weechat "$name" true || return 1
  weechat_reconcile_units "$name" || return 1
  weechat_lifecycle_enable_start "$name" || return 1
}

# WI#1300: resolve every worker lane ONCE and hand the decisions to the writer
# consumers, so one pass cannot read the registry twice and act on two different
# answers (a first read that confirms and a second that cannot). This is the
# canonical WI#1293 all-lane resolver — the same contract, the same refusal
# message and the same no-partial-choices rule — read for the INIT_SYSTEM this
# host actually runs, so the writer pass never re-implements the gate. The
# status is the canonical gate's: 0 confirmed, 2 unconfirmable.
tenant_writer_selection() {  # <tenant> <associative array> <error_out>
  tenant_worker_selection "$1" "$2" "$3" "${INIT_SYSTEM:-}"
}

# List services that can mutate a migration snapshot. PostgreSQL remains
# running so export can take a consistent pg_dump after quiescence.
#
# WI#1300: if selection is unknown, list all potential worker units and
# return 2. Callers that already checked selection use the helper below.
tenant_writer_services() {  # <tenant>
  local name="$1" error
  local -A choices=()
  local status=0
  tenant_writer_selection "$name" choices error || status=$?
  _tenant_writer_services_with "$name" choices
  return "$status"
}

# List selected and paused workers. A missing decision includes the lane
# because the resolver clears the entire array on an unknown selection.
_tenant_writer_services_with() {  # <tenant> <selection array name>
  local name="$1"
  local -n _writer_lanes="$2"
  printf '%s\n' "lunarwing-${name}" "xmpp-bridge-${name}"
  tenant_proxy_enabled "$name" && printf '%s\n' "lunarwing-proxy-${name}"
  if tenant_weechat_enabled "$name"; then
    printf '%s\n' "lunarwing-weechat-adapter-${name}" "lunarwing-weechat-${name}"
  fi
  if tenant_darkirc_enabled "$name"; then
    printf '%s\n' "lunarwing-darkirc-adapter-${name}" "lunarwing-darkirc-${name}"
  fi
  if tenant_vision_local "$name"; then
    [[ "$INIT_SYSTEM" != openrc ]] || printf '%s\n' "lunarwing-vision-${name}-sup"
    printf '%s\n' "lunarwing-vision-${name}"
  fi
  local worker task_container
  for worker in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    task_container="$(worker_task_container_name "$worker" "$name")"
    if [[ "${_writer_lanes[$worker]:-true}" != false ]]; then
      printf '%s\n' "lunarwing-${worker}-${name}" "$task_container"
      [[ "$INIT_SYSTEM" != openrc ]] || printf '%s\n' "lunarwing-${worker}-${name}-sup" "${task_container}-sup"
    elif [[ "$INIT_SYSTEM" == openrc ]]; then
      # A deselected worker may still have an old init script/supervisor.
      # Export must inspect it even though the registry no longer selects it.
      [[ ! -x "$OPENRC_INITD_DIR/lunarwing-${worker}-${name}" ]] \
        || printf '%s\n' "lunarwing-${worker}-${name}"
      [[ ! -x "$OPENRC_INITD_DIR/lunarwing-${worker}-${name}-sup" ]] \
        || printf '%s\n' "lunarwing-${worker}-${name}-sup"
      [[ ! -x "$OPENRC_INITD_DIR/${task_container}" ]] || printf '%s\n' "$task_container"
      [[ ! -x "$OPENRC_INITD_DIR/${task_container}-sup" ]] || printf '%s\n' "${task_container}-sup"
    fi
  done
}

tenant_writer_containers() {
  local name="$1" worker
  for worker in pebble opencode kimi opencode2 lunardepth; do
    printf 'lunarwing-%s-%s\n' "$worker" "$name"
    worker_task_container_name "$worker" "$name"
  done
  tenant_vision_local "$name" && printf 'lunarwing-vision-%s\n' "$name"
}

container_name_list_has() {
  local names="$1" expected="$2" current
  while IFS= read -r current; do
    [[ "$current" == "$expected" ]] && return 0
  done <<<"$names"
  return 1
}

# Stop selected workers, including paused ones. On OpenRC, also stop stale
# supervisors for deselected workers with executable init scripts.
_stop_tenant_writer_lanes() {  # <tenant> <selection array name>
  local name="$1" worker container
  local -n _stop_lanes="$2"
  for worker in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    container="$(worker_task_container_name "$worker" "$name")"
    if [[ "${_stop_lanes[$worker]:-true}" != false ]] \
        || { [[ "$INIT_SYSTEM" == openrc ]] \
          && { [[ -x "$OPENRC_INITD_DIR/lunarwing-${worker}-${name}" ]] \
            || [[ -x "$OPENRC_INITD_DIR/lunarwing-${worker}-${name}-sup" ]] \
            || [[ -x "$OPENRC_INITD_DIR/${container}" ]] \
            || [[ -x "$OPENRC_INITD_DIR/${container}-sup" ]]; }; }; then
      stop_worker "$name" "$worker"
    fi
  done
}

# WI#1300: the unit list and worker stop loop used separate selection reads.
# An unknown result could omit systemd units or skip a worker stop even
# though the container sweep still covered every lane. OpenRC also checked
# for executable init scripts and could still stop an installed supervisor.
# Confirm every lane before the first stop and reuse those decisions.
stop_tenant_writers() {
  local name="$1" service state rc container names running writer_rc
  local selection_error
  local -A writer_lanes=()
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_init_system
  if ! tenant_writer_selection "$name" writer_lanes selection_error; then
    die "$selection_error; refusing to stop writers for tenant '$name' (repair the ports registry, then retry)"
  fi
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    # WI#731: a dead user manager owns no running unit (systemd tears the user
    # slice down with it), and its bus cannot answer is-active. Skip the unit
    # half instead of failing per writer; the container half below stays
    # authoritative.
    if _tenant_user_manager_gate "$name" report; then
      while IFS= read -r service; do
        rc=0
        state="$(_systemctl_user "$name" is-active "${service}.service" 2>/dev/null)" || rc=$?
        case "$state" in
          active|activating|reloading|deactivating)
            _systemctl_user "$name" stop "${service}.service" >/dev/null \
              || die "failed to stop writer ${service}.service" ;;
          inactive|dead|failed|maintenance) ;;
          unknown) [[ "$rc" -eq 4 ]] || die "could not inspect writer ${service}.service" ;;
          *) [[ "$rc" -eq 4 ]] || die "could not classify writer ${service}.service state '$state'" ;;
        esac
      done < <(_tenant_writer_services_with "$name" writer_lanes)
    fi
  else
    while IFS= read -r service; do
      # stop_worker handles worker units AND removes their supervisor's boot
      # links. Do not stop them here first: a second rc-service stop can fail
      # when the unit is already stopped.
      case "$service" in
        "lunarwing-pebble-${name}"|"lunarwing-pebble-${name}-sup"|\
        "lunarwing-pebble-task-${name}"|"lunarwing-pebble-task-${name}-sup"|\
        "lunarwing-opencode-${name}"|"lunarwing-opencode-${name}-sup"|\
        "lunarwing-opencode-task-${name}"|"lunarwing-opencode-task-${name}-sup"|\
        "lunarwing-kimi-${name}"|"lunarwing-kimi-${name}-sup"|\
        "lunarwing-kimi-task-${name}"|"lunarwing-kimi-task-${name}-sup"|\
        "lunarwing-opencode2-${name}"|"lunarwing-opencode2-${name}-sup"|\
        "lunarwing-opencode2-task-${name}"|"lunarwing-opencode2-task-${name}-sup") continue ;;
      esac
      [[ -x "$OPENRC_INITD_DIR/$service" ]] || continue
      _openrc_service "$service" stop >/dev/null 2>&1 \
        || _openrc_service "$service" status 2>&1 | grep -Eqi 'stopped|inactive|dead' \
        || die "failed to stop writer $service"
    done < <(_tenant_writer_services_with "$name" writer_lanes)
  fi

  _stop_tenant_writer_lanes "$name" writer_lanes
  stop_tenant_vision "$name"

  ensure_container_runtime
  names="$(_ctr "$name" ps -a --format '{{.Names}}' 2>/dev/null)" \
    || die "could not inspect tenant container store"
  while IFS= read -r container; do
    container_name_list_has "$names" "$container" || continue
    running="$(_ctr_inspect "$name" -f '{{.State.Running}}' "$container" 2>/dev/null)" \
      || die "could not inspect writer container $container"
    case "$running" in
      true) _ctr "$name" stop --time 0 "$container" >/dev/null \
        || die "failed to stop writer container $container" ;;
      false) ;;
      *) die "could not classify writer container $container" ;;
    esac
  done < <(tenant_writer_containers "$name")

  writer_rc=0
  await_writer_quiescence "$name" || writer_rc=$?
  case "$writer_rc" in
    0) ;;
    1) die "tenant '$name' still has active writers after stop" ;;
    *) die "could not verify writer quiescence for tenant '$name'" ;;
  esac
  say "tenant writers stopped for $name (PostgreSQL left running)"
}

# Returns 0 when any writer is active, 1 when all are stopped/absent, and 2
# when state cannot be classified safely.
tenant_writers_active() {
  local name="$1" service state rc container running names
  local selection_error
  local -A writer_lanes=()
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || return 2
  ensure_init_system || return 2
  # WI#1300: an unconfirmable selection makes this probe UNKNOWN (2), never
  # "stopped". The writer list now includes an unconfirmable lane, but a
  # selection nobody can confirm cannot prove that list is complete, and
  # "stopped" is the verdict export-tenant acts on. Resolve once, refuse here.
  if ! tenant_writer_selection "$name" writer_lanes selection_error; then
    say "$selection_error; cannot classify tenant writers for '$name'" >&2
    return 2
  fi
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    # WI#731: a dead user manager's units are gone with it, so the unit half
    # has nothing active to report; the container half below decides.
    if _tenant_user_manager_gate "$name" report; then
      while IFS= read -r service; do
        rc=0
        state="$(_systemctl_user "$name" is-active "${service}.service" 2>/dev/null)" || rc=$?
        case "$state" in
          active|activating|reloading|deactivating) return 0 ;;
          inactive|dead|failed|maintenance) ;;
          unknown) [[ "$rc" -eq 4 ]] || return 2 ;;
          *) [[ "$rc" -eq 4 ]] || return 2 ;;
        esac
      done < <(_tenant_writer_services_with "$name" writer_lanes)
    fi
  else
    while IFS= read -r service; do
      [[ -x "$OPENRC_INITD_DIR/$service" ]] || continue
      rc=0
      state="$(_openrc_service "$service" status 2>&1)" || rc=$?
      [[ "$rc" -ne 125 ]] || return 2
      case "$state" in
        # WI#137: the WeeChat unit reports "session is up" / "session is not
        # running" instead of the standard started/stopped wording. "not
        # running" must classify as STOPPED — the substring "running" alone
        # made every stopped WeeChat tenant (starforce) report an active
        # writer forever. Mirror openrc_service_state's special case.
        *"session is up"*) return 0 ;;
        *"session is not running"*) ;;
        # A crashed supervised service is not writing (supervise-daemon gave
        # up respawning); the container branch below is authoritative for the
        # containers themselves.
        *stopped*|*inactive*|*dead*|*crashed*) ;;
        # Transitional states (supervise-daemon teardown is asynchronous) still
        # count as active so the bounded quiesce-wait keeps polling until they
        # settle instead of misclassifying a mid-stop service as quiesced.
        *started*|*running*|*active*|*starting*|*stopping*) return 0 ;;
        *) [[ "$rc" -eq 3 ]] || return 2 ;;
      esac
    done < <(_tenant_writer_services_with "$name" writer_lanes)
  fi

  # WI#133/#134 follow-up: the respawn defect this check defends against needs a
  # working container runtime. When none is present (uninstalled, broken, or a
  # daemon-only tenant), zero writer containers can exist or respawn, so absence
  # is "quiesced" — not "unclassifiable". Still fail closed when a runtime exists
  # but its introspection fails (a live runtime could respawn writers).
  local rt
  rt="$(detect_container_runtime 2>/dev/null || true)"
  if [[ -z "$rt" ]]; then
    return 1
  fi
  # Reuse the result so _ctr's own ensure_container_runtime does not re-detect.
  CONTAINER_RT="$rt"
  ensure_container_runtime || return 2
  names="$(_ctr "$name" ps -a --format '{{.Names}}' 2>/dev/null)" || return 2
  while IFS= read -r container; do
    container_name_list_has "$names" "$container" || continue
    running="$(_ctr_inspect "$name" -f '{{.State.Running}}' "$container" 2>/dev/null)" \
      || return 2
    [[ "$running" != true ]] || return 0
    [[ "$running" == false ]] || return 2
  done < <(tenant_writer_containers "$name")
  return 1
}

# WI#137: supervise-daemon teardown is asynchronous — after the stop sequence a
# writer container can still report Running=true for a few seconds while its
# supervisor finishes killing it, which made the immediate quiescence check die
# with "still has active writers" on healthy OpenRC stops. Poll the check for a
# bounded window (1s interval, default 30s deadline, env-overridable) and only
# fail when a writer is STILL active after the deadline. Unclassifiable state
# (rc 2) keeps failing closed immediately: a live runtime could respawn writers.
#
# Returns 0 when quiesced within the window, 1 when writers stayed active, and
# 2 when state could not be classified.
await_writer_quiescence() {
  local name="$1" interval="${LUNARWING_MT_QUIESCE_INTERVAL:-1}" \
    deadline="${LUNARWING_MT_QUIESCE_DEADLINE:-30}" rc=0 elapsed=0
  name="$(sanitize_name "$name")"
  while true; do
    rc=0
    tenant_writers_active "$name" || rc=$?
    case "$rc" in
      0) ;;
      1) return 0 ;;
      *) return 2 ;;
    esac
    if (( elapsed >= deadline )); then
      say "tenant '$name' still has active writers after ${deadline}s of quiesce polling" >&2
      return 1
    fi
    sleep "$interval"
    elapsed=$((elapsed + interval))
  done
}

tenant_writers_probe_status() {
  local rc=0
  tenant_writers_active "$1" || rc=$?
  case "$rc" in
    0) return 0 ;;
    1) return 10 ;;
    *) return 2 ;;
  esac
}

# Diagnostic-only in Stage A. Both init-managed services and authenticated
# adapter connectivity must be healthy; this does not activate an exchange.
darkirc_health_strict() {
  local name="$1" attempts="${2:-10}" quiet="${3:-false}"
  local adapter_port env_path secret response attempt
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || return 1
  tenant_darkirc_enabled "$name" || return 1
  ensure_init_system

  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _systemctl_user "$name" is-active --quiet "lunarwing-darkirc-${name}.service" \
      || return 1
    _systemctl_user "$name" is-active --quiet "lunarwing-darkirc-adapter-${name}.service" \
      || return 1
  else
    _openrc_service "lunarwing-darkirc-${name}" status >/dev/null 2>&1 || return 1
    _openrc_service "lunarwing-darkirc-adapter-${name}" status >/dev/null 2>&1 || return 1
  fi

  adapter_port="$(ports_get "$name" darkirc_adapter 2>/dev/null || true)"
  [[ "$adapter_port" =~ ^[0-9]+$ ]] || return 1
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  secret="$(read_tenant_env_value \
    "$name" "$env_path" DARKIRC_ADAPTER_SECRET 2>/dev/null)" || return 1
  [[ -n "$secret" ]] || return 1
  # WI#1014: --header @- parses stdin by line, so a CR/LF in the tenant-owned
  # token would add a header line to root's request. Refuse it.
  header_value_is_single_line "Authorization: Bearer ${secret}" || return 1
  require_cmd curl
  require_cmd jq

  for ((attempt = 1; attempt <= attempts; attempt++)); do
    response="$(printf 'Authorization: Bearer %s\n' "$secret" | \
      curl -fsS --max-time 2 --header @- \
        "http://127.0.0.1:${adapter_port}/health" 2>/dev/null || true)"
    if jq -e '(.status == "ok") and (.irc_connected == true)' <<<"$response" \
      >/dev/null 2>&1; then
      [[ "$quiet" == true ]] || say "strict DarkIRC health passed for $name"
      return 0
    fi
    [[ "$attempt" -lt "$attempts" ]] && sleep 1
  done
  say "strict DarkIRC health failed for $name" >&2
  return 1
}

# ── Stage B operator activation ───────────────────────────────────────────
# Health and loaded configuration are two separate gates. A healthy service
# can still be running a configuration that predates the activation write, so
# strict health alone must never promote a contact to LocallyActivated. The
# adapter's /health carries no loaded-config fingerprint at all, so the
# configuration evidence is collected here, independently, from the daemon
# process itself.

# Print the PID of the tenant's running DarkIRC daemon, or fail.
#
# On systemd this is the unit's MainPID read through the tenant user manager
# (never the system bus). On OpenRC the pidfile holds the supervisor's PID, so
# the daemon PID comes from supervise-daemon's own child_pid record. The PID
# must belong to the tenant and /proc/<pid>/exe must be the pinned immutable
# release daemon; a stale or replaced executable fails closed.
darkirc_daemon_pid() {
  local name="$1" svc="lunarwing-darkirc-$1" pid
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || return 1
  tenant_darkirc_enabled "$name" || return 1
  ensure_init_system
  darkirc_resolve_release || return 1
  [[ -x "$DARKIRC_RELEASE_DAEMON" ]] || return 1

  if [[ "$INIT_SYSTEM" == openrc ]]; then
    local record="${RC_SVCDIR:-/run/openrc}/options/${svc}/child_pid"
    [[ -r "$record" ]] || return 1
    pid="$(cat -- "$record" 2>/dev/null | _daemon_pid_read_record)" || return 1
  else
    pid="$(_systemctl_user "$name" show "${svc}.service" -p MainPID --value 2>/dev/null \
      | _daemon_pid_read_record)" || return 1
  fi

  [[ -d "/proc/$pid" ]] || return 1
  [[ "$(stat -c %u "/proc/$pid" 2>/dev/null || echo -1)" == "$(id -u "$name")" ]] || return 1
  _exe_matches_path "$pid" "$DARKIRC_RELEASE_DAEMON" || return 1
  printf '%s\n' "$pid"
}

# Print "<device>:<inode>:<ctime-ns>" for one regular file, or fail.
#
# Both fields come from a single stat buffer, so they describe one observed
# generation. ctime is the unforgeable half: unlike mtime it cannot be set
# backwards by an unprivileged or root caller with `touch -d`.
darkirc_config_identity() {  # <path>
  local path="$1" identity ns
  [[ -f "$path" && ! -L "$path" ]] || return 1
  identity="$(LC_ALL=C stat -c '%d:%i %.9Z' -- "$path" 2>/dev/null)" || return 1
  [[ "$identity" =~ ^[0-9]+:[0-9]+[[:space:]][0-9]+(\.[0-9]{1,9})?$ ]] || return 1
  ns="$(darkirc_timestamp_ns "${identity##* }")" || return 1
  printf '%s:%s\n' "${identity%% *}" "$ns"
}

# ── The intended configuration generation, recorded across the restart ─────
#
# Kumo 36984: a daemon that parses its configuration and closes it leaves no
# descriptor, so the digest leg used to degrade to hashing whatever bytes sat
# at the path, and the ordering leg only proved "the file changed before the
# process started". An attacker with write access to the tenant's own DarkIRC
# state directory could therefore forge the file BEFORE the restart and have
# the forged bytes certified as the configuration the daemon loaded.
#
# The record below closes that. mt-admin runs as root and performs the restart
# itself, so it can observe the configuration generation on both sides of that
# restart and keep the observation in state the tenant cannot reach. The
# confirmation then compares the running daemon against that record instead of
# trusting the path's current bytes.
#
# Only a complete sequence for this scope and exchange is evidence:
#   intended file <dev:ino:ctime_ns> <digest> <observation_ns>:<tx:deadline|rollback>
#   after    file <dev:ino:ctime_ns> <digest> 0
#   loaded   fd   <dev:ino:ctime_ns> <digest> <pid>:<start_ticks>
# `loaded closed - - <pid>` records unavailable evidence (0 for no PID).

# Print the directory holding the admin-owned activation generation records.
darkirc_generation_record_dir() {
  printf '%s\n' "${DARKIRC_WRITER_LOCK_DIR:-${LUNARWING_MT_LOCK_ROOT:-/run/lunarwing/mt-admin}/darkirc}"
}

# Print the record path for one exchange, or fail.
#
# The exchange ID is validated before it is used to build a path, so an
# operator-supplied value can never escape the record directory.
darkirc_generation_record_path() {  # <exchange-id>
  local exchange_id="$1"
  [[ "$exchange_id" =~ ^[0-9a-f]{32}$ ]] || return 1
  [[ "$exchange_id" != "00000000000000000000000000000000" ]] || return 1
  [[ "$DARKIRC_WRITER_SCOPE" =~ ^[0-9a-f]{32}$ ]] || return 1
  printf '%s/activation-%s-%s.generation\n' "$(darkirc_generation_record_dir)" \
    "$DARKIRC_WRITER_SCOPE" "$exchange_id"
}

# Fail unless the record directory exists and is safe for root-owned state.
#
# `_lw_lock_dir_prepare` creates the leaf 0700 root-owned when it is missing
# and refuses an existing directory another account could write to, so a tenant
# can neither pre-create the directory nor plant a record inside it.
darkirc_generation_record_dir_ready() {
  # Contain its fatal refusal so the activation caller can report recovery.
  ( _lw_lock_dir_prepare "$(darkirc_generation_record_dir)" 700 )
}

# Print "<identity> <digest>" for the file at <path>, or fail.
#
# Both values describe one observed generation: the identity comes from a single
# stat buffer and the digest is taken from that same file, so a caller can
# compare a whole pair and know the two halves belong together.
darkirc_config_generation() {  # <path>
  local path="$1" identity digest
  identity="$(darkirc_config_identity "$path")" || return 1
  digest="$(sha256sum -- "$path" 2>/dev/null)" || return 1
  [[ "$(darkirc_config_identity "$path")" == "$identity" ]] || return 1
  [[ "$digest" =~ ^([0-9a-f]{64})[[:space:]] ]] || return 1
  printf '%s sha256:%s\n' "$identity" "${BASH_REMATCH[1]}"
}

# Both capture and confirmation must see this daemon invocation, started
# strictly after the last configuration change. Print the descriptor to hash
# for managed units, or "scan" for a legacy direct-path invocation.
darkirc_config_process_matches() {  # <pid> <path> <identity> [earliest-ns]
  local pid="$1" path="$2" identity="$3" earliest="${4:-0}" started_at
  local input=scan arg
  local -a argv=()
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  mapfile -d '' -t argv <"/proc/$pid/cmdline" || return 1
  [[ ${#argv[@]} -ge 3 && "${argv[-2]}" == --config ]] || return 1
  for arg in "${argv[@]:1:${#argv[@]}-3}"; do
    case "$arg" in --|--config|--config=*|-c*) return 1 ;; esac
  done
  if [[ "${argv[-1]}" == /proc/self/fd/3 ]]; then
    # The launcher made this descriptor the parser's actual input. An
    # unrelated open descriptor cannot substitute for a different --config.
    [[ "$(stat -Lc '%d:%i' "/proc/$pid/fd/3" 2>/dev/null)" == "${identity%:*}" ]] || return 1
    input=3
  else
    # Older units can only supply evidence while the parser still has it open.
    [[ "${argv[-1]}" == "$path" ]] || return 1
  fi
  started_at="$(darkirc_process_start_time_ns "$pid")" || return 1
  [[ "$started_at" =~ ^[0-9]+$ && "$earliest" =~ ^([1-9][0-9]{18}|0)$ ]] || return 1
  (( started_at > ${identity##*:} && started_at > earliest )) || return 1
  [[ "$(darkirc_config_identity "$path")" == "$identity" ]] || return 1
  printf '%s\n' "$input"
}

darkirc_daemon_config_generation() {  # <pid> <path>
  local pid="$1" path="$2" identity digest input
  identity="$(darkirc_config_identity "$path")" || return 1
  input="$(darkirc_config_process_matches "$pid" "$path" "$identity")" || return 1
  digest="$(darkirc_daemon_config_fd_digest "$pid" "${identity%:*}" "$input")" || return 1
  [[ "$(darkirc_config_identity "$path")" == "$identity" ]] || return 1
  [[ "$digest" =~ ^([0-9a-f]{64})[[:space:]] ]] || return 1
  printf '%s sha256:%s\n' "$identity" "${BASH_REMATCH[1]}"
}

# Append one fixed-shape line to an exchange's record, or fail.
#
# The write goes through a temporary file in the same directory and is renamed
# into place, so a crash leaves either the previous record or the new one and
# never a half-written line the confirmation would have to guess about.
darkirc_generation_record_append() {  # <exchange-id> <kind> <subject> <pair> <stamp>
  local exchange_id="$1" kind="$2" subject="$3" pair="$4" stamp="$5"
  local path identity digest tmp
  path="$(darkirc_generation_record_path "$exchange_id")" || return 1
  case "$kind:$subject" in
    intended:file) [[ "$stamp" =~ ^[1-9][0-9]{18}:([0-9a-f]{32}:[1-9][0-9]*|rollback)$ ]] || return 1 ;;
    after:file) [[ "$stamp" == 0 ]] || return 1 ;;
    loaded:fd) [[ "$stamp" =~ ^[1-9][0-9]*:[0-9]+$ ]] || return 1 ;;
    loaded:closed) [[ "$stamp" =~ ^[0-9]+$ ]] || return 1 ;;
    *) return 1 ;;
  esac
  identity="${pair%% *}"
  digest="${pair##* }"
  # A `closed` subject carries no observation at all, so its two halves are
  # placeholders. Every other subject must name a real generation.
  if [[ "$subject" == closed ]]; then
    [[ "$identity" == - && "$digest" == - ]] || return 1
  else
    [[ "$identity" =~ ^[0-9]+:[0-9]+:[0-9]+$ ]] || return 1
    [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
  fi
  darkirc_generation_record_dir_ready || return 1
  [[ ! -L "$path" && ( ! -e "$path" || -f "$path" ) ]] || return 1
  tmp="$(mktemp "$path.tmp.XXXXXX")" || return 1
  # A new activation or rollback starts a fresh observation. Never complete
  # a partial record with rows left over from an earlier restart.
  if [[ "$kind" != intended && -f "$path" ]] && ! cat -- "$path" >"$tmp" 2>/dev/null; then
    rm -f -- "$tmp"
    return 1
  fi
  if ! printf '%s %s %s %s %s\n' \
    "$kind" "$subject" "$identity" "$digest" "$stamp" >>"$tmp"; then
    rm -f -- "$tmp"
    return 1
  fi
  if ! chmod 0600 -- "$tmp" || ! mv -fT -- "$tmp" "$path"; then
    rm -f -- "$tmp"
    return 1
  fi
}

# Record the generation mt-admin intends the restart it is about to perform to
# load. The caller holds the DarkIRC writer lock and has already verified the
# tenant and scope, so the record is scoped to that exchange.
darkirc_generation_record_intended() {  # <exchange-id> <config-path> <digest> <tx:deadline|rollback>
  local exchange_id="$1" config_path="$2" expected="$3" intent="$4" pair
  pair="$(darkirc_config_generation "$config_path")" || return 1
  # A change between the journal commit and the operator's first observation
  # cannot redefine what the helper actually asked the daemon to load.
  [[ "${pair##* }" == "$expected" ]] || return 1
  darkirc_generation_record_append "$exchange_id" intended file "$pair" "$(date +%s%N):$intent"
}

# Record the generation on disk immediately after the restart mt-admin performed.
#
# Kumo 36984: this is what makes the record an observation rather than a
# re-derivation. A confirmation that re-hashes the path would certify whatever
# bytes are there now; a confirmation that compares root's own before/after
# observations certifies only a generation that did not change across the
# restart window. When the two differ, the file moved while the service was
# being restarted and no claim about what the daemon loaded can be made.
darkirc_generation_record_after() {  # <exchange-id> <config-path>
  local exchange_id="$1" config_path="$2" pair
  pair="$(darkirc_config_generation "$config_path")" || return 1
  darkirc_generation_record_append "$exchange_id" after file "$pair" 0
}

# Record the generation the daemon's own descriptor holds after the restart.
#
# With the managed launcher the input descriptor survives parser closure.
# A missing observation (including a closed legacy loader) remains unavailable.
# Only the restart writer calls this; confirmation never re-samples the digest.
darkirc_generation_record_loaded() {  # <exchange-id> <config-path> <pid>
  local exchange_id="$1" config_path="$2" pid="$3" pair ticks
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  if ticks="$(darkirc_process_start_ticks "$pid" 2>/dev/null)" &&
      pair="$(darkirc_daemon_config_generation "$pid" "$config_path" 2>/dev/null)" &&
      [[ "$(darkirc_process_start_ticks "$pid" 2>/dev/null)" == "$ticks" ]]; then
    darkirc_generation_record_append "$exchange_id" loaded fd "$pair" "$pid:$ticks"
  else
    darkirc_generation_record_append "$exchange_id" loaded closed "-" "$pid"
  fi
}

# Decide whether the running daemon provably holds the intended generation.
#
# Kumo 36984: the confirmation may only promote `LocallyActivated` on evidence
# that does not depend on the path's current bytes. That means all of:
#
#   * a record survives for this exchange, written by mt-admin around the
#     restart it performed itself;
#   * the generation observed before that restart and the one observed after it
#     are the same generation, so nothing moved while the service was coming up;
#   * the daemon's own descriptor holds that same generation, which is the only
#     independent evidence of what the process loaded.
#
# Prints `match <intent> <digest>`, `mismatch <digest>` or nothing. Nothing is the
# BJR-4 outcome — evidence is unavailable, which is not a failed health check —
# and the caller keeps the intent recoverable. `mismatch` is a proven
# difference, and only that reaches the contact-only rollback.
darkirc_generation_verdict() {  # <tenant> <exchange-id> [rollback]
  local name="$1" exchange_id="$2" path config_path identity intended_digest observed
  local loaded_digest pid ticks intent
  local -a rows=()
  path="$(darkirc_generation_record_path "$exchange_id")" || return 1
  [[ -f "$path" && ! -L "$path" ]] || return 1
  mapfile -t rows <"$path" || return 1
  [[ ${#rows[@]} == 3 ]] || return 1
  [[ "${rows[0]}" =~ ^intended\ file\ ([0-9]+:[0-9]+:[0-9]+)\ (sha256:[0-9a-f]{64})\ ([1-9][0-9]{18}):([0-9a-f]{32}:[1-9][0-9]*|rollback)$ ]] || return 1
  identity="${BASH_REMATCH[1]}"
  intended_digest="${BASH_REMATCH[2]}"
  observed="${BASH_REMATCH[3]}"
  intent="${BASH_REMATCH[4]}"
  if [[ "${3:-}" == rollback ]]; then
    [[ "$intent" == rollback ]] || return 1
  else
    [[ "$intent" != rollback ]] || return 1
  fi
  [[ "${rows[1]}" == "after file $identity $intended_digest 0" ]] || return 1
  [[ "${rows[2]}" =~ ^loaded\ fd\ ([0-9]+:[0-9]+:[0-9]+)\ (sha256:[0-9a-f]{64})\ ([1-9][0-9]*):([0-9]+)$ ]] || return 1
  [[ "${BASH_REMATCH[1]}" == "$identity" ]] || return 1
  loaded_digest="${BASH_REMATCH[2]}"
  pid="${BASH_REMATCH[3]}"
  ticks="${BASH_REMATCH[4]}"
  config_path="$(tenant_state_dir "$name")/darkirc/darkirc_config.toml"
  [[ "$pid" == "$(darkirc_daemon_pid "$name")" ]] || return 1
  darkirc_config_process_matches "$pid" "$config_path" "$identity" "$observed" >/dev/null || return 1
  [[ "$(darkirc_process_start_ticks "$pid")" == "$ticks" ]] || return 1
  if [[ "$loaded_digest" == "$intended_digest" ]]; then
    printf 'match %s %s\n' "$intent" "$intended_digest"
    return 0
  fi
  printf 'mismatch %s\n' "$loaded_digest"
  return 0
}

# Remove one exchange's record. A missing record is not an error.
darkirc_generation_record_clear() {  # <exchange-id>
  local path
  path="$(darkirc_generation_record_path "$1")" || return 1
  [[ ! -L "$path" ]] || return 1
  rm -f -- "$path"
}

# Diagnostic read using the same argv, ordering and descriptor checks as the
# operator's capture. This alone cannot prove an activation restart.
darkirc_loaded_config_digest() {
  local name="$1" pid config_path pair
  config_path="$(tenant_state_dir "$name")/darkirc/darkirc_config.toml"
  pid="$(darkirc_daemon_pid "$name")" || return 1
  pair="$(darkirc_daemon_config_generation "$pid" "$config_path")" || return 1
  printf '%s\n' "${pair##* }"
}

# Print the sha256sum line for the descriptor <pid> holds on <device:inode>.
#
# Selection is by inode identity, never by readlink's path string: once the
# configuration has been atomically replaced, the daemon's surviving descriptor
# renders as "<path> (deleted)", which a path-string match would miss, and the
# caller would then hash the replacement's bytes as if the daemon loaded them.
# /proc/<pid>/fd/<n> still resolves to the unlinked inode, so identity is the
# only sound discriminator. Descriptors that cannot be stat'd (sockets, pipes,
# anonymous inodes) simply do not match.
darkirc_daemon_config_fd_digest() {  # <pid> <device:inode> <3|scan>
  local pid="$1" wanted="$2" input="$3" link candidate digest
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  [[ "$wanted" =~ ^[0-9]+:[0-9]+$ ]] || return 1
  for link in "/proc/$pid/fd/"*; do
    [[ "$input" == scan || "${link##*/}" == "$input" ]] || continue
    candidate="$(stat -Lc '%d:%i' -- "$link" 2>/dev/null || true)"
    [[ "$candidate" == "$wanted" ]] || continue
    digest="$(sha256sum -- "$link" 2>/dev/null)" || return 1
    [[ "$(stat -Lc '%d:%i' -- "$link" 2>/dev/null)" == "$wanted" ]] || return 1
    printf '%s\n' "$digest"
    return 0
  done
  return 1
}

# Print a POSIX timestamp as epoch nanoseconds, or fail.
darkirc_timestamp_ns() {
  local value="$1" seconds fraction
  [[ "$value" =~ ^([0-9]+)(\.([0-9]{1,9}))?$ ]] || return 1
  seconds="${BASH_REMATCH[1]}"
  fraction="${BASH_REMATCH[3]:-}"
  fraction="${fraction}000000000"
  fraction="${fraction:0:9}"
  printf '%s\n' "$((10#$seconds * 1000000000 + 10#$fraction))"
}

# PID plus field 22 identifies the process across separate operator commands.
darkirc_process_start_ticks() {
  local pid="$1" stat_line rest ticks
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  stat_line="$(<"/proc/$pid/stat")" || return 1
  # Drop through the last ')' so a comm containing spaces or parentheses
  # cannot shift the field count.
  rest="${stat_line##*) }"
  # `rest` now starts at field 3 (state); starttime is field 22, so 20 more.
  ticks="$(awk '{ print $20; exit }' <<<"$rest")"
  [[ "$ticks" =~ ^[0-9]+$ ]] || return 1
  printf '%s\n' "$ticks"
}

# Read realtime first and allow for /proc/uptime truncating a centisecond.
# The lower bound must strictly exceed ctime, even near a clock tick.
darkirc_process_start_time_ns() {
  local ticks hz realtime_ns uptime uptime_ns tick_ns
  ticks="$(darkirc_process_start_ticks "$1")" || return 1
  hz="$(getconf CLK_TCK 2>/dev/null || true)"
  [[ "$hz" =~ ^[1-9][0-9]*$ ]] || return 1
  realtime_ns="$(date +%s%N 2>/dev/null || true)"
  [[ "$realtime_ns" =~ ^[0-9]+$ ]] || return 1
  uptime="$(awk 'NR == 1 { print $1; exit }' /proc/uptime 2>/dev/null || true)"
  uptime_ns="$(darkirc_timestamp_ns "$uptime")" || return 1
  tick_ns=$((ticks / hz * 1000000000 + ticks % hz * 1000000000 / hz))
  printf '%s\n' "$((realtime_ns - uptime_ns - 10000000 + tick_ns))"
}

# Restart the tenant's DarkIRC services through mt-admin's own init path.
#
# The key manager never restarts anything; the operator path does, and only
# through the tenant user manager or OpenRC, so systemd and OpenRC stay
# first-class and no bare system-bus systemctl call is introduced.
darkirc_restart_services() {
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  tenant_darkirc_enabled "$name" || die "DarkIRC is disabled for tenant '$name'"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _systemctl_user "$name" restart "lunarwing-darkirc-${name}.service" || return 1
    _systemctl_user "$name" restart "lunarwing-darkirc-adapter-${name}.service"
  else
    _openrc_service "lunarwing-darkirc-${name}" restart || return 1
    _openrc_service "lunarwing-darkirc-adapter-${name}" restart
  fi
}

add_tenant() {
  local name="$1"
  local docker_group="${2:-false}"
  local xmpp_jid="${3:-}"   # resolved below (preserve an existing one on re-run)
  local xmpp_password="${4:-}"
  local tensorzero_url="${5:-$DEFAULT_TENSORZERO_URL}"
  local gotify_url="${6:-$DEFAULT_GOTIFY_URL}"
  local gotify_title="${7:-$DEFAULT_GOTIFY_TITLE}"
  local llm_api_key="${8:-}"
  local llm_base_url="${9:-$DEFAULT_LLM_BASE_URL}"
  local enable_darkirc="${10:-false}"
  local enable_proxy="${11:-false}"
  local llm_model="${12:-}"
  local gateway_host="${13:-}"
  local xmpp_allow_from="${14:-}"
  local opencode_model="${15:-}"
  local opencode_base_url="${16:-}"
  # External worker selection (default off). Persisted into the port registry so
  # start_tenant_<worker> starts only what this tenant chose, not every worker
  # whose shared host image happens to exist. See PER_TENANT_WORKER_GATING.md.
  local with_pebble="${17:-false}"
  local with_opencode="${18:-false}"
  local with_kimi="${19:-false}"
  local kimi_model="${20:-}"
  local kimi_base_url="${21:-}"
  local kimi_api_key="${22:-}"
  local darkirc_scope_override="${23:-}"
  local with_study_mcp="${24:-false}"
  local study_mcp_home="${25:-}"
  local with_opencode2="${26:-false}"
  local opencode2_model="${27:-}"
  local opencode2_base_url="${28:-}"
  local with_lunardepth="${29:-false}"
  local lunardepth_model="${30:-}"
  local lunardepth_base_url="${31:-}"
  local lunardepth_api_key="${32:-}"
  local lunardepth_allow_insecure="${33:-false}"
  local lunardepth_allow_placeholder="${34:-false}"
  # WI#1318: the deliberate database backend ("" means PostgreSQL). An empty
  # value keeps every existing caller on the default, and a resume that names a
  # different backend than the registry recorded is refused by ports_allocate.
  local database_backend="${35:-}"

  name="$(sanitize_name "$name")"
  [[ -n "$name" ]] || die "invalid tenant name"
  # A tenant whose name begins with a reserved per-service prefix would make its
  # primary daemon unit (lunarwing-<name>) collide with another tenant's
  # per-service unit — e.g. tenant 'pebble-1' -> lunarwing-pebble-1, byte-identical
  # to tenant '1's pebble worker unit (lunarwing-pebble-1). That collision is
  # undisambiguatable downstream (health-openrc.sh's started-gate would mis-key the
  # unit and could mask a real outage as `skipped`), so forbid such names at the
  # source. (weechat-* also covers weechat-adapter-*.)
  case "$name" in
    pg-*|proxy-*|nanocode-*|pebble-*|opencode-*|kimi-*|opencode2-*|lunardepth-*|weechat-*)
      die "tenant name '$name' collides with a reserved per-service unit prefix (pg-/proxy-/nanocode-/pebble-/opencode-/kimi-/opencode2-/lunardepth-/weechat-/weechat-adapter-); choose another name" ;;
  esac

  # WI#730: a service-manager override that contradicts this host must stop the
  # add before the account, the registry or anything under /etc is written. The
  # lifecycle-lock wrapper suppresses errexit, so propagate the refusal here.
  ensure_init_system || return 1

  # WI#330: never render an unreachable built-in endpoint; require a real one.
  require_tenant_llm_endpoint "$tensorzero_url" "$llm_base_url" "$enable_proxy"

  # Resolve after sanitize_name so a preserved/default JID keys off the real name.
  local xmpp_jid_prev
  xmpp_jid_prev="$(read_tenant_env_value "$name" "$(tenant_env_dir "$name")/lunarwing.env" XMPP_JID)" \
    || die "could not safely read XMPP_JID from $(tenant_env_dir "$name")/lunarwing.env as tenant '$name'"
  xmpp_jid="$(resolve_tenant_xmpp_jid "$name" "$xmpp_jid")"

  say "=== Adding tenant: $name ==="
  say ""
  if [[ -n "$xmpp_jid_prev" && "$xmpp_jid" == "$xmpp_jid_prev" ]]; then
    say "preserving existing XMPP JID: $xmpp_jid"
  elif [[ -n "$xmpp_jid_prev" && "$xmpp_jid" != "$xmpp_jid_prev" ]]; then
    say "WARNING: changing XMPP JID: $xmpp_jid_prev -> $xmpp_jid (bridge restart required)" >&2
  fi

  ports_registry_init
  local base_port workers_json
  workers_json="$(printf '{"nanocode":false,"pebble":%s,"opencode":%s,"kimi":%s,"opencode2":%s,"lunardepth":%s}' \
    "$with_pebble" "$with_opencode" "$with_kimi" "$with_opencode2" "$with_lunardepth")"
  # The lifecycle lock disables errexit. An allocation refusal exits only
  # the substitution, so propagate it before any account or env writes.
  base_port="$(ports_allocate "$name" "$enable_darkirc" "$enable_proxy" "$workers_json" "$darkirc_scope_override" "$database_backend")" \
    || return 1
  say ""

  create_tenant_user "$name" "$docker_group"
  say ""

  warn_if_adapter_deps_missing "$name"

  clone_tenant_repo "$name"
  say ""

  retire_tenant_nanocode "$name" \
    || die "failed to retire legacy Nanocode resources for tenant '$name'"
  say ""

  say "--- Generating environment files ---"
  write_tenant_vision_env "$name" >/dev/null \
    || die "could not safely write the vision env for tenant '$name'"
  write_tenant_voice_env "$name" >/dev/null \
    || die "could not safely write the voice env for tenant '$name'"
  write_tenant_lunarwing_env "$name" "$xmpp_jid" "$xmpp_password" "$tensorzero_url" "$llm_api_key" "$llm_base_url" "$llm_model" "$gateway_host" "$xmpp_allow_from" "$opencode_model" "$opencode_base_url" "$kimi_model" "$kimi_base_url" "$kimi_api_key" "$opencode2_model" "$opencode2_base_url"
  write_tenant_bridge_env "$name" "$xmpp_jid" "$xmpp_password" "$xmpp_allow_from"
  if [[ "$enable_proxy" == "true" ]]; then
    write_tenant_proxy_env "$name" "$tensorzero_url"
  fi
  if [[ "$enable_darkirc" == "true" ]]; then
    ensure_darkirc_scope_id "$name" >/dev/null
    write_tenant_darkirc_adapter_env "$name" \
      || die "could not safely write the DarkIRC adapter env for tenant '$name'"
    if darkirc_resolve_release; then
      generate_darkirc_config "$name"
    else
      say "DarkIRC config deferred until build-darkirc installs the attested helper"
    fi
  fi
  write_tenant_gotify_config "$name" "$gotify_url" "$gotify_title" \
    || die "could not safely write the gotify config for tenant '$name'"
  # WI#390 (review HH-2): a refused tenant-side write must abort the add here,
  # under the lifecycle lock's suppressed errexit, not surface at the worker's
  # first call.
  ensure_external_worker_config "$name" "pebble" "pebble_wss" \
    || die "could not safely write the pebble external-worker config for tenant '$name'"
  ensure_external_worker_config "$name" "opencode" "opencode_wss" \
    || die "could not safely write the opencode external-worker config for tenant '$name'"
  ensure_external_worker_config "$name" "kimi" "kimi_wss" \
    || die "could not safely write the kimi external-worker config for tenant '$name'"
  ensure_external_worker_config "$name" "opencode2" "opencode2_wss" \
    || die "could not safely write the opencode2 external-worker config for tenant '$name'"
  ensure_external_worker_config "$name" "lunardepth" "lunardepth_wss" \
    || die "could not safely write the LunarDepth external-worker config for tenant '$name'"
  # WI#1288: resume keeps prior selections even if --with-* flags are omitted.
  # Clean up generated routes that predate selection gating, using the current
  # registry selection. Customized or ambiguous entries need operator review.
  reconcile_unselected_external_worker_config "$name" \
    || die "could not safely reconcile the unselected external-worker entries for tenant '$name'"
  if [[ "$with_lunardepth" == "true" ]]; then
    configure_lunardepth "$name" "$lunardepth_model" "$lunardepth_base_url" "$lunardepth_api_key" \
      "$lunardepth_allow_insecure" "$lunardepth_allow_placeholder" \
      || die "could not configure the explicit LunarDepth route for tenant '$name'"
  fi

  # WeeChat relay auto-bootstrap: write a dedicated minimal weechat.env, then
  # attempt a one-shot relay configuration. Non-fatal: a degraded WeeChat setup
  # must not strand the base tenant. Recovery: configure-weechat-relay <name>.
  local weechat_bootstrap_ok="configured"
  if [[ "$WEECHAT_BOOTSTRAP_OPT_OUT" == "true" ]]; then
    local relay_password
    # WI#423: tenant-side read. This bootstrap is deliberately non-fatal, so
    # an unsafe path degrades to "credential env setup failed" like any other
    # setup miss instead of aborting add-tenant.
    relay_password="$(read_tenant_env_value "$name" "$(tenant_env_dir "$name")/lunarwing.env" RELAY_PASSWORD)" \
      || relay_password=""
    if [[ -n "$relay_password" ]] && _write_weechat_env "$name" "$relay_password"; then
      weechat_bootstrap_ok="disabled (--no-weechat-bootstrap)"
    else
      weechat_bootstrap_ok="disabled (credential env setup failed)"
      say "WARNING: WeeChat bootstrap was disabled, but the minimal credential env could not be written." >&2
    fi
  elif ! configure_weechat_relay "$name" 2>&1; then
    weechat_bootstrap_ok="needs recovery"
    say ""
    say "WARNING: WeeChat relay auto-bootstrap failed for tenant '$name'."
    say "         WeeChat will start but the relay is not configured."
    say "         Recovery: sudo $0 configure-weechat-relay $name"
    say ""
  fi

  # SSH harness: config.toml [[ssh.hosts]] block + ed25519 key pair.
  # Enabled by default; opt out with --no-ssh or LUNARWING_MT_SSH_ENABLED=false.
  if [[ "$DEFAULT_SSH_ENABLED" == "true" && "$SSH_OPT_OUT" != "true" ]]; then
    say "--- Provisioning SSH harness ---"
    ensure_ssh_config "$name" \
      || die "could not safely write the SSH host config for tenant '$name'"
    provision_tenant_ssh_key "$name"
    warn_if_sshd_unreachable "$name"
  else
    say "SSH harness: disabled (enabled=$DEFAULT_SSH_ENABLED, opt-out=$SSH_OPT_OUT)"
  fi

  # Study Notes MCP (lw2studymcp): opt-in self-knowledge bootstrap. The shared
  # host checkout is always synced to the latest upstream before wiring, so the
  # new tenant starts with current knowledge of the LunarWing codebase.
  # Non-fatal: a sync/checkout problem must not strand the base tenant.
  local study_mcp_bootstrap_ok="disabled (pass --with-study-mcp to enable)"
  if [[ "$with_study_mcp" == "true" ]]; then
    say "--- Configuring Study Notes MCP (latest lw2studymcp) ---"
    if provision_tenant_study_mcp "$name" "$study_mcp_home"; then
      study_mcp_bootstrap_ok="configured (latest lw2studymcp checkout)"
    else
      study_mcp_bootstrap_ok="needs recovery"
      say "WARNING: Study Notes MCP auto-configuration failed for tenant '$name'." >&2
      say "         Recovery: sudo $0 configure-study-mcp $name --sync" >&2
    fi
    say ""
  fi

  if tenant_vision_local "$name" \
      && ! "$CONTAINER_RT" image inspect "$VISION_SIDECAR_IMAGE" &>/dev/null; then
    build_vision_sidecar_image || true
  fi
  say ""

  # WI#223/596 applies only to tenants with the mt-admin-managed sandbox image.
  # Rebuild when the committed Dockerfile/snapshot digest differs; an existing
  # image with the same input label needs no build or redistribution. The build
  # context comes from the operator checkout, never the tenant-writable tree.
  # Build/distribution failure remains non-fatal for base provisioning.
  local sandbox_image_ok="operator-managed" sandbox_image sandbox_image_rc=0
  sandbox_image="$(_env_existing "$(tenant_env_dir "$name")/lunarwing.env" SANDBOX_IMAGE)"
  if tenant_uses_managed_sandbox_image "$name"; then
    sandbox_image_ok="ready"
    ( ensure_sandbox_image_current_from_tenant "$name" "$SANDBOX_IMAGE_POLICY" ) \
      || sandbox_image_rc=$?
    case "$sandbox_image_rc" in
      0) ;;
      2) sandbox_image_ok="not rebuilt: tenant is behind the operator checkout" ;;
      *) sandbox_image_ok="needs recovery" ;;
    esac
    if ! ensure_tenant_sandbox_image "$name"; then
      sandbox_image_ok="needs recovery"
      say "WARNING: sandbox image $SANDBOX_IMAGE_TAG is unavailable for '$name'. Recovery: sudo $0 build-sandbox-image $name; sudo $0 start-tenant $name" >&2
    fi
  fi
  say ""

  # WI#1318: the daemon creates the libSQL file and its schema on first boot,
  # so there is nothing to start here; start_tenant_postgres itself says so.
  say "--- Starting PostgreSQL ---"
  start_tenant_postgres "$name"
  say ""

  ensure_init_system
  say "--- Rendering $INIT_SYSTEM services ---"
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    render_tenant_systemd_units "$name"
  else
    render_tenant_openrc_units "$name"
  fi
  say ""

  # Pre-delegated cgroup v2 subtree (docs/ops/PREDELEGATED_SUBTREE_CGROUPS.md):
  # contains tenant login sessions and hosts the per-build cgroup. Warn-only:
  # the build path bounds without it, and `setup-cgroups` can repair it later.
  if [[ "$INIT_SYSTEM" != systemd* ]]; then
    say "--- Setting up pre-delegated cgroup v2 subtree ---"
    if ! setup_tenant_cgroups "$name"; then
      say "WARNING: cgroup subtree setup failed for '$name' (recovery: sudo $0 setup-cgroups)" >&2
    fi
    say ""
  fi

  # Host-global health-check + self-heal pipeline (auto-covers every tenant).
  if [[ "$DEFAULT_HEALTH_ENABLED" == "true" && "$HEALTH_OPT_OUT" != "true" ]]; then
    ensure_health_pipeline
  else
    say "health pipeline: disabled (enabled=$DEFAULT_HEALTH_ENABLED, opt-out=$HEALTH_OPT_OUT)"
  fi
  say ""

  say "=== Tenant '$name' added ==="
  say ""
  say "Port block: $base_port-$((base_port + PORT_BLOCK_SIZE - 1))"
  say "  database backend: $(tenant_database_backend "$name")"
  say "  gateway:          $(ports_get "$name" gateway)"
  say "  http:             $(ports_get "$name" http)"
  say "  bridge:           $(ports_get "$name" bridge)"
  say "  postgres:         $(ports_get "$name" postgres)"
  say "  proxy:            $(ports_get "$name" proxy)"
  say "  weechat:          $(ports_get "$name" weechat)"
  say "  orchestrator:     $(ports_get "$name" orchestrator)"
  say "  nanocode_wss:     $(ports_get "$name" nanocode_wss) (reserved legacy slot)"
  say "  pebble_wss:       $(ports_get "$name" pebble_wss)"
  say "  opencode_wss:     $(ports_get "$name" opencode_wss)"
  say "  opencode2_wss:    $(ports_get "$name" opencode2_wss)"
  say "  lunardepth_wss:   $(ports_get "$name" lunardepth_wss)"
  say "  kimi_wss:         $(ports_get "$name" kimi_wss)"
  say "  weechat_adapter:  $(ports_get "$name" weechat_adapter)"
  say "  darkirc:          $( [[ "$enable_darkirc" == "true" ]] && echo "enabled" || echo "disabled (pass --enable-darkirc to enable)" )"
  say "  proxy:            $( [[ "$enable_proxy" == "true" ]] && echo "enabled" || echo "disabled (pass --enable-proxy to enable)" )"
  say "  workers:          $( _selected="$( [[ "$with_pebble" == "true" ]] && printf 'pebble '; [[ "$with_opencode" == "true" ]] && printf 'opencode '; [[ "$with_kimi" == "true" ]] && printf 'kimi '; [[ "$with_opencode2" == "true" ]] && printf 'opencode2 '; [[ "$with_lunardepth" == "true" ]] && printf 'lunardepth ' )"; [[ -n "$_selected" ]] && echo "${_selected% }" || echo "none (pass --with-pebble/--with-opencode/--with-kimi/--with-opencode2/--with-lunardepth to select)" )"
  say "  ssh:              $( [[ "$DEFAULT_SSH_ENABLED" == "true" && "$SSH_OPT_OUT" != "true" ]] && echo "enabled (key upload + activation handled by start-tenant)" || echo "disabled (pass --no-ssh)" )"
  say "  weechat relay:    $weechat_bootstrap_ok"
  say "  study mcp:        $study_mcp_bootstrap_ok"
  say "  sandbox image:    $sandbox_image_ok (${sandbox_image:-daemon default})"
  say ""
  say "Next steps:"
  say "  sudo $0 build-tenant $name --with-wasm"
  say "  sudo $0 start-tenant $name"
}

add_tenants() {
  local names_csv="$1"
  shift

  local IFS=','
  local names_array
  read -ra names_array <<< "$names_csv"

  for raw_name in "${names_array[@]}"; do
    local name
    name="$(sanitize_name "$(echo "$raw_name" | xargs)")"
    [[ -n "$name" ]] || continue
    say ""
    add_tenant "$name" "$@"
  done
}

remove_tenant() {
  local name="$1"
  local purge="${2:-false}"

  name="$(sanitize_name "$name")"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == openrc ]]; then
    require_safe_openrc_proxy_units || {
      if [[ -n "${MT_ADMIN_OPENRC_CONTRACT_REFUSAL:-}" ]]; then
        die "OpenRC proxy unit contract unavailable; refusing removal"
      fi
      die "OpenRC proxy migration required; refusing removal"
    }
  fi
  say "=== Removing tenant: $name ==="
  say ""

  # WI#731: say the one line before the first user-bus call (retire, stop and
  # uninstall below) so removal is not silently blind to a dead manager.
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    _tenant_user_manager_gate "$name" report || true
  fi

  # WI#688: refresh the identity record while the account exists, so a rerun
  # after `userdel` below can still prove the old uid idle. Without the account
  # a rootless store is unreachable; every step below then skips it, and that
  # is safe only when no process of the former uids is left.
  local account_state=0
  tenant_account_state "$name" || account_state=$?
  if ((account_state == 0)); then
    tenant_identity_record "$name" \
      || die "cannot record the uid of tenant '$name' in $TENANT_IDENTITY_DIR; refusing removal"
  elif ((account_state != 2)); then
    die "cannot tell whether the account of tenant '$name' is gone: its lookup fails, but it is not both absent from $TENANT_PASSWD_FILE and unknown to getent; refusing removal"
  elif tenant_rootless_account_gone "$name"; then
    tenant_former_identity_idle "$name" \
      || die "tenant account '$name' is gone and its former uid is not proven idle; refusing removal"
    say "tenant account '$name' is gone and no process of its former uids remains; its rootless store is treated as gone"
    say ""
  fi

  retire_tenant_nanocode "$name" \
    || die "failed to retire legacy Nanocode resources for tenant '$name'; refusing removal"

  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    stop_tenant_systemd "$name" || die "stop failed; refusing removal of '$name'"
  else
    stop_tenant_openrc "$name" || die "stop failed; refusing removal of '$name'"
  fi

  # Match stop-tenant's per-lane order. Both worker roles and their supervisors
  # must be down before unit/container deletion and, critically, before the
  # egress allowlist is touched. This runs for purge and non-purge removals.
  local worker
  for worker in vision voice pebble opencode kimi opencode2 lunardepth; do
    "stop_tenant_${worker}" "$name" \
      || die "failed to stop $worker resources; refusing removal of '$name'"
  done
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    uninstall_tenant_systemd "$name" || die "unit/container removal failed for '$name'"
  else
    uninstall_tenant_openrc "$name" || die "unit/container removal failed for '$name'"
  fi
  say ""

  stop_tenant_postgres "$name"
  if [[ "$purge" == "true" ]]; then
    reset_tenant_postgres "$name"
  fi
  say ""

  ports_deallocate "$name"
  say ""

  # WI#424 (run-226 OQ-6): drop the tenant's egress network, rendered state and
  # live chains while the tenant account still exists (the rootless netns and
  # rootless network are owned by it). Only when this tenant ever had egress.
  # WI#688: without the account the teardown proves the former uids idle again
  # and drops the rendered state; rootless chains stay in the unreachable
  # namespace, where no process is left to filter.
  # WI#638: teardown itself refuses to flush with attachments; never downgrade
  # that refusal to a warning and report the tenant removed while workers remain.
  if [[ -n "$(worker_egress_state_get "$name" SUBNET)" ]]; then
    worker_egress_teardown "$name" \
      || die "worker egress teardown failed for '$name'; removal aborted"
    say ""
  fi

  # WI#450 (run-181 MC-3): the config-hash sidecars now live in root-owned
  # host state, so remove-tenant no longer loses them with the home. The name
  # has already been through sanitize_name; the guard keeps an empty name
  # from resolving to the whole base directory.
  [[ -n "$name" ]] && rm -rf -- "$(_hash_dir "$name")"
  # WI#970 (MR !2941 review ARZ-4): the bridge build record is per-tenant
  # root-owned state. Leaving it behind would make a later tenant of the same
  # name inherit a stale commit that wins over its checkout.
  [[ -n "$name" ]] && rm -f -- "$(tenant_xmpp_bridge_build_file "$name")"
  say ""

  remove_tenant_user "$name" "$purge" || die "user removal failed for '$name'"
  # WI#707: when the account is gone and its former home survives (a non-purge
  # removal, or `userdel -r` failing on a busy mount), the record is what ties
  # that orphaned tree to its uid. Deleting it here would make the follow-up
  # `remove-tenant '<name>' --purge` refuse for a missing record, so keep it
  # unless the account is still present. Re-check instead of trusting the state
  # read before the removal: it changes on this path. A lookup that cannot tell
  # (exit 1) keeps the record too — keeping it costs nothing, losing it strands
  # the home.
  local state_after=0
  tenant_account_state "$name" || state_after=$?
  if ((state_after != 0)) && [[ -d "$(tenant_home "$name")" ]]; then
    say "kept the identity record $(tenant_identity_path "$name") so a later --purge can prove the former uid idle"
  else
    rm -f -- "$(tenant_identity_path "$name")"
  fi
  say ""

  # Drop the pre-delegated cgroup subtree and re-render the boot-time setup
  # without the removed tenant (only when the host assets were ever installed).
  if [[ "$INIT_SYSTEM" != systemd* ]]; then
    _openrc_tenant_subtree_remove "$name" || true
    if [[ -f "$(_openrc_cgroups_locald_path)" ]]; then
      _openrc_cgroups_locald_render \
        || say "WARNING: could not re-render boot-time cgroup setup" >&2
    fi
    say ""
  fi

  # If that was the last tenant, retire the host-global health pipeline schedule.
  if [[ -z "$(all_tenant_names)" ]]; then
    remove_health_pipeline
    say ""
  fi

  say "=== Tenant '$name' removed ==="
}

# Re-render a tenant's service units from the current generator WITHOUT touching
# secrets/env or restarting anything — for applying a generator change (e.g. an
# updated init-script status()) to an already-provisioned tenant. The command
# daemon-reloads once after all systemd assets are written; OpenRC reads scripts
# per invocation. A status()/health change takes effect immediately; a change to
# the run command needs a restart.
render_tenant_units() {
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  with_tenant_lifecycle_lock "$name" _render_tenant_units_locked "$name" \
    || die "failed to re-render units for tenant '$name'"
}

_render_tenant_units_locked() {
  local name="$1"
  _retire_tenant_nanocode "$name" || return 1
  ensure_init_system
  say "--- Re-rendering $INIT_SYSTEM units for $name ---"
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    render_voice_systemd_assets "$name" || return 1
    render_tenant_systemd_units "$name" || return 1
    # WI#1034: a bridge Quadlet left without its Requires= task Quadlet can
    # never start; drop it before daemon-reload so the next lane start
    # re-renders the pair (task first) instead of the lane wedging on it.
    repair_orphan_worker_bridge_quadlets "$name" || return 1
    _systemctl_user "$name" daemon-reload >/dev/null || return 1
  else
    render_voice_openrc_assets "$name" || return 1
    render_tenant_openrc_units "$name" || return 1
  fi
  say "units re-rendered for '$name' (services NOT restarted)."
  say "run-command changes need a restart to apply: $0 restart-tenant $name"
}

# Print a post-start SSH readiness block sourced from the live API. Warn-only:
# a missing/failed API must never fail start-tenant.
_ssh_ready_summary() {
  local name="$1" http_port status keys hosts
  hosts="$(_ssh_hosts_from_config "$name" | paste -sd, -)"
  [[ -n "$hosts" ]] || return 0  # SSH not configured for this tenant

  http_port="$(ports_get "$name" http)"
  status="$(curl -sf --max-time 3 "http://127.0.0.1:${http_port}/agent/status" 2>/dev/null)" || status=""
  keys="$(jq -r '.data.keys_loaded // "?"' <<<"$status" 2>/dev/null)" || keys="?"

  say ""
  say "--- SSH readiness ---"
  say "  hosts:        $hosts"
  if [[ "$keys" =~ ^[0-9]+$ ]] && ((keys >= 1)); then
    say "  agent:        running, $keys key(s) loaded — ssh/ssh_git tools ready"
  else
    say "  agent:        keys_loaded=$keys — if a key upload just failed, re-run '$0 start-tenant $name'"
  fi
  if [[ -f "$(tenant_state_dir "$name")/tools/ssh-tool.wasm" ]]; then
    say "  wasm ssh:     installed (activate it in the web panel: Settings → Extensions → ssh)"
  fi
  say "  verify:       curl -s http://127.0.0.1:${http_port}/agent/status | jq"
}

# Poll the authenticated tenant gateway until reachable (up to ~30s).
_wait_tenant_gateway() {
  local name="$1" env_path gateway_port gateway_token auth_header auth_config i=0
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  gateway_port="$(ports_get "$name" gateway)"
  gateway_token="$(read_tenant_env_value "$name" "$env_path" GATEWAY_AUTH_TOKEN)" || return 1
  [[ -n "$gateway_token" ]] || return 1
  auth_header="Authorization: Bearer ${gateway_token}"
  auth_config="$(curl_config_escape "$auth_header")" || return 1
  while ! curl -sf --max-time 2 \
    -K <(printf 'header = "%s"\n' "$auth_config") \
    "http://127.0.0.1:${gateway_port}/api/gateway/status" >/dev/null 2>&1; do
    i=$((i + 1))
    [[ $i -lt 15 ]] || return 1
    sleep 2
  done
  return 0
}

# The bridge build identity recorded by build-tenant (see
# _record_tenant_xmpp_bridge_build). Prints "commit identity" where identity
# is yes/no. Falls back to the checkout for tenants whose bridge was built
# before the record existed: commit from HEAD, identity from the bridge
# source that checkout contains.
_tenant_xmpp_bridge_build_record() {  # <tenant>
  local name="$1" file commit="" identity="" fallback_identity=no
  file="$(tenant_xmpp_bridge_build_file "$name")"
  if [[ -r "$file" ]]; then
    commit="$(sed -n 's/^commit=//p' "$file" 2>/dev/null | head -n 1)"
    identity="$(sed -n 's/^identity=//p' "$file" 2>/dev/null | head -n 1)"
  fi
  if [[ "$commit" =~ ^[0-9a-f]{8,}(-dirty)?$ && ( "$identity" == yes || "$identity" == no ) ]]; then
    printf '%s %s\n' "$commit" "$identity"
    return 0
  fi
  commit="$(_tenant_xmpp_build_commit "$name")" || return 1
  if _tenant_xmpp_checkout_reports_identity "$name"; then fallback_identity=yes; fi
  printf '%s %s\n' "$commit" "$fallback_identity"
}

_tenant_xmpp_expected_build_commit() {  # <tenant>
  local commit
  read -r commit _ <<<"$(_tenant_xmpp_bridge_build_record "$1")" || return 1
  [[ -n "$commit" ]] || return 1
  printf '%s\n' "$commit"
}

# yes when the build behind the running bridge reports version/build_commit.
# A pre-WI#970 bridge cannot, and its start must not fail for the absence
# (MR !2908 review ARE-1); the pid and executable checks still apply.
_tenant_xmpp_expected_identity_support() {  # <tenant>
  local commit identity
  read -r commit identity <<<"$(_tenant_xmpp_bridge_build_record "$1")" || return 1
  [[ -n "$commit" ]] || return 1
  printf '%s\n' "${identity:-yes}"
}

_tenant_xmpp_managed_pid() {  # <tenant>; prints the init-owned bridge child PID
  local name="$1" svc="xmpp-bridge-$1" pid uid
  ensure_init_system || return 1
  if [[ "$INIT_SYSTEM" == openrc ]]; then
    local record="${RC_SVCDIR:-/run/openrc}/options/${svc}/child_pid"
    [[ -r "$record" ]] || return 1
    pid="$(cat -- "$record" 2>/dev/null | _daemon_pid_read_record)" || return 1
  else
    pid="$(_systemctl_user "$name" show "${svc}.service" -p MainPID --value 2>/dev/null \
      | _daemon_pid_read_record)" || return 1
  fi
  uid="$(id -u "$name" 2>/dev/null)" || return 1
  [[ -d "/proc/$pid" && "$(stat -c %u "/proc/$pid" 2>/dev/null || echo -1)" == "$uid" ]] || return 1
  printf '%s\n' "$pid"
}

# Fallback for hosts without iproute2 (`ss`): map the listening socket inode
# from /proc/net/tcp{,6} to /proc/<pid>/fd owners. Both files are namespace-
# aware, and the bridge listens on host loopback, so root sees it either way.
_tenant_xmpp_listener_pids_from_proc() {  # <bridge port>; prints a space-separated PID set
  local port="$1" hex pid fd target inode
  [[ "$port" =~ ^[1-9][0-9]*$ ]] || return 1
  hex="$(printf '%04X' "$port")" || return 1
  local -A wanted=()
  while IFS= read -r inode; do
    [[ -n "$inode" ]] && wanted["$inode"]=1
  done < <(awk -v hex="$hex" '
    $4 == "0A" { split($2, parts, ":"); if (parts[2] == hex) print $10 }
  ' /proc/net/tcp /proc/net/tcp6 2>/dev/null)
  [[ "${#wanted[@]}" -gt 0 ]] || { printf '\n'; return 0; }
  for pid in /proc/[0-9]*; do
    pid="${pid##*/}"
    for fd in /proc/"$pid"/fd/*; do
      target="$(readlink -- "$fd" 2>/dev/null)" || continue
      [[ "$target" == socket:\[*\] ]] || continue
      inode="${target#socket:[}"
      inode="${inode%]}"
      if [[ -n "${wanted[$inode]:-}" ]]; then
        printf '%s\n' "$pid"
        continue 2
      fi
    done
  done | sort -un | paste -sd' ' -
}

_tenant_xmpp_listener_pids() {  # <bridge port>; prints a space-separated PID set
  local port="$1" output
  [[ "$port" =~ ^[1-9][0-9]*$ ]] || return 1
  if command -v ss >/dev/null 2>&1; then
    output="$(ss -H -ltnp "sport = :${port}" 2>/dev/null)" || return 1
    printf '%s\n' "$output" | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -un | paste -sd' ' - || true
    return 0
  fi
  _tenant_xmpp_listener_pids_from_proc "$port"
}

_tenant_xmpp_status() {  # <tenant>; authenticated status without exposing its token
  local name="$1" port token env_path auth_config
  port="$(ports_get "$name" bridge)" || return 1
  env_path="$(tenant_env_dir "$name")/xmpp-bridge.env"
  token="$(read_tenant_env_value "$name" "$env_path" XMPP_BRIDGE_TOKEN)" || return 1
  [[ -n "$token" ]] || return 1
  auth_config="$(curl_config_escape "Authorization: Bearer ${token}")" || return 1
  curl --disable --silent --show-error --fail --connect-timeout 2 --max-time 2 \
    --noproxy '*' -K <(printf 'header = "%s"\n' "$auth_config") \
    "http://127.0.0.1:${port}/v1/status" 2>/dev/null
}

# Compare the device and inode of the running executable with the file on disk.
# Return 1 for a proven mismatch and 2 when identity is unavailable.
_exe_identity() {  # <pid> <path>; return 2 when either identity cannot be read
  local pid="$1" path="$2" proc_id file_id
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 2
  proc_id="$(stat -Lc '%d:%i' -- "/proc/$pid/exe" 2>/dev/null)" || return 2
  file_id="$(stat -Lc '%d:%i' -- "$path" 2>/dev/null)" || return 2
  [[ "$proc_id" =~ ^[0-9]+:[0-9]+$ && "$file_id" =~ ^[0-9]+:[0-9]+$ ]] || return 2
  [[ "$proc_id" == "$file_id" ]]
}

_exe_matches_path() {
  _exe_identity "$@"
}

# True when the kernel renders /proc/<pid>/exe with the " (deleted)" suffix,
# i.e. the running executable was unlinked or replaced on disk since exec.
_exe_is_deleted() {  # <pid>
  local exe
  exe="$(readlink -- "/proc/$1/exe" 2>/dev/null)" || return 1
  [[ "$exe" == *' (deleted)' ]]
}

verify_tenant_xmpp_bridge() {  # <tenant>; fail if the port is not the new managed build
  local name="$1" expected identity_supported expected_exe response version reported
  local listener_pids listener_pid listener_exes managed_pid managed_exe failure_detail
  local attempt max_attempts="${LUNARWING_MT_XMPP_VERIFY_ATTEMPTS:-15}"
  local -a listener_pid_array=()
  [[ "$max_attempts" =~ ^[1-9][0-9]*$ ]] || max_attempts=15
  expected="$(_tenant_xmpp_expected_build_commit "$name")" || {
    say "ERROR: cannot determine the XMPP bridge build commit for tenant '$name'" >&2
    return 1
  }
  # A recorded build says whether its bridge reports identity; without one the
  # checkout's bridge source decides, and an unreadable or symlinked main.rs
  # reads back as "no" — that bridge is held to the pid and executable checks
  # only rather than failed for missing identity fields. The one path to `yes`
  # is a checkout whose HEAD cannot be read at all: identity is then required,
  # i.e. fail closed (MR !2941 review ARZ-1).
  identity_supported="$(_tenant_xmpp_expected_identity_support "$name")" || identity_supported=yes
  expected_exe="$(realpath -e -- "$(tenant_repo "$name")/bridges/xmpp-bridge/target/${PROFILE}/xmpp-bridge" 2>/dev/null)" || {
    say "ERROR: cannot resolve the managed XMPP bridge executable for tenant '$name'" >&2
    return 1
  }

  for ((attempt = 1; attempt <= max_attempts; attempt++)); do
    listener_pids="" listener_pid="" listener_exes="" managed_pid="" managed_exe=""
    response="" version="" reported=""
    listener_pids="$(_tenant_xmpp_listener_pids "$(ports_get "$name" bridge)" 2>/dev/null)" || listener_pids=""
    read -r -a listener_pid_array <<<"$listener_pids"
    if [[ "${#listener_pid_array[@]}" -eq 1 ]]; then
      listener_pid="${listener_pid_array[0]}"
      listener_exes="$(readlink -- "/proc/$listener_pid/exe" 2>/dev/null)" || listener_exes="unreadable"
    else
      local pid exe
      for pid in "${listener_pid_array[@]}"; do
        exe="$(readlink -- "/proc/$pid/exe" 2>/dev/null)" || exe="unreadable"
        listener_exes+="${listener_exes:+; }${pid}=${exe}"
      done
    fi
    managed_pid="$(_tenant_xmpp_managed_pid "$name" 2>/dev/null)" || managed_pid=""
    if [[ -n "$managed_pid" ]]; then
      managed_exe="$(readlink -- "/proc/$managed_pid/exe" 2>/dev/null)" || managed_exe="unreadable"
    fi
    # WI#1091: compare the running executable by device+inode, not by path
    # string. A bridge that outlived a rebuild of the same path keeps the old
    # inode, so /proc/<pid>/exe renders "<path> (deleted)" while realpath -e
    # resolves the new file: byte equality could never hold in the window this
    # guard exists to police. An inode match also rejects a swapped-in binary.
    if [[ -n "$listener_pid" && "$listener_pid" == "$managed_pid" ]] \
        && _exe_matches_path "$managed_pid" "$expected_exe"; then
      if [[ "$identity_supported" == no ]]; then
        # Pre-WI#970 bridge: it reports no version or commit, and requiring
        # them would fail every start of a tenant on an earlier release.
        say "verified xmpp-bridge-${name}: pid=${managed_pid}, executable=${managed_exe} (build reports no identity; pid and executable check only)"
        return 0
      fi
      response="$(_tenant_xmpp_status "$name")" || response=""
      if [[ -n "$response" ]]; then
        version="$(jq -r '.version // empty' <<<"$response" 2>/dev/null)" || version=""
        reported="$(jq -r '.build_commit // empty' <<<"$response" 2>/dev/null)" || reported=""
        if [[ -n "$version" && "$reported" == "$expected" ]]; then
          say "verified xmpp-bridge-${name}: pid=${managed_pid}, version=${version}, commit=${reported}"
          return 0
        fi
      fi
    fi
    if [[ "$attempt" -lt "$max_attempts" ]]; then
      sleep "${LUNARWING_MT_XMPP_VERIFY_SLEEP_SECS:-1}"
    fi
  done

  # WI#1091: name the actual defect. "Deleted" and "could not reach status"
  # are different diagnoses and need different operator responses.
  failure_detail=""
  if [[ -n "$managed_pid" ]] && _exe_is_deleted "$managed_pid"; then
    failure_detail=" is running a replaced executable; it predates this build (deleted inode); repair: $0 restart-tenant $name"
  elif [[ -n "$managed_pid" && -n "$expected_exe" ]] \
      && ! _exe_matches_path "$managed_pid" "$expected_exe"; then
    failure_detail=" is not running the on-disk executable ${expected_exe}; repair: $0 restart-tenant $name"
  elif [[ -n "$listener_pid" && -n "$managed_pid" && "$listener_pid" != "$managed_pid" ]]; then
    failure_detail=" is listening under pid ${listener_pid}, not the init-managed pid ${managed_pid}"
  elif [[ -z "$reported" ]]; then
    failure_detail=" did not answer its authenticated status endpoint (running build identity unavailable)"
  fi
  say "ERROR: xmpp-bridge-${name} failed post-start verification: listener pid=${listener_pids:-unknown} executable=${listener_exes:-unknown}; managed pid=${managed_pid:-unknown} executable=${managed_exe:-unknown}; expected commit=${expected}, reported commit=${reported:-unavailable}${failure_detail}" >&2
  return 1
}

# Restart the tenant's init-owned XMPP bridge unit (both inits, owner module).
# Used when the running child predates the on-disk build (WI#1091): a plain
# `start` is a no-op for an already-running unit, so only a restart replaces
# the stale child and its inode with the freshly built executable.
_restart_tenant_xmpp_bridge() {  # <tenant>
  local name="$1"
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _systemctl_user "$name" restart "xmpp-bridge-${name}.service"
  else
    _openrc_service "xmpp-bridge-${name}" restart
  fi
}

# True when the init-managed bridge child is alive but runs an executable that
# is not the file now on disk (or was deleted from it). Only then is a restart
# the right remedy; a foreign process holding the port is not.
_tenant_xmpp_bridge_is_stale() {  # <tenant> <expected_exe>
  local name="$1" expected_exe="$2" managed_pid listener_pids port rc=0
  managed_pid="$(_tenant_xmpp_managed_pid "$name" 2>/dev/null)" || return 1
  port="$(ports_get "$name" bridge)" || return 1
  listener_pids="$(_tenant_xmpp_listener_pids "$port" 2>/dev/null)" || return 1
  [[ -n "$managed_pid" && "$listener_pids" == "$managed_pid" ]] || return 1
  _exe_identity "$managed_pid" "$expected_exe" || rc=$?
  [[ "$rc" -eq 1 ]]
}

_tenant_xmpp_expected_exe() {  # <tenant>; prints the on-disk bridge executable
  realpath -e -- "$(tenant_repo "$1")/bridges/xmpp-bridge/target/${PROFILE}/xmpp-bridge" 2>/dev/null
}

# WI#1091: replace a surviving stale bridge child before the daemon is started,
# so it never comes up against an executable that predates this build. Returns
# 0 only when a repair was attempted; the caller must then confirm it.
_repair_stale_xmpp_bridge() {  # <tenant> <expected_exe> <context>
  local name="$1" expected_exe="$2" context="$3"
  _tenant_xmpp_bridge_is_stale "$name" "$expected_exe" || return 1
  say "xmpp-bridge-${name} is running a stale executable; restarting the unit ${context} to pick up the new build ..." >&2
  _restart_tenant_xmpp_bridge "$name" \
    || say "WARNING: could not restart xmpp-bridge-${name} ${context}" >&2
  return 0
}

# WI#970: the daemon polls whatever holds the bridge port, and a surviving old
# bridge hands every queued message to it — exactly the replay the incident
# produced. So an unverified bridge must stop the daemon rather than leave it
# running (MR !2908 review ARE-3).
_stop_daemon_on_unverified_bridge() {  # <tenant> <reason>
  local name="$1" reason="$2"
  _stop_tenant_daemon "$name" \
    && say "stopped lunarwing-${name}: it must not poll an unverified XMPP bridge (${reason})" >&2 \
    || say "WARNING: could not stop lunarwing-${name} after XMPP bridge verification failed (${reason}); it may still poll the bridge" >&2
}

_start_tenant_init_services() {
  local name="$1" expected_exe repaired=0
  ensure_init_system || return 1
  expected_exe="$(_tenant_xmpp_expected_exe "$name")" || expected_exe=""
  # WI#1091: a bridge child that survived a rebuild of its own path holds the
  # old inode, and `start` on an already-running unit is a no-op, so an
  # otherwise successful upgrade could never converge. Repair that here, before
  # the daemon is started, and confirm the replacement actually happened: a
  # no-op or failed restart leaves the old child in place, and starting the
  # stack anyway would let the daemon poll the superseded build.
  if [[ -n "$expected_exe" ]] \
      && _repair_stale_xmpp_bridge "$name" "$expected_exe" "before the stack start"; then
    repaired=1
    if _tenant_xmpp_bridge_is_stale "$name" "$expected_exe"; then
      say "ERROR: xmpp-bridge-${name} is still running a stale executable after the repair attempt; refusing to start the stack against it. repair: $0 restart-tenant $name" >&2
      _stop_daemon_on_unverified_bridge "$name" "the bridge repair could not be confirmed"
      return 1
    fi
    say "verified xmpp-bridge-${name}: the repair replaced the stale executable" >&2
  fi
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    start_tenant_systemd "$name" || return 1
  else
    start_tenant_openrc "$name" || return 1
  fi
  if ! verify_tenant_xmpp_bridge "$name"; then
    if [[ "$repaired" -eq 0 && -n "$expected_exe" ]] \
        && _repair_stale_xmpp_bridge "$name" "$expected_exe" "after the stack start"; then
      # The child went stale while the stack was coming up. A genuine hijack is
      # unaffected, because a restart cannot dislodge a foreign listener.
      verify_tenant_xmpp_bridge "$name" \
        || { _stop_daemon_on_unverified_bridge "$name" "post-repair verification failed"; return 1; }
      return 0
    fi
    _stop_daemon_on_unverified_bridge "$name" "post-start verification failed"
    return 1
  fi
  return 0
}

# Restart ONLY the lunarwing daemon unit for a tenant (not the full stack).
# Used by start_tenant to make a freshly-uploaded SSH key signable: the agent
# loads keys from the secrets store at startup only ("runtime key add is
# status-only" — see docs/architecture/SSH_AGENT_HARNESS.md §7).
_restart_tenant_daemon() {
  local name="$1"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    _systemctl_user "$name" restart "lunarwing-${name}.service"
  else
    _openrc_service "lunarwing-${name}" restart
  fi
}

# Stop ONLY the lunarwing daemon unit for a tenant (not the full stack).
# Used when the daemon must not keep polling an XMPP bridge that failed
# post-start verification (WI#970).
_stop_tenant_daemon() {
  local name="$1"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    _systemctl_user "$name" stop "lunarwing-${name}.service"
  else
    _openrc_service "lunarwing-${name}" stop
  fi
}

start_tenant() {
  local name="$1"
  TENANT_START_FAILED_WORKERS=()
  TENANT_START_NOT_ATTEMPTED_WORKERS=()
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  # Backfill pre-WI#688 tenants and refresh subordinate ranges while the
  # account exists, so a later account-gone removal has a current record.
  tenant_identity_record "$name" \
    || die "cannot record the uid of tenant '$name' in $TENANT_IDENTITY_DIR; refusing start"

  say "=== Starting tenant: $name ==="

  # WI#731: PostgreSQL, vision/voice and the unit start below all need the
  # tenant's user bus. Detect a dead user manager once here, before the first
  # `systemctl --user` call, and either restore it or stop with one named line.
  ensure_init_system
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _tenant_user_manager_gate "$name" recover || return 1
  fi

  local darkirc_config
  darkirc_config="$(tenant_state_dir "$name")/darkirc/darkirc_config.toml"
  if tenant_darkirc_enabled "$name"; then
    darkirc_load_compatibility \
      || die "attested DarkIRC release is unavailable; run ensure-darkirc-release $name"
    darkirc_service_uses_release_selector "$name" \
      || die "DarkIRC service unit is stale or unsafe; run render-units $name"
    if [[ ! -f "$darkirc_config" || -L "$darkirc_config" ]]; then
      say "finalizing deferred DarkIRC config before start ..."
      generate_darkirc_config "$name"
    fi
  fi

  retire_tenant_nanocode "$name" \
    || die "failed to retire legacy Nanocode resources for tenant '$name'; refusing start"

  # Safety net: if the tenant has LUNARWING_OWNER_ID set but the DB still has
  # orphaned 'default'-scoped rows (e.g. an upgrade that didn't run patch-env),
  # migrate them before starting the daemon so no data is orphaned.
  local env_path
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  if grep -q '^LUNARWING_OWNER_ID=' "$env_path" 2>/dev/null && _owner_scope_needs_migration "$name"; then
    say "found orphaned 'default'-scoped DB data; auto-migrating to '$name' scope"
    migrate_owner_scope "$name" || say "WARNING: owner-scope migration failed (run 'migrate-owner-scope $name' manually)"
  fi

  # WI#223: a failed add-tenant build/distribution can be recovered by
  # build-sandbox-image + start-tenant. Reconcile the rootless tenant store
  # before the daemon starts; skip legacy and custom-image tenants unchanged.
  if tenant_uses_managed_sandbox_image "$name" \
      && ! ensure_tenant_sandbox_image "$name"; then
    say "WARNING: sandbox image $SANDBOX_IMAGE_TAG is unavailable for '$name'. Recovery: sudo $0 build-sandbox-image $name; sudo $0 start-tenant $name" >&2
  fi

  # Pre-create the SSH agent socket DIRECTORY so podman can bind-mount it into
  # worker containers. The daemon creates the actual Unix socket inside it at
  # startup; mounting the directory (not the socket file) means workers resolve
  # the socket fresh at connect time, so daemon restarts no longer leave them
  # pinned to a dead inode. 0o755 so worker UIDs (which differ from the
  # daemon's) can traverse to the 0o666 socket.
  local ssh_agent_dir
  ssh_agent_dir="$(tenant_run_dir "$name")/ssh-agent"
  if [[ ! -d "$ssh_agent_dir" ]]; then
    sudo -u "$name" mkdir -p -m 755 "$ssh_agent_dir" 2>/dev/null || true
  fi

  # Existing tenants may predate SSH_API_TOKEN. Backfill before daemon start so
  # the fail-closed SSH API router is mounted when a staged key needs upload.
  local staged_key
  staged_key="$(tenant_env_dir "$name")/ssh_key_staged"
  local ssh_token_backfilled="false"
  if [[ -f "$staged_key" ]]; then
    tenant_ssh_api_token_present "$name" || ssh_token_backfilled="true"
    ensure_ssh_api_token "$name" \
      || die "failed to provision SSH API credential for tenant '$name'"
  fi

  # Start the daemon before the workers so the SSH agent socket exists when
  # the worker containers are created. The daemon's SSH agent creates the
  # socket at <run_dir>/ssh-agent/ssh-agent.sock; the workers bind-mount the
  # containing DIRECTORY, so they pick up a fresh daemon-created inode at
  # connect time and never sit on a stale one.
  start_tenant_postgres "$name"
  start_tenant_vision "$name"
  start_tenant_voice "$name"

  with_tenant_lifecycle_lock "$name" _start_tenant_init_services "$name" \
    || die "failed to start init services for tenant '$name'"

  # `start` is a no-op for an already-running service. If this invocation added
  # the token, restart once so the daemon mounts the authenticated SSH router.
  if [[ "$ssh_token_backfilled" == "true" ]]; then
    say "restarting lunarwing-${name} to load the new SSH API credential ..."
    _restart_tenant_daemon "$name" \
      || die "failed to restart tenant '$name' after SSH API credential backfill"
  fi

  # Upload the staged SSH key to the secrets store (if one was provisioned by
  # add-tenant but not yet uploaded), BEFORE the workers start. If a key was
  # actually ingested, bounce the daemon once so the agent loads it (keys are
  # only read from the secrets store at startup). Workers mount the agent
  # socket's parent directory, so the post-bounce socket inode is picked up
  # at connect time — no worker recreate is needed.
  warn_if_sshd_unreachable "$name"
  if [[ -f "$staged_key" ]]; then
    upload_tenant_ssh_key "$name" \
      || die "SSH key upload failed for tenant '$name'; staged key retained"
    if [[ ! -f "$staged_key" ]]; then
      # Upload succeeded (upload_tenant_ssh_key deletes the staged file).
      say "restarting lunarwing-${name} so the SSH agent loads the new key ..."
      if _restart_tenant_daemon "$name"; then
        if _wait_tenant_gateway "$name"; then
          say "lunarwing-${name} restarted; SSH key active"
        else
          say "WARNING: gateway not reachable after SSH-key restart (check 'status $name')" >&2
        fi
      else
        say "WARNING: daemon restart failed after SSH key upload; run '$0 restart-tenant $name' manually" >&2
      fi
    fi
  fi

  # Seed the optional DarkIRC adapter secret into the encrypted secrets store
  # so the WASM channel authenticates outbound adapter requests. Best-effort:
  # a failed upload warns and continues; the WASM channel refreshes the credential
  # live from the store, so no daemon restart is required.
  upload_tenant_darkirc_secret "$name" || true

  # Seed the Brave Search API key into the web-search tool's secrets store so
  # fresh tenants have working web search from first boot. Best-effort: warns
  # and continues on failure (upload manually via the API if needed).
  upload_tenant_brave_search_secret "$name" || true

  # Patch WeeChat channel caps with the tenant's allocated ports. This ensures
  # the ports are correct even if install-wasm wasn't run or the caps were
  # manually edited. Runs before workers start so the channel connects immediately.
  patch_weechat_caps "$name"

  # WI#1034: drop any bridge Quadlet whose task Quadlet is absent before the
  # worker pass. Without this, a lane that refuses at egress prep (status 4)
  # leaves a loaded bridge unit that Requires= a nonexistent task unit and
  # fails in milliseconds on every boot, with no path back to a render.
  repair_orphan_worker_bridge_quadlets "$name" || true

  # Workers start AFTER the daemon (and after any SSH-key bounce) so the SSH
  # agent socket is already a real, current Unix socket when podman bind-mounts it.
  # Capture without `if`/`||`, which would disable the starters' inner errexit.
  local worker_rc caller_errexit=false
  [[ $- != *e* ]] || caller_errexit=true
  set +e
  _start_tenant_workers "$name"
  worker_rc=$?
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  _ssh_ready_summary "$name" || true
  return "$worker_rc"
}

_record_not_attempted_workers() {
  local name="$1" failed="$2" _w after_failed=false decision
  TENANT_START_NOT_ATTEMPTED_WORKERS=()
  for _w in pebble opencode kimi opencode2 lunardepth; do
    if [[ "$after_failed" == false ]]; then
      [[ "$_w" != "$failed" ]] || after_failed=true
      continue
    fi
    if ! tenant_worker_decision "$name" "$_w" "$INIT_SYSTEM" decision; then
      warn_err "cannot confirm whether $_w should run for $name; startup was not attempted"
    elif [[ "$decision" == true ]]; then
      TENANT_START_NOT_ATTEMPTED_WORKERS+=("$_w")
    fi
  done
}

_tenant_worker_start_failure_summary() {
  printf 'failed worker lanes: %s' "${TENANT_START_FAILED_WORKERS[*]:-unknown}"
  if [[ "${#TENANT_START_NOT_ATTEMPTED_WORKERS[@]}" -ne 0 ]]; then
    printf '; not attempted: %s' "${TENANT_START_NOT_ATTEMPTED_WORKERS[*]}"
  fi
}

# Called with errexit off, outside an ignored-errexit context. Image/task setup
# (3), lane-local config (4), and bridge Quadlet start (5) failures continue;
# shared failures abort and name the selected lanes not attempted.
_start_tenant_workers() {
  local name="$1" _w worker_rc decision
  # Shared with upgrade_tenant_locked's degraded summary; reset on every pass.
  TENANT_START_FAILED_WORKERS=()
  TENANT_START_NOT_ATTEMPTED_WORKERS=()

  # Gate each worker on the tenant's persisted selection (add-tenant --with-*).
  # Without this, start_tenant_<worker> would start every worker whose SHARED
  # host image happens to exist — regardless of what this tenant chose — because
  # its only guards are "port allocated" (always true) and "image present"
  # (host-wide). See tenant_worker_enabled / PER_TENANT_WORKER_GATING.md.
  for _w in pebble opencode kimi opencode2 lunardepth; do
    if ! tenant_worker_decision "$name" "$_w" "$INIT_SYSTEM" decision; then
      TENANT_START_FAILED_WORKERS+=("$_w")
      warn_err "cannot confirm whether $_w should run for $name; leaving the lane unchanged"
      continue
    fi
    if [[ "$decision" == true ]]; then
      ( set -e; "start_tenant_${_w}" "$name" )
      worker_rc=$?
      if [[ "$worker_rc" -ne 0 ]]; then
        TENANT_START_FAILED_WORKERS+=("$_w")
        if [[ "$worker_rc" -ne 3 && "$worker_rc" -ne 4 && "$worker_rc" -ne 5 ]]; then
          _record_not_attempted_workers "$name" "$_w"
          warn_err "$_w worker startup failed for $name (status $worker_rc); aborting worker pass"
          say "WARNING: tenant '$name' startup degraded; $(_tenant_worker_start_failure_summary)" >&2
          return "$worker_rc"
        fi
        if [[ "$worker_rc" -eq 3 ]]; then
          say "WARNING: $_w worker image refused for $name; continuing with later selected lanes" >&2
        elif [[ "$worker_rc" -eq 5 ]]; then
          # WI#796: the unit/container exists but never reached its listener.
          # Report the dead port; a green exit here is what hid a refused
          # pebble lane behind "Connection refused (os error 111)" on dispatch.
          warn_err "$_w worker did not start for $name (status 5); its WSS port is dead; continuing with later selected lanes"
        else
          say "WARNING: $_w worker configuration refused for $name; continuing with later selected lanes" >&2
        fi
      fi
    elif [[ "$decision" == paused ]]; then
      say "$_w worker intentionally stopped for $name (skipping; use 'start-worker $name $_w')"
    else
      say "$_w worker not selected for $name (skipping; enable with 'add-tenant $name --with-$_w')"
    fi
  done
  if [[ "${#TENANT_START_FAILED_WORKERS[@]}" -ne 0 ]]; then
    say "WARNING: tenant '$name' startup degraded; $(_tenant_worker_start_failure_summary)" >&2
    return 1
  fi
  # WI#882: a green lane pass is not a ready worker. Probe each enabled lane's
  # published loopback port and name the dead ones, so a container that runs
  # but never bound its WSS socket is loud at start time instead of only on the
  # next dispatch. Advisory here: a lane may still be binding (the container
  # start already succeeded), so this never changes the start's exit status.
  # `mt-admin worker-readiness <name>` is the strict gate.
  check_tenant_worker_readiness "$name" || true
  return 0
}

# Stop init-managed processes/supervisors without asking a potentially broken
# container runtime to prove quiescence. Only the userns repair uses this as an
# intermediate step; ordinary stop/export still require runtime-backed quiescence.
stop_tenant_init_services() {
  local name="$1"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    stop_tenant_systemd "$name"
  else
    stop_tenant_openrc "$name"
  fi
}

stop_tenant() {
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"

  say "=== Stopping tenant: $name ==="
  # Without the account there is no rootless store or user manager to stop.
  # Do not turn that into a silent success while an old process may still run.
  if tenant_rootless_account_gone "$name"; then
    tenant_former_identity_idle "$name" || return 1
    say "tenant account '$name' is gone and no process of its former uids remains; nothing is left to stop"
    return 0
  fi
  stop_tenant_init_services "$name" || return 1

  stop_tenant_vision "$name"
  stop_tenant_voice "$name"
  stop_tenant_pebble "$name"
  stop_tenant_opencode "$name"
  stop_tenant_kimi "$name"
  stop_tenant_opencode2 "$name"
  stop_tenant_lunardepth "$name"
  stop_tenant_postgres "$name"

  # WI#133/#134: stopping must be verified, not assumed. On OpenRC a container
  # with a restart policy (or a -sup babysitter still registered) can be
  # respawned by the runtime after the stop calls above; on any init an
  # unclassifiable writer state must not pass silently. Fail loudly instead of
  # leaving a tenant whose writers are live while its daemon and PostgreSQL
  # are down (the "no quiesce active writers" condition). WI#137: the check is
  # polled over a bounded window because supervise-daemon teardown is
  # asynchronous — a writer mid-teardown reports active for a few seconds
  # after a healthy stop.
  local writer_rc=0
  await_writer_quiescence "$name" || writer_rc=$?
  case "$writer_rc" in
    0) ;;
    1) die "tenant '$name' still has active writers after stop" ;;
    *) die "could not verify writer quiescence for tenant '$name' after stop" ;;
  esac

  # WI#504: keep the rootless namespace alive through the final writer check,
  # then release its infra pod so the next start recreates a verified keeper.
  # WI#769: with the tenant's systemd user manager dead a release is
  # impossible without its user bus; the keeper is kept on purpose (one line,
  # exit 0) and the next start validates it before use.
  worker_egress_stop_keeper "$name" keep \
    || say "WARNING: could not release worker egress namespace keeper for '$name'" >&2

  # Shutdown must not be blocked by malformed legacy config or an unsafe
  # rollback path. Retire Nanocode only after every supported service is down.
  retire_tenant_nanocode "$name" \
    || die "tenant '$name' stopped, but legacy Nanocode retirement failed"
}

# WI#1283: the boundary returns 20 when a prerequisite explicitly refuses
# before stop_tenant. Record that decision before unlocking so an interruption
# during cleanup cannot turn a refusal into a request to restart services.
if [[ -z "${EXIT_STOP_REFUSED:-}" ]]; then
  readonly EXIT_STOP_REFUSED=20
fi

# Report the prerequisite on stderr and return the marker write status.
_refuse_stop_for_upgrade() {  # <name> <reason>
  printf 'error: %s\n' "$2" >&2
  _record_stop_phase "$1" refused
}

# External upgrade wrappers use this boundary so migration readiness cannot race
# another DarkIRC writer between the check and the completed tenant stop.
stop_tenant_for_upgrade() {
  local name="$1" scope_id result=0 writer_lock_owned=false
  name="$(sanitize_name "$name")"
  # Initialize this attempt before any prerequisite can exit early.
  _ensure_marker_dir || die "could not prepare the stop-phase marker directory for tenant '$name'"
  _reset_stop_phase_file "$name" \
    || die "could not record the stop phase for tenant '$name'; refusing to stop"

  # The wrapper built candidates in an earlier invocation. Confirm the tenant
  # and all lanes again here, while a refusal can still leave services alone.
  local -A stop_workers=()
  local selection_error
  if ! tenant_worker_selection "$name" stop_workers selection_error; then
    _refuse_stop_for_upgrade "$name" "$selection_error; tenant '$name' was not stopped" \
      || die "could not record the stop phase for tenant '$name'; refusing to stop"
    return "$EXIT_STOP_REFUSED"
  fi

  # WI#456 review SR-1: this is the stop boundary the external upgrade wrapper
  # (ic/scripts/upgrade-tenant.sh) uses — it runs upgrade-preflight.sh, then
  # `stop-tenant-for-upgrade`, then `build-tenant`, so it never reaches
  # upgrade_tenant_locked's own preflight. Check the opencode2 builder floor
  # here too, or a below-floor host strands the tenant on that path exactly as
  # before. Runs root-side and read-only; nothing has been stopped yet.
  if [[ "${stop_workers[opencode2]}" == true ]]; then
    if ! opencode2_builder_supported; then
      _refuse_stop_for_upgrade "$name" \
        "$OPENCODE2_BUILDER_FLOOR_PROBLEM; tenant '$name' was not stopped" \
        || die "could not record the stop phase for tenant '$name'; refusing to stop"
      return "$EXIT_STOP_REFUSED"
    fi
  fi
  if [[ "${stop_workers[lunardepth]}" == true ]]; then
    if ! lunardepth_preflight "$name"; then
      _refuse_stop_for_upgrade "$name" \
        "LunarDepth preflight failed; tenant '$name' was not stopped" \
        || die "could not record the stop phase for tenant '$name'; refusing to stop"
      return "$EXIT_STOP_REFUSED"
    fi
  fi

  if tenant_darkirc_enabled "$name"; then
    if [[ "$DARKIRC_WRITER_LOCK_HELD" != true ]]; then
      darkirc_writer_lock "$name"
      writer_lock_owned=true
    fi
    scope_id="$(darkirc_scope_id "$name")"
    if ! darkirc_scope_id_usable "$scope_id"; then
      _refuse_stop_for_upgrade "$name" \
        "invalid DarkIRC scope ID; tenant '$name' was not stopped" \
        || die "could not record the stop phase for tenant '$name'; refusing to stop"
      _stop_for_upgrade_unlock "$writer_lock_owned"
      return "$EXIT_STOP_REFUSED"
    fi
    if ! run_darkirc_key_helper "$name" migration-ready \
      --tenant "$name" --scope-id "$scope_id" --json >/dev/null; then
      _refuse_stop_for_upgrade "$name" \
        "DarkIRC migration state is not settled; refusing upgrade; tenant '$name' was not stopped" \
        || die "could not record the stop phase for tenant '$name'; refusing to stop"
      _stop_for_upgrade_unlock "$writer_lock_owned"
      return "$EXIT_STOP_REFUSED"
    fi
  fi

  # WI#1283: from here the stop is committed. The record must land before the
  # first stop action, so a stop that dies halfway can never be misread as a
  # pre-stop refusal; a failure to record it keeps the stop from starting at all.
  _record_stop_phase "$name" started \
    || die "could not record that the stop of tenant '$name' started; refusing to stop"
  stop_tenant "$name" || result=$?
  _stop_for_upgrade_unlock "$writer_lock_owned"
  return "$result"
}

# Release the DarkIRC writer lock only when this boundary took it itself, so an
# inherited lock (upgrade_tenant_locked, migration-export) stays held.
_stop_for_upgrade_unlock() {  # <owned>
  if [[ "$1" == true ]]; then
    darkirc_writer_unlock
  fi
}

# Machine export runs as a child so its existing passphrase and archive handling
# stay in export-tenant.sh. Both inherited lock descriptors remain open until that
# child has validated readiness, stopped/verified writers, pinned DarkIRC state,
# and sealed the final bundle.
migration_export_child() {
  local name="$1"
  shift
  local -a inherited_env=(
    "LUNARWING_MT_EXPORT_BOUNDARY_TENANT=$name"
    "LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD=$LUNARWING_MT_ACTIVE_LIFECYCLE_LOCK_FD"
    "LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_TENANT=$name"
  )
  if [[ "$DARKIRC_WRITER_LOCK_HELD" == true ]]; then
    inherited_env+=(
      "LUNARWING_MT_INHERITED_DARKIRC_LOCK_FD=$DARKIRC_WRITER_LOCK_FD"
      "LUNARWING_MT_INHERITED_DARKIRC_LOCK_SCOPE=$DARKIRC_WRITER_SCOPE"
    )
  fi
  env "${inherited_env[@]}" "$SCRIPT_DIR/export-tenant.sh" "$name" "$@"
}

migration_export_darkirc_locked() {
  local name="$1" scope_id
  shift
  scope_id="$(darkirc_scope_id "$name")"
  validate_darkirc_scope_id "$scope_id"
  run_darkirc_key_helper "$name" migration-ready \
    --tenant "$name" --scope-id "$scope_id" --json >/dev/null \
    || die "DarkIRC migration state is not settled; refusing export"
  migration_export_child "$name" "$@"
}

migration_export_boundary_locked() {
  local name="$1"
  shift
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  if tenant_darkirc_enabled "$name"; then
    with_darkirc_writer_lock "$name" migration_export_darkirc_locked "$name" "$@"
  else
    migration_export_child "$name" "$@"
  fi
}

migration_export_boundary() {
  local name="$1"
  shift
  name="$(sanitize_name "$name")"
  with_tenant_lifecycle_lock "$name" migration_export_boundary_locked "$name" "$@"
}

upgrade_wrapper_child() {
  local name="$1"
  shift
  local -a inherited_env=(
    "LUNARWING_MT_UPGRADE_BOUNDARY_TENANT=$name"
    "LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD=$LUNARWING_MT_ACTIVE_LIFECYCLE_LOCK_FD"
    "LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_TENANT=$name"
    "LUNARWING_MT_INHERITED_UPGRADE_LOCK_FD=$LUNARWING_MT_ACTIVE_UPGRADE_LOCK_FD"
  )
  if [[ "$DARKIRC_WRITER_LOCK_HELD" == true ]]; then
    inherited_env+=(
      "LUNARWING_MT_INHERITED_DARKIRC_LOCK_FD=$DARKIRC_WRITER_LOCK_FD"
      "LUNARWING_MT_INHERITED_DARKIRC_LOCK_SCOPE=$DARKIRC_WRITER_SCOPE"
    )
  fi
  env "${inherited_env[@]}" "$SCRIPT_DIR/upgrade-tenant.sh" "$@"
}

upgrade_wrapper_boundary_locked() {
  local name="$1" upgrade_lock_fd result=0
  shift
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  # WI#505: fail fast instead of blocking on an upgrade lock orphaned by
  # leaked descriptors in tenant daemons started under the lock.
  _lock_held_preflight "upgrade for '$name'" "${BUILD_LOCK}.${name}.upgrade"
  _lw_lock_open_fd "${BUILD_LOCK}.${name}.upgrade" upgrade_lock_fd
  flock -x "$upgrade_lock_fd" || die "failed to acquire tenant upgrade lock"
  LUNARWING_MT_ACTIVE_UPGRADE_LOCK_FD="$upgrade_lock_fd"
  if tenant_darkirc_enabled "$name"; then
    with_darkirc_writer_lock "$name" upgrade_wrapper_child "$name" "$@" || result=$?
  else
    upgrade_wrapper_child "$name" "$@" || result=$?
  fi
  unset LUNARWING_MT_ACTIVE_UPGRADE_LOCK_FD
  flock -u "$upgrade_lock_fd" || result=1
  exec {upgrade_lock_fd}>&-
  return "$result"
}

upgrade_wrapper_boundary() {
  local name="$1"
  shift
  name="$(sanitize_name "$name")"
  with_tenant_lifecycle_lock "$name" upgrade_wrapper_boundary_locked "$name" "$@"
}

validate_upgrade_wrapper_boundary_locked() {
  local name="$1" upgrade_fd="${LUNARWING_MT_INHERITED_UPGRADE_LOCK_FD:-}"
  [[ "${LUNARWING_MT_UPGRADE_BOUNDARY_TENANT:-}" == "$name" ]] \
    || die "upgrade wrapper boundary tenant marker mismatch"
  inherited_lock_fd_is_held "$upgrade_fd" "${BUILD_LOCK}.${name}.upgrade" \
    || die "invalid inherited tenant upgrade lock"
  if tenant_darkirc_enabled "$name"; then
    with_darkirc_writer_lock "$name" true
  elif [[ -n "${LUNARWING_MT_INHERITED_DARKIRC_LOCK_FD:-}${LUNARWING_MT_INHERITED_DARKIRC_LOCK_SCOPE:-}" ]]; then
    die "unexpected inherited DarkIRC writer lock for disabled tenant '$name'"
  fi
}

validate_upgrade_wrapper_boundary() {
  local name="$1"
  name="$(sanitize_name "$name")"
  with_tenant_lifecycle_lock "$name" validate_upgrade_wrapper_boundary_locked "$name"
}

validate_migration_export_boundary_locked() {
  local name="$1"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  if tenant_darkirc_enabled "$name"; then
    with_darkirc_writer_lock "$name" true
  elif [[ -n "${LUNARWING_MT_INHERITED_DARKIRC_LOCK_FD:-}${LUNARWING_MT_INHERITED_DARKIRC_LOCK_SCOPE:-}" ]]; then
    die "unexpected inherited DarkIRC writer lock for disabled tenant '$name'"
  fi
}

validate_migration_export_boundary() {
  local name="$1"
  name="$(sanitize_name "$name")"
  [[ "${LUNARWING_MT_EXPORT_BOUNDARY_TENANT:-}" == "$name" ]] \
    || die "migration export boundary tenant marker mismatch"
  with_tenant_lifecycle_lock "$name" validate_migration_export_boundary_locked "$name"
}

restart_tenant() {
  local name="$1"
  # WI#731: both halves need the tenant's user bus; recover it once up front
  # (and print the one line either way) instead of letting the stop phase fail
  # per unit against a dead manager.
  ensure_init_system
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _tenant_user_manager_gate "$name" recover || return 1
  fi
  stop_tenant "$name"
  start_tenant "$name"
}

# Classifies a failed tenant podman probe: returns 0 when the output matches
# the rootless userns join-machinery failure (WI#142) — podman's pause/conmon
# join path fails before it can re-exec into the existing user namespace.
_podman_userns_join_failure() {  # <probe-output>
  local out="$1"
  grep -q "cannot re-exec process to join the existing user namespace" <<<"$out" \
    || grep -q "failed to reexec: Permission denied" <<<"$out" \
    || grep -q "Try running .*podman system migrate" <<<"$out"
}

# The tenant worker lanes and their image refs ("<lane> <ref>" per line), in
# status-display order. Mirrors the refs 09-worker-config.sh's
# start_tenant_<lane> functions pass to _ensure_tenant_image. Whether a lane is
# actually expected for a given tenant is the caller's job
# (tenant_worker_enabled — add-tenant --with-<lane>).
_worker_image_refs() {
  printf '%s %s\n' \
    pebble lunarwing-worker-pebble:latest \
    opencode lunarwing-worker-opencode:latest \
    opencode2 lunarwing-worker-opencode2:latest \
    lunardepth lunarwing-worker-lunardepth:latest \
    kimi lunarwing-worker-kimi:latest
}

# Repair a tenant's broken rootless-podman user-namespace pairing (WI#142).
#
# Symptom: every `podman` invocation as the tenant — including the agent's
# tool-shell commands inside the workload scopes — fails with
# "cannot re-exec process to join the existing user namespace" (or the
# "... Try running 'podman system migrate'" wrapper): the pause/conmon
# processes live in a user namespace the tenant can no longer join. Known
# triggers: rootless state left by a previous uid holder, state created under
# a foreign euid (host-side podman run against tenant dirs), or podman stacks
# created inside a context (daemon-forked workload scope) whose namespace
# pairing other contexts cannot rejoin. See
# docs/bugs/BUG-workload-scope-podman-userns.md.
#
# Sequence, under the tenant lifecycle lock:
#   probe (healthy -> no-op) -> stop init services/supervisors (init-agnostic)
#   -> stale pause.pid cleanup -> `podman system migrate` as the tenant
#   (stops remaining containers and resets the userns pairing) -> full tenant
#   stop with verified writer quiescence -> start tenant
#   (recreates pg/vision/voice/daemon/workers in a clean, tenant-owned
#   userns) -> verify probe.
#
# The stop/start cycle is deliberate: conmons already running inside the
# foreign userns cannot be stopped by tenant podman (the same join failure),
# so the init system must stop them. Quadlet/OpenRC units recreate the
# sidecars on the way back up.
repair_tenant_podman_userns() {
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_container_runtime
  [[ "$MT_ROOTLESS" == "true" && "$CONTAINER_RT" == "podman" ]] \
    || die "fix-podman-userns only applies to rootless podman tenants ('$name' uses $CONTAINER_RT)"
  with_tenant_lifecycle_lock "$name" _repair_tenant_podman_userns_locked "$name"
}

_repair_tenant_podman_userns_locked() {
  local name="$1"
  local probe rc=0

  rc=0
  probe="$(_ctr "$name" ps 2>&1)" || rc=$?
  if (( rc == 0 )); then
    say "rootless podman probe OK for $name; userns pairing is healthy, nothing to repair"
    return 0
  fi
  say "rootless podman probe failed for $name (rc=$rc):"
  printf '%s\n' "$probe"
  if ! _podman_userns_join_failure "$probe"; then
    # Not the userns-join signature. Still try the cheap, side-effect-free
    # pause.pid cleanup; anything beyond that needs a human looking at the
    # error (storage corruption, registry auth, ...) rather than a
    # stop/migrate/start cycle.
    clean_stale_pause_pid "$name"
    rc=0
    probe="$(_ctr "$name" ps 2>&1)" || rc=$?
    if (( rc == 0 )); then
      say "podman OK for $name after stale pause.pid cleanup"
      return 0
    fi
    die "podman for '$name' fails with an error that is not the userns-join signature; inspect the output above before repairing manually"
  fi

  say "userns join failure confirmed for $name; repairing (stop services -> cleanup -> migrate -> verify stopped -> start)"

  # stop_tenant's final writer probe necessarily fails while podman is broken.
  # Stop its init-managed launchers first, repair the runtime, THEN run the full
  # verified stop. Never treat failed runtime introspection as snapshot-safe.
  stop_tenant_init_services "$name" \
    || die "could not stop init services for '$name'; refusing podman userns repair"
  clean_stale_pause_pid "$name"

  say "running 'podman system migrate' as $name (resets the rootless userns pairing) ..."
  rc=0
  probe="$(_ctr "$name" system migrate 2>&1)" || rc=$?
  if (( rc != 0 )); then
    say "WARNING: 'podman system migrate' failed for $name (rc=$rc); continuing with cleanup only" >&2
    printf '%s\n' "$probe" >&2
  fi

  stop_tenant "$name" || return 1
  # Keep the worker subshells' errexit live on this recovery path too.
  local startup_rc caller_errexit=false
  [[ $- != *e* ]] || caller_errexit=true
  set +e
  start_tenant "$name"
  startup_rc=$?
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  [[ "$startup_rc" == 0 ]] || return 1

  rc=0
  probe="$(_ctr "$name" ps 2>&1)" || rc=$?
  if (( rc != 0 )); then
    say "podman probe still failing after repair for $name:" >&2
    printf '%s\n' "$probe" >&2
    die "rootless podman userns repair did not recover tenant '$name'; rebooting the tenant host (or the tenant user manager) is the remaining remedy"
  fi

  # The runtime probe does not prove the tenant store still holds the images
  # its selected workers need: a failed save|load during start_tenant (or a
  # store-level problem) leaves already-materialized containers running while
  # the image itself is absent, so the next recreate would strand the worker
  # (WI#271). The userns repair itself succeeded, so warn — do not fail.
  _userns_repair_report_worker_images "$name"
}

# Post-repair worker-image inventory for the userns repair path (WI#1303).
# Split out of _repair_tenant_podman_userns_locked so the caller stays inside
# the function-size budget and so the three-state gate can be exercised on its
# own.
#
# rc=1 (confirmed unselected) skips silently — that is an operator choice.
# rc=2 (unconfirmable) used to collapse into the same `|| continue`, so an
# unreadable ports registry verified no lane at all and the repair still
# printed a bare "probe OK": a clean verdict built on zero evidence. Report
# those lanes instead, and keep the warn-only shape (the repair itself
# succeeded, so this must never `die`).
_userns_repair_report_worker_images() {  # <tenant>
  local name="$1" lane img selection_rc=0
  local missing_images="" unconfirmed_lanes=""
  while read -r lane img; do
    selection_rc=0
    tenant_worker_enabled "$name" "$lane" || selection_rc=$?
    if (( selection_rc == 1 )); then
      continue
    elif (( selection_rc != 0 )); then
      unconfirmed_lanes+="${unconfirmed_lanes:+ }$lane"
      continue
    fi
    _ctr_probe "$name" image inspect "$img" && continue
    missing_images+="${missing_images:+ }$img"
  done < <(_worker_image_refs)

  if [[ -n "$unconfirmed_lanes" ]]; then
    say "WARNING: cannot confirm whether worker lane(s) $unconfirmed_lanes are selected for $name (ports registry read failed); their images were NOT checked" >&2
    say "  re-run 'mt-admin status $name' once the ports registry is readable to complete the image inventory" >&2
  fi
  if [[ -n "$missing_images" ]]; then
    say "WARNING: worker image(s) missing from ${name}'s rootless store after repair: $missing_images" >&2
    say "  running containers are unaffected, but the next recreate needs the image; re-distribute with 'start-tenant $name' (build the image first if the admin store also lacks it)" >&2
  fi

  local verdict="probe OK"
  if [[ -n "$missing_images" ]]; then
    verdict+="; worker image(s) missing"
  fi
  if [[ -n "$unconfirmed_lanes" ]]; then
    verdict+="; worker selection unconfirmed for $unconfirmed_lanes"
  fi
  say "rootless podman userns repair complete for $name ($verdict)"
}

darkirc_managed_state_exists() {
  local state_root
  state_root="$(tenant_state_dir "$1")/darkirc/key-exchange"
  [[ -e "$state_root" || -L "$state_root" ]]
}

upgrade_tenant_darkirc_locked() {
  local name="$1" scope_id
  scope_id="$(darkirc_scope_id "$name")"
  validate_darkirc_scope_id "$scope_id"
  run_darkirc_key_helper "$name" migration-ready \
    --tenant "$name" --scope-id "$scope_id" --json >/dev/null \
    || die "DarkIRC managed state is not settled; upgrade refused"
  # The caller retains the DarkIRC writer lock while upgrade_tenant_locked stops
  # the tenant, closing the readiness-check/stop race.
  upgrade_tenant_locked "$@"
}

# In-place tenant upgrade: composes the verified sequence (backup -> fetch ->
# clean-tree gate -> stop -> checkout as the tenant user -> rebuild with WASM ->
# re-render units -> patch env -> start). The verbs it calls dispatch
# OpenRC/systemd themselves, so this works on any supported init system. See
# docs/ops/TENANT-RENAME-MIGRATION-1.1.9.md for the 1.1.9 rename specifics.
# OpenRC additionally neutralizes fleet proxy units before backup/probes, then
# validates proxy settings before stopping (WI#376 / !1547). Other units retain
# their installed stop contract until the old processes have been stopped.
upgrade_tenant() {
  local name="$1"
  shift
  name="$(sanitize_name "$name")"
  tenant_identity_record "$name" \
    || die "cannot record the uid of tenant '$name' in $TENANT_IDENTITY_DIR; refusing upgrade"
  (
    trap 'rc=$?; [[ "$rc" -eq 0 ]] || clear_sandbox_image_status "$name"' EXIT
    with_tenant_lifecycle_lock "$name" _upgrade_tenant_lifecycle_locked "$name" "$@"
  )
}

_upgrade_tenant_lifecycle_locked() {
  local name="$1" upgrade_lock_fd upgrade_rc caller_errexit=false
  say "acquiring tenant upgrade lock ..."
  # WI#505: fail fast instead of blocking on an upgrade lock orphaned by
  # leaked descriptors in tenant daemons started under the lock.
  _lock_held_preflight "upgrade for '$name'" "${BUILD_LOCK}.${name}.upgrade"
  _lw_lock_open_fd "${BUILD_LOCK}.${name}.upgrade" upgrade_lock_fd
  flock -x "$upgrade_lock_fd" || die "failed to acquire tenant upgrade lock"
  # Track the descriptor so OpenRC service starts inside the locked section
  # close it before exec; an inherited fd would orphan the lock on a die.
  LUNARWING_MT_UPGRADE_LOCK_FD="$upgrade_lock_fd"
  [[ $- != *e* ]] || caller_errexit=true
  set +e
  if tenant_darkirc_enabled "$name" && darkirc_managed_state_exists "$name"; then
    with_darkirc_writer_lock "$name" upgrade_tenant_darkirc_locked "$@"
    upgrade_rc=$?
  else
    upgrade_tenant_locked "$@"
    upgrade_rc=$?
  fi
  unset LUNARWING_MT_UPGRADE_LOCK_FD
  flock -u "$upgrade_lock_fd" || die "failed to release tenant upgrade lock"
  exec {upgrade_lock_fd}>&-
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  return "$upgrade_rc"
}

# ── WI#527: pre-stop candidate builds and post-stop convergence ──────────────
# upgrade-tenant used to stop first and rebuild second, so any lane build failure
# stranded the tenant with every lane down (WI#456 SF-4). The upgrade now checks
# out the target and builds every selected worker image to a candidate tag while
# the tenant still runs, stops, rebuilds only the daemon/bridge/WASM, promotes
# the candidates once all of them exist, and converges on a failure by what was
# actually built (stage markers), never by matching die prose.

# Check out <commit> as the tenant user. Returns non-zero instead of dying so a
# pre-stop abort can restore the previous commit and a recovery can report it.
_upgrade_checkout() {  # <name> <lw_root> <ref-name> <commit> <create-branch:true|false>
  local name="$1" lw_root="$2" ref_name="$3" commit="$4" create_branch="${5:-false}"
  local tgit=(sudo -u "$name" git -c safe.directory="$lw_root" -C "$lw_root")
  if [[ "$create_branch" == true ]]; then
    # Branch on origin: (re)create the local branch on the pinned fetched commit
    # so concurrent ref updates cannot change the deployed source.
    "${tgit[@]}" checkout -B "$ref_name" "$commit"
  else
    "${tgit[@]}" checkout "$commit"
  fi
}

# Discard this run's candidate worker and managed sandbox images. Best effort:
# a stale candidate never affects the running lanes, which still use :latest.
cleanup_candidate_workers() {  # <name>
  local name="$1" lane candidate_ref rc=0
  local -a lanes=() kept=()
  cleanup_candidate_sandbox_image "$name" || rc=1
  mapfile -t lanes < <(upgrade_candidate_lanes "$name")
  if [[ "${#lanes[@]}" -eq 0 ]]; then return "$rc"; fi
  if [[ -n "${CONTAINER_RT:-}" && -n "$(command -v "$CONTAINER_RT" 2>/dev/null)" ]]; then
    for lane in "${lanes[@]}"; do
      _upgrade_validate_lane "$lane" || continue
      candidate_ref="$(upgrade_candidate_image_ref "$name" "$lane")"
      "$CONTAINER_RT" rmi "$candidate_ref" >/dev/null 2>&1 || kept+=("$lane")
    done
  else
    kept=("${lanes[@]}")
  fi
  _ensure_marker_dir
  # TD-13: only forget lanes whose image was actually removed, so a skipped rmi
  # stays visible to the next cleanup instead of leaking a stale candidate.
  if [[ "${#kept[@]}" -eq 0 ]]; then
    : >"$(tenant_candidate_lanes_file "$name")"
  else
    printf '%s\n' "${kept[@]}" >"$(tenant_candidate_lanes_file "$name")"
  fi
  return "$rc"
}

# WI#527 (run-300 TO-1): run a candidate-build or promote verb under the tenant
# upgrade lock. The upgrade wrapper holds that lock for its whole run and
# re-enters this script for these verbs, so an inherited descriptor is used as
# is: the parent already serialises the run, and a second open-file description
# would block against it forever. Any other caller holds the lock for the whole
# verb, which closes the check-then-run race the old preflight left open (it
# released the probe immediately).
with_tenant_upgrade_lock() {  # <name> <cmd> [args...]
  local name="$1" lock_fd rc=0
  shift
  if upgrade_lock_inherited_for "$name"; then
    "$@"
    return
  fi
  _lock_held_preflight "upgrade for '$name'" "${BUILD_LOCK}.${name}.upgrade" || return 1
  _lw_lock_open_fd "${BUILD_LOCK}.${name}.upgrade" lock_fd || return 1
  flock -x "$lock_fd" || { eval "exec $lock_fd>&-"; return 1; }
  "$@" || rc=$?
  flock -u "$lock_fd" || rc=1
  eval "exec $lock_fd>&-"
  return "$rc"
}

# Build every selected worker image to a candidate tag while the tenant runs.
# On failure, discard the candidates and return the clone to <previous_commit>,
# so the running tenant is exactly as it was. Never dies.
upgrade_build_candidates_prestop() {  # <name> <lw_root> <previous_commit> <pebble> <oc> <kimi> <oc2> <release_ref> <lunardepth> [sandbox_policy] [selected_commit]
  local name="$1" lw_root="$2" previous_commit="$3"
  local pebble="$4" oc="$5" kimi="$6" oc2="$7" release_ref="$8" lunardepth="${9:-false}"
  local sandbox_policy="${10:-$SANDBOX_IMAGE_POLICY}" selected_commit="${11:-}"
  local rc=0 caller_errexit=false
  [[ $- != *e* ]] || caller_errexit=true
  set +e
  ( set -e; build_candidate_workers "$name" "$oc" "$kimi" "$oc2" "$pebble" "false" "$release_ref" "$lunardepth" "$sandbox_policy" "$selected_commit" )
  rc=$?
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  [[ "$rc" -eq 0 ]] && return 0
  say "worker candidate build failed; discarding candidates and restoring the previous checkout (tenant was not stopped)" >&2
  cleanup_candidate_workers "$name"
  clear_sandbox_image_status "$name"
  _upgrade_checkout "$name" "$lw_root" "$previous_commit" "$previous_commit" false \
    || say "WARNING: could not return the clone to $previous_commit; tenant '$name' is still running its previous build" >&2
  return "$rc"
}

# Converge after a post-stop upgrade step failed: restart the tenant on its
# previous build, then die with a message naming the cause and the real state.
#
# run-287 SX-1: an in-place restart is only honest while the NEW daemon binary
# has not been built. Once the daemon stage completed, a restart runs the target
# binary and applies the target's migrations, so this path rebuilds the previous
# commit before starting. If even that fails, the tenant is reported stopped
# with explicit rollback commands — never as "restored".
upgrade_converge_after_failure() {  # <name> <lw_root> <previous_commit> <cause>
  local name="$1" lw_root="$2" previous_commit="$3" cause="$4"
  local describe_prev rc=0 caller_errexit=false stage_state stage_note=""
  describe_prev="$(sudo -u "$name" git -c safe.directory="$lw_root" -C "$lw_root" \
    describe --tags --always "$previous_commit" 2>/dev/null || printf '%s' "$previous_commit")"
  [[ $- != *e* ]] || caller_errexit=true

  # run-294 TJ-9: tri-state, never fail-open on a missing/unreadable marker.
  stage_state="$(upgrade_daemon_stage_state "$name")"
  [[ "$stage_state" == unknown ]] \
    && stage_note=" (build stage unreadable; treating it as past the daemon build)"

  if [[ "$stage_state" == none ]]; then
    say "" >&2
    say "upgrade aborted: $cause; the new daemon was not built, restarting tenant '$name' on its previous build (WI#527) ..." >&2
    # TD-4: restore any already-promoted worker/sandbox :latest tags before restarting.
    restore_promoted_workers "$name" \
      || say "WARNING: could not restore every worker/sandbox :latest tag; see the warnings above" >&2
    # WI#970 (ARE-2): the daemon and bridge binaries on disk are the previous
    # build, but the checkout is at the target. Return it to the previous
    # commit before starting, so the units, the post-start bridge check and the
    # source all describe the build that is actually running.
    _upgrade_checkout "$name" "$lw_root" "$previous_commit" "$previous_commit" false \
      || say "WARNING: could not return the clone to $previous_commit; the XMPP bridge check compares against the target commit" >&2
    set +e
    ( start_tenant "$name" )
    rc=$?
    if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
    cleanup_candidate_workers "$name"
    if [[ "$rc" -eq 0 ]]; then
      die "upgrade aborted: $cause; tenant '$name' is running its previous build ($describe_prev)"
    fi
    die "upgrade aborted: $cause; automatic restart FAILED — tenant '$name' remains stopped. Fix the failure and run: $0 start-tenant $name"
  fi

  say "" >&2
  say "upgrade aborted: $cause; the new daemon was built$stage_note, so restoring tenant '$name' to $describe_prev by rebuilding it (WI#527) ..." >&2
  # TD-4: restore old worker/sandbox :latest tags before rebuilding the previous
  # daemon so a "restored" report never leaves new images beside the old daemon.
  restore_promoted_workers "$name" \
    || say "WARNING: could not restore every worker/sandbox :latest tag; see the warnings above" >&2
  set +e
  (
    set -e
    _upgrade_checkout "$name" "$lw_root" "$previous_commit" "$previous_commit" false
    # TJ-8: non-strict WASM. If the target build failed *because* the WASM
    # toolchain is broken, a strict restore fails the same way and leaves the
    # tenant stopped although the previous binary and its installed artifacts
    # are fine.
    build_tenant "$name" "true" "false" "false" "false" "false" "false" "false"
    render_tenant_units "$name"
    patch_tenant_env "$name"
    start_tenant "$name"
  )
  rc=$?
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  cleanup_candidate_workers "$name"
  if [[ "$rc" -eq 0 ]]; then
    die "upgrade aborted: $cause; tenant '$name' was automatically restored and is running $describe_prev"
  fi
  die "upgrade aborted: $cause; automatic restore FAILED — tenant '$name' remains stopped. Roll back with: sudo -u $name git -C $lw_root checkout $previous_commit && $0 build-tenant $name --with-wasm --require-wasm && $0 start-tenant $name"
}

upgrade_tenant_locked() {
  local name="$1" target="$2" source_repo="$3" do_backup="$4" do_render="$5"
  local sandbox_policy="${6:-$SANDBOX_IMAGE_POLICY}"
  local lw_root repo
  lw_root="$(tenant_lw_root "$name")"
  repo="$(tenant_repo "$name")"
  validate_sandbox_image_policy "$sandbox_policy"

  [[ -d "$lw_root/.git" ]] || die "no git checkout at $lw_root; run add-tenant first"

  # WI#376: even a status/stop of another tenant may rebuild OpenRC's entire
  # dependency cache. Neutralize ALL installed proxies before any such call,
  # including backup preflights. Mandatory even with --skip-render.
  ensure_init_system
  if [[ "$INIT_SYSTEM" == openrc ]]; then
    render_all_openrc_proxy_units || die "failed to neutralize OpenRC proxy units; tenant was not stopped"
  fi

  local tgit=(sudo -u "$name" git -c safe.directory="$lw_root" -c safe.directory="$LUNARWING_ROOT" -C "$lw_root")

  if [[ -n "$source_repo" ]]; then
    [[ -d "$source_repo/.git" || -f "$source_repo/HEAD" ]] || die "--source-repo $source_repo is not a git repository"
    say "pointing origin at $source_repo ..."
    "${tgit[@]}" remote set-url origin "$source_repo" || die "failed to retarget origin"
  fi

  local before
  before="$("${tgit[@]}" describe --tags --always 2>/dev/null || echo unknown)"
  say "upgrading tenant '$name': $before -> $target"

  if [[ "$do_backup" == "true" ]]; then
    backup_tenant_postgres "$name"
  else
    say "skipping pre-upgrade backup (--no-backup)"
  fi

  say "fetching tags + refs from origin (as $name) ..."
  "${tgit[@]}" fetch --tags --prune origin || die "git fetch failed"

  local checkout_ref target_commit operator_release_ref
  _resolve_operator_upgrade_target "$target" \
    || die "$OPERATOR_UPGRADE_TARGET_ERROR (tenant was not stopped)"
  target_commit="$OPERATOR_UPGRADE_TARGET_COMMIT"
  operator_release_ref="$OPERATOR_UPGRADE_TARGET_REF"
  "${tgit[@]}" cat-file -e "${target_commit}^{commit}" 2>/dev/null \
    || die "operator-selected commit $target_commit is missing from tenant clone $lw_root after fetch (tenant was not stopped)"
  checkout_ref="$target"
  if "${tgit[@]}" rev-parse --verify --quiet "refs/remotes/origin/$target" >/dev/null 2>&1; then
    checkout_ref="origin/$target"
  fi

  local build_lock_fd migrations_type previous_commit
  # WI#1293: use the same checked selection for prerequisites and candidates.
  local -A upgrade_workers=()
  local selection_error
  tenant_worker_selection "$name" upgrade_workers selection_error \
    || die "$selection_error; tenant '$name' was not stopped"

  say "acquiring build lock for checkout ..."
  # run-294 TJ-12: fail fast instead of blocking silently on an inherited build
  # lock (WI#526 class) while other tenants wait.
  _lock_held_preflight "candidate build for '$name'" "$BUILD_LOCK"
  _lw_lock_open_fd "$BUILD_LOCK" build_lock_fd \
    || die "failed to open build lock for checkout"
  flock -x "$build_lock_fd" || die "failed to acquire build lock for checkout"
  prepare_tenant_checkout "$name" "$lw_root" "$target_commit"
  migrations_type="$("${tgit[@]}" cat-file -t "${target_commit}:ic/migrations" 2>/dev/null || true)"
  [[ "$migrations_type" == "tree" ]] \
    || die "target ref '$target' has no ic/migrations directory (tenant was not stopped)"

  # WI#330: validate/backfill enabled worker endpoints before stopping the
  # working tenant, not just before rebuilding placeholder-refusing images.
  # An unresolvable endpoint is an operator-fixable preflight failure.
  backfill_tenant_worker_base_urls "$name" upgrade_workers

  previous_commit="$("${tgit[@]}" rev-parse --verify HEAD)" \
    || die "failed to record current tenant commit"
  if [[ "$INIT_SYSTEM" == openrc ]] && tenant_proxy_enabled "$name"; then
    validate_openrc_proxy_env "$name" || die "proxy validation failed; tenant was not stopped"
  fi

  # WI#456: preflight the opencode2 builder floor while the tenant still runs.
  # build_opencode2_worker refuses a below-floor builder; the pre-stop candidate
  # build below would otherwise surface it after every lane was built.
  if [[ "${upgrade_workers[opencode2]}" == true ]]; then
    opencode2_builder_supported \
      || die "$OPENCODE2_BUILDER_FLOOR_PROBLEM; tenant '$name' was not stopped"
  fi
  if [[ "${upgrade_workers[lunardepth]}" == true ]]; then
    lunardepth_preflight "$name" || die "LunarDepth preflight failed; tenant '$name' was not stopped"
  fi

  # WI#527 (run-287 SX-2): check out the target and build every selected worker
  # image to a candidate tag WHILE the tenant still runs. Image builds do not
  # need the tenant down, so any lane build failure is now a no-op for a running
  # tenant (the checkout is reverted and the candidates discarded) instead of a
  # stranding stop-then-fail.
  say "checking out $target at $target_commit (as $name) ..."
  if [[ "$checkout_ref" != "$target" ]]; then
    _upgrade_checkout "$name" "$lw_root" "$target" "$target_commit" true
  else
    _upgrade_checkout "$name" "$lw_root" "$target" "$target_commit" false
  fi || recover_failed_tenant_checkout "$name" "$lw_root" "$target" "$previous_commit"
  # TD-6: revert the checkout on pre-stop exits so the next attempt's
  # previous_commit is honest and the running tenant's clone is unchanged.
  if [[ ! -d "$repo/migrations" ]]; then
    _upgrade_checkout "$name" "$lw_root" "$previous_commit" "$previous_commit" false \
      || say "WARNING: could not return the clone to $previous_commit" >&2
    die "ic/migrations missing after checkout — wrong ref?"
  fi
  say "  now at: $("${tgit[@]}" describe --tags --always 2>/dev/null)"

  upgrade_build_candidates_prestop "$name" "$lw_root" "$previous_commit" \
    "${upgrade_workers[pebble]}" "${upgrade_workers[opencode]}" "${upgrade_workers[kimi]}" \
    "${upgrade_workers[opencode2]}" "$operator_release_ref" "${upgrade_workers[lunardepth]}" "$sandbox_policy" "$target_commit" \
    || die "worker image candidate build failed; tenant '$name' was not stopped and is unchanged"

  # Candidate builds read the tenant revision as its owner and build from
  # operator archives; the build lock guards that checkout/build sequence.
  # Release it before build_tenant,
  # which takes it again for the daemon build (a nested flock would deadlock).
  flock -u "$build_lock_fd" || die "failed to release build lock after candidate build"
  exec {build_lock_fd}>&-

  # The whole candidate build ran while the tenant was up; only now is it taken
  # down. Everything past this point converges through upgrade_converge_after_failure.
  # TD-6: on stop failure, revert the checkout so the running tenant's clone is
  # unchanged and a later "restore" rebuilds what was actually running.
  if ! stop_tenant "$name"; then
    _upgrade_checkout "$name" "$lw_root" "$previous_commit" "$previous_commit" false \
      || say "WARNING: could not return the clone to $previous_commit" >&2
    die "stop failed; not upgrading '$name'"
  fi
  say "building the target daemon, bridge and WASM for $name (tenant stopped) ..."
  local build_log
  build_log="$(mktemp "${TMPDIR:-/tmp}/lw-upgrade-build.XXXXXX")" \
    || die "cannot create upgrade build log; tenant '$name' remains stopped"
  local build_rc=0 caller_errexit=false
  [[ $- != *e* ]] || caller_errexit=true
  set +e
  ( set -e; build_tenant "$name" "true" "false" "false" "false" "false" "true" "false" ) 2>&1 \
    | tee "$build_log"
  build_rc=${PIPESTATUS[0]}
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  if [[ "$build_rc" -ne 0 ]]; then
    upgrade_converge_after_failure "$name" "$lw_root" "$previous_commit" \
      "target build failed (exit $build_rc); build log: $build_log"
  fi
  rm -f "$build_log"

  # Promote only after the daemon binary exists, so the new daemon and the new
  # worker/sandbox images switch together. A promote failure is recoverable by
  # re-running `$0 promote-worker-images <name>`.
  # TD-3: run in a subshell so die() exits the subshell, not this process; the
  # || branch can then converge the tenant instead of leaving it stopped.
  local promote_rc=0
  ( set -e; promote_candidate_workers "$name" ) || promote_rc=$?
  if [[ "$promote_rc" -ne 0 ]]; then
    upgrade_converge_after_failure "$name" "$lw_root" "$previous_commit" \
      "worker/sandbox image promotion failed (exit $promote_rc)"
  fi

  # Promotion already happened. A refused refresh must be reported, but the
  # tenant still needs its render, env patch and start (also under errexit).
  local refresh_rc=0
  ( upgrade_refresh_worker_containers "$name" ) || refresh_rc=$?

  local post_rc=0
  set +e
  if [[ "$do_render" == "true" ]]; then
    ( set -e; render_tenant_units "$name" ) || post_rc=$?
  else
    say "skipping ordinary render-units (--skip-render)"
  fi
  if [[ "$post_rc" -eq 0 ]]; then ( set -e; patch_tenant_env "$name" ) || post_rc=$?; fi
  if [[ "$post_rc" -eq 0 ]]; then
    ( set -e; migrate_tenant_xmpp_bridge_replay_defaults "$name" ) || post_rc=$?
  fi
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  if [[ "$post_rc" -ne 0 ]]; then
    upgrade_converge_after_failure "$name" "$lw_root" "$previous_commit" \
      "unit render/env patch failed (exit $post_rc)"
  fi

  local startup_rc=0
  TENANT_START_FAILED_WORKERS=()
  TENANT_START_NOT_ATTEMPTED_WORKERS=()
  set +e
  start_tenant "$name"
  startup_rc=$?
  if [[ "$caller_errexit" == true ]]; then set -e; else set +e; fi
  refresh_deployed_health_pipeline
  # WI#1085: prove the installed extension artifacts belong to the release the
  # daemon just moved to. Advisory only — a failed check must not strand an
  # otherwise healthy tenant, but it must not be silent either.
  if ! extension_artifacts_verify "$(tenant_state_dir "$name")" "$repo"; then
    say "WARNING: installed extension artifacts need a refresh for $name (see verify-extensions output above)" >&2
  fi
  # WI#715: the root-side Study Notes sync runs from a staged copy of this
  # checkout. Refresh it when a snapshot already exists so upgrade-delivered
  # fixes reach the hourly root job; a schedule an operator removed or disabled
  # stays that way (only the staged files are republished).
  refresh_deployed_knowledge_sync_scheduler

  # Pre-1.1.9 units embed renamed adapter paths that only keep working through
  # the 1.1.9-only compat symlinks — warn (don't fail) if any remain.
  local stale
  stale="$(grep -rlE 'ironclaw_weechat_wss|darkirc_channel_for_ironclaw' \
    /etc/init.d /etc/conf.d "$(tenant_home "$name")/.config/systemd/user" 2>/dev/null \
    | grep -F -- "$name" || true)"
  if [[ -n "$stale" ]]; then
    say "WARNING: these units still embed pre-rename paths (run render-units before v2.0.0):"
    say "$stale"
  fi

  say ""
  report_retained_sandbox_image "$name"
  if [[ "$startup_rc" -ne 0 ]]; then
    warn_err "tenant '$name' upgrade incomplete: $before -> $("${tgit[@]}" describe --tags --always 2>/dev/null); startup failed (status $startup_rc); $(_tenant_worker_start_failure_summary)"
    say "target is installed; repair the failed lanes and re-run start-tenant $name; verify with: $0 status $name"
    return "$startup_rc"
  fi
  if [[ "$refresh_rc" -ne 0 ]]; then
    warn_err "tenant '$name' upgrade incomplete: startup succeeded but worker-container refresh failed (status $refresh_rc); verify worker selection and images before retrying refresh-worker-containers and start-tenant"
    return "$refresh_rc"
  fi
  say "tenant '$name' upgraded: $before -> $("${tgit[@]}" describe --tags --always 2>/dev/null)"
  # run-300 TO-2: only now is the promotion final. Removing the rollback record
  # at the end of promote reported "restored" while new worker images stayed on
  # :latest when a later render/env/start step failed.
  clear_promote_rollback "$name"
  say "verify with: $0 status $name"
}

openrc_service_state() {
  local svc="$1" output state
  require_safe_openrc_proxy_units || return 1

  if output="$(_openrc_service "$svc" status 2>/dev/null)"; then
    state="$(grep -oE 'started|stopped|crashed' <<<"$output" | head -n 1 || true)"
    printf '%s\n' "${state:-started}"
    return 0
  fi

  state="$(grep -oE 'started|stopped|crashed' <<<"$output" | head -n 1 || true)"
  if [[ -n "$state" ]]; then
    printf '%s\n' "$state"
  elif [[ "$output" == *"session is not running"* ]]; then
    printf 'stopped\n'
  else
    printf 'unknown\n'
  fi
}

# Print the PID of the tenant's *daemon process* — the process that actually
# loaded the tenant env file — for read-only diagnostics such as
# /proc/<pid>/environ inspection (WI#268 overlay audits).
#
# On systemd this is the unit's MainPID, read through the tenant user manager
# (never the system bus). On OpenRC the daemon runs under supervise-daemon,
# whose pidfile holds the SUPERVISOR's PID (supervise-daemon(8): "-p pidfile
# Sets a path for the supervisor's pid file. Note that this is not the pid file
# of the process that is being supervised"). The tenant env file is applied
# even later, by lunarwing-openrc-env-exec.sh in the child. So the daemon PID
# comes from OpenRC's own per-service value record —
# $(rc_svcdir)/options/<svc>/child_pid, written by supervise-daemon itself
# (default rc_svcdir /run/openrc, overridable via RC_SVCDIR) — never from the
# supervisor pidfile.
#
# PID records are checked as byte streams BEFORE command substitution can
# discard NULs; only surrounding whitespace is stripped. A resolved PID must
# also be tenant-owned and /proc/<pid>/exe must match the device and inode at
# $(tenant_repo)/target/${PROFILE}/lunarwing used by both service renderers.
# Neither a tenant path in arbitrary arguments nor a forged argv[0] establishes
# daemon identity (WI#268 / !1276 review). Use the same LUNARWING_MT_PROFILE as
# the rendered service (release by default); unreadable or changed executables
# fail closed. /proc/<pid> existence alone is never sufficient.
#
# Prints the numeric PID and returns 0, or prints nothing and returns 1 when
# the PID cannot be resolved (unit not running/unknown state, missing or
# malformed record, or a PID that is not alive / not the tenant's daemon). A
# failed probe must be treated as *uninspected*, not as evidence of anything.
#
# Usage: tenant_daemon_pid <name>
tenant_daemon_pid() {
  local name="$1" svc pid
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_init_system
  svc="lunarwing-${name}"

  if [[ "$INIT_SYSTEM" == "openrc" ]]; then
    local record="${RC_SVCDIR:-/run/openrc}/options/${svc}/child_pid"
    [[ -r "$record" ]] || return 1
    pid="$(cat -- "$record" 2>/dev/null | _daemon_pid_read_record)" || return 1
  else
    pid="$(_systemctl_user "$name" show "${svc}.service" -p MainPID --value 2>/dev/null \
      | _daemon_pid_read_record)" || return 1
  fi

  _daemon_pid_belongs_to_tenant "$pid" "$name" || return 1
  printf '%s\n' "$pid"
}

# Read until EOF, using NUL as an explicit delimiter. read succeeds only when
# it finds a NUL, so that success is a malformed-record failure. Unlike command
# substitution, this sees the NUL before Bash can silently strip it. pipefail
# in mt-admin also rejects producer errors, even if they emitted numeric data.
_daemon_pid_read_record() {
  local raw
  if IFS= read -r -d '' raw; then
    return 1
  fi
  _daemon_pid_valid "$raw" || return 1
  raw="${raw#"${raw%%[![:space:]]*}"}"
  raw="${raw%"${raw##*[![:space:]]}"}"
  printf '%s\n' "$raw"
}

# Validate a NUL-free PID record: only surrounding whitespace (including the
# trailing newline OpenRC never writes but callers may add) may be removed.
# Any embedded non-digit — including digits mixed with non-digits — makes the
# record malformed and the probe fails (prints nothing, returns 1).
_daemon_pid_valid() {
  local raw="${1#"${1%%[![:space:]]*}"}"
  raw="${raw%"${raw##*[![:space:]]}"}"
  [[ "$raw" =~ ^[1-9][0-9]*$ ]]
}

_daemon_pid_belongs_to_tenant() {
  local pid="$1" name="$2" uid
  [[ -d "/proc/$pid" ]] || return 1
  uid="$(id -u "$name" 2>/dev/null)" || return 1
  [[ "$(stat -c %u "/proc/$pid" 2>/dev/null || echo -1)" == "$uid" ]] || return 1
  # A daemon running the replaced inode must still fail verification.
  _exe_matches_path "$pid" "$(tenant_repo "$name")/target/${PROFILE}/lunarwing"
}

status_tenant() {
  local name="$1"
  name="$(sanitize_name "$name")"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == openrc ]]; then
    require_safe_openrc_proxy_units || return 1
  fi

  if ! tenant_exists_in_registry "$name"; then
    say "tenant '$name' not found in registry"
    return 1
  fi

  say "=== Tenant: $name ==="
  say ""
  say "Ports:"
  say "  gateway:          $(ports_get "$name" gateway)"
  say "  http:             $(ports_get "$name" http)"
  say "  bridge:           $(ports_get "$name" bridge)"
  say "  postgres:         $(ports_get "$name" postgres)"
  say "  proxy:            $(ports_get "$name" proxy)"
  say "  weechat:          $(ports_get "$name" weechat)"
  say "  orchestrator:     $(ports_get "$name" orchestrator)"
  say "  nanocode_wss:     $(ports_get "$name" nanocode_wss) (reserved legacy slot)"
  say "  pebble_wss:       $(ports_get "$name" pebble_wss)"
  say "  opencode_wss:     $(ports_get "$name" opencode_wss)"
  say "  opencode2_wss:    $(ports_get "$name" opencode2_wss)"
  say "  kimi_wss:         $(ports_get "$name" kimi_wss)"
  say "  vision_service:   $(ports_get "$name" vision_service)"
  say "  vision_health:    $(ports_get "$name" vision_health)"
  say "  voice_service:    $(ports_get "$name" voice_service)"
  say "  voice_health:     $(ports_get "$name" voice_health)"
  say "  weechat_adapter:  $(ports_get "$name" weechat_adapter)"
  say ""

  # WI#1318: a libSQL tenant has no PostgreSQL container to report, and status
  # must keep printing what it can rather than requiring a container runtime.
  local pg_service=""
  if tenant_uses_libsql "$name"; then
    local libsql_db
    libsql_db="$(tenant_state_dir "$name")/lunarwing.db"
    if [[ -f "$libsql_db" ]]; then
      say "PostgreSQL: n/a (database_backend=libsql-local; $libsql_db present)"
    else
      say "PostgreSQL: n/a (database_backend=libsql-local; $libsql_db not created yet)"
    fi
    # Worker probes run in subshells. Detect an available runtime here so
    # the service list knows whether to include rootless units. A missing
    # runtime must still allow a daemon-only status report.
    if [[ -n "$CONTAINER_RT" ]] || CONTAINER_RT="$(detect_container_runtime 2>/dev/null)"; then
      ensure_container_runtime
    fi
  else
    pg_service="lunarwing-pg-$name"
    ensure_container_runtime
    if _ctr_inspect "$name" -f '{{.State.Running}}' "$pg_service" 2>/dev/null | grep -q true; then
      say "PostgreSQL: running ($pg_service)"
    else
      say "PostgreSQL: stopped ($pg_service)"
    fi
  fi

  local nanocode_container="lunarwing-nanocode-$name"
  # WI#1142: status must print what it can and never end the process. A direct
  # `_ctr` call dies on a rootless tenant with no account, which aborted
  # `status <tenant>` before any of the lines below.
  if _ctr_inspect "$name" -f '{{.State.Running}}' "$nanocode_container" 2>/dev/null | grep -q true; then
    say "Nanocode (retired): WARNING still running ($nanocode_container)"
  elif _ctr_inspect_probe "$name" "$nanocode_container"; then
    say "Nanocode (retired): stopped container preserved ($nanocode_container)"
  else
    say "Nanocode (retired): no container in active runtime store"
  fi

  # WI#882: a running container is not a ready worker. Report the loopback WSS
  # listener verdict beside each lane so an upgrade that left a worker dead on
  # its socket is visible in `status` instead of only on the next dispatch.
  status_worker_line "$name" pebble "Pebble worker" pebble_wss
  status_worker_line "$name" opencode "OpenCode worker" opencode_wss
  status_worker_line "$name" opencode2 "OpenCode 2 worker" opencode2_wss
  status_worker_line "$name" lunardepth "LunarDepth worker" lunardepth_wss
  status_worker_line "$name" kimi "Kimi worker" kimi_wss

  # Image presence in the tenant's own store (WI#271): a running/stopped
  # container says nothing about whether the image survived — it only matters
  # at (re)creation time, which is exactly when its absence strands a worker.
  # WI#882: a present image also reports its revision, so an upgrade that left
  # a lane on the previous worker build is visible without inspecting by hand.
  say "Worker images:"
  # WI#1300: "not selected for tenant" is an operator choice, so it may only be
  # printed for a CONFIRMED unselected lane. An unconfirmable read (rc=2) used
  # to collapse into the same branch, which reported a merely-unreadable
  # registry as a deliberate deselection on the operator's primary audit
  # command — while worker_config_consistency below said "cannot confirm" for
  # the very same lane. Report the truth and keep printing the report.
  local img_lane img_ref img_selection_rc=0
  while read -r img_lane img_ref; do
    img_selection_rc=0
    tenant_worker_enabled "$name" "$img_lane" || img_selection_rc=$?
    if (( img_selection_rc == 1 )); then
      say "  $img_ref: not selected for tenant"
    elif (( img_selection_rc != 0 )); then
      say "  $img_ref: cannot confirm whether this lane is selected (ports registry read failed)"
    elif _ctr_probe "$name" image inspect "$img_ref"; then
      say "  $img_ref: present (revision $(worker_image_revision "$name" "$img_ref"))"
    else
      say "  $img_ref: missing"
    fi
  done < <(_worker_image_refs)

  # WI#882: registry selection vs the daemon's effective config. A lane that
  # is enabled but missing from config.toml is unreachable on every dispatch,
  # whatever its container says.
  worker_config_consistency "$name" || true

  local vision_container="lunarwing-vision-$name"
  if tenant_vision_disabled "$name"; then
    say "LunarVision: disabled for this tenant (no sidecar, no external instance)"
  elif tenant_vision_external "$name"; then
    local external_vision_url
    external_vision_url="$(tenant_vision_external_url "$name")"
    if _external_vision_endpoint_healthy "$external_vision_url"; then
      say "LunarVision: healthy external instance ($external_vision_url)"
    else
      say "LunarVision: external instance unhealthy ($external_vision_url)"
    fi
  elif _vision_container_healthy "$name" "$vision_container"; then
    say "LunarVision: healthy ($vision_container, API/health ports $(ports_get "$name" vision_service)/$(ports_get "$name" vision_health))"
  elif _ctr_inspect "$name" -f '{{.State.Running}}' "$vision_container" 2>/dev/null | grep -q true; then
    say "LunarVision: running but unhealthy ($vision_container)"
  elif _ctr_inspect_probe "$name" "$vision_container"; then
    say "LunarVision: stopped ($vision_container)"
  else
    say "LunarVision: not created"
  fi

  local voice_container="lunarwing-voice-$name"
  if _voice_container_healthy "$name" "$voice_container"; then
    say "LunarVoice: ready ($voice_container, API/health ports $(ports_get "$name" voice_service)/$(ports_get "$name" voice_health))"
  elif _ctr_inspect "$name" -f '{{.State.Running}}' "$voice_container" 2>/dev/null | grep -q true; then
    say "LunarVoice: running but unready ($voice_container)"
  elif _ctr_inspect_probe "$name" "$voice_container"; then
    say "LunarVoice: stopped ($voice_container)"
  else
    say "LunarVoice: not created (enabled=$(tenant_voice_enabled "$name" && echo true || echo false))"
  fi

  ensure_init_system
  say ""
  say "Services ($INIT_SYSTEM):"
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    # WI#731: one named line for a dead user manager; per-unit state is
    # unknowable without its bus, so do not print a line per unit.
    if ! _tenant_user_manager_gate "$name" report; then
      return 0
    fi
    local svcs=("lunarwing-${name}" "xmpp-bridge-${name}" "lunarwing-proxy-${name}" \
                "lunarwing-weechat-${name}" "lunarwing-weechat-adapter-${name}")
    if tenant_darkirc_enabled "$name"; then
      svcs+=("lunarwing-darkirc-${name}" "lunarwing-darkirc-adapter-${name}")
    fi
    # Sidecars are supervised for every rootless Podman systemd deployment:
    # Quadlet where supported, otherwise a managed podman-wait fallback unit.
    if [[ "$MT_ROOTLESS" == "true" && "$CONTAINER_RT" == "podman" ]]; then
      tenant_vision_local "$name" && svcs+=("lunarwing-vision-${name}")
      tenant_voice_enabled "$name" && svcs+=("lunarwing-voice-${name}")
    fi
    # PostgreSQL and workers use Quadlet only when the Podman version supports it.
    if [[ "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
      [[ -z "$pg_service" ]] || svcs+=("$pg_service")
      svcs+=("lunarwing-pebble-${name}" "lunarwing-opencode-${name}" "lunarwing-opencode2-${name}" "lunarwing-kimi-${name}")
    fi
    local svc state
    for svc in "${svcs[@]}"; do
      state="$(_systemctl_user "$name" is-active "${svc}.service" 2>/dev/null || echo "inactive")"
      say "  ${svc}.service: $state"
    done
  else
    local -a rc_svcs=()
    [[ -z "$pg_service" ]] || rc_svcs+=("$pg_service" "${pg_service}-sup")
    rc_svcs+=("lunarwing-${name}" "xmpp-bridge-${name}" "lunarwing-proxy-${name}" \
              "lunarwing-weechat-${name}" "lunarwing-weechat-adapter-${name}")
    if tenant_vision_local "$name"; then
      rc_svcs+=("lunarwing-vision-${name}" "lunarwing-vision-${name}-sup")
    fi
    if tenant_darkirc_enabled "$name"; then
      rc_svcs+=("lunarwing-darkirc-${name}" "lunarwing-darkirc-adapter-${name}")
    fi
    rc_svcs+=("lunarwing-pebble-${name}" "lunarwing-pebble-${name}-sup" \
              "lunarwing-opencode-${name}" "lunarwing-opencode-${name}-sup" \
              "lunarwing-opencode2-${name}" "lunarwing-opencode2-${name}-sup" \
              "lunarwing-kimi-${name}" "lunarwing-kimi-${name}-sup")
    if tenant_voice_enabled "$name"; then
      rc_svcs+=("lunarwing-voice-${name}")
      [[ "$MT_ROOTLESS" == "true" ]] && rc_svcs+=("lunarwing-voice-${name}-sup")
    fi
    local svc state
    for svc in "${rc_svcs[@]}"; do
      state="$(openrc_service_state "$svc")"
      say "  $svc: $state"
    done
  fi
}

list_tenants() {
  ports_registry_init
  say "=== Registered tenants ==="
  say ""

  local names
  names="$(all_tenant_names)"
  if [[ -z "$names" ]]; then
    say "no tenants registered"
    return 0
  fi

  printf '%-15s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s\n' \
    "TENANT" "GATEWAY" "HTTP" "BRIDGE" "PG" "PROXY" "WEECHAT" "WS_ADPT" "ORCH" "NC_RSVD" "PEBBLE" "OPENCODE" "KIMI"
  printf '%-15s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s\n' \
    "------" "-------" "----" "------" "--" "-----" "-------" "-------" "----" "--------" "------" "--------" "----"

  while IFS= read -r name; do
    printf '%-15s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s %-8s\n' \
      "$name" \
      "$(ports_get "$name" gateway)" \
      "$(ports_get "$name" http)" \
      "$(ports_get "$name" bridge)" \
      "$(ports_get "$name" postgres)" \
      "$(ports_get "$name" proxy)" \
      "$(ports_get "$name" weechat)" \
      "$(ports_get "$name" weechat_adapter)" \
      "$(ports_get "$name" orchestrator)" \
      "$(ports_get "$name" nanocode_wss)" \
      "$(ports_get "$name" pebble_wss)" \
      "$(ports_get "$name" opencode_wss)" \
      "$(ports_get "$name" kimi_wss)"
  done <<< "$names"
}

show_tokens() {
  local filter="${1:-}"

  say "=== Gateway auth tokens ==="
  say ""

  local names
  if [[ -n "$filter" ]]; then
    names="$(sanitize_name "$filter")"
  else
    names="$(all_tenant_names)"
  fi

  if [[ -z "$names" ]]; then
    say "no tenants found"
    return 0
  fi

  while IFS= read -r name; do
    local env_path gateway_port token
    env_path="$(tenant_env_dir "$name")/lunarwing.env"
    gateway_port="$(ports_get "$name" gateway)"
    token="$(_read_env_value "$env_path" GATEWAY_AUTH_TOKEN)"
    say "$name (port $gateway_port): ${token:-<not set>}"
  done <<< "$names"
}

doctor() {
  say "=== Multi-tenant doctor ==="
  say ""

  local pass=0 fail=0
  _check() {
    local label="$1"; shift
    if "$@" >/dev/null 2>&1; then
      printf '[PASS] %s\n' "$label"
      pass=$((pass + 1))
    else
      printf '[FAIL] %s\n' "$label"
      fail=$((fail + 1))
    fi
  }

  _check "running as root" test "${EUID}" -eq 0
  _check "jq installed" command -v jq
  _check "git installed" command -v git
  _check "python3 installed" command -v python3
  _check "cargo installed" command -v cargo
  _check "rustup installed" command -v rustup

  if command -v docker >/dev/null 2>&1; then
    _check "docker available" docker info
  fi
  if command -v podman >/dev/null 2>&1; then
    _check "podman available" podman info
  fi

  # Informational: which runtime commands will use, and why. Single call,
  # protected by the if: detect_container_runtime dies (exits) on a box with
  # neither runtime, and only a $( ) subshell can contain that exit. The
  # source label is re-derived here with the same precedence the function
  # uses (env > saved file > auto-detect).
  local _rt_resolved _rt_source
  if _rt_resolved="$(detect_container_runtime 2>/dev/null)"; then
    if [[ -n "${LUNARWING_CONTAINER_RUNTIME:-}" ]]; then
      _rt_source="env"
    elif [[ "$(_load_saved_container_runtime 2>/dev/null)" == "$_rt_resolved" ]]; then
      _rt_source="saved — $RUNTIME_STATE_FILE"
    else
      _rt_source="auto-detected"
    fi
    printf '[info] container runtime: %s (%s)\n' "$_rt_resolved" "$_rt_source"
  else
    printf '[info] container runtime: unresolved (install docker or podman, or set LUNARWING_CONTAINER_RUNTIME)\n'
  fi

  _check "sshd listening on 127.0.0.1:22 (needed for loopback SSH tenants)" \
    bash -c 'timeout 2 bash -c "exec 3<>/dev/tcp/127.0.0.1/22"'

  # ssh_git runs the HOST's openssh-client. Its KexAlgorithms list is
  # validated by that binary at config-parse time, so a client missing the
  # hybrid names breaks every git-over-SSH call before the network (WI#1070).
  _check "openssh-client installed (ssh_git)" command -v ssh
  if command -v ssh >/dev/null 2>&1; then
    _check "openssh-client speaks a hybrid KEX (needs >= 8.5 for ssh_git hybrid-first)" \
      bash -c 'ssh -Q kex 2>/dev/null | grep -q "^sntrup761x25519-sha512@openssh.com$"'
    printf '[info] openssh-client: %s\n' "$(ssh -V 2>&1)"
    if ! ssh -Q kex 2>/dev/null | grep -qx 'mlkem768x25519-sha256'; then
      printf '[info] openssh-client lacks mlkem768x25519-sha256 (< 9.9): ssh_git %s; hybrid-required is unusable there\n' \
        'falls back to the NTRUP hybrid'
    fi
  fi

  ensure_container_runtime
  if [[ "$MT_ROOTLESS" == "true" ]]; then
    _check "rootless: newuidmap setuid" bash -c '[ -u "$(command -v newuidmap 2>/dev/null)" ]'
    _check "rootless: newgidmap setuid" bash -c '[ -u "$(command -v newgidmap 2>/dev/null)" ]'
    _check "rootless: /etc/subuid populated" test -s /etc/subuid
    _check "rootless: /etc/subgid populated" test -s /etc/subgid
    # Every per-tenant container publishes 127.0.0.1:<port>:…, which under rootless
    # needs a userspace port-forwarder (pasta or slirp4netns).
    _check "rootless: pasta or slirp4netns (port-forward)" \
      bash -c 'command -v pasta >/dev/null 2>&1 || command -v slirp4netns >/dev/null 2>&1'
  fi

  ensure_init_system
  _check "init system detected ($INIT_SYSTEM)" true

  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    _check "loginctl available" command -v loginctl
    if [[ "$MT_ROOTLESS" == "true" ]]; then
      _check "podman >= 4.6 (Quadlet supervision)" podman_supports_quadlet
    fi
    # Per-tenant linger keeps /run/user/<uid> + the systemd --user manager alive
    # across reboot — boot-persistent Quadlet/user units depend on it. (Highest-
    # value rootless-on-systemd check.)
    local _dt _du _duid
    while IFS=$'\t' read -r _dt _du; do
      [[ -n "$_du" ]] || continue
      _duid="$(id -u "$_du" 2>/dev/null || echo "")"
      [[ -n "$_duid" ]] || continue
      _check "tenant $_dt: linger enabled" \
        bash -c "loginctl show-user '$_du' -p Linger --value 2>/dev/null | grep -qx yes"
      _check "tenant $_dt: /run/user/$_duid present" test -d "/run/user/$_duid"
    done < <(jq -r '.tenants // {} | to_entries[] | "\(.key)\t\(.value.user)"' "$PORTS_REGISTRY" 2>/dev/null || true)
  else
    _check "rc-service available" command -v rc-service
    _check "rc-update available" command -v rc-update
  fi

  _check "port registry exists" test -f "$PORTS_REGISTRY"
  # ISSUE-65: surface registry-internal port collisions (a hand-edited or
  # migrated registry assigning one port to two slots). The migration scripts
  # abort on collisions they would create, but nothing flagged pre-existing
  # duplicates until now.
  if [[ -f "$PORTS_REGISTRY" ]]; then
    local _port_dups
    if _port_dups="$(ports_registry_duplicate_ports)"; then
      if [[ -n "$_port_dups" ]]; then
        printf '[FAIL] no duplicate ports in registry (colliding: %s)\n' "$_port_dups"
        fail=$((fail + 1))
      else
        printf '[PASS] no duplicate ports in registry\n'
        pass=$((pass + 1))
      fi
    else
      # An unparseable registry is itself the failure (NY-9, !1907 review): the
      # duplicate check must not report PASS for a file it could not read.
      printf '[FAIL] could not parse port registry\n'
      fail=$((fail + 1))
    fi
  fi
  _check "source repo exists" test -d "$SOURCE_REPO/ic"
  _check "proxy script exists" test -f "$SOURCE_REPO/tensorzero-proxy-configurations/lunarwing-proxy.py"
  _check "health-check orchestrator present" test -x "$HEALTH_SRC_DIR/infrastructure-health-check.sh"
  _check "self-heal script present" test -x "$HEALTH_SRC_DIR/lunarwing-self-heal.sh"
  _check "curl installed (self-heal/gotify)" command -v curl
  _check "flock installed (self-heal lock)" command -v flock
  if [[ "$DEFAULT_HEALTH_ENABLED" == "true" ]]; then
    _check "health pipeline scheduled" bash -c 'systemctl is-enabled lunarwing-mt-health.timer >/dev/null 2>&1 || crontab -l 2>/dev/null | grep -q lunarwing-mt-health || { command -v fcrontab >/dev/null 2>&1 && fcrontab -l 2>/dev/null | grep -q lunarwing-mt-health; }'
  fi
  # WI#715: report what the hourly root-side Study Notes sync is running, so a
  # snapshot frozen at an older checkout is visible instead of silent.
  report_knowledge_sync_scheduler_status
  _check "pebble worker dir exists" test -d "$LUNARWING_ROOT/pebble4lunarwing"
  _check "pebble worker Dockerfile exists" test -f "$LUNARWING_ROOT/pebble4lunarwing/Dockerfile"
  _check "opencode worker dir exists" test -d "$LUNARWING_ROOT/opencode4lunarwing"
  _check "opencode worker Dockerfile exists" test -f "$LUNARWING_ROOT/opencode4lunarwing/Dockerfile"
  _check "opencode2 worker dir exists" test -d "$LUNARWING_ROOT/opencode2.4lunarwing"
  _check "opencode2 worker Dockerfile exists" test -f "$LUNARWING_ROOT/opencode2.4lunarwing/Dockerfile"
  _check "LunarDepth worker dir exists" test -d "$LUNARWING_ROOT/lunardepth4lunarwing"
  _check "LunarDepth worker Dockerfile exists" test -f "$LUNARWING_ROOT/lunardepth4lunarwing/Dockerfile"
  _check "kimi worker dir exists" test -d "$LUNARWING_ROOT/kimicode4lunarwing"
  _check "kimi worker Dockerfile exists" test -f "$LUNARWING_ROOT/kimicode4lunarwing/Dockerfile"

  # Check if worker images are built
  if command -v docker >/dev/null 2>&1; then
    _check "pebble worker image exists" docker image inspect lunarwing-worker-pebble:latest
    _check "opencode worker image exists" docker image inspect lunarwing-worker-opencode:latest
    _check "kimi worker image exists" docker image inspect lunarwing-worker-kimi:latest
    _check "vision sidecar image exists" docker image inspect "$VISION_SIDECAR_IMAGE"
  elif command -v podman >/dev/null 2>&1; then
    _check "pebble worker image exists" podman image inspect lunarwing-worker-pebble:latest
    _check "opencode worker image exists" podman image inspect lunarwing-worker-opencode:latest
    _check "kimi worker image exists" podman image inspect lunarwing-worker-kimi:latest
    _check "vision sidecar image exists" podman image inspect "$VISION_SIDECAR_IMAGE"
  fi
  _check "default sandbox image exists" "$(sandbox_container_runtime)" image inspect "$SANDBOX_IMAGE_TAG"

  say ""
  say "passed: $pass, failed: $fail"
  [[ $fail -eq 0 ]]
}

# ── Coordination knowledge-share doctor ──────────────────────────────────────

_coord_doctor_has_room() {
  local room="$1" candidate
  local -n room_list="$2"
  for candidate in "${room_list[@]}"; do
    [[ "${candidate,,}" == "${room,,}" ]] && return 0
  done
  return 1
}

_coord_doctor_publishers() {
  local share="$1" publishers="$2" coord_channels="$3"
  [[ "$share" == "true" ]] || return 0
  if [[ -z "$publishers" ]]; then
    _fail "COORD_KNOWLEDGE_SHARE=true but COORD_KNOWLEDGE_PUBLISHERS is empty; every KNOW: share is ignored (deny-all)"
    return
  fi

  _pass "COORD_KNOWLEDGE_SHARE=true with a non-empty publisher allowlist"
  say "  publishers (classified):"
  local entry room_nick
  while IFS= read -r entry; do
    [[ -n "$entry" ]] || continue
    if [[ "$entry" == */* ]]; then
      room_nick="${entry%%/*}"
      printf '    - %-40s exact occupant (room-wide equivalent: %s)\n' "$entry" "$room_nick"
    else
      printf '    - %-40s bare JID (room-wide if it names a MUC room; never matches if it is a user JID)\n' "$entry"
    fi
  done < <(printf '%s' "$publishers" | tr ',' '\n')
  # A bare entry only works if it names one of the coordination rooms
  # (room-wide opt-in); a user bare JID never matches a MUC occupant sender.
  local bare user_bare=0
  local -a coord_rooms=()
  read -r -a coord_rooms <<<"${coord_channels//,/ }"
  while IFS= read -r bare; do
    [[ -n "$bare" ]] || continue
    if _coord_doctor_has_room "$bare" coord_rooms; then
      _w "publisher '$bare' is a coordination room bare JID: room-wide opt-in (every occupant of that room may publish)"
    else
      user_bare=$((user_bare + 1))
    fi
  done < <(printf '%s' "$publishers" | tr ',' '\n' | grep -Ev '/.+' || true)
  if [[ "$user_bare" -gt 0 ]]; then
    _fail "publisher allowlist carries bare JID(s) matching no coordination room: a user bare JID (user@server) never matches a MUC occupant sender; use a full occupant JID (room@server/nick) or a coordination room bare JID (room@server)"
  fi
}

_coord_doctor_rooms_from_json() {
  jq -ers --arg field "${2:-}" '
    select(length == 1) | .[0]
    | if $field == "" then . else objects | .[$field] end
    | arrays | select(all(.[]; type == "string" and length > 0 and (test("[[:cntrl:]]") | not)))
    | unique | join("\n")
  ' <<<"$1" 2>/dev/null
}

_coord_doctor_static_rooms() {
  local bridge_env="$1" allow_rooms allow_rooms_json room_list
  local -n rooms="$2"
  allow_rooms="$(_read_env_value "$bridge_env" XMPP_ALLOW_ROOMS)"
  allow_rooms_json="$(_read_env_value "$bridge_env" XMPP_ALLOW_ROOMS_JSON)"
  say "Bridge config (static fallback, not live):"
  say "  XMPP_ALLOW_ROOMS      = ${allow_rooms:-<unset>}"
  say "  XMPP_ALLOW_ROOMS_JSON = ${allow_rooms_json:-<unset>}"
  if [[ -n "$allow_rooms_json" && "$allow_rooms_json" != "[]" ]]; then
    room_list="$(_coord_doctor_rooms_from_json "$allow_rooms_json")" || room_list=""
    mapfile -t rooms < <(printf '%s' "$room_list")
  else
    read -r -a rooms <<<"${allow_rooms//,/ }"
  fi
}

_coord_doctor_check_allowlist() {
  local coord_enabled="$1" coord_channels="$2" room
  local -n allowlist="$3"
  if (( ${#allowlist[@]} > 0 )); then
    _pass "bridge allowlist is non-empty"
  elif [[ "$coord_enabled" == "true" ]]; then
    _fail "no MUC room configured on the bridge: the daemon will neither join nor receive any coordination groupchat"
  else
    _w "no MUC room configured: the daemon will drop all inbound groupchat (join + receive allowlist)"
  fi

  [[ "$coord_enabled" == "true" ]] || return 0
  local -a coord_rooms=()
  read -r -a coord_rooms <<<"${coord_channels//,/ }"
  for room in "${coord_rooms[@]}"; do
    if _coord_doctor_has_room "$room" "$3"; then
      _pass "coordination room '$room' is on the bridge allowlist"
    else
      _fail "coordination room '$room' is NOT on the bridge allowlist: the bridge is not configured to join it"
    fi
  done
}

_coord_doctor_check_presence() {
  local configured_rooms="$1" rooms_with_presence="$2" room
  local -a present=()
  mapfile -t present < <(printf '%s' "$rooms_with_presence")
  while IFS= read -r room; do
    # The receive wildcard is not a room the bridge can join.
    [[ -n "$room" && "$room" != "*" ]] || continue
    if _coord_doctor_has_room "$room" present; then
      _pass "room '$room' shows presence (joined)"
    else
      _fail "room '$room' is configured but shows no presence"
    fi
  done <<<"$configured_rooms"
}

_coord_doctor_bridge() {
  local name="$1" bridge_env="$2" coord_enabled="$3" coord_channels="$4"
  local bridge_port bridge_token status="" configured_rooms rooms_with_presence display
  bridge_port="$(ports_get "$name" bridge)" || bridge_port=""
  # WI#423: tenant-side read; a refusal is treated as a missing token.
  bridge_token="$(read_tenant_env_value "$name" "$bridge_env" XMPP_BRIDGE_TOKEN)" || bridge_token=""
  say ""
  if [[ -z "$bridge_token" || -z "$bridge_port" ]]; then
    _w "cannot query bridge status: missing bridge port or XMPP_BRIDGE_TOKEN"
  elif ! header_value_is_single_line "Authorization: Bearer $bridge_token"; then
    _w "cannot query bridge status: XMPP_BRIDGE_TOKEN is not a single header line"
  elif status="$(curl -sf --max-time 3 \
    -H "Authorization: Bearer $bridge_token" \
    "http://127.0.0.1:${bridge_port}/v1/status" 2>/dev/null)" && [[ -n "$status" ]]; then
    _pass "bridge /v1/status reachable on 127.0.0.1:${bridge_port}"
  else
    _w "bridge /v1/status unreachable on 127.0.0.1:${bridge_port} (bridge down or token mismatch)"
    status=""
  fi

  local -a allowed=()
  if ! configured_rooms="$(_coord_doctor_rooms_from_json "$status" configured_rooms)"; then
    [[ -z "$status" ]] || _w "bridge /v1/status has no usable configured_rooms list; cannot check live room presence"
    _coord_doctor_static_rooms "$bridge_env" allowed
    _coord_doctor_check_allowlist "$coord_enabled" "$coord_channels" allowed
    return
  fi

  display="${configured_rooms//$'\n'/,}"
  say "  bridge configured_rooms    = ${display:-<none>}"
  mapfile -t allowed < <(printf '%s' "$configured_rooms")
  _coord_doctor_check_allowlist "$coord_enabled" "$coord_channels" allowed
  if rooms_with_presence="$(_coord_doctor_rooms_from_json "$status" rooms_with_presence)"; then
    display="${rooms_with_presence//$'\n'/,}"
    say "  bridge rooms_with_presence = ${display:-<none>}"
    _coord_doctor_check_presence "$configured_rooms" "$rooms_with_presence"
  else
    _w "bridge /v1/status has no usable rooms_with_presence list; cannot check live room presence"
  fi
}

# Read-only, init-agnostic validation; room lists are reported, not credentials.
coord_doctor() {
  ports_registry_init
  local name="${1:-}"
  name="$(sanitize_name "$name")"

  if [[ -z "$name" ]]; then
    say "usage: coord-doctor <tenant>"
    return 2
  fi
  tenant_exists_in_registry "$name" || { say "tenant '$name' not in registry"; return 1; }

  local env_dir bridge_env daemon_env
  env_dir="$(tenant_env_dir "$name")"
  daemon_env="$env_dir/lunarwing.env"
  bridge_env="$env_dir/xmpp-bridge.env"

  local pass=0 fail=0 warn=0
  _pass() { printf '[PASS] %s\n' "$1"; pass=$((pass + 1)); }
  _fail() { printf '[FAIL] %s\n' "$1"; fail=$((fail + 1)); }
  _w() { printf '[WARN] %s\n' "$1"; warn=$((warn + 1)); }

  say "=== Coordination knowledge-share doctor: $name ==="
  say ""

  # --- Daemon-side switches (read-only) -------------------------------------
  local coord_enabled coord_channels share publish publishers
  coord_enabled="$(_read_env_value "$daemon_env" COORD_ENABLED)"
  coord_channels="$(_read_env_value "$daemon_env" COORD_CHANNELS)"
  share="$(_read_env_value "$daemon_env" COORD_KNOWLEDGE_SHARE)"
  publish="$(_read_env_value "$daemon_env" COORD_KNOWLEDGE_PUBLISH)"
  publishers="$(_read_env_value "$daemon_env" COORD_KNOWLEDGE_PUBLISHERS)"

  say "Daemon config (non-secret):"
  say "  COORD_ENABLED         = ${coord_enabled:-<unset>}"
  say "  COORD_CHANNELS        = ${coord_channels:-<unset>}"
  say "  COORD_KNOWLEDGE_SHARE = ${share:-<unset>}"
  say "  COORD_KNOWLEDGE_PUBLISH= ${publish:-<unset>}"
  say ""
  if [[ "${coord_enabled:-false}" == "true" ]]; then
    if [[ -n "${coord_channels:-}" ]]; then
      _pass "COORD_ENABLED=true with COORD_CHANNELS set"
    else
      _fail "COORD_ENABLED=true but COORD_CHANNELS is empty; coordination hooks are not registered"
    fi
  else
    _w "COORD_ENABLED is not true; coordination is disabled"
  fi

  _coord_doctor_publishers "$share" "$publishers" "$coord_channels"
  _coord_doctor_bridge "$name" "$bridge_env" "$coord_enabled" "$coord_channels"

  # --- Coord admin knowledge counters (optional, non-secret) -----------------
  local admin_port admin_token
  admin_port="$(read_tenant_env_value "$name" "$daemon_env" COORD_ADMIN_PORT)" || admin_port=""
  admin_token="$(read_tenant_env_value "$name" "$daemon_env" COORD_ADMIN_TOKEN)" || admin_token=""
  say ""
  if [[ -n "$admin_token" ]] && ! header_value_is_single_line "Authorization: Bearer $admin_token"; then
    say "  (skipping coord/knowledge: COORD_ADMIN_TOKEN is not a single header line)"
  elif [[ -n "$admin_token" ]] && [[ -n "$admin_port" ]]; then
    local kstatus
    kstatus="$(curl -sf --max-time 3 \
      -H "Authorization: Bearer $admin_token" \
      "http://127.0.0.1:${admin_port}/coord/knowledge" 2>/dev/null)" || kstatus=""
    if [[ -n "$kstatus" ]]; then
      say "  KNOW: ingest drop counters:"
      printf '%s' "$kstatus" | jq -r '.dropped[]? | "    - \(.reason)=\(.count)"' 2>/dev/null \
        || _w "coord/knowledge returned an unrecognized payload"
    else
      say "  (coord/knowledge not available; daemon may predate the diagnostics endpoint)"
    fi
  else
    say "  (skipping coord/knowledge: missing COORD_ADMIN_PORT/TOKEN)"
  fi

  say ""
  say "coord-doctor $name: passed=$pass failed=$fail warnings=$warn"
  [[ $fail -eq 0 ]]
}
