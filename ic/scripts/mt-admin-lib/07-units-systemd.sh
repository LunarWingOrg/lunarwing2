#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 07-units-systemd.sh — part of the lunarwing-mt-admin library.
#
# systemd user-unit rendering (daemon, postgres, worker, weechat, vision/voice
# quadlets + fallback units) and systemd tenant lifecycle. _systemctl_user is
# the sole tenant systemctl path.
#
# Sourced by ic/scripts/lunarwing-mt-admin.sh; do not execute directly. The
# composition root defines all constants and `set -euo pipefail` before any
# library is sourced.
#
# Extracted from the v2.0.8.0 monolith (goals item #9), keeping the library
# structure of ref2/sunburst/mtadmin-refactor-v2.0.6.0 per
# docs/proposals/MT-ADMIN-DECOMPOSITION.md. Pure line-range move: no function
# body was rewritten.


_remove_vision_systemd_fallback() {
  local name="$1" service="lunarwing-vision-${1}.service" path
  path="$(tenant_home "$name")/.config/systemd/user/$service"
  [[ ! -e "$path" && ! -L "$path" ]] && return 0
  if [[ ! -f "$path" || -L "$path" ]] \
      || ! grep -q '^# Managed by lunarwing-mt-admin: LunarVision fallback$' "$path"; then
    say "ERROR: refusing to remove unmanaged systemd unit $path" >&2
    return 1
  fi
  _systemctl_user "$name" disable --now "$service" >/dev/null 2>&1 || true
  rm -f -- "$path"
}

remove_vision_systemd_assets() {
  local name="$1" container="lunarwing-vision-${1}" qfile
  qfile="$(tenant_quadlet_dir "$name")/${container}.container"
  _systemctl_user "$name" stop "${container}.service" >/dev/null 2>&1 || true
  _remove_vision_systemd_fallback "$name" || return 1
  if [[ -e "$qfile" || -L "$qfile" ]]; then
    [[ -f "$qfile" && ! -L "$qfile" ]] \
      || { say "ERROR: refusing to remove unsafe LunarVision Quadlet $qfile" >&2; return 1; }
    rm -f -- "$qfile"
  fi
  rm -f -- "$(_hash_dir "$name")/${container}.hash"
  _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || true
}

render_vision_systemd_fallback_unit() {
  local name="$1" container="lunarwing-vision-${1}" unit_dir path runtime_bin babysitter home uid
  unit_dir="$(tenant_home "$name")/.config/systemd/user"
  path="$unit_dir/${container}.service"
  runtime_bin="$(command -v "$CONTAINER_RT" 2>/dev/null || true)"
  babysitter="${LUNARWING_MT_BABYSITTER_HELPER:-/usr/local/sbin/lunarwing-ctr-babysit}"
  home="$(tenant_home "$name")"
  uid="$(id -u "$name" 2>/dev/null || true)"
  [[ "$CONTAINER_RT" == "podman" && -n "$runtime_bin" && -n "$uid" ]] || return 1
  ensure_babysitter_helper
  [[ -x "$babysitter" ]] || return 1
  if [[ -e "$path" || -L "$path" ]]; then
    if [[ ! -f "$path" || -L "$path" ]] \
        || ! grep -q '^# Managed by lunarwing-mt-admin: LunarVision fallback$' "$path"; then
      say "ERROR: refusing to overwrite unmanaged systemd unit $path" >&2
      return 1
    fi
  fi
  # WI#446 (run-174 LW-1): the unit dir and file are created tenant-side — a
  # symlinked ~/.config component must not redirect root's writes.
  tenant_mkdir_p "$name" "$unit_dir" || return 1
  _write_systemd_unit "$name" "$path" 644 <<EOF || return 1
# Managed by lunarwing-mt-admin: LunarVision fallback
[Unit]
Description=LunarWing vision sidecar ($name)
After=network-online.target
Wants=network-online.target
Before=lunarwing-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=10

[Service]
Type=simple
Environment=HOME=${home}
Environment=XDG_RUNTIME_DIR=/run/user/${uid}
ExecStart=${babysitter} ${container}
ExecStop=${runtime_bin} stop --time 30 ${container}
Restart=always
RestartSec=2
TimeoutStopSec=45

[Install]
WantedBy=default.target
EOF
}

_prepare_vision_systemd_fallback() {
  local name="$1" container="lunarwing-vision-${1}" qfile
  qfile="$(tenant_quadlet_dir "$name")/${container}.container"
  [[ ! -e "$qfile" && ! -L "$qfile" ]] && return 0
  _systemctl_user "$name" stop "${container}.service" >/dev/null 2>&1 || true
  rm -f -- "$qfile"
  _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || return 1
}

_register_vision_systemd_fallback() {
  local name="$1" container="lunarwing-vision-${1}"
  render_vision_systemd_fallback_unit "$name" || return 1
  _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || return 1
  _systemctl_user "$name" reset-failed "${container}.service" >/dev/null 2>&1 || true
  _systemctl_user "$name" enable --now "${container}.service" >/dev/null 2>&1 || return 1
  _wait_tenant_vision_healthy "$name" "$container"
}

render_vision_quadlet() {
  local name="$1" qdir vision_port vision_health_port env_path path
  _ensure_container_health_interval || return 1
  qdir="$(tenant_quadlet_dir "$name")"
  vision_port="$(ports_get "$name" vision_service)" || return 1
  vision_health_port="$(ports_get "$name" vision_health)" || return 1
  _vision_port_valid "$vision_port" && _vision_port_valid "$vision_health_port" || return 1
  env_path="$(tenant_env_dir "$name")/vision.env"
  [[ -f "$env_path" && ! -L "$env_path" ]] \
    || { say "ERROR: regular LunarVision env file required: $env_path" >&2; return 1; }
  # WI#446 (run-174 LW-1): the Quadlet dir and file are created tenant-side —
  # a symlinked ~/.config component could otherwise redirect root's writes
  # into the ROOTFUL Quadlet search path (/etc/containers/systemd).
  tenant_mkdir_p "$name" "$qdir" || return 1
  path="$qdir/lunarwing-vision-${name}.container"
  if [[ -e "$path" || -L "$path" ]]; then
    [[ -f "$path" && ! -L "$path" ]] \
      || { say "ERROR: refusing to overwrite unsafe Quadlet path $path" >&2; return 1; }
  fi
  _write_systemd_unit "$name" "$path" 644 <<EOF || return 1
[Unit]
Description=LunarWing vision sidecar ($name)
After=network-online.target
Wants=network-online.target
Before=lunarwing-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=5

[Container]
ContainerName=lunarwing-vision-${name}
Image=${VISION_SIDECAR_IMAGE}
PublishPort=127.0.0.1:${vision_port}:${VISION_SIDECAR_INTERNAL_PORT}
PublishPort=127.0.0.1:${vision_health_port}:${VISION_SIDECAR_HEALTH_PORT}
EnvironmentFile=${env_path}
HealthCmd=curl -sf http://127.0.0.1:${VISION_SIDECAR_HEALTH_PORT}/health || exit 1
HealthInterval=${CONTAINER_HEALTH_INTERVAL_SEC}s
HealthTimeout=5s
HealthRetries=3
HealthStartPeriod=30s
PodmanArgs=--security-opt=no-new-privileges
SecurityLabelDisable=false

[Service]
Restart=on-failure
RestartSec=5
TimeoutStartSec=120

[Install]
WantedBy=default.target
EOF
}

render_vision_systemd_assets() {
  local name="$1" container qfile fallback has_quadlet=false has_fallback=false
  # WI#1136: external and disabled both mean "no managed sidecar here", so both
  # drop any units a previous local configuration left behind.
  if ! tenant_vision_local "$name"; then
    remove_vision_systemd_assets "$name"
    return
  fi
  ensure_container_runtime
  [[ "$MT_ROOTLESS" == "true" && "$CONTAINER_RT" == "podman" ]] || return 0
  container="lunarwing-vision-${name}"
  qfile="$(tenant_quadlet_dir "$name")/${container}.container"
  fallback="$(tenant_home "$name")/.config/systemd/user/${container}.service"
  [[ -e "$qfile" || -L "$qfile" ]] && has_quadlet=true
  [[ -e "$fallback" || -L "$fallback" ]] && has_fallback=true
  if [[ "$has_quadlet" == "true" && "$has_fallback" == "true" ]]; then
    say "ERROR: conflicting LunarVision Quadlet and fallback unit for $name" >&2
    return 1
  fi
  if [[ "$has_fallback" == "true" ]]; then
    render_vision_systemd_fallback_unit "$name"
  elif [[ "$has_quadlet" == "true" ]]; then
    render_vision_quadlet "$name"
  # WI#1142: this is a pure existence check. A direct `_ctr` call dies on a
  # rootless tenant with no account, so it must not be able to end the process
  # here; the probe's non-zero status is the "no container" answer.
  elif ! _ctr_inspect_probe "$name" "$container"; then
    return 0
  elif podman_supports_quadlet; then
    render_vision_quadlet "$name"
  else
    render_vision_systemd_fallback_unit "$name"
  fi
}

_remove_voice_systemd_fallback() {
  local name="$1" service="lunarwing-voice-${1}.service" path
  path="$(tenant_home "$name")/.config/systemd/user/$service"
  [[ ! -e "$path" && ! -L "$path" ]] && return 0
  if [[ ! -f "$path" || -L "$path" ]] \
      || ! grep -q '^# Managed by lunarwing-mt-admin: LunarVoice fallback$' "$path"; then
    say "ERROR: refusing to remove unmanaged systemd unit $path" >&2
    return 1
  fi
  _systemctl_user "$name" disable --now "$service" >/dev/null 2>&1 || true
  rm -f -- "$path"
}

# Older Podman (<4.6) has no Quadlet generator, so rootless tenants get a
# supervised user unit around the babysitter helper instead (podman wait).
render_voice_systemd_fallback_unit() {
  local name="$1" container="lunarwing-voice-${1}" unit_dir path runtime_bin babysitter home uid
  unit_dir="$(tenant_home "$name")/.config/systemd/user"
  path="$unit_dir/${container}.service"
  runtime_bin="$(command -v "$CONTAINER_RT" 2>/dev/null || true)"
  babysitter="${LUNARWING_MT_BABYSITTER_HELPER:-/usr/local/sbin/lunarwing-ctr-babysit}"
  home="$(tenant_home "$name")"
  uid="$(id -u "$name" 2>/dev/null || true)"
  [[ "$CONTAINER_RT" == "podman" && -n "$runtime_bin" && -n "$uid" ]] || return 1
  ensure_babysitter_helper
  [[ -x "$babysitter" ]] || return 1
  if [[ -e "$path" || -L "$path" ]]; then
    if [[ ! -f "$path" || -L "$path" ]] \
        || ! grep -q '^# Managed by lunarwing-mt-admin: LunarVoice fallback$' "$path"; then
      say "ERROR: refusing to overwrite unmanaged systemd unit $path" >&2
      return 1
    fi
  fi
  # WI#446 (run-174 LW-1): the unit dir and file are created tenant-side — a
  # symlinked ~/.config component must not redirect root's writes.
  tenant_mkdir_p "$name" "$unit_dir" || return 1
  _write_systemd_unit "$name" "$path" 644 <<EOF || return 1
# Managed by lunarwing-mt-admin: LunarVoice fallback
[Unit]
Description=LunarVoice ONNX sidecar ($name)
After=network-online.target
Wants=network-online.target
Before=lunarwing-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=10

[Service]
Type=simple
Environment=HOME=${home}
Environment=XDG_RUNTIME_DIR=/run/user/${uid}
ExecStart=${babysitter} ${container}
ExecStop=${runtime_bin} stop --time 30 ${container}
Restart=always
RestartSec=2
TimeoutStopSec=45

[Install]
WantedBy=default.target
EOF
}

# Switching from Quadlet to the fallback shape: retire the generated unit first
# so both never own the same container.
_prepare_voice_systemd_fallback() {
  local name="$1" container="lunarwing-voice-${1}" qfile
  qfile="$(tenant_quadlet_dir "$name")/${container}.container"
  [[ ! -e "$qfile" && ! -L "$qfile" ]] && return 0
  _systemctl_user "$name" stop "${container}.service" >/dev/null 2>&1 || true
  rm -f -- "$qfile"
  _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || return 1
}

_register_voice_systemd_fallback() {
  local name="$1" container="lunarwing-voice-${1}"
  render_voice_systemd_fallback_unit "$name" || return 1
  _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || return 1
  _systemctl_user "$name" reset-failed "${container}.service" >/dev/null 2>&1 || true
  _systemctl_user "$name" enable --now "${container}.service" >/dev/null 2>&1 || return 1
  _wait_tenant_voice_healthy "$name" "$container"
}

render_voice_quadlet() {
  local name="$1" qdir voice_port voice_health_port env_path path
  _ensure_container_health_interval || return 1
  qdir="$(tenant_quadlet_dir "$name")"
  voice_port="$(ports_get "$name" voice_service)" || return 1
  voice_health_port="$(ports_get "$name" voice_health)" || return 1
  _voice_port_valid "$voice_port" && _voice_port_valid "$voice_health_port" || return 1
  env_path="$(tenant_env_dir "$name")/voice.env"
  [[ -f "$env_path" && ! -L "$env_path" ]] \
    || { say "ERROR: regular LunarVoice env file required: $env_path" >&2; return 1; }
  # WI#446 (run-174 LW-1): the Quadlet dir and file are created tenant-side —
  # a symlinked ~/.config component could otherwise redirect root's writes
  # into the ROOTFUL Quadlet search path (/etc/containers/systemd).
  tenant_mkdir_p "$name" "$qdir" || return 1
  path="$qdir/lunarwing-voice-${name}.container"
  if [[ -e "$path" || -L "$path" ]]; then
    [[ -f "$path" && ! -L "$path" ]] \
      || { say "ERROR: refusing to overwrite unsafe Quadlet path $path" >&2; return 1; }
  fi
  _write_systemd_unit "$name" "$path" 644 <<EOF || return 1
[Unit]
Description=LunarVoice ONNX sidecar ($name)
After=network-online.target
Wants=network-online.target
Before=lunarwing-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=5

[Container]
ContainerName=lunarwing-voice-${name}
Image=${VOICE_SIDECAR_IMAGE}
PublishPort=127.0.0.1:${voice_port}:${VOICE_SIDECAR_INTERNAL_PORT}
PublishPort=127.0.0.1:${voice_health_port}:${VOICE_SIDECAR_HEALTH_PORT}
EnvironmentFile=${env_path}
Volume=${VOICE_MODELS_DIR}:/models:ro
HealthCmd=curl -sf http://127.0.0.1:${VOICE_SIDECAR_HEALTH_PORT}/health && curl -sf http://127.0.0.1:${VOICE_SIDECAR_HEALTH_PORT}/ready || exit 1
HealthInterval=${CONTAINER_HEALTH_INTERVAL_SEC}s
HealthTimeout=5s
HealthRetries=3
HealthStartPeriod=60s
PodmanArgs=--security-opt=no-new-privileges
SecurityLabelDisable=false

[Service]
Restart=on-failure
RestartSec=10
TimeoutStartSec=180

[Install]
WantedBy=default.target
EOF
}

# Refresh an enabled tenant's existing voice supervision shape without starting
# anything (render-units). Disabled tenants get their managed units removed.
# Selection and image availability decide whether units should exist at all;
# start_tenant_voice owns first render + start.
render_voice_systemd_assets() {
  local name="$1" container qfile fallback has_quadlet=false has_fallback=false
  ensure_container_runtime
  container="lunarwing-voice-${name}"
  qfile="$(tenant_quadlet_dir "$name")/${container}.container"
  fallback="$(tenant_home "$name")/.config/systemd/user/${container}.service"
  if ! tenant_voice_enabled "$name"; then
    rm -f -- "$qfile"
    [[ ! -e "$fallback" && ! -L "$fallback" ]] && return 0
    _remove_voice_systemd_fallback "$name"
    return
  fi
  [[ "$MT_ROOTLESS" == "true" && "$CONTAINER_RT" == "podman" ]] || return 0
  [[ -e "$qfile" || -L "$qfile" ]] && has_quadlet=true
  [[ -e "$fallback" || -L "$fallback" ]] && has_fallback=true
  if [[ "$has_quadlet" == "true" && "$has_fallback" == "true" ]]; then
    say "ERROR: conflicting LunarVoice Quadlet and fallback unit for $name" >&2
    return 1
  fi
  if [[ "$has_fallback" == "true" ]]; then
    render_voice_systemd_fallback_unit "$name"
  elif [[ "$has_quadlet" == "true" ]]; then
    render_voice_quadlet "$name"
  # WI#1142: pure existence check, so it must not be able to end the process.
  elif ! _ctr_inspect_probe "$name" "$container"; then
    return 0
  elif podman_supports_quadlet; then
    render_voice_quadlet "$name"
  else
    render_voice_systemd_fallback_unit "$name"
  fi
}

# ── Systemd service units ────────────────────────────────────────────────────

# Write one tenant unit file without root ever opening the tenant-controlled
# ~/.config destination (WI#446, run-166 LF-8): the body (a heredoc — an
# infallible producer once expanded) is staged into a root-private mktemp and
# committed through the tenant-side atomic writer, which refuses pre-placed
# symlinks and foreign-owned targets. Plain user units land 0644 like the old
# root `cat >` under umask 022; secret-bearing Quadlets land 0600.
_write_systemd_unit() {  # <tenant> <path> <mode> — unit body on stdin
  local name="$1" path="$2" mode="$3" staged rc=1
  staged="$(mktemp)" || return 1
  if cat >"$staged" \
    && write_tenant_file_atomic "$name" "$path" "$mode" owned-parent <"$staged"; then
    rc=0
  fi
  rm -f -- "$staged"
  return "$rc"
}

# Render a per-tenant Quadlet .container for the Postgres container. The podman
# user-generator turns this into lunarwing-pg-<t>.service at `systemctl --user
# daemon-reload`; [Install] makes the lingering user manager start it at boot.
# Quadlet owns creation (the imperative `_ctr run` is skipped on this path), so
# the named volume below preserves data across container replacement.
render_pg_quadlet() {
  local name="$1" image="${2:-}"
  local qdir pg_port pg_password pg_snapshot=""
  _ensure_container_health_interval || return 1
  qdir="$(tenant_quadlet_dir "$name")"
  # Ordinary starts/upgrades reconcile units, not database image versions.
  # Only refresh-pg-image supplies an explicit replacement after its pull.
  # Snapshot as the tenant: the unit also contains a database password.
  if [[ -z "$image" ]]; then
    if [[ -e "$qdir/lunarwing-pg-${name}.container" || -L "$qdir/lunarwing-pg-${name}.container" ]]; then
      _snapshot_tenant_env "$name" "$qdir/lunarwing-pg-${name}.container" pg_snapshot
      image="$(sed -n 's/^Image=//p' "$pg_snapshot")"
      rm -f -- "$pg_snapshot"
      [[ -n "$image" && "$image" != *[$'\r\n\t ']* ]] \
        || die "existing PostgreSQL Quadlet has no unambiguous Image=; run: $0 refresh-pg-image $name to rewrite it with the configured image after preflight checks"
    else
      image="$PG_IMAGE"
    fi
  fi
  pg_port="$(ports_get "$name" postgres)"
  # Run-166 LF-3: a resolver refusal is fatal — an empty password inlined
  # into the 0600 .container would break the tenant's database at start.
  if ! pg_password="$(tenant_pg_password "$name")"; then
    die "could not resolve the PostgreSQL password for tenant '$name'"
  fi
  # WI#446 (run-166 LF-8): the Quadlet dir and file are created tenant-side —
  # root mkdir/cat/chmod/chown through ~/.config followed tenant-planted
  # symlinks, and the file embeds POSTGRES_PASSWORD, so a redirect would have
  # leaked it into an attacker-chosen path.
  tenant_mkdir_p "$name" "$qdir" \
    || die "could not safely create $qdir as tenant '$name'"
  _write_systemd_unit "$name" "$qdir/lunarwing-pg-${name}.container" 600 <<EOF \
    || die "could not safely write the Postgres Quadlet as tenant '$name'"
[Unit]
Description=LunarWing Postgres container ($name)
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=300
StartLimitBurst=5

[Container]
ContainerName=lunarwing-pg-${name}
Image=${image}
PublishPort=127.0.0.1:${pg_port}:5432
Volume=lunarwing-pg-${name}:/var/lib/postgresql/data
Environment=POSTGRES_USER=lunarwing
Environment=POSTGRES_PASSWORD=${pg_password}
Environment=POSTGRES_DB=lunarwing
HealthCmd=pg_isready -U lunarwing -q
HealthInterval=${CONTAINER_HEALTH_INTERVAL_SEC}s
HealthTimeout=3s
HealthRetries=5
HealthStartPeriod=30s

[Service]
Restart=on-failure
RestartSec=5
TimeoutStartSec=120

[Install]
WantedBy=default.target
EOF
}

# Render a per-tenant Quadlet .container for an external worker.
# Mirrors the imperative env from start_tenant_<worker>: the WORKER_AUTH_TOKEN ->
# AGENT_AUTH_TOKEN and LLM_API_KEY -> TENSORZERO_API_KEY remap is resolved here and
# inlined as Environment= in a 0600 tenant-owned unit. Kimi uses a separate
# mode-0600 runtime env file so its API key never enters generated unit commands.
# Returns early (no unit) when the worker has no allocated wss port.
render_worker_quadlet() {
  local name="$1" worker="$2" health_port="${3:-8443}"
  case "$worker" in
    pebble|opencode|kimi|opencode2|lunardepth) ;;
    *) die "unsupported external worker '$worker'" ;;
  esac
  local qdir wss_port workspace_dir env_dir tenant_env_path worker_env_path host_health_port
  local runtime_env_path="" runtime_env_hash="" health_path="health"
  _ensure_container_health_interval || return 1
  qdir="$(tenant_quadlet_dir "$name")"
  wss_port="$(ports_get "$name" "${worker}_wss")"
  host_health_port="$(ports_get "$name" "${worker}_health")"
  [[ -n "$wss_port" ]] || return 0
  env_dir="$(tenant_env_dir "$name")"
  tenant_env_path="$env_dir/lunarwing.env"
  worker_env_path="$env_dir/${worker}.env"
  workspace_dir="$(tenant_lw_root "$name")/${worker}-workspace"
  if [[ "$worker" == "kimi" || "$worker" == "opencode" || "$worker" == "opencode2" || "$worker" == "lunardepth" ]]; then
    # WI#453: same tenant-side create/verify/tighten contract as pebble below
    # — no root mkdir/chown through the tenant-controlled ~/lunarwing chain.
    # The || die keeps a refusal fatal under suppressed errexit (subshell call).
    workspace_dir="$(prepare_worker_workspace "$name" "$worker")" \
      || die "unsafe $worker workspace for tenant '$name'"
  else
    # WI#390 (HH-4): pebble's workspace is created/verified/tightened as the
    # tenant — root chown/chmod here followed a tenant-planted symlink. The
    # || die keeps a refusal fatal under suppressed errexit (subshell call).
    workspace_dir="$(prepare_pebble_workspace "$name")" \
      || die "unsafe pebble workspace for tenant '$name'"
  fi
  [[ "$worker" != "kimi" ]] || runtime_env_path="$(write_kimi_runtime_env "$name")"
  [[ -z "$runtime_env_path" ]] \
    || runtime_env_hash="$(sha256sum "$runtime_env_path" | cut -d' ' -f1)"
  [[ "$worker" != "kimi" && "$worker" != "lunardepth" ]] || health_path="ready"
  tenant_mkdir_p "$name" "$qdir" \
    || die "could not safely create $qdir as tenant '$name'"

  local agent_token tz_key env_snapshot
  # Scoped worker credential (WI#205): the worker is the WS server and this is
  # the only secret it validates. Never the gateway bearer — the value lands in
  # a tenant-readable 0600 unit and in `podman inspect`.
  # WI#423: every value below crosses into the tenant-readable unit — the
  # resolver reads per-key as the tenant and the plain keys come from ONE
  # tenant-side snapshot, so a symlinked lunarwing.env cannot render another
  # tenant's LLM key or model into this unit.
  # Run-166 LF-2: the resolver's die only exits the $(...) subshell, and under
  # the lifecycle lock's "$@ || result=$?" errexit is suppressed — a plain
  # assignment would render the unit with AGENT_AUTH_TOKEN absent, i.e. a
  # worker whose loopback bridge accepts unauthenticated peers. Refuse.
  if ! agent_token="$(resolve_worker_auth_token "$name" "$tenant_env_path")"; then
    die "could not resolve the scoped worker credential for tenant '$name'"
  fi
  _snapshot_tenant_env "$name" "$tenant_env_path" env_snapshot
  tz_key="$(_read_env_value "$env_snapshot" LLM_API_KEY)"
  # systemd treats % as a unit specifier; escape so a token containing % survives.
  agent_token="${agent_token//%/%%}"
  tz_key="${tz_key//%/%%}"

  # NOTE: the SSH agent socket mount and the Study Notes mounts are NOT
  # assembled here. Both reach the task container through TASK_MOUNTS, which
  # prepare_worker_task_launch / prepare_worker_task_study_mounts build in
  # 09-worker-config.sh (the socket set comes from the shared allow-list
  # helper worker_receives_ssh_agent — WI#1097). This function renders the
  # bridge quadlet body only; do not reintroduce per-lane mount logic here.

  # WI#424 control 1: the container joins the tenant's egress network, and the
  # tenant's rootless netns gets the allowlist loaded before the container
  # starts at every boot (the netns is recreated when no container pins it, so
  # a build-once rule set would be gone after a reboot). ExecStartPre failure
  # refuses the unit start: fail closed.
  local egress_network egress_ruleset egress_guard egress_chain egress_subnet egress_mappings
  egress_network="$(worker_egress_network_name "$name")"
  egress_ruleset="$(worker_egress_ruleset_path "$name")"
  egress_guard="$WORKER_EGRESS_GUARD"
  egress_chain="$(worker_egress_chain "$name")"
  egress_subnet="$(worker_egress_state_get "$name" SUBNET)"
  [[ -n "$egress_subnet" ]] || die "worker egress is not prepared for '$name'"
  egress_mappings="$(worker_egress_host_mappings "$name")" \
    || die "worker egress static hosts are not prepared for '$name'"

  local unit_staged
  # WI#446 (run-166 LF-8): the Quadlet embeds AGENT_AUTH_TOKEN/TENSORZERO_API_KEY,
  # and its ~/.config/containers destination is tenant-controlled — the producer
  # group below is not infallible, so per the atomic writer's contract it is
  # staged root-private first and only committed tenant-side once it completed.
  unit_staged="$(mktemp)" || return 1
  {
    cat <<EOF
[Unit]
Description=LunarWing ${worker} bridge container ($name)
After=network-online.target lunarwing-${worker}-task-${name}.service
Wants=network-online.target
Requires=lunarwing-${worker}-task-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=5

[Container]
ContainerName=lunarwing-${worker}-${name}
Network=${egress_network}
DNS=127.0.0.1
Image=lunarwing-worker-${worker}:latest
User=$(worker_bridge_uid "$worker"):$(worker_task_uid "$worker")
PublishPort=127.0.0.1:${wss_port}:${wss_port}
Volume=${workspace_dir}:/workspace:z
Volume=$(worker_ipc_volume_name "$worker" "$name"):/run/lunarwing-shared:z
Environment=LUNARWING_CONTAINER_ROLE=split-bridge
Environment=LUNARWING_WORKER_ID=worker-${worker}-${name}
Environment=WS_PORT=${wss_port}
Environment=HEALTH_PORT=${health_port}
Environment=WS_BIND_HOST=0.0.0.0
Environment=WS_PATH=/ws/agent
PodmanArgs=--security-opt=no-new-privileges --cap-drop=ALL
EOF
    [[ "$worker" == "lunardepth" ]] || printf 'Environment=LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy\n'
    local egress_mapping
    while IFS= read -r egress_mapping; do
      [[ -n "$egress_mapping" ]] && printf 'AddHost=%s\n' "$egress_mapping"
    done <<<"$egress_mappings"
    if [[ "$worker" == "opencode" ]]; then
      printf 'UserNS=%s\n' "$OPENCODE_USERNS"
    elif [[ "$worker" == "kimi" ]]; then
      printf 'UserNS=%s\n' "$KIMI_USERNS"
    elif [[ "$worker" == "opencode2" ]]; then
      printf 'UserNS=%s\n' "$OPENCODE2_USERNS"
    elif [[ "$worker" == "lunardepth" ]]; then
      printf 'UserNS=%s\n' "$LUNARDEPTH_USERNS"
    elif [[ "$worker" == "pebble" ]]; then
      printf 'UserNS=%s\n' "$PEBBLE_USERNS"
    fi
    # Publish the per-tenant dedicated health port (v8) -> container's 8443, so
    # the host self-heal pipeline can probe the worker directly. Container still
    # listens on HEALTH_PORT=8443 internally (matches image healthcheck).
    [[ -n "$host_health_port" ]] && printf 'PublishPort=127.0.0.1:%s:8443\n' "$host_health_port"
    if [[ "$worker" == "pebble" ]]; then
      printf 'Environment=PEBBLE_MODE=websocket\n'
    elif [[ "$worker" == "opencode" ]]; then
      printf 'Environment=OPENCODE_MODE=websocket\n'
      printf 'Environment=WS_ROLE=server\n'
    elif [[ "$worker" == "opencode2" ]]; then
      printf 'Environment=OPENCODE_MODE=websocket\n'
      printf 'Environment=WS_ROLE=server\n'
    elif [[ "$worker" == "kimi" ]]; then
      printf 'Environment=KIMI_MODE=websocket\n'
      printf 'Environment=WS_ROLE=server\n'
    fi
    [[ "$worker" == "kimi" || -z "$agent_token" ]] \
      || printf 'Environment=AGENT_AUTH_TOKEN=%s\n' "$agent_token"
    [[ "$worker" == "opencode" || "$worker" == "opencode2" ]] && [[ -n "$tz_key" ]] && printf 'Environment=TENSORZERO_API_KEY=%s\n' "$tz_key"
    local oc_model oc_base_url
    oc_model="$(_read_env_value "$env_snapshot" OPENCODE_MODEL)"
    oc_base_url="$(_read_env_value "$env_snapshot" OPENCODE_BASE_URL)"
    [[ "$worker" == "opencode" && -n "$oc_model" ]] && printf 'Environment=OPENCODE_MODEL=%s\n' "$oc_model"
    [[ "$worker" == "opencode" && -n "$oc_base_url" ]] && printf 'Environment=OPENCODE_BASE_URL=%s\n' "$oc_base_url"
    local oc2_model oc2_base_url
    oc2_model="$(_read_env_value "$env_snapshot" OPENCODE2_MODEL)"
    oc2_base_url="$(_read_env_value "$env_snapshot" OPENCODE2_BASE_URL)"
    [[ "$worker" == "opencode2" && -n "$oc2_model" ]] && printf 'Environment=OPENCODE2_MODEL=%s\n' "$oc2_model"
    [[ "$worker" == "opencode2" && -n "$oc2_base_url" ]] && printf 'Environment=OPENCODE2_BASE_URL=%s\n' "$oc2_base_url"
    rm -f -- "$env_snapshot"
    if [[ -n "$runtime_env_path" ]]; then
      printf '# RuntimeEnvHash=%s\n' "$runtime_env_hash"
      printf 'EnvironmentFile=%s\n' "$runtime_env_path"
    fi
    # Operator override file (optional). EnvironmentFile= has existed since the
    # Quadlet 4.4 debut, so it is safe at our >= 4.6 floor.
    [[ -f "$worker_env_path" ]] && printf 'EnvironmentFile=%s\n' "$worker_env_path"
    [[ "$worker" == "opencode" || "$worker" == "kimi" || "$worker" == "opencode2" || "$worker" == "lunardepth" ]] && printf 'Exec=--mode websocket\n'
    cat <<EOF
HealthCmd=curl -sf http://127.0.0.1:${health_port}/${health_path} || exit 1
HealthInterval=${CONTAINER_HEALTH_INTERVAL_SEC}s
HealthTimeout=5s
HealthRetries=3
HealthStartPeriod=30s

[Service]
Restart=on-failure
RestartSec=5
TimeoutStartSec=120
ExecStartPre=${egress_guard} ${egress_ruleset} rootless ${egress_chain}
ExecStartPost=${egress_guard} --verify ${egress_ruleset} rootless ${egress_chain}

[Install]
WantedBy=default.target
EOF
  } >"$unit_staged"
  if ! prepare_worker_task_launch "$name" "$worker"; then
    rm -f -- "$unit_staged"
    return 1
  fi

  local task_staged task_target
  task_staged="$(mktemp)" || { rm -f -- "$unit_staged"; return 1; }
  if ! _worker_task_quadlet_body "$name" "$worker" "$workspace_dir" >"$task_staged"; then
    rm -f -- "$unit_staged" "$task_staged"
    return 1
  fi
  task_target="$qdir/$(worker_task_container_name "$worker" "$name").container"
  # WI#1034: commit the task Quadlet before the bridge Quadlet. The bridge unit
  # carries Requires=<task>.service, so a failure between the two writes must
  # never leave a committed bridge whose required task file is absent; a task
  # without its bridge is inert and heals on the next lane render. Both bodies
  # are staged first, so a render failure leaves neither file.
  if ! write_tenant_file_atomic "$name" "$task_target" 600 owned-parent <"$task_staged"; then
    rm -f -- "$unit_staged" "$task_staged"
    die "could not safely write the ${worker} task Quadlet as tenant '$name'"
  fi
  rm -f -- "$task_staged"
  if ! write_tenant_file_atomic "$name" "$qdir/lunarwing-${worker}-${name}.container" 600 owned-parent <"$unit_staged"; then
    rm -f -- "$unit_staged"
    die "could not safely write the ${worker} Quadlet as tenant '$name'"
  fi
  rm -f -- "$unit_staged"
}

render_worker_task_quadlet() {
  local name="$1" worker="$2" workspace_dir="$3"
  local qdir task_container
  qdir="$(tenant_quadlet_dir "$name")"
  task_container="$(worker_task_container_name "$worker" "$name")"
  tenant_mkdir_p "$name" "$qdir" \
    || die "could not safely create $qdir as tenant '$name'"

  local unit_staged
  unit_staged="$(mktemp)" || return 1
  if ! _worker_task_quadlet_body "$name" "$worker" "$workspace_dir" >"$unit_staged"; then
    rm -f -- "$unit_staged"
    return 1
  fi
  if ! write_tenant_file_atomic "$name" "$qdir/${task_container}.container" 600 owned-parent <"$unit_staged"; then
    rm -f -- "$unit_staged"
    die "could not safely write the ${worker} task Quadlet as tenant '$name'"
  fi
  rm -f -- "$unit_staged"
}

# Emit one task Quadlet body on stdout. Callers stage the pair before writing
# either file so a failure cannot leave a bridge Quadlet without its task.
_worker_task_quadlet_body() {
  local name="$1" worker="$2" workspace_dir="$3"
  local task_container ipc_volume task_uid egress_network egress_ruleset egress_guard egress_chain egress_subnet egress_mappings health_command
  _ensure_container_health_interval || return 1
  task_container="$(worker_task_container_name "$worker" "$name")"
  ipc_volume="$(worker_ipc_volume_name "$worker" "$name")"
  task_uid="$(worker_task_uid "$worker")"
  health_command="$(worker_task_health_command "$worker" "$name")" || return 1
  egress_network="$(worker_egress_network_name "$name")"
  egress_ruleset="$(worker_egress_ruleset_path "$name")"
  egress_guard="$WORKER_EGRESS_GUARD"
  egress_chain="$(worker_egress_chain "$name")"
  egress_subnet="$(worker_egress_state_get "$name" SUBNET)"
  [[ -n "$egress_subnet" ]] || die "worker egress is not prepared for '$name'"
  egress_mappings="$(worker_egress_host_mappings "$name")" \
    || die "worker egress static hosts are not prepared for '$name'"

  cat <<EOF
[Unit]
Description=LunarWing ${worker} task container ($name)
After=network-online.target
Wants=network-online.target
Before=lunarwing-${worker}-${name}.service
StartLimitIntervalSec=300
StartLimitBurst=5

[Container]
ContainerName=${task_container}
Network=${egress_network}
DNS=127.0.0.1
Image=lunarwing-worker-${worker}:latest
User=${task_uid}:${task_uid}
Volume=${workspace_dir}:/workspace:z
Volume=${ipc_volume}:/run/lunarwing-shared:z
Environment=LUNARWING_CONTAINER_ROLE=split-task
Environment=WORKSPACE_ROOT=/workspace
Environment=LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy
PodmanArgs=--security-opt=no-new-privileges --cap-drop=ALL
EOF
    local mapping
    while IFS= read -r mapping; do
      [[ -n "$mapping" ]] && printf 'AddHost=%s\n' "$mapping"
    done <<<"$egress_mappings"
    case "$worker" in
      opencode) printf 'UserNS=%s\n' "$OPENCODE_USERNS" ;;
      kimi) printf 'UserNS=%s\n' "$KIMI_USERNS" ;;
      opencode2) printf 'UserNS=%s\n' "$OPENCODE2_USERNS" ;;
      pebble) printf 'UserNS=%s\n' "$PEBBLE_USERNS" ;;
      lunardepth) printf 'UserNS=%s\n' "$LUNARDEPTH_USERNS" ;;
    esac

    local index key value
    index=0
    while [[ "$index" -lt "${#TASK_ENV_FLAGS[@]}" ]]; do
      key="${TASK_ENV_FLAGS[$index]}"
      value="${TASK_ENV_FLAGS[$((index + 1))]}"
      [[ "$value" != AGENT_AUTH_TOKEN=* && "$value" != AGENT_AUTH_TOKEN_FILE=* ]] \
        || die "hub credential reached the task Quadlet environment"
      case "$key" in
        -e) printf 'Environment=%s\n' "${value//%/%%}" ;;
        --env-file) printf 'EnvironmentFile=%s\n' "$value" ;;
        *) die "unknown task environment argument '$key'" ;;
      esac
      index=$((index + 2))
    done
    index=0
    while [[ "$index" -lt "${#TASK_MOUNTS[@]}" ]]; do
      key="${TASK_MOUNTS[$index]}"
      value="${TASK_MOUNTS[$((index + 1))]}"
      case "$key" in
        -v) printf 'Volume=%s\n' "$value" ;;
        -e) printf 'Environment=%s\n' "${value//%/%%}" ;;
        *) die "unknown task mount argument '$key'" ;;
      esac
      index=$((index + 2))
    done
    cat <<EOF
HealthCmd=${health_command}
HealthInterval=${CONTAINER_HEALTH_INTERVAL_SEC}s
HealthTimeout=5s
HealthRetries=3
HealthStartPeriod=30s

[Service]
Restart=on-failure
RestartSec=5
TimeoutStartSec=120
ExecStartPre=${egress_guard} ${egress_ruleset} rootless ${egress_chain}
ExecStartPost=${egress_guard} --verify ${egress_ruleset} rootless ${egress_chain}

[Install]
WantedBy=default.target
EOF
}

# WI#1034: a worker bridge Quadlet whose task Quadlet is absent can never
# start — the bridge unit Requires= the task unit, so systemd fails it in
# milliseconds and burns StartLimitBurst. A pre-WI#1034 renderer could commit
# the bridge and then die before the task file, and the lane starter then
# returned 4 at egress prep on every later attempt without ever re-rendering.
# Remove such orphans here, in the unit-render path rather than the lane
# starter, so a boot or a re-render cannot resurrect the instant failure; the
# next lane start re-renders the pair task-first. Safe by contract: a bridge
# without its task is always broken, while a task without its bridge is inert.
repair_orphan_worker_bridge_quadlets() {  # <tenant>
  local name="$1" worker qdir bridge task unit removed=false
  [[ "${INIT_SYSTEM:-}" == systemd ]] || return 0
  qdir="$(tenant_quadlet_dir "$name")"
  for worker in pebble opencode kimi opencode2 lunardepth; do
    bridge="$qdir/lunarwing-${worker}-${name}.container"
    task="$qdir/$(worker_task_container_name "$worker" "$name").container"
    [[ -e "$bridge" ]] || continue
    [[ ! -e "$task" ]] || continue
    # A running bridge proves the pair worked at start; only the failing
    # (inactive) unit is this repair's target, so never unlink a live one.
    unit="lunarwing-${worker}-${name}.service"
    if _systemctl_user "$name" is-active --quiet "$unit" >/dev/null 2>&1; then
      say "WARNING: ${worker} bridge for '$name' is running without a task Quadlet file; leaving its unit in place" >&2
      continue
    fi
    rm -f -- "$bridge" || return 1
    removed=true
    say "removed orphan ${worker} bridge Quadlet for '$name': its task Quadlet is absent (the next lane start re-renders the pair)" >&2
  done
  [[ "$removed" != true ]] || _systemctl_user "$name" daemon-reload >/dev/null 2>&1 || true
}

reconcile_worker_task_quadlet() {
  local name="$1" worker="$2" launch_contract="$3"
  local task_container task_service task_file
  task_container="$(worker_task_container_name "$worker" "$name")"
  task_service="${task_container}.service"
  task_file="$(tenant_quadlet_dir "$name")/${task_container}.container"
  if _container_config_changed "$name" "$task_container" "$task_file" "$launch_contract"; then
    _recreate_quadlet_container "$name" "$task_service" "$task_container"
  fi
  _systemctl_user "$name" reset-failed "$task_service" >/dev/null 2>&1 || true
  if ! _systemctl_user "$name" start "$task_service" >/dev/null 2>&1; then
    say "WARNING: $task_service failed to start" >&2
    _systemctl_user "$name" status "$task_service" --no-pager --full >&2 || true
    return 1
  fi
  worker_egress_verify_after_start "$name" "$task_container"
  _store_container_hash "$name" "$task_container" "$task_file" "$launch_contract"
}

# Render the WeeChat systemd user unit into <out_dir>.
# Loads only weechat.env (RELAY_PASSWORD), not the full lunarwing.env.
# ExecStop sends /upgrade -quit via the WeeChat FIFO so WeeChat saves its
# session (buffers, lines, connections) before exiting; next start restores
# it. Falls back to tmux kill-session if the graceful stop fails.
_render_weechat_systemd_unit() {  # <tenant> <out_dir>
  local name="$1" out_dir="$2"
  local weechat_home env_dir start_helper stop_helper weechat_binary
  weechat_home="$(tenant_weechat_home "$name")"
  env_dir="$(tenant_env_dir "$name")"
  start_helper="$(tenant_lw_root "$name")/ic/scripts/lunarwing-weechat-start.sh"
  stop_helper="$(tenant_lw_root "$name")/ic/scripts/lunarwing-weechat-stop.sh"
  weechat_binary="$(command -v weechat)"
  # WI#446: the unit lands in the tenant-controlled ~/.config tree, so the
  # write goes through the tenant-side atomic writer (0644, matching the old
  # root `cat >` under umask 022).
  _write_systemd_unit "$name" "$out_dir/lunarwing-weechat-${name}.service" 644 <<EOF \
    || die "could not safely write the WeeChat unit as tenant '$name'"
[Unit]
Description=WeeChat IRC client ($name)
After=network.target

[Service]
Type=forking
ExecStart=$(command -v tmux) -L weechat-${name} new-session -d -s weechat '$(command -v python3) $RELAY_ENV_EXEC --env-file $env_dir/weechat.env -- $start_helper --weechat-bin $weechat_binary --weechat-home ${weechat_home}'
ExecStop=$stop_helper --weechat-home ${weechat_home} --tmux-socket weechat-${name} --session weechat
TimeoutStopSec=30
EnvironmentFile=$env_dir/weechat.env
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF
}

render_tenant_systemd_units() {
  local name="$1"
  ensure_container_runtime
  local user_unit_dir
  user_unit_dir="$(tenant_home "$name")/.config/systemd/user"
  # WI#446 (run-166 LF-8): the unit tree under the tenant-controlled ~/.config
  # is created and written tenant-side. The historical root `mkdir -p` plus
  # `chown -R ~/.config` dereferenced tenant-planted symlinks (the chown
  # operand follows a pre-placed link and recursively re-owns an
  # attacker-chosen tree); tenant-side creation owns the directories outright,
  # so the handover chown disappears entirely.
  tenant_mkdir_p "$name" "$user_unit_dir" \
    || die "could not safely create $user_unit_dir as tenant '$name'"

  # WI#991 (ARH-2): the daemon renders with PrivateTmp= off, so it needs a
  # private scratch directory of its own; the unit names it as the TMPDIR
  # default below.
  ensure_tenant_tmp_dir "$name" \
    || die "could not prepare $(tenant_tmp_dir "$name") for tenant '$name'"

  local repo env_dir state_dir proxy_port bridge_port weechat_port
  repo="$(tenant_repo "$name")"
  env_dir="$(tenant_env_dir "$name")"
  state_dir="$(tenant_state_dir "$name")"
  proxy_port="$(ports_get "$name" proxy)"
  bridge_port="$(ports_get "$name" bridge)"
  weechat_port="$(ports_get "$name" weechat)"

  local proxy_bin
  # Run from the tenant's own clone (in their home), not the admin's source repo,
  # so a tenant's services aren't coupled to another user's home directory.
  proxy_bin="$(tenant_lw_root "$name")/tensorzero-proxy-configurations/lunarwing-proxy.py"

  local ws_adapter_path
  ws_adapter_path="$(tenant_lw_root "$name")/lunarwing_weechat_wss/weechat_relay/ws_adapter.py"
  local weechat_enabled=false
  tenant_weechat_enabled "$name" && weechat_enabled=true
  local relay_exec_prefix=""
  if [[ "$weechat_enabled" == true ]]; then
    prepare_relay_start_barrier "$name" || return 1
    relay_exec_prefix="$(command -v python3) $RELAY_ENV_EXEC --env-file $env_dir/lunarwing.env -- "
  fi

  # Proxy unit (only when enabled). The upstream is the tenant's own
  # TENSORZERO_URL from proxy.env (WI#330: the fleet default used to render a
  # developer-LAN address here, so proxy-enabled tenants on any other host
  # dialed an endpoint that could never answer).
  if tenant_proxy_enabled "$name"; then
  local proxy_upstream
  proxy_upstream="$(read_tenant_env_value "$name" "$env_dir/proxy.env" TENSORZERO_URL)" \
    || die "cannot safely read proxy.env for tenant '$name'"
  [[ -n "$proxy_upstream" ]] \
    || die "proxy enabled for tenant '$name' but $env_dir/proxy.env has no TENSORZERO_URL; re-render with: $0 add-tenant $name --tensorzero-url <url>"
  validate_llm_url "$proxy_upstream" "proxy.env TENSORZERO_URL ($name)"
  _write_systemd_unit "$name" "$user_unit_dir/lunarwing-proxy-${name}.service" 644 <<EOF \
    || return 1
[Unit]
Description=LunarWing TensorZero proxy ($name)
After=network.target

[Service]
Type=simple
ExecStart=$(command -v python3) $proxy_bin --port $proxy_port --bind 127.0.0.1 --tensorzero $proxy_upstream
EnvironmentFile=$env_dir/proxy.env
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=default.target
EOF
  fi

  if [[ "$weechat_enabled" == "true" ]]; then
    # WeeChat unit (runs in tmux so you can attach: tmux -L weechat-${name} attach)
    local weechat_home
    weechat_home="$(tenant_home "$name")/.config/weechat"
    # WI#446 (run-166 LF-8, the review's prototyped fix): root's mkdir+chown
    # through the tenant-controlled ~/.config chain is replaced by a
    # tenant-side mkdir — the chown operand dereferenced a pre-placed symlink
    # at ~/.config/weechat and re-owned an attacker-chosen path.
    tenant_mkdir_p "$name" "$weechat_home" \
      || die "could not safely create $weechat_home as tenant '$name'"

    _render_weechat_systemd_unit "$name" "$user_unit_dir"

    # WeeChat WS adapter unit
    _write_systemd_unit "$name" "$user_unit_dir/lunarwing-weechat-adapter-${name}.service" 644 <<EOF \
      || return 1
[Unit]
Description=LunarWing WeeChat WS adapter ($name)
After=network.target lunarwing-weechat-${name}.service
Requires=lunarwing-weechat-${name}.service
PartOf=lunarwing-${name}.service

[Service]
Type=simple
WorkingDirectory=$(dirname "$ws_adapter_path")
EnvironmentFile=$env_dir/lunarwing.env
ExecStart=${relay_exec_prefix}$(command -v python3) $ws_adapter_path
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=default.target
EOF
  else
    # Remove stale files and enablement links so render-units also reconciles a
    # tenant whose registry flag was changed outside the lifecycle command.
    rm -f \
      "$user_unit_dir/lunarwing-weechat-${name}.service" \
      "$user_unit_dir/lunarwing-weechat-adapter-${name}.service" \
      "$user_unit_dir/default.target.wants/lunarwing-weechat-${name}.service" \
      "$user_unit_dir/default.target.wants/lunarwing-weechat-adapter-${name}.service"
  fi

  if tenant_darkirc_enabled "$name"; then
    local darkirc_adapter_path
    darkirc_adapter_path="$(tenant_lw_root "$name")/darkirc_channel_for_lunarwing/darkirc/adapter/darkirc_adapter.py"

    _write_systemd_unit "$name" "$user_unit_dir/lunarwing-darkirc-adapter-${name}.service" 644 <<EOF \
      || return 1
[Unit]
Description=LunarWing DarkIRC adapter ($name)
After=network.target

[Service]
Type=simple
WorkingDirectory=$(dirname "$darkirc_adapter_path")
EnvironmentFile=$env_dir/darkirc-adapter.env
ExecStart=$(command -v python3) $darkirc_adapter_path
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=default.target
EOF

    # DarkIRC daemon unit
    install_darkirc_config_exec || return 1
    # WI#1280: UMask only governs what the daemon creates, so a legacy or
    # pre-hardening state/darkirc keeps its wider mode across a restart. The
    # key helper requires exact 0700 and fails closed, so re-assert the mode
    # before every start. The unit runs as the tenant, which already owns the
    # directory; no ownership change is made here. systemd requires absolute
    # executables, so bake one canonical spelling per tool rather than relying
    # on the manager's PATH.
    local darkirc_config_dir darkirc_test_bin darkirc_install_bin
    darkirc_config_dir="$(tenant_state_dir "$name")/darkirc"
    darkirc_test_bin="$(PATH=/usr/local/bin:/usr/bin:/bin type -P test || true)"
    darkirc_install_bin="$(PATH=/usr/local/bin:/usr/bin:/bin type -P install || true)"
    [[ -n "$darkirc_test_bin" && -n "$darkirc_install_bin" ]] || return 1
    _write_systemd_unit "$name" "$user_unit_dir/lunarwing-darkirc-${name}.service" 644 <<EOF \
      || return 1
[Unit]
Description=DarkIRC daemon ($name)
After=network.target

[Service]
Type=simple
# Five octal digits also clear inherited setgid on an existing directory.
ExecStartPre=$darkirc_test_bin ! -L $darkirc_config_dir
ExecStartPre=$darkirc_install_bin -d -m 00700 $darkirc_config_dir
ExecStart=$DARKIRC_CONFIG_EXEC $DARKIRC_RELEASE_DAEMON --config $(tenant_state_dir "$name")/darkirc/darkirc_config.toml
Restart=always
RestartSec=10
NoNewPrivileges=true
UMask=0077

[Install]
WantedBy=default.target
EOF
  fi

  # Bridge unit
  _write_systemd_unit "$name" "$user_unit_dir/xmpp-bridge-${name}.service" 644 <<EOF \
    || return 1
[Unit]
Description=LunarWing XMPP bridge ($name)
After=network.target
PartOf=lunarwing-${name}.service

[Service]
Type=simple
WorkingDirectory=$repo/bridges/xmpp-bridge
EnvironmentFile=$env_dir/xmpp-bridge.env
ExecStart=$repo/bridges/xmpp-bridge/target/${PROFILE}/xmpp-bridge
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=default.target
EOF

  # Postgres dependency — only when the pg Quadlet is rendered (systemd + rootless
  # podman with Quadlet support). Mirrors the OpenRC `need lunarwing-pg-<t>`.
  # Rootful docker has no pg unit (the container survives via --restart), so the
  # dependency is omitted there to avoid a Requires on a non-existent unit.
  local pg_dep_after="" pg_dep_requires=""
  if [[ "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
    pg_dep_after="lunarwing-pg-${name}.service "
    pg_dep_requires="Requires=lunarwing-pg-${name}.service"
  fi

  local darkirc_sd_after="" darkirc_sd_wants=""
  if tenant_darkirc_enabled "$name"; then
    darkirc_sd_after=" lunarwing-darkirc-adapter-${name}.service"
    darkirc_sd_wants=" lunarwing-darkirc-adapter-${name}.service"
  fi

  local proxy_sd_after="" proxy_sd_wants=""
  if tenant_proxy_enabled "$name"; then
    proxy_sd_after=" lunarwing-proxy-${name}.service"
    proxy_sd_wants=" lunarwing-proxy-${name}.service"
  fi

  local weechat_sd_after="" weechat_sd_wants=""
  if [[ "$weechat_enabled" == "true" ]]; then
    weechat_sd_after=" lunarwing-weechat-${name}.service lunarwing-weechat-adapter-${name}.service"
    weechat_sd_wants=" lunarwing-weechat-${name}.service lunarwing-weechat-adapter-${name}.service"
  fi

  # Main daemon unit.
  # NOTE: unit bodies below are UNQUOTED heredocs, so `$var` expands and
  # backticks or `$(...)` are executed. Do not put either in a comment or text
  # that should reach the unit verbatim; write command names plainly instead.
  _write_systemd_unit "$name" "$user_unit_dir/lunarwing-${name}.service" 644 <<EOF \
    || return 1
[Unit]
Description=LunarWing AI assistant ($name)
After=network.target ${pg_dep_after}xmpp-bridge-${name}.service${proxy_sd_after}${weechat_sd_after}${darkirc_sd_after}
Wants=xmpp-bridge-${name}.service${proxy_sd_wants}${weechat_sd_wants}${darkirc_sd_wants}
${pg_dep_requires}

[Service]
Type=simple
WorkingDirectory=$repo
EnvironmentFile=$env_dir/lunarwing.env
# WI#663: sbin is where Gentoo installs pasta, and rootless podman resolves it
# by name. The sandbox adds these directories to every runtime command itself
# (sandbox::runtime_path); this line is for whatever else the daemon starts by
# name, and it is the PATH those runtime commands inherit. Two rules of order:
# the bin directories stay first, because on a host where /usr/sbin is a link
# to /usr/bin, sbin in front would put /usr/bin ahead of /usr/local/bin; and
# sbin stays ahead of the tenant-writable cargo directory.
Environment=PATH=/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin:/home/${name}/.cargo/bin
# WI#991: scratch-space default for the daemon and everything it spawns. A
# TMPDIR line in lunarwing.env wins over this one (systemd applies
# EnvironmentFile= after Environment=), so an operator can point it elsewhere.
Environment=TMPDIR=$(tenant_tmp_dir "$name")
ExecStart=${relay_exec_prefix}$repo/target/${PROFILE}/lunarwing --no-onboard run
Restart=always
RestartSec=5
TimeoutStartSec=60
TimeoutStopSec=30
KillSignal=SIGTERM
UMask=0077
NoNewPrivileges=true
# WI#991: PrivateTmp stays OFF for the tenant daemon. systemd puts an
# unprivileged user-scope unit that requests ANY mount-namespace sandboxing
# (PrivateTmp= among others) into an identity-mapped user namespace, forcing
# PrivateUsers=self even when the unit says PrivateUsers=no — see
# exec_context_need_unprivileged_private_users() in exec-invoke.c, which has
# done this since before 258; on 258+ an explicit DelegateNamespaces= implies
# PrivateUsers=self as well. Inside that namespace files owned by host root
# stat as nobody:nobody, so OpenSSH's strict config ownership check fatally
# rejects /etc/ssh/ssh_config.d/* and every ssh-based MCP server dies on
# initialize. The DelegateNamespaces value that systemctl-show prints on such
# units, 18446744073709551615, is the unset sentinel (ULONG_MAX), not a
# configured default; and explicit PrivateUsers=no / DelegateNamespaces= do
# NOT prevent the implied namespace (verified on systemd 262: both still run
# the unit in a private userns). The mount namespace is the trigger, so the
# daemon must not request one. Without it the daemon shares the host tmpfs,
# so mt-admin gives every tenant its own 0700 TMPDIR
# (<tenant_home>/lunarwing/tmp) instead; the daemon's own sockets live under
# <tenant_home>/lunarwing/run either way.
PrivateTmp=false
# BUG-005/WI#181: the daemon is capped separately from its transient workloads;
# shell/compile jobs run as transient services under lunarwing-workloads.slice
# (see ic/src/tools/process.rs), so their memory never lands here.
MemoryHigh=$DAEMON_MEMORY_HIGH
MemoryMax=$DAEMON_MEMORY_MAX
TasksMax=$DAEMON_TASKS_MAX

[Install]
WantedBy=default.target
EOF

  # BUG-005/WI#181: transient workload slices. Agent-spawned shell/compile jobs
  # run as transient services under lunarwing-workloads.slice; operator-driven
  # builds (build_tenant) run under lunarwing-build.slice. Slice names are
  # constant across tenants because each tenant has its own systemd user
  # manager.
  _write_systemd_unit "$name" "$user_unit_dir/$WORKLOAD_SLICE" 644 <<EOF \
    || return 1
[Unit]
Description=LunarWing transient agent workloads ($name)

[Slice]
MemoryHigh=$WORKLOAD_MEMORY_HIGH
MemoryMax=$WORKLOAD_MEMORY_MAX
CPUQuota=$WORKLOAD_CPU_QUOTA
TasksMax=$WORKLOAD_TASKS_MAX
EOF

  _write_systemd_unit "$name" "$user_unit_dir/$BUILD_SLICE" 644 <<EOF \
    || return 1
[Unit]
Description=LunarWing operator build workloads ($name)

[Slice]
MemoryHigh=$BUILD_MEMORY_HIGH
MemoryMax=$BUILD_MEMORY_MAX
EOF

  # Refresh LunarVision's existing supervision shape without starting it. PG and
  # worker Quadlets remain owned by their start functions because selection and
  # image availability determine whether those units should exist.
  render_vision_systemd_assets "$name" || return 1

  say "rendered systemd units for $name in $user_unit_dir"
}

# ---------------------------------------------------------------------------
# WI#731 / WI#758: tenant user-manager liveness.
#
# A lingering tenant's `user@<uid>.service` can die (SIGKILL leaves it failed;
# the unit has Restart=no and linger only starts it at boot). Every
# `systemctl --user` call then fails with "Failed to connect to user scope
# bus", and stop_tenant_systemd reported one "could not classify" line per
# unit without ever naming the cause. Probe the manager once per process,
# before trusting any `systemctl --user` call, and reduce the state to one
# operator line that names the unit and the recovery command.
# ---------------------------------------------------------------------------

# Drop cache directories left by runs that no longer exist. Names carry the
# owning pid, so liveness is a cheap test; only our own prefixes are touched.
_user_manager_cache_prune() {  # <parent-dir>
  local parent="$1" dir name pid
  for dir in "$parent"/.usermgr-*-* "$parent"/lunarwing-mt-admin-usermgr-*-*; do
    [[ -d "$dir" && ! -L "$dir" && -O "$dir" ]] || continue
    name="${dir##*/}"
    pid="${name#.usermgr-}"
    pid="${pid#lunarwing-mt-admin-usermgr-}"
    pid="${pid%%-*}"
    [[ "$pid" =~ ^[0-9]+$ ]] || continue
    [[ "$pid" == "$$" ]] && continue
    kill -0 "$pid" 2>/dev/null || rm -rf -- "$dir" 2>/dev/null || true
  done
  return 0
}

# The probe result and the "line already printed" flag must survive a command
# substitution: `state="$(func)"` runs in a subshell, where an assignment to a
# shell array is lost. A per-process directory carries both across those
# subshells. The name carries a per-sourcing random tag so a reused pid cannot
# read a dead run's answer.
_USER_MANAGER_CACHE_TAG="$$-${RANDOM}${RANDOM}"

# Where that directory lives is decided once, when mt-admin is sourced, so
# every subshell of the process uses the same place (!2543 AFR-2). The
# lifecycle lock directory is used only when this user owns it, its mode is
# 0700 and it is not a link. A directory another account made first (possible
# where /run/lock is writable by everyone) must not hold root's answer: that
# account could replace it. Otherwise TMPDIR, where the 0700 directory and the
# owner checks below keep the cache private.
_user_manager_cache_parent_pick() {
  local lock_dir="${TENANT_LIFECYCLE_LOCK_DIR:-}"
  if [[ -n "$lock_dir" && -d "$lock_dir" && ! -L "$lock_dir" && -O "$lock_dir" \
      && "$(stat -c '%a' -- "$lock_dir" 2>/dev/null)" == 700 ]]; then
    _USER_MANAGER_CACHE_PARENT="$lock_dir"
    _USER_MANAGER_CACHE_PREFIX=.usermgr-
  else
    _USER_MANAGER_CACHE_PARENT="${TMPDIR:-/tmp}"
    _USER_MANAGER_CACHE_PREFIX=lunarwing-mt-admin-usermgr-
  fi
}
_user_manager_cache_parent_pick

_user_manager_cache_dir() {
  # Test-only seam (the harness at ic/scripts/tests/). Unlike the default
  # place, this path has no per-process tag, so an answer written there
  # outlives the run that wrote it. Nothing outside the harness sets it.
  if [[ -n "${LUNARWING_MT_USER_MANAGER_CACHE_DIR:-}" ]]; then
    printf '%s\n' "$LUNARWING_MT_USER_MANAGER_CACHE_DIR"
  else
    printf '%s/%s%s\n' "$_USER_MANAGER_CACHE_PARENT" "$_USER_MANAGER_CACHE_PREFIX" \
      "$_USER_MANAGER_CACHE_TAG"
  fi
}

# Create the cache directory 0700 and refuse anything that is not a directory
# owned by this user, so a pre-made symlink cannot redirect a root write.
# Failure only loses the cache, never the probe itself.
_user_manager_cache_ready() {
  local dir parent
  dir="$(_user_manager_cache_dir)"
  [[ -d "$dir" && ! -L "$dir" && -O "$dir" ]] && return 0
  [[ -e "$dir" || -L "$dir" ]] && return 1
  parent="$(dirname -- "$dir")"
  _user_manager_cache_prune "$parent"
  (umask 077 && mkdir "$dir" 2>/dev/null) || true
  [[ -d "$dir" && ! -L "$dir" && -O "$dir" ]]
}

_user_manager_cache_read() {  # <name> <state|notice>
  local dir file value
  dir="$(_user_manager_cache_dir)"
  # Only our own directory and a plain file may answer; a directory or file
  # placed here by another user must not decide whether a manager is dead.
  [[ -d "$dir" && ! -L "$dir" && -O "$dir" ]] || return 1
  file="$dir/$(sanitize_name "$1").$2"
  [[ -f "$file" && ! -L "$file" && -O "$file" ]] || return 1
  IFS= read -r value <"$file" 2>/dev/null || return 1
  printf '%s\n' "$value"
}

_user_manager_cache_write() {  # <name> <state|notice> <value>
  local dir file
  dir="$(_user_manager_cache_dir)"
  _user_manager_cache_ready || return 0
  file="$dir/$(sanitize_name "$1").$2"
  [[ -L "$file" ]] && return 0
  printf '%s\n' "$3" >"$file" 2>/dev/null || true
}

# Whether logind keeps this tenant's user manager up for the whole session.
# `loginctl show-user` can fail once logind has dropped the user record — it
# keeps a lingering user only while one of the user's own units is active — so
# fall back to the marker file logind itself reads. That file does not depend
# on the user record, and a lingering tenant with no open session still has it.
_tenant_linger_enabled() {
  local name="$1" linger
  linger="$(loginctl show-user "$name" --property=Linger --value 2>/dev/null)" || linger=''
  case "$linger" in
    yes) return 0 ;;
    no) return 1 ;;
  esac
  # Test-only seam: the harness replaces logind's marker directory (AFR-3).
  [[ -f "${LUNARWING_MT_LINGER_DIR:-/var/lib/systemd/linger}/$name" ]]
}

# Print `ok` when the tenant's user manager and bus answer; otherwise the
# system-bus unit state (`failed`, `inactive`, ...), `no-bus` or `unknown`.
# Read-only: safe to call from any verb before its first user-bus call.
_user_manager_probe() {
  local name="$1" uid unit state
  uid="$(id -u "$name" 2>/dev/null)" || { printf 'unknown\n'; return 0; }
  # This failure mode is specific to a *lingering* tenant, where the manager is
  # supposed to be up for the whole session. A non-lingering account's
  # user@<uid>.service being down is normal and says nothing about the tenant.
  _tenant_linger_enabled "$name" || { printf 'unknown\n'; return 0; }
  # The bus is authoritative: a just-enabled manager can still be starting
  # while its unit state is transitional. A failed probe is only a dead
  # manager when it carries systemd's own bus-connection signature — a
  # sudo/account failure must not be mistaken for one.
  state="$(_systemctl_user_raw "$name" is-system-running 2>&1)" || true
  case "$state" in
    *"Failed to connect to user scope bus"*|*"Connection refused"*|*"No such file or directory"*) ;;
    '') ;;
    *) printf 'ok\n'; return 0 ;;
  esac
  unit="user@${uid}.service"
  state="$(systemctl is-active "$unit" 2>/dev/null)" || true
  case "$state" in
    # Only a known down state proves the manager dead. Anything else (no
    # systemd answer, an unrecognized probe output) is unknown and must fall
    # through to the real call rather than invent a dead manager.
    failed|inactive|dead|maintenance) printf '%s\n' "$state" ;;
    '') printf 'no-bus\n' ;;
    *) printf 'unknown\n' ;;
  esac
}

# Print the single operator line for a dead manager, at most once per tenant
# per process. `recover-*` modes report the outcome of an attempted start.
# The flag is a file, not a shell variable, so a caller that reaches this
# through a command substitution still prints only once.
#
# A caller that sends stderr to /dev/null (73 of the wrapper's call sites do)
# must not use the line up: it would be printed nowhere and then count as
# said, and a verb without a gate of its own would report nothing at all
# (!2543 AFR-1). The next call that keeps stderr prints it.
_user_manager_notice() {  # <name> <state> <report|recover-ok|recover-failed>
  local name="$1" state="$2" mode="$3" uid unit
  [[ -z "$(_user_manager_cache_read "$name" notice 2>/dev/null)" ]] || return 0
  [[ /dev/stderr -ef /dev/null ]] && return 0
  _user_manager_cache_write "$name" notice 1
  uid="$(id -u "$name" 2>/dev/null)" || uid='?'
  unit="user@${uid}.service"
  case "$mode" in
    recover-ok)
      say "WARNING: tenant '$name': systemd user manager $unit was $state; started it (systemctl start $unit) and its user bus is back" >&2
      ;;
    recover-failed)
      say "ERROR: tenant '$name': systemd user manager $unit is $state; 'systemctl start $unit' did not restore its user bus, so its user units are unavailable" >&2
      ;;
    *)
      say "ERROR: tenant '$name': systemd user manager $unit is $state and its user bus is unreachable; its user units are treated as down. Recover with: systemctl start $unit" >&2
      ;;
  esac
}

# Cached manager state for this process (one probe per tenant per invocation).
# The answer is a file because every caller reads this through a command
# substitution, where an array assignment would be lost and each of the 118
# `_systemctl_user` call sites would re-probe.
_user_manager_state() {
  local name="$1" cached
  cached="$(_user_manager_cache_read "$name" state 2>/dev/null)" || cached=''
  if [[ -z "$cached" ]]; then
    cached="$(_user_manager_probe "$name")"
    _user_manager_cache_write "$name" state "$cached"
  fi
  printf '%s\n' "$cached"
}

# Returns 0 when `systemctl --user` can be trusted for this tenant. On a dead
# manager it prints the one line and fails the call instead of letting systemd
# spray "Failed to connect to user scope bus" per unit.
_user_manager_usable() {
  local name="$1" state
  state="$(_user_manager_state "$name")"
  if [[ "$state" == ok || "$state" == unknown ]]; then
    return 0
  fi
  _user_manager_notice "$name" "$state" report
  return 1
}

_systemctl_user_raw() {
  local name="$1"
  shift
  local uid
  uid="$(id -u "$name")"
  # WI#505: never let user-manager units inherit tracked mt-admin lock
  # descriptors; an inherited fd keeps the flock held after mt-admin dies.
  # Run systemctl with the descriptors closed; mt-admin keeps its own fds and
  # still owns the unlocks. (sudo already closes fds above 2 by default, so
  # this is defense-in-depth for the systemd path.)
  with_tracked_lock_fds_closed \
    sudo -u "$name" XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user "$@"
}

# WI#731: the sole tenant `systemctl --user` path, gated by the cached probe.
_systemctl_user() {
  local name="$1"
  shift
  _user_manager_usable "$name" || return 1
  _systemctl_user_raw "$name" "$@"
}

# Wait, bounded, for the user bus after starting the manager; updates the cache.
_wait_user_manager_bus() {  # <name> [attempts]
  local name="$1" attempts="${2:-40}" i state
  for ((i = 1; i <= attempts; i++)); do
    state="$(_user_manager_probe "$name")"
    if [[ "$state" == ok ]]; then
      _user_manager_cache_write "$name" state ok
      return 0
    fi
    sleep 0.5
  done
  return 1
}

# A manager that starts begins its enabled units by itself (observed:
# PostgreSQL, workers, vision/voice activating). Wait, bounded, until the job
# queue has drained and none of the tenant's units is mid-transition, so
# restart-tenant's own stop/start order does not race that burst. Reading the
# queue matters: a start job still queued shows its unit `inactive`.
_user_manager_settle() {
  local name="$1" i jobs units tenant_units
  for ((i = 0; i < 30; i++)); do
    jobs="$(_systemctl_user_raw "$name" list-jobs --no-legend --no-pager --plain 2>/dev/null || true)"
    units="$(_systemctl_user_raw "$name" list-units --all --no-legend --no-pager --plain 2>/dev/null || true)"
    tenant_units="$(grep -F -- "-${name}.service" <<<"$units" || true)"
    if ! grep -Fq -- "-${name}." <<<"$jobs" \
        && ! grep -Eq '(^|[[:space:]])(activating|reloading|deactivating)([[:space:]]|$)' <<<"$tenant_units"; then
      return 0
    fi
    sleep 1
  done
  return 0
}

# The one place a tenant verb learns whether the tenant's user manager is
# alive. `report` prints the single line and returns 1 (the caller treats the
# tenant's user units as down); `recover` also starts user@<uid>.service,
# waits for its bus, and lets the units it auto-starts settle, returning 0
# only when the bus is back.
_tenant_user_manager_gate() {  # <name> <report|recover>
  local name="$1" mode="$2" state uid
  state="$(_user_manager_state "$name")"
  if [[ "$state" == ok || "$state" == unknown ]]; then
    return 0
  fi
  # Without a resolvable account there is no user@<uid>.service to name or
  # start; leave the caller's own account handling to fail as it did before.
  uid="$(id -u "$name" 2>/dev/null)" || uid=''
  if [[ ! "$uid" =~ ^[0-9]+$ ]]; then
    return 0
  fi
  if [[ "$mode" != recover ]]; then
    _user_manager_notice "$name" "$state" report
    return 1
  fi
  systemctl start --no-block "user@${uid}.service" >/dev/null 2>&1 || true
  if _wait_user_manager_bus "$name"; then
    _user_manager_notice "$name" "$state" recover-ok
    _user_manager_settle "$name"
    return 0
  fi
  _user_manager_notice "$name" "$state" recover-failed
  return 1
}

# Best-effort wait for the tenant's `systemd --user` manager + bus to be ready,
# so `systemctl --user` and the Quadlet generator work right after enable-linger
# (which can return before the user manager is fully up). Proceeds after ~10s.
_wait_user_manager() {
  local name="$1" uid i
  uid="$(id -u "$name" 2>/dev/null)" || return 0
  for i in $(seq 1 20); do
    [[ -S "/run/user/$uid/bus" ]] && return 0
    sleep 0.5
  done
  return 0
}

start_tenant_systemd() {
  local name="$1"
  _tenant_user_manager_gate "$name" recover || return 1
  _systemctl_user "$name" daemon-reload
  if tenant_darkirc_enabled "$name"; then
    darkirc_service_uses_release_selector "$name" \
      || die "effective DarkIRC systemd unit is stale or overridden; run render-units $name"
  fi
  # Quadlet-generated units (pg, supported workers, vision) are NOT in the
  # enable_list: `systemctl enable` fails on generated/transient units. Each is
  # rendered, started, and health-gated by its owning start_tenant_* function.
  local enable_list=("lunarwing-${name}.service" "xmpp-bridge-${name}.service")
  # WeeChat units join the enable list only when the tenant's registry flag
  # allows them (ISSUE-006): a disabled tenant must not be re-enabled for
  # future boots by start-tenant.
  if tenant_weechat_enabled "$name"; then
    enable_list+=("lunarwing-weechat-${name}.service" "lunarwing-weechat-adapter-${name}.service")
  fi
  if tenant_proxy_enabled "$name"; then
    enable_list+=("lunarwing-proxy-${name}.service")
  fi
  if tenant_darkirc_enabled "$name"; then
    enable_list+=("lunarwing-darkirc-${name}.service" "lunarwing-darkirc-adapter-${name}.service")
  fi
  _systemctl_user "$name" enable "${enable_list[@]}"
  if tenant_darkirc_enabled "$name"; then
    # Type=simple can acknowledge start before the launcher has run. Check
    # the pre-start result here too, before proceeding to the other services.
    local darkirc_dir darkirc_mode start_failed=false mode_error=""
    darkirc_dir="$(tenant_state_dir "$name")/darkirc"
    _systemctl_user "$name" start "lunarwing-darkirc-${name}.service" || start_failed=true
    darkirc_mode="$(stat -c '%a' -- "$darkirc_dir" 2>/dev/null)" || darkirc_mode=unknown
    if [[ "$darkirc_mode" != 700 || ! -d "$darkirc_dir" || -L "$darkirc_dir" ]]; then
      mode_error="; check $darkirc_dir (observed mode: $darkirc_mode, expected 0700); \
stop the tenant, confirm it is a tenant-owned directory and not a link, then run: $0 patch-env $name"
    fi
    if [[ "$start_failed" == true || -n "$mode_error" ]]; then
      _systemctl_user "$name" status "lunarwing-darkirc-${name}.service" --no-pager >&2 || true
      die "lunarwing-darkirc-${name}.service failed to start$mode_error"
    fi
    sleep 2
  fi
  _systemctl_user "$name" start "lunarwing-${name}.service"
  sleep 2
  if _systemctl_user "$name" is-active --quiet "lunarwing-${name}.service"; then
    say "lunarwing-${name}.service is active"
  else
    say "WARNING: lunarwing-${name}.service failed to start" >&2
    _systemctl_user "$name" status "lunarwing-${name}.service" --no-pager >&2 || true
    return 1
  fi
}

stop_tenant_systemd() {
  local name="$1"
  local uid state rc stop_failed=false worker
  if tenant_rootless_account_gone "$name"; then
    tenant_former_identity_idle "$name" || return 1
    say "skipped systemd unit stop for $name: the tenant account is gone and its former identity is proven idle"
    return 0
  fi
  uid="$(id -u "$name" 2>/dev/null)" || {
    if [[ "$MT_ROOTLESS" == true ]]; then
      say "ERROR: cannot resolve the tenant account '$name'; systemd stop state is unknown" >&2
      return 1
    fi
    say "skipped systemd unit stop for $name: the account is unavailable; rootful container stops continue"
    return 0
  }
  # WI#731: with the tenant's user manager dead there is no bus to classify
  # or stop units on; the manager's death already took them down with it. The
  # gate prints the one line naming the unit and the recovery command instead
  # of a "could not classify" line per unit.
  if ! _tenant_user_manager_gate "$name" report; then
    return 0
  fi
  local -a services=(
    "lunarwing-${name}.service" "xmpp-bridge-${name}.service"
    "lunarwing-proxy-${name}.service" "lunarwing-weechat-adapter-${name}.service"
    "lunarwing-weechat-${name}.service" "lunarwing-darkirc-adapter-${name}.service"
    "lunarwing-darkirc-${name}.service" "lunarwing-nanocode-${name}.service"
  )
  for worker in pebble opencode opencode2 lunardepth kimi; do
    services+=("$(worker_task_container_name "$worker" "$name").service")
    services+=("lunarwing-${worker}-${name}.service")
  done
  services+=("lunarwing-vision-${name}.service" "lunarwing-voice-${name}.service" "lunarwing-pg-${name}.service")

  for svc in "${services[@]}"; do
    rc=0
    state="$(_systemctl_user "$name" is-active "$svc" 2>/dev/null)" || rc=$?
    case "$state" in
      active|activating|reloading|deactivating) ;;
      inactive|dead|failed|maintenance) continue ;;
      *)
        [[ "$rc" -ne 4 ]] || continue # Absent optional unit.
        say "could not classify $svc before stop" >&2
        stop_failed=true
        continue ;;
    esac
    if _systemctl_user "$name" stop "$svc"; then
      say "stopped $svc"
    else
      say "failed to stop $svc" >&2
      stop_failed=true
    fi
  done
  [[ "$stop_failed" == false ]]
}

uninstall_tenant_systemd() {
  local name="$1"
  local user_unit_dir
  user_unit_dir="$(tenant_home "$name")/.config/systemd/user"

  for svc in "lunarwing-${name}.service" "xmpp-bridge-${name}.service" "lunarwing-proxy-${name}.service" "lunarwing-weechat-adapter-${name}.service" "lunarwing-weechat-${name}.service" "lunarwing-darkirc-adapter-${name}.service" "lunarwing-darkirc-${name}.service"; do
    rm -f "$user_unit_dir/$svc"
  done
  _remove_vision_systemd_fallback "$name" || return 1
  rm -f "$(_hash_dir "$name")/lunarwing-vision-${name}.hash"
  _remove_voice_systemd_fallback "$name" || return 1
  rm -f "$(_hash_dir "$name")/lunarwing-voice-${name}.hash"

  # Quadlet .container units (rootless pg + workers + vision/voice sidecars). Remove the
  # worker containers (their workspace data is bind-mounted in the home); the pg
  # container + named volume are handled by stop_tenant_postgres /
  # reset_tenant_postgres so non-purge removals keep the data for a later re-add.
  local qdir; qdir="$(tenant_quadlet_dir "$name")"
  rm -f "$qdir/lunarwing-pg-${name}.container" \
        "$qdir/lunarwing-nanocode-${name}.container" \
        "$qdir/lunarwing-pebble-${name}.container" \
        "$qdir/lunarwing-pebble-task-${name}.container" \
        "$qdir/lunarwing-opencode-${name}.container" \
        "$qdir/lunarwing-opencode-task-${name}.container" \
        "$qdir/lunarwing-opencode2-${name}.container" \
        "$qdir/lunarwing-opencode2-task-${name}.container" \
        "$qdir/lunarwing-lunardepth-${name}.container" \
        "$qdir/lunarwing-lunardepth-task-${name}.container" \
        "$qdir/lunarwing-kimi-${name}.container" \
        "$qdir/lunarwing-kimi-task-${name}.container" \
        "$qdir/lunarwing-vision-${name}.container" \
        "$qdir/lunarwing-voice-${name}.container"
  if id -u "$name" >/dev/null 2>&1 && _user_manager_usable "$name"; then
    # The generated task units have Restart=on-failure. Forget every removed
    # Quadlet before deleting its container so systemd cannot resurrect it into
    # the egress teardown window. A dead manager has nothing loaded to forget
    # (WI#731), so removal must not fail on the reload.
    _systemctl_user "$name" daemon-reload || return 1
  fi
  # WI#688: a rootful store needs no account; a rootless one without its
  # account is skipped there only after the former uids are proven idle.
  remove_tenant_worker_containers "$name" || return 1

  say "uninstalled systemd units for $name"
}

cleanup_legacy_weechat_systemd() {
  local name="$1" unit unit_dir unit_path link load_state known=false
  local changed=false
  unit="weechat-${name}.service"
  unit_dir="$(tenant_home "$name")/.config/systemd/user"
  unit_path="$unit_dir/$unit"

  load_state="$(_systemctl_user "$name" show --value -p LoadState "$unit" 2>/dev/null)" \
    || return 1
  [[ "$load_state" == not-found ]] || known=true
  if [[ -e "$unit_path" || -L "$unit_path" ]]; then
    [[ -f "$unit_path" && ! -L "$unit_path" ]] \
      || die "refusing to operate on non-regular legacy unit: $unit_path"
    known=true
  fi
  if [[ "$known" == true ]]; then
    _systemctl_user "$name" disable --now "$unit" || return 1
    changed=true
  fi
  if [[ -e "$unit_path" || -L "$unit_path" ]]; then
    sudo -u "$name" -- rm -- "$unit_path" || return 1
  fi

  for link in "$unit_dir"/*.wants/"$unit" "$unit_dir"/*.requires/"$unit"; do
    [[ -e "$link" || -L "$link" ]] || continue
    [[ -L "$link" ]] || die "refusing to remove non-symlink legacy enablement: $link"
    sudo -u "$name" -- rm -- "$link" || return 1
    changed=true
  done

  if [[ "$changed" == true ]]; then
    _systemctl_user "$name" daemon-reload || return 1
    say "removed legacy systemd user unit $unit for $name"
  else
    say "legacy systemd user unit $unit absent for $name"
  fi
}
