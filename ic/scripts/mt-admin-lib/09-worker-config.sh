#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 09-worker-config.sh — part of the lunarwing-mt-admin library.
#
# External worker configuration and lifecycle (opencode/kimi/pebble, retired
# nanocode), worker unit registration, workspace prep, and the study-notes MCP
# wiring.
#
# Sourced by ic/scripts/lunarwing-mt-admin.sh; do not execute directly. The
# composition root defines all constants and `set -euo pipefail` before any
# library is sourced.
#
# Extracted from the v2.0.8.0 monolith (goals item #9), keeping the library
# structure of ref2/sunburst/mtadmin-refactor-v2.0.6.0 per
# docs/proposals/MT-ADMIN-DECOMPOSITION.md. Pure line-range move: no function
# body was rewritten.


worker_task_container_name() {
  printf 'lunarwing-%s-task-%s\n' "$1" "$2"
}

worker_ipc_volume_name() {
  printf 'lunarwing-%s-%s-ipc-v2\n' "$1" "$2"
}

# WI#796: name a worker whose Quadlet unit refused to start, then return the
# lane status the caller must propagate (5). Before this, every lane warned and
# returned success, so upgrade-tenant finished green while the lane's WSS port
# was dead and the daemon reported "Connection refused (os error 111)" on the
# next dispatch. Status 5 continues the worker pass (one lane must not block the
# others) but it is recorded as a failed lane, so start/upgrade report degraded.
worker_quadlet_start_failed() {  # <tenant> <service> <lane>
  local name="$1" service="$2" lane="$3" task_container
  task_container="$(worker_task_container_name "$lane" "$name")"
  say "WARNING: $service failed to start" >&2
  _systemctl_user "$name" status "$service" --no-pager --full >&2 || true
  say "WARNING: $lane worker never reached its listener; dispatch will fail with Connection refused until '$service' starts" >&2
  # WI#994: the bridge log carries only its wait for the task runner; the
  # actual refusal (for pebble, a stale runner socket in the IPC volume) is in
  # the task container. Name both halves, and point at the command that reads
  # both without a hand-run docker/podman call.
  say "WARNING: bridge log: podman logs lunarwing-${lane}-${name}" >&2
  say "WARNING: task runner log: podman logs ${task_container}" >&2
  say "WARNING: or run: ic/scripts/lunarwing-mt-admin.sh worker-failure-log ${name} ${lane} 80" >&2
}

# WI#882: how long a connection to a lane's published port must stay open
# before the lane counts as answering. A forwarder with nothing behind it drops
# the connection within milliseconds, so one second is ample; a fraction
# (`0.3`) is accepted for harnesses.
WORKER_PORT_HOLD_SECS=1

# WI#882: does something behind a lane's published loopback port answer?
#
# A plain connect is not enough. Rootless podman publishes a port through a
# user-space forwarder (`rootlessport` on a bridge network, `pasta` on the
# default one), and that forwarder accepts on 127.0.0.1 for as long as the
# container runs, whether or not the bridge inside ever bound its port. With
# nothing inside, the forwarder then drops the connection at once (end of file
# or a reset); a bridge that listens keeps it open while it waits for the
# WebSocket request. So: connect, then wait `WORKER_PORT_HOLD_SECS` for the
# peer. Still open, or a byte received, is an answer; refused, closed or reset
# is not. `_port_in_use` keeps its own meaning ("is this port taken") for the
# ports registry and is not used here.
#
# Returns 0 = answers, 1 = connection refused, 2 = accepted and then dropped,
# 124 = the probe itself timed out. A reset that reaches the client before its
# connect() returns fails the connect, so a resetting forwarder can read as 1
# or as 2; both are "does not answer". This is weaker than the daemon's own
# probe, which completes the WebSocket handshake (WI#464): an answer here does
# not prove that a job can connect.
_worker_port_answers() {  # <port>
  local port="${1:-}" hold="${WORKER_PORT_HOLD_SECS:-1}" rc=0
  [[ "$port" =~ ^[0-9]+$ ]] || return 1
  [[ "$hold" =~ ^[0-9]+(\.[0-9]+)?$ ]] || hold=1
  # A wait of zero would read every open connection as dropped.
  [[ ! "$hold" =~ ^0*(\.0*)?$ ]] || hold=1
  # The outer bound covers the connect and the wait; `${hold%.*}` drops a
  # fraction so the arithmetic stays integral.
  timeout -k 1 "$(( ${hold%.*} + 3 ))" bash -c '
    exec 3<>"/dev/tcp/127.0.0.1/$1" || exit 1
    IFS= read -r -t "$2" -N 1 -u 3 _byte
    rc=$?
    # 0: a byte arrived. >128: the wait ran out with the connection open.
    # Anything else is end of file or a read error (a reset).
    if (( rc == 0 || rc > 128 )); then exit 0; fi
    exit 2
  ' _ "$port" "$hold" 2>/dev/null || rc=$?
  return "$rc"
}

# WI#882: `.State.Running` says nothing about whether the lane's bridge ever
# bound its WSS port, and a published port that merely accepts says nothing
# either (see `_worker_port_answers`). The verdict is "listening" only when the
# published loopback port accepted the connection and kept it open; a refused
# connection and one that is accepted and then dropped both read as dead, each
# with what was seen. Empty/absent port (no registry slot) is reported rather
# than silently treated as healthy. The daemon's boot probe line in its log
# (a full WebSocket handshake) remains the stronger check.
worker_wss_readiness() {  # <port>; prints "listening" or a dead/unknown reason
  local port="${1:-}" rc=0
  if [[ ! "$port" =~ ^[0-9]+$ ]]; then
    printf 'unknown (no WSS port allocated)'
    return 0
  fi
  _worker_port_answers "$port" || rc=$?
  case "$rc" in
    0) printf 'listening' ;;
    1) printf 'dead (no listener on 127.0.0.1)' ;;
    2) printf 'dead (accepted on 127.0.0.1 and dropped at once, nothing answers behind the published port)' ;;
    *) printf 'dead (no answer on 127.0.0.1 within the probe time)' ;;
  esac
}

# WI#882: the effective worker image revision (the pin baked into the image),
# so `status` records which worker build a lane actually runs. Never a
# credential; the revision label is a commit id or a release tag.
worker_image_revision() {  # <tenant> <image ref>
  local name="$1" image="$2" revision
  revision="$(_ctr "$name" image inspect \
    --format '{{index .Labels "org.opencontainers.image.revision"}}' \
    "$image" 2>/dev/null || true)"
  revision="${revision//$'\n'/ }"
  case "$revision" in
    ""|"<no value>") printf 'unknown' ;;
    # 64 keeps a full 40-char commit id (and a release tag) intact; the
    # default 160 would not, and a truncated revision cannot be matched.
    *) printf '%s' "$(sanitize_display_value "$revision" 64)" ;;
  esac
}

# WI#882: one status line per worker lane, carrying both the container state
# and the loopback WSS listener verdict. The "running (...)" prefix is kept
# because lunarwing_mt_onboard's verifier reads the first word of this line.
status_worker_line() {  # <tenant> <lane> <label> <wss port slot>
  local name="$1" lane="$2" label="$3" slot="$4"
  local container="lunarwing-${lane}-${name}" port
  # WI#1142: a status line must print what it can and never end the process.
  # A direct `_ctr` call dies on a rootless tenant with no OS account.
  if _ctr_inspect "$name" -f '{{.State.Running}}' "$container" 2>/dev/null | grep -q true; then
    port="$(ports_get "$name" "$slot" 2>/dev/null || true)"
    say "$label: running ($container, WSS port ${port:-none}: $(worker_wss_readiness "$port"))"
  elif _ctr_inspect_probe "$name" "$container"; then
    say "$label: stopped ($container)"
  else
    say "$label: not created"
  fi
}

# WI#882: a best-effort redaction of credential-shaped values in worker log
# lines (stdin to stdout). A bridge or task log can carry the WebSocket bearer
# token in a URL query, an `Authorization` header, an API key from the lane's
# environment, or a URL with a user part, and `worker-failure-log` output gets
# pasted into work items. Redacted, keeping the key so the line stays useful:
#  - a cookie header, to the end of the line;
#  - the value of any key that ends in token, secret, password, passwd, pwd,
#    passphrase, auth, authorization, bearer, credential(s), cookie, session,
#    session_id, signature, api_key or key, written `key=value`, `key: value`
#    or `"key": "value"`, with an optional Bearer/Basic scheme word;
#  - a bare `Bearer <token>` or `Basic <base64>`;
#  - the user part of a URL (`scheme://user:pass@host`);
#  - strings with a well-known secret prefix (`sk-`, `glpat-`, `ghp_`, ...);
#  - a JSON web token.
# This is a pattern filter, not a guarantee: a secret that matches none of the
# shapes, or one split over two lines, passes. Read the output before pasting
# it anywhere public. Counters such as `prompt_tokens=12` are left alone (the
# key must end in the word). Needs GNU sed (`-E`, the `I` flag, `\b`); if sed
# fails, nothing is printed for that log.
_worker_log_redact() {
  local kw='token|secret|password|passwd|pwd|passphrase|authorization|auth|bearer|credentials?|cookie|session[_-]?id|session|signature|api[_-]?key|key'
  LC_ALL=C sed -E \
    -e 's/((^|[^A-Za-z0-9_.-])(set-)?cookie["'\'']?[[:space:]]*[:=][[:space:]]*).*/\1[redacted]/I' \
    -e 's/((^|[^A-Za-z0-9_.-])[A-Za-z0-9_.-]*('"$kw"')["'\'']?[[:space:]]*[:=][[:space:]]*)((bearer|basic|digest|token)[[:space:]]+)?("[^"]*"|'\''[^'\'']*'\''|[^][[:space:]&,;})"'\'']+)/\1[redacted]/Ig' \
    -e 's/\b(bearer)[[:space:]]+[A-Za-z0-9._~+\/=-]{12,}/\1 [redacted]/Ig' \
    -e 's/\b(basic)[[:space:]]+[A-Za-z0-9+\/=]{16,}/\1 [redacted]/Ig' \
    -e 's#([A-Za-z][A-Za-z0-9+.-]*://)[^/[:space:]@"'\''<>]+@#\1[redacted]@#g' \
    -e 's/\b(sk-|glpat-|glrt-|ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|xox[abprs]-|AKIA|AIza)[A-Za-z0-9_-]{8,}/\1[redacted]/g' \
    -e 's/\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}/[redacted-jwt]/g'
}

# Redact before the display length limit cuts a value. A process that died
# mid-message may have left its last log line without a newline.
_worker_log_display() {  # <indent>
  local indent="$1" line
  _worker_log_redact |
    while IFS= read -r line || [[ -n "$line" ]]; do
      printf '%s%s\n' "$indent" "$(sanitize_display_value "$line" 300)"
    done
}

# WI#882: the first failure log for one worker lane, read host-side. The item
# reports both configured workers unreachable after an upgrade, and the
# agent-visible daemon log had no worker-liveness lines for their ports, so
# the operator had to guess which container failed and why. This prints the
# lane's container state plus a bounded tail of the bridge and task
# containers' logs. Each line is first redacted (`_worker_log_redact`, best
# effort) and then passed through the display sanitizer used for other
# operator output (unprintable bytes escaped, long lines cut).
worker_failure_log() {  # <tenant> <lane> [lines=40]
  local name="$1" lane="$2" lines="${3:-40}"
  case "$lane" in
    pebble|opencode|opencode2|kimi|lunardepth) ;;
    *) die "worker-failure-log supports pebble, opencode, opencode2, kimi or lunardepth (got '$lane')" ;;
  esac
  [[ "$lines" =~ ^[1-9][0-9]*$ ]] || die "lines must be a positive integer (got '$lines')"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_container_runtime

  local container task_container state pair
  container="lunarwing-${lane}-${name}"
  task_container="$(worker_task_container_name "$lane" "$name")"

  say "=== $lane worker for $name ==="
  # WI#1293: a read that could not confirm the selection must never print
  # "enabled: false" — that reads as an explicit operator choice.
  local selection_rc=0 selection_label
  tenant_worker_enabled "$name" "$lane" || selection_rc=$?
  case "$selection_rc" in
    0) selection_label="true" ;;
    1) selection_label="false" ;;
    *) selection_label="unknown (registry read could not confirm the selection)" ;;
  esac
  say "enabled: $selection_label"
  # WI#1288: report both halves of a split lane. A running bridge proves
  # nothing about the published WSS port (the split launcher execs the bridge
  # only after the task runner socket appears), so the task container's own
  # state is the evidence that tells "never started" from "started, then
  # died" — the distinction the #994 late-bind hypothesis turns on.
  for pair in "bridge:$container" "task:$task_container"; do
    local role="${pair%%:*}" target_name="${pair#*:}"
    state="$(_ctr_inspect "$name" -f '{{.State.Running}} {{.State.Status}} {{.Image}}' "$target_name" 2>/dev/null || true)"
    if [[ -z "$state" ]]; then
      say "$role container: absent ($target_name)"
      continue
    fi
    # Short image id: the full digest is 64 hex chars and drowns the line.
    local running status image
    read -r running status image <<<"$state"
    say "$role container: $target_name running=$running status=$status image=${image:0:12}"
  done

  local target log_rc
  for target in "$container" "$task_container"; do
    # WI#1142: this loop decides whether there is a log to read; it must not be
    # able to end the process on a tenant whose account is gone.
    _ctr_inspect_probe "$name" "$target" || continue
    say "--- last $lines log lines: $target ---"
    # WI#1294: a `||` operand makes the pipeline's status the last command's, so
    # `set -euo pipefail` can never end the report on a half-read log.
    log_rc=0
    _ctr "$name" logs --tail "$lines" "$target" 2>&1 \
      | _worker_log_display '  ' || log_rc=$?
    (( log_rc == 0 )) \
      || say "  (the log of $target could not be read or redacted completely)"
  done

  # WI#1288: the babysitter/Quadlet start evidence the item asks for lives in
  # the init system, not in a container log. A Quadlet lane whose unit never
  # started (or whose start was refused) leaves nothing for `podman logs` to
  # show, so without this the operator has no host-side record of the boot at
  # all. Both init shapes are reported through their own abstractions.
  _worker_init_failure_evidence "$name" "$lane" "$container" "$task_container" "$lines"

  say "Redaction is best effort: read this output before pasting it anywhere public."
  return 0
}

# WI#1288: print one init-system unit's state plus a bounded, redacted journal
# tail for a worker lane. Read-only; never starts, stops or restarts a unit.
# The caller names both the bridge and the task unit, because a split lane can
# fail on either half. A manager that cannot be reached is said, never assumed
# healthy and never probed on the system bus.
_worker_unit_failure_evidence() {  # <tenant> <unit> <lines>
  local name="$1" unit="$2" lines="$3" active props line
  if _user_manager_usable "$name"; then
    active="$(_systemctl_user "$name" is-active "$unit" 2>/dev/null || true)"
    [[ -n "$active" ]] || active="unknown"
    say "  unit $unit: active=$active"
    # Keep property names so each value has a label.
    props="$(_systemctl_user "$name" show "$unit" \
      -p Result -p ExecMainStatus -p NRestarts -p ActiveEnterTimestamp 2>/dev/null || true)"
    while IFS= read -r line; do
      [[ -n "$line" ]] || continue
      printf '    %s\n' "$(sanitize_display_value "$line" 300)"
    done <<<"$props"
  else
    say "  (the user manager of '$name' is not reachable; $unit state unknown)"
  fi
  # The tenant's persistent journal may outlive the user manager.
  say "  --- last $lines journal lines: $unit ---"
  # WI#1294: the reader's nonzero return must reach `say`, and only then. As an
  # `if` condition it is exempt from `set -e`, so an early abort inside the
  # reader cannot end the report before this notice, the second unit and the
  # trailing redaction advisory have printed.
  if ! _worker_journal_tail "$name" "$unit" "$lines"; then
    say "  (the journal of $unit could not be read or redacted completely)"
  fi
}

# WI#1288: read one systemd user unit's journal as the tenant, bounded in
# time and line count, and redact it exactly like a container log. `journalctl
# --user` has no `systemctl` equivalent, so the tenant account and its
# XDG_RUNTIME_DIR are resolved here; an unresolvable account is reported
# rather than silently falling back to root's journal.
#
# WI#1294: the pipeline is captured, not allowed to end the function. Under
# `set -euo pipefail` a `journalctl` that prints the records it managed to read
# and then exits nonzero — a partially-readable journal, or one killed by the
# 10s bound — used to abort this reader (and, before the caller became
# errexit-safe, the whole report) before its own failure notice could print.
# The tail is still printed and still redacted; the nonzero status is what
# tells the caller the read was incomplete.
_worker_journal_tail() {  # <tenant> <unit> <lines>
  local name="$1" unit="$2" lines="$3" uid
  uid="$(id -u "$name" 2>/dev/null || true)"
  [[ -n "$uid" ]] || { say "  (cannot resolve the uid of '$name'; journal not read)"; return 1; }
  local -a drop=(sudo -n -u "$name")
  [[ "$(id -un)" != "$name" ]] || drop=()
  local rc=0
  timeout -k 2 10 "${drop[@]}" \
    env XDG_RUNTIME_DIR="/run/user/$uid" \
    journalctl --user -u "$unit" --no-pager -n "$lines" 2>&1 \
    | _worker_log_display '    ' || rc=$?
  return "$rc"
}

# WI#1288: report the init-system evidence for one lane. systemd reads the two
# Quadlet units' state and journal; OpenRC reads the installed unit and
# babysitter logs, which live in the tenant's own log dir and are therefore
# read as the tenant through the bounded regular-file reader.
_worker_init_failure_evidence() {  # <tenant> <lane> <bridge_container> <task_container> <lines>
  local name="$1" lane="$2" container="$3" task_container="$4" lines="$5"
  ensure_init_system || {
    say "init system could not be detected; skipping unit evidence"
    return 0
  }
  say "--- init-system evidence (${INIT_SYSTEM}) ---"
  # WI#1294: both units are evidence sources, so neither may end the report for
  # the other. Each reader reports its own gaps and returns success, but a
  # reader that still fails must not abort the second unit or the trailing
  # redaction advisory; an `if` condition is exempt from `set -e`.
  case "$INIT_SYSTEM" in
    systemd)
      if ! _worker_unit_failure_evidence "$name" "${container}.service" "$lines"; then
        say "  (the evidence of ${container}.service could not be read completely)"
      fi
      if ! _worker_unit_failure_evidence "$name" "${task_container}.service" "$lines"; then
        say "  (the evidence of ${task_container}.service could not be read completely)"
      fi
      ;;
    openrc)
      if ! _worker_openrc_failure_evidence "$name" "$lane" "$container" "$task_container" "$lines"; then
        say "  (the OpenRC unit evidence could not be read completely)"
      fi
      ;;
    *)
      say "  (no unit evidence reader for init system '$INIT_SYSTEM')"
      ;;
  esac
  return 0
}

# WI#1288: OpenRC half of the unit evidence. The babysitter unit writes to
# <tenant>/lunarwing/logs/<lane>-babysitter.{log,err}; the container units
# themselves have no separate log file, so their state is read from the
# installed init script's presence. The log lives in the tenant's own
# directory, so it is read as the tenant into a root-private staged copy
# (WI#390) and only that copy is filtered and printed — a symlink or a FIFO
# reads as unreadable and is reported, never printed and never silently empty.
_worker_openrc_failure_evidence() {  # <tenant> <lane> <bridge_container> <task_container> <lines>
  local name="$1" lane="$2" container="$3" task_container="$4" lines="$5"
  local initd="${OPENRC_INITD_DIR:-/etc/init.d}" unit log_dir base staged
  local max_bytes=1048576 bytes tail_rc
  for unit in "$container" "$task_container" "${container}-sup" "${task_container}-sup"; do
    if [[ -f "$initd/$unit" ]]; then
      say "  unit $unit: installed ($initd/$unit)"
    else
      say "  unit $unit: absent ($initd/$unit)"
    fi
  done
  log_dir="$(tenant_log_dir "$name")"
  staged="$(mktemp)" || return 0
  for base in "${lane}-babysitter.log" "${lane}-babysitter.err"; do
    # A bounded read can succeed with only a prefix. Probe one byte past
    # the limit before presenting any lines as the end of this log.
    if ! tenant_read_regular_file_bounded "$name" "$log_dir/$base" "$((max_bytes + 1))" 5 >"$staged" 2>/dev/null ||
       ! bytes="$(stat -c %s -- "$staged")"; then
      say "  (no readable $base in $log_dir)"
      continue
    fi
    if (( bytes > max_bytes )); then
      say "  ($base exceeds 1 MiB; tail unavailable)"
      continue
    fi
    say "  --- last $lines lines: $log_dir/$base ---"
    # WI#1294: captured, not allowed to end the loop. A display stage that
    # fails mid-stream (sed refusing a hostile or oversized line) used to
    # abort under `set -euo pipefail` before this notice could print and
    # before the second log file was read at all.
    tail_rc=0
    tail -n "$lines" "$staged" \
      | _worker_log_display '    ' || tail_rc=$?
    (( tail_rc == 0 )) \
      || say "  ($base could not be read or redacted completely)"
  done
  rm -f -- "$staged"
  return 0
}

# WI#882: the readiness pass `_start_tenant_workers` runs after every lane. A
# lane whose container is `.State.Running` can still never have bound its WSS
# port, and before this pass every start and upgrade reported green whatever
# the port did; the only host-side listener audit was the WI#357 exposure
# scan. Probe each enabled lane's published loopback port once
# (`_worker_port_answers`: the connection must be accepted and kept open) and
# report the dead ones, so a green start no longer hides a worker that does
# not answer.
#
# The wait is capped by the lane's own start age: `LUNARWING_MT_WORKER_READY_WAIT_SECS`
# overrides the budget, an explicit 0 turns the poll back into a single probe.
# The default is the lanes' own start budget, not 0 (WI#994 ask #2): every
# worker bridge Quadlet carries `TimeoutStartSec=120` and a split launcher
# waits up to 120s for the task-runner socket before the bridge is exec'd, so
# a probe that fires immediately after `systemctl start` can report a lane
# that is still starting as "not listening". The probe cannot distinguish a
# lane that binds late from one that never binds (the same statement the
# daemon's boot probe comment makes); it only has to avoid asserting a fault
# inside the start budget.
#
# WI#994 review ASD-1: the window only covers the part of that budget the lane
# has left. A bridge container that has already been up longer than the budget
# cannot still be starting, so it is reported on the first probe; waiting on it
# would only hold the tenant lifecycle lock (and every harness that stubs a
# dead port) for two minutes per start. A healthy lane also answers on the
# first dial. A lane whose start time cannot be read (docker's inspect template
# has no `.State.StartedAt.Unix`, or the container is absent) is treated as not
# fresh: one probe, then the report. Report-only: a dead lane degrades the
# start, it never aborts the other lanes.
WORKER_READY_WAIT_DEFAULT=120

_worker_ready_wait_secs() {
  local secs="${LUNARWING_MT_WORKER_READY_WAIT_SECS:-$WORKER_READY_WAIT_DEFAULT}"
  [[ "$secs" =~ ^[0-9]+$ ]] || secs=$WORKER_READY_WAIT_DEFAULT
  printf '%s' "$secs"
}

# WI#994 review ASD-1: seconds since the lane's bridge container started, or
# nothing when that cannot be read. Only podman exposes `.State.StartedAt` as a
# time with a `Unix` method; anything else degrades to a single probe rather
# than spending the full window on an undateable container.
_worker_lane_start_age_secs() {  # <tenant> <container>
  local name="$1" container="$2" started now age
  started="$(_ctr_inspect "$name" -f '{{.State.StartedAt.Unix}}' "$container" 2>/dev/null)" || return 1
  started="${started%%$'\n'*}"
  [[ "$started" =~ ^[0-9]+$ ]] || return 1
  printf -v now '%(%s)T' -1
  age=$((now - started))
  (( age >= 0 )) || age=0
  printf '%s' "$age"
}

# WI#882: one enabled lane's readiness verdict, as `"<lane> <port> <state>"`.
# A lane with no allocated WSS slot reports `no-port` without dialing.
_worker_lane_readiness() {  # <tenant> <lane> <wss slot>
  local name="$1" lane="$2" slot="$3" port
  port="$(ports_get "$name" "$slot" 2>/dev/null || true)"
  if [[ -z "$port" ]]; then
    printf '%s - no-port\n' "$lane"
    return 0
  fi
  printf '%s %s %s\n' "$lane" "$port" \
    "$(_worker_port_answers "$port" && echo listening || echo dead)"
}

# WI#882: returns non-zero if an enabled lane has no WSS port allocated or
# its port does not answer. Never stops or restarts a lane itself.
check_tenant_worker_readiness() {  # <tenant>
  local name="$1" wait_secs lane port verdict age remaining selection_error
  local -a pending=() reported=()
  local -A lane_deadline=() ready_workers=()
  wait_secs="$(_worker_ready_wait_secs)"

  if ! tenant_worker_selection "$name" ready_workers selection_error "${INIT_SYSTEM:-}"; then
    warn_err "$selection_error; worker readiness is unknown"
    return 1
  fi
  for lane in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    [[ "${ready_workers[$lane]}" == true ]] || continue
    pending+=("$lane")
    # WI#994 review ASD-1: only the remainder of the lane's own start budget.
    # An old or undateable container gets deadline "now": one probe, no wait.
    remaining=$wait_secs
    if age="$(_worker_lane_start_age_secs "$name" "lunarwing-${lane}-${name}")"; then
      remaining=$((wait_secs - age))
    else
      # WI#994 review ASD-1: an unreadable start time cannot prove the lane is
      # still inside its budget, so it gets one probe, never the full window.
      remaining=0
    fi
    (( remaining > 0 )) || remaining=0
    lane_deadline["$lane"]=$((SECONDS + remaining))
  done
  [[ "${#pending[@]}" -ne 0 ]] || return 0

  while :; do
    local -a still=()
    for lane in "${pending[@]}"; do
      verdict="$(_worker_lane_readiness "$name" "$lane" "${lane}_wss")"
      if [[ "$verdict" == *" listening" ]]; then
        continue
      fi
      # WI#994 review ASD-3: a missing registry slot cannot appear by waiting.
      if [[ "$verdict" == *" no-port" ]] || (( SECONDS >= lane_deadline["$lane"] )); then
        reported+=("$lane")
      else
        still+=("$lane")
      fi
    done
    pending=("${still[@]}")
    [[ "${#pending[@]}" -eq 0 ]] && break
    sleep 1
  done

  for lane in "${reported[@]}"; do
    port="$(ports_get "$name" "${lane}_wss" 2>/dev/null || true)"
    if [[ -z "$port" ]]; then
      say "WARNING: $lane worker for $name has no WSS port allocated (${lane}_wss in the ports registry)." >&2
    else
      say "WARNING: $lane worker for $name is not listening on 127.0.0.1:$port. Inspect: $0 worker-failure-log $name $lane" >&2
    fi
  done
  [[ "${#reported[@]}" -eq 0 ]]
}

# WI#882: the daemon dials whatever `[[sandbox.external_workers]]` blocks its
# config carries, so a lane enabled in the ports registry but absent from the
# config is unreachable no matter how healthy its container looks (and the
# reverse leaves the daemon dialing a worker the operator thinks is off). This
# is a read-only, registry-vs-config consistency report: it never edits either.
# A missing or unreadable config is reported, never assumed consistent.
#
# The config sits in the tenant's own state directory, so root never opens the
# path itself (WI#390, the same rule as `set_external_worker_tool_allowlist`):
# the file is read under the tenant account into a root-private copy, bounded
# in time and size, and only that copy is searched. A link, a named pipe or
# anything else that is not a regular file reads as unreadable. Only the five
# known lane names are compared; nothing from the file is printed.
worker_config_consistency() {  # <tenant>
  local name="$1" config_path configured="" lane selection_rc status=0 staged readable=false
  config_path="$(tenant_state_dir "$name")/config.toml"
  staged="$(mktemp)" || return 0
  if tenant_read_regular_file_bounded "$name" "$config_path" >"$staged" 2>/dev/null; then
    readable=true
    configured="$(LC_ALL=C grep -aoE '^name = "[^"]+"' "$staged" | cut -d'"' -f2 | sort -u | tr '\n' ' ' || true)"
  fi
  rm -f -- "$staged"
  if [[ "$readable" != true ]]; then
    say "Worker config: $config_path is missing, is not a regular file, or is unreadable as tenant '$name' — cannot confirm the daemon's effective lanes"
    return 0
  fi
  if [[ -z "$configured" ]]; then
    say "Worker config: no external workers in $config_path — cannot confirm the daemon's effective lanes"
    return 0
  fi

  for lane in pebble opencode opencode2 kimi lunardepth; do
    selection_rc=0
    tenant_worker_enabled "$name" "$lane" || selection_rc=$?
    if (( selection_rc == 0 )); then
      if [[ " $configured " == *" $lane "* ]]; then
        say "Worker config: $lane enabled in registry and configured for the daemon"
      else
        say "Worker config: $lane enabled in registry but MISSING from $config_path — the daemon cannot dispatch to it"
        status=1
      fi
    elif (( selection_rc != 1 )); then
      say "Worker config: cannot confirm $lane selection in the ports registry"
      status=1
    elif [[ " $configured " == *" $lane "* ]]; then
      say "Worker config: $lane disabled in registry but still configured in $config_path — the daemon will dial a lane the operator disabled"
      status=1
    fi
  done
  return "$status"
}

worker_task_health_command() {
  case "$1" in
    kimi) printf '/usr/local/bin/node /app/scripts/task_runner.js --healthcheck %s\n' \
      /run/lunarwing-shared/runner/task-runner.sock ;;
    opencode|opencode2) printf '/usr/local/bin/bun --cwd /app /app/scripts/task_runner.ts --healthcheck %s\n' \
      /run/lunarwing-shared/runner/task-runner.sock ;;
    pebble) printf '/usr/local/bin/pebble4lunarwing task-runner-ping /run/lunarwing-shared/runner/task-runner.sock\n' ;;
    lunardepth) printf '/usr/local/bin/node /app/scripts/lunardepth_task_runner.js --healthcheck %s\n' \
      /run/lunarwing-shared/runner/task-runner.sock ;;
    *) die "unsupported external worker '$1'" ;;
  esac
}

worker_bridge_uid() {
  case "$1" in
    opencode) printf '%s\n' "$OPENCODE_BRIDGE_UID" ;;
    kimi) printf '%s\n' "$KIMI_BRIDGE_UID" ;;
    opencode2) printf '%s\n' "$OPENCODE2_BRIDGE_UID" ;;
    pebble) printf '%s\n' "$PEBBLE_BRIDGE_UID" ;;
    lunardepth) printf '%s\n' "$LUNARDEPTH_BRIDGE_UID" ;;
    *) die "unsupported external worker '$1'" ;;
  esac
}

worker_task_uid() {
  case "$1" in
    opencode) printf '%s\n' "$OPENCODE_CONTAINER_UID" ;;
    kimi) printf '%s\n' "$KIMI_CONTAINER_UID" ;;
    opencode2) printf '%s\n' "$OPENCODE2_CONTAINER_UID" ;;
    pebble) printf '%s\n' "$PEBBLE_CONTAINER_UID" ;;
    lunardepth) printf '%s\n' "$LUNARDEPTH_CONTAINER_UID" ;;
    *) die "unsupported external worker '$1'" ;;
  esac
}

write_worker_task_runtime_env() {
  local name="$1" source="$2" target="$3" staged env_snapshot=""
  _snapshot_tenant_env "$name" "$source" env_snapshot
  staged="$(mktemp)" || { rm -f -- "$env_snapshot"; return 1; }
  if ! awk '!/^AGENT_AUTH_TOKEN(_FILE)?=/' "$env_snapshot" >"$staged" \
    || ! write_tenant_file_atomic "$name" "$target" 600 owned-parent <"$staged"; then
    rm -f -- "$staged" "$env_snapshot"
    return 1
  fi
  rm -f -- "$staged" "$env_snapshot"
  printf '%s\n' "$target"
}

# WI#1361: a configured override that cannot be read or hashed is NOT "no
# override configured". The two mean opposite things for the launch contract
# (recreate vs keep serving), so they must never collapse into the same empty
# result. Say so on stderr and contribute a sentinel component instead, so a
# contract built from an unreadable override can never be identical to the
# no-override contract. `_store_container_hash` refuses to persist such a
# contract, so a second failed read cannot match the first one either.
_worker_override_env_unreadable() {  # <tenant> <worker> <override env path>
  say "WARNING: could not read the $2 override environment $3 as tenant '$1'; the launch contract carries override-env=unreadable and the worker containers will be recreated instead of reusing a possibly stale environment" >&2
  printf 'override-env=unreadable'
}

# Hash the optional override for the task and bridge launch contracts (#1321 F1).
# Read as the tenant (WI#390).
#
# WI#1361: every failure path used to `exit 0` with an empty result, so a
# transient tenant-side read failure (sudo hiccup, tenant_cat error, permission
# race) silently produced NO digest and the contract became identical to a
# no-override start — the container was then reused and an override-only edit
# (configure-pebble --model) kept serving the OLD env with no error and no
# contract diff. An absent file stays quiet and contributes nothing; a
# configured but unreadable one is reported and contributes the sentinel.
# Staging the task environment still requires a readable snapshot of any
# configured override.
# Usage: _worker_override_env_digest <tenant> <worker>
_worker_override_env_digest() {
  local name="$1" worker="$2" override_env snapshot digest
  override_env="$(tenant_env_dir "$name")/${worker}.env"
  [[ -f "$override_env" ]] || return 0
  # `_snapshot_tenant_env` dies on a failed tenant-side read, and a die inside a
  # command substitution only ends that substitution. Take the snapshot in a
  # subshell of its own and hand back its path plus status, so a failed read is
  # a distinguishable outcome here instead of an empty string.
  snapshot=""
  if ! snapshot="$(
        env_snapshot=""
        _snapshot_tenant_env "$name" "$override_env" env_snapshot 2>/dev/null || exit 3
        printf '%s' "$env_snapshot"
      )" || [[ -z "$snapshot" ]]; then
    _worker_override_env_unreadable "$name" "$worker" "$override_env"
    return 0
  fi
  digest="$(sha256sum "$snapshot" 2>/dev/null | cut -d' ' -f1 || true)"
  rm -f -- "$snapshot"
  if [[ -z "$digest" ]]; then
    _worker_override_env_unreadable "$name" "$worker" "$override_env"
    return 0
  fi
  printf 'override-env=%s' "$digest"
}

prepare_worker_task_study_mounts() {
  local name="$1" worker="$2"
  [[ "$worker" == "opencode" || "$worker" == "opencode2" ]] || return 0
  local home state allow_write
  home="$(tenant_study_notes_home "$name")"
  if [[ -n "$home" ]]; then
    validate_study_notes_home "$home"
    if ! study_notes_sync_home_trusted "$home"; then
      say "WARNING: tenant '$name' Study Notes home is not trusted for the task mount; starting without Study Notes"
      home=""
    fi
  fi
  [[ -n "$home" ]] || return 0
  state="$(tenant_study_notes_state_home "$name")"
  allow_write="$(tenant_study_notes_allow_write "$name")"
  if study_notes_write_enabled "$allow_write"; then
    [[ -n "$state" ]] || die "Study Notes write mode requires LW2STUDYMCP_STATE_HOME"
  fi
  [[ -z "$state" ]] || validate_study_notes_state_home "$state"
  TASK_MOUNTS+=(
    -v "${home}:${STUDY_NOTES_CONTAINER_HOME}:ro,z"
    -e "LW2STUDYMCP_HOME=${STUDY_NOTES_CONTAINER_HOME}"
  )
  if [[ -n "$state" ]]; then
    TASK_MOUNTS+=(
      -v "${state}:${STUDY_NOTES_CONTAINER_STATE_HOME}:ro,z"
      -e "LW2STUDYMCP_STATE_HOME=${STUDY_NOTES_CONTAINER_STATE_HOME}"
    )
  fi
}

prepare_worker_task_launch() {
  local name="$1" worker="$2" env_dir source env_snapshot="" value model base_url
  local runtime_env override_env task_env ssh_agent_dir
  env_dir="$(tenant_env_dir "$name")"
  source="$env_dir/lunarwing.env"
  TASK_WORKSPACE_DIR="$(prepare_worker_workspace "$name" "$worker")" \
    || die "unsafe $worker workspace for tenant '$name'"
  TASK_WORKSPACE_ARGS=()
  if [[ "$MT_ROOTLESS" != "true" ]]; then
    local workspace_identity
    workspace_identity="$(stat -c '%d:%i' -- "$TASK_WORKSPACE_DIR")" || return 1
    TASK_WORKSPACE_ARGS=(-e LUNARWING_ROOTFUL_WORKSPACE=1 -e "LUNARWING_WORKSPACE_ID=$workspace_identity")
  fi
  TASK_USERNS_ARGS=()
  if [[ "$CONTAINER_RT" == "podman" && "$MT_ROOTLESS" == "true" ]]; then
    case "$worker" in
      opencode) TASK_USERNS_ARGS=(--userns "$OPENCODE_USERNS") ;;
      kimi) TASK_USERNS_ARGS=(--userns "$KIMI_USERNS") ;;
      opencode2) TASK_USERNS_ARGS=(--userns "$OPENCODE2_USERNS") ;;
      pebble) TASK_USERNS_ARGS=(--userns "$PEBBLE_USERNS") ;;
      lunardepth) TASK_USERNS_ARGS=(--userns "$LUNARDEPTH_USERNS") ;;
    esac
  fi
  TASK_RESTART_ARG=()
  [[ "$MT_ROOTLESS" == "true" ]] || TASK_RESTART_ARG=(--restart unless-stopped)
  TASK_ENV_FLAGS=()
  TASK_MOUNTS=()
  WORKER_TASK_LAUNCH_CONTRACT=""

  if [[ "$worker" == "lunardepth" ]]; then
    task_env="$env_dir/lunardepth-task.env"
    [[ -f "$task_env" ]] || die "LunarDepth task env is missing; run configure-lunardepth $name first"
    TASK_ENV_FLAGS=(--env-file "$task_env")
    [[ -n "${LUNARDEPTH_OVERLAY_FILE:-}" && -f "$LUNARDEPTH_OVERLAY_FILE" ]] \
      || die "LunarDepth effective overlay is missing; run configure-lunardepth $name first"
    local overlay_hash
    overlay_hash="$(sha256sum "$LUNARDEPTH_OVERLAY_FILE" | cut -d' ' -f1)"
    TASK_MOUNTS+=(
      -v "$LUNARDEPTH_OVERLAY_FILE:/run/lunardepth-config/lunarwing-lane.patch.yml:ro,z"
      -e "LUNARDEPTH_EFFECTIVE_OVERLAY_SHA256=$overlay_hash"
    )
    WORKER_TASK_LAUNCH_CONTRACT="overlay=$overlay_hash;task-env=$(sha256sum "$task_env" | cut -d' ' -f1);lunardepth-split-v1"
  elif [[ "$worker" == "kimi" ]]; then
    runtime_env="$(write_kimi_runtime_env "$name")" || return 1
    task_env="$(write_worker_task_runtime_env "$name" "$runtime_env" "$env_dir/kimi-task-runtime.env")" || return 1
    TASK_ENV_FLAGS=(--env-file "$task_env")
  elif [[ -f "$source" ]]; then
    _snapshot_tenant_env "$name" "$source" env_snapshot
    value="$(_read_env_value "$env_snapshot" LLM_API_KEY)"
    [[ -n "$value" ]] && TASK_ENV_FLAGS+=(-e "TENSORZERO_API_KEY=$value")
    case "$worker" in
      opencode|opencode2)
        model="$(_read_env_value "$env_snapshot" "${worker^^}_MODEL")"
        base_url="$(_read_env_value "$env_snapshot" "${worker^^}_BASE_URL")"
        [[ -n "$model" ]] && TASK_ENV_FLAGS+=(-e "${worker^^}_MODEL=$model")
        [[ -n "$base_url" ]] && TASK_ENV_FLAGS+=(-e "${worker^^}_BASE_URL=$base_url")
        ;;
    esac
    rm -f -- "$env_snapshot"
  fi
  override_env="$env_dir/${worker}.env"
  if [[ -f "$override_env" ]]; then
    task_env="$(write_worker_task_runtime_env "$name" "$override_env" "$env_dir/${worker}-task-overrides.env")" || return 1
    TASK_ENV_FLAGS+=(--env-file "$task_env")
  fi

  # WI#1097: the socket matrix is derived from the single allow-list helper
  # worker_receives_ssh_agent (in 05-tenant-build.sh), not a per-site deny-list.
  # Only opencode/opencode2/pebble receive the agent; kimi and lunardepth stay
  # excluded, and an unlisted lane fails safe (no socket). Every lane that
  # passes this helper also runs worker_ssh_client_smoke at build time, so the
  # socket set and the ssh-client set cannot drift apart.
  if worker_receives_ssh_agent "$worker"; then
    ssh_agent_dir="$(tenant_run_dir "$name")/ssh-agent"
    TASK_MOUNTS+=(-v "${ssh_agent_dir}:/tmp/ssh-agent:ro,z" -e SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock)
  fi
  prepare_worker_task_study_mounts "$name" "$worker"
}

start_worker_task_container() {
  local name="$1" worker="$2" image="$3" workspace_dir="$4"
  local userns_name="$5" env_name="$6" mounts_name="$7" restart_name="$8"
  # shellcheck disable=SC2178
  local -n userns_ref="$userns_name" env_ref="$env_name" mounts_ref="$mounts_name" restart_ref="$restart_name"
  local task_container ipc_volume task_uid task_gid launch_contract env_file_for_hash health_command
  local -a health_args=()
  task_container="$(worker_task_container_name "$worker" "$name")"
  ipc_volume="$(worker_ipc_volume_name "$worker" "$name")"
  task_uid="$(worker_task_uid "$worker")"
  task_gid="$task_uid"
  health_command="$(worker_task_health_command "$worker" "$name")" || return 1
  _ensure_container_health_interval || return 1
  health_args=(--health-cmd "$health_command" --health-interval "${CONTAINER_HEALTH_INTERVAL_SEC}s" --health-timeout 3s --health-retries 3)
  if _openrc_podman_uses_init_health; then
    health_args=(--no-healthcheck)
  fi
  local base_launch_contract="non-root-split-v2-runner-ping"
  [[ -z "${WORKER_TASK_LAUNCH_CONTRACT:-}" ]] || base_launch_contract="$WORKER_TASK_LAUNCH_CONTRACT"
  launch_contract="$(_worker_launch_contract "$name" "$image" "$base_launch_contract")"
  env_file_for_hash="$(tenant_env_dir "$name")/lunarwing.env"
  [[ "$worker" != "lunardepth" ]] || env_file_for_hash="$(tenant_env_dir "$name")/lunardepth-task.env"
  worker_egress_reconcile_container "$name" "$task_container"

  if _ctr_inspect "$name" "$task_container" &>/dev/null; then
    if _container_config_changed "$name" "$task_container" "$env_file_for_hash" "$launch_contract"; then
      say "config changed for $task_container; force-recreating"
      _ctr "$name" stop "$task_container" >/dev/null 2>&1 || true
      _ctr "$name" rm -f "$task_container" >/dev/null 2>&1 || true
    elif _ctr_inspect "$name" -f '{{.State.Running}}' "$task_container" 2>/dev/null | grep -q true; then
      worker_egress_verify_after_start "$name" "$task_container"
      _store_container_hash "$name" "$task_container" "$env_file_for_hash" "$launch_contract"
      return 0
    else
      _ctr "$name" start "$task_container" >/dev/null
      worker_egress_verify_after_start "$name" "$task_container"
      _store_container_hash "$name" "$task_container" "$env_file_for_hash" "$launch_contract"
      return 0
    fi
  fi

  local -a mode_args=(--mode websocket)
  [[ "$worker" != "pebble" ]] || mode_args=()
  local -a role_env=(-e LUNARWING_CONTAINER_ROLE=split-task -e WORKSPACE_ROOT=/workspace)
  [[ "$worker" == "lunardepth" ]] || role_env+=(-e LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy)
  say "creating $worker task container $task_container"
  _ctr "$name" run -d \
    --name "$task_container" \
    "${health_args[@]}" \
    "${userns_ref[@]}" \
    --user "${task_uid}:${task_gid}" \
    --security-opt no-new-privileges \
    --cap-drop ALL \
    "${role_env[@]}" \
    "${env_ref[@]}" \
    "${mounts_ref[@]}" \
    "${TASK_WORKSPACE_ARGS[@]}" \
    -v "$workspace_dir:/workspace:z" \
    -v "$ipc_volume:/run/lunarwing-shared:z" \
    "${restart_ref[@]}" \
    "${WORKER_EGRESS_LAUNCH_ARGS[@]}" \
    --label "lunarwing.egress=$(worker_egress_network_name "$name")" \
    --label "lunarwing.worker-role=task" \
    "$image" "${mode_args[@]}" >/dev/null
  worker_egress_verify_after_start "$name" "$task_container"
  _store_container_hash "$name" "$task_container" "$env_file_for_hash" "$launch_contract"
}

stop_worker_task_container() {
  local name="$1" worker="$2" grace="${3:-30}" task_container load_state managed=false manager_ok=true
  task_container="$(worker_task_container_name "$worker" "$name")"
  ensure_init_system
  # WI#758 (AFK-1): a dead tenant user manager owns no running unit, and its
  # bus cannot answer LoadState — but only the *unit* half depends on that.
  # A container the manager did not start (MT_ROOTLESS=false: Docker or
  # rootful podman, `--restart unless-stopped`) outlives it and must still be
  # stopped. Skip the Quadlet stop alone; the runtime stop below decides.
  if [[ "$INIT_SYSTEM" == "systemd" ]] && ! _user_manager_usable "$name"; then
    manager_ok=false
  fi
  if [[ "$INIT_SYSTEM" == "openrc" && -f "$OPENRC_INITD_DIR/${task_container}" ]]; then
    _openrc_stop_worker_nondestructive "$task_container"
  elif [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" && "$manager_ok" == "true" ]] \
      && podman_supports_quadlet; then
    load_state="$(_systemctl_user "$name" show --value -p LoadState "${task_container}.service" 2>/dev/null)" \
      || return 1
    if [[ "$load_state" != not-found ]]; then
      managed=true
      _systemctl_user "$name" stop --no-block "${task_container}.service" >/dev/null 2>&1 || return 1
    fi
  fi
  if _ctr_inspect "$name" "$task_container" &>/dev/null; then
    _ctr "$name" stop --time "$grace" "$task_container" >/dev/null 2>&1 || return 1
  fi
  if [[ "$managed" == true ]]; then
    _systemctl_user "$name" stop "${task_container}.service" >/dev/null 2>&1 || return 1
  fi
  say "$worker task container stopped ($task_container)"
}

# Render a dedicated OpenRC unit for a tenant's supported external worker,
# modeled on the lunarwing-pg-<t> unit. Health-aware status() checks the worker's
# /health endpoint (curl is present in both worker images) so the host self-heal
# pipeline — which auto-discovers /etc/init.d/lunarwing-* units — can detect and
# remediate a crashed OR hung worker, and so it survives reboot. OpenRC only.
render_worker_openrc_unit() {
  local name="$1" worker="$2" health_port="${3:-8443}" role="${4:-bridge}"
  ensure_container_runtime
  local runtime_bin="" container="lunarwing-${worker}-${name}" uid home after=""
  [[ "$role" != "task" ]] || container="$(worker_task_container_name "$worker" "$name")"
  [[ "$role" != "bridge" ]] || after="lunarwing-${worker}-task-${name}"
  [[ -n "${CONTAINER_RT:-}" ]] && runtime_bin="$(command -v "$CONTAINER_RT" 2>/dev/null || true)"
  uid="$(id -u "$name" 2>/dev/null || echo "")"
  home="$(tenant_home "$name")"
  # WI#424 control 1: the boot path (OpenRC starts this unit directly) must
  # reload the egress filter before the container starts. The ruleset lives in
  # root-owned state and the netns is recreated across reboots, so a rule set
  # loaded once at provision time would not be there.
  local egress_ruleset egress_guard egress_chain initd health_command=""
  if [[ "$role" == "task" ]]; then
    health_command="$(worker_task_health_command "$worker" "$name")" || return 1
  fi
  egress_ruleset="$(worker_egress_ruleset_path "$name")"
  egress_guard="$WORKER_EGRESS_GUARD"
  egress_chain="$(worker_egress_chain "$name")"
  initd="${OPENRC_INITD_DIR:-/etc/init.d}"

  cat >"${initd}/${container}" <<INITEOF
#!/sbin/openrc-run

description="LunarWing ${worker} ${role} container ($name)"

: "\${wk_runtime:=$runtime_bin}"
: "\${wk_container:=$container}"
: "\${wk_role:=$role}"
: "\${wk_rootless:=$MT_ROOTLESS}"
: "\${wk_user:=$name}"
: "\${wk_home:=$home}"
: "\${wk_uid:=$uid}"
: "\${wk_health_port:=$health_port}"
: "\${wk_wait:=60}"
: "\${wk_egress_ruleset:=$egress_ruleset}"
: "\${wk_egress_guard:=$egress_guard}"
: "\${wk_egress_chain:=$egress_chain}"

depend() {
    need net localmount
    after firewall lunarwing-${name} ${after}
}

# Run the container runtime as the owning user (rootless) or root (rootful).
_wk() {
    if [ "\${wk_rootless}" = "true" ]; then
        sudo -u "\${wk_user}" env HOME="\${wk_home}" XDG_RUNTIME_DIR="/run/user/\${wk_uid}" "\${wk_runtime}" "\$@"
    else
        "\${wk_runtime}" "\$@"
    fi
}

# Healthy = container running and its role-specific liveness check passing.
_wk_healthy() {
    [ "\$(_wk container inspect -f '{{.State.Running}}' "\${wk_container}" 2>/dev/null)" = "true" ] || return 1
    if [ "\${wk_role}" = "task" ]; then
        _wk exec "\${wk_container}" ${health_command}
    else
        _wk exec "\${wk_container}" curl -sf -o /dev/null --max-time 3 "http://127.0.0.1:\${wk_health_port}/health" 2>/dev/null
    fi
}

start() {
    [ -n "\${wk_runtime}" ] && [ -x "\${wk_runtime}" ] || { ewarn "no container runtime; skipping ${worker} for $name"; return 0; }
    ebegin "Starting ${worker} worker (\${wk_container})"
    if [ "\${wk_rootless}" = "true" ]; then
        checkpath -d -m 0700 -o "\${wk_user}:\${wk_user}" "/run/user/\${wk_uid}"
    fi
    # WI#424 control 1: fail closed — no verified egress filter, no worker.
    # Same root-owned guard the Quadlet ExecStartPre runs, so the two init
    # paths cannot drift.
    if [ ! -x "\${wk_egress_guard}" ]; then
        eend 1 "worker egress guard missing (\${wk_egress_guard}); run worker-egress-apply as root"
        return 1
    fi
    _egress_mode="rootful"
    [ "\${wk_rootless}" = "true" ] && _egress_mode="rootless"
    # OpenRC runs this as root; pass the tenant so the guard enters that user's
    # rootless netns (a Quadlet ExecStartPre already runs as the tenant).
    "\${wk_egress_guard}" "\${wk_egress_ruleset}" "\${_egress_mode}" "\${wk_egress_chain}" "\${wk_user}" \
        || { eend 1 "worker egress filter failed to load or verify; refusing to start unfiltered"; return 1; }
    _wk start "\${wk_container}" >/dev/null 2>&1 || { eend 1 "container start failed"; return 1; }
    "\${wk_egress_guard}" --verify "\${wk_egress_ruleset}" "\${_egress_mode}" "\${wk_egress_chain}" "\${wk_user}" \
        || { eend 1 "worker egress filter vanished after start; stopping the container"; _wk stop "\${wk_container}" >/dev/null 2>&1 || true; return 1; }
    _w=0
    while ! _wk_healthy; do
        _w=\$((_w + 1))
        [ "\$_w" -lt "\${wk_wait}" ] || { eend 1 "${worker} worker not healthy after \${wk_wait}s"; return 1; }
        sleep 1
    done
    eend 0
}

stop() {
    [ -n "\${wk_runtime}" ] && [ -x "\${wk_runtime}" ] || return 0
    ebegin "Stopping ${worker} worker (\${wk_container})"
    _wk stop --time 30 "\${wk_container}" >/dev/null 2>&1
    eend 0
}

status() {
    # Standard OpenRC started/stopped wording so health-openrc.sh classifies it.
    if _wk_healthy; then
        einfo "\${wk_container}: started"; return 0
    fi
    einfo "\${wk_container}: stopped"; return 3
}
INITEOF
  chmod 0755 "${initd}/${container}"
}

# Promote a (rootless) worker container to a dedicated OpenRC unit so it is
# health-monitored, self-healed, and boot-persistent. No-op unless OpenRC.
_register_worker_unit() {
  local name="$1" worker="$2"
  local container="lunarwing-${worker}-${name}" task_container
  task_container="$(worker_task_container_name "$worker" "$name")"
  worker_egress_verify_after_start "$name" "$container"
  worker_egress_verify_after_start "$name" "$task_container"
  ensure_init_system
  [[ "$INIT_SYSTEM" == "openrc" ]] || return 0
  render_worker_openrc_unit "$name" "$worker" 8443 task
  _openrc_update add "$task_container" default >/dev/null 2>&1 || true
  _openrc_service "$task_container" start >/dev/null 2>&1 || true
  render_worker_openrc_unit "$name" "$worker"
  _openrc_update add "lunarwing-${worker}-${name}" default >/dev/null 2>&1 || true
  _openrc_service "lunarwing-${worker}-${name}" start >/dev/null 2>&1 || true
  say "registered OpenRC units $task_container and lunarwing-${worker}-${name} (health-monitored, boot-persistent)"
  local uid home
  uid="$(id -u "$name" 2>/dev/null || echo "")"
  home="$(tenant_home "$name")"
  _register_babysitter "$name" "$worker" "$task_container" "$uid" "$home"
  _register_babysitter "$name" "$worker" "$container" "$uid" "$home"
}

# Tear down a worker's OpenRC unit (boot-disable + remove the init script).
_deregister_worker_unit() {
  local name="$1" worker="$2" task_container
  task_container="$(worker_task_container_name "$worker" "$name")"
  ensure_init_system
  [[ "$INIT_SYSTEM" == "openrc" ]] || return 0
  if [[ -f "/etc/init.d/lunarwing-${worker}-${name}" ]]; then
    _deregister_babysitter "lunarwing-${worker}-${name}"
    _openrc_service "lunarwing-${worker}-${name}" stop >/dev/null 2>&1 || true
    _openrc_update del "lunarwing-${worker}-${name}" default >/dev/null 2>&1 || true
    rm -f "/etc/init.d/lunarwing-${worker}-${name}" "/etc/conf.d/lunarwing-${worker}-${name}"
  fi
  if [[ -f "/etc/init.d/${task_container}" ]]; then
    _deregister_babysitter "$task_container"
    _openrc_service "$task_container" stop >/dev/null 2>&1 || true
    _openrc_update del "$task_container" default >/dev/null 2>&1 || true
    rm -f "/etc/init.d/${task_container}" "/etc/conf.d/${task_container}"
  fi
}

# ── External-worker config.toml generation ────────────────────────────────────
#
# External workers speak the lunarwing-agent-v1 WebSocket
# protocol and are routed by the agent's `create_job(mode: "<worker>")` tool.
# The daemon discovers them from `[[sandbox.external_workers]]` blocks in
# `config.toml` under the tenant's LUNARWING_BASE_DIR (the state dir). Without
# this block the agent has nothing to route `create_job(mode: "<worker>")` to
# and never logs `External workers configured: <worker>` on startup.
#
# The worker container binds 127.0.0.1:<wss_port> (path /ws/agent) and is
# launched with AGENT_AUTH_TOKEN set to the tenant's WORKER_AUTH_TOKEN, so the
# daemon side must present that same token as the WebSocket bearer — hence
# auth_token mirrors WORKER_AUTH_TOKEN here. This credential is scoped to the
# worker handshake only; it is never accepted by the gateway API, so a leaked
# `podman inspect` value no longer yields the tenant's dashboard surface
# (WI#205).
#
# Idempotent: a tenant entry is written once; re-runs disable unsupported
# OpenCode credential grants and migrate exact legacy 5-minute deadlines. Set
# LUNARWING_MT_MIGRATE_LEGACY_EXTERNAL_WORKER_TIMEOUTS=false to preserve an
# intentional 5-minute value. Other explicit values remain untouched.

# Scoped bearer for the daemon<->external-worker WebSocket handshake (WI#205).
#
# The worker is the WS *server*: it validates an inbound bearer on the upgrade
# and the daemon presents the same value as `auth_token`. Both sides MUST
# derive the value through this helper — a mismatch shows up only as a failed
# handshake ("worker connection refused"), never as a config error.
#
# Falls back to GATEWAY_AUTH_TOKEN for tenants provisioned before
# WORKER_AUTH_TOKEN existed; those converge on the next lifecycle pass, which
# regenerates the env file, rewrites the worker units, and upgrades the
# config.toml entry together.
#
# WI#210: the fallback mints the scoped token on first use instead of leaving
# the gateway bearer in place. `ensure_worker_auth_token` writes
# WORKER_AUTH_TOKEN into the tenant env file (0600, same file the daemon
# reads), so an upgrade-path tenant gets a real scoped credential immediately
# and never exposes the full gateway bearer to `podman inspect` or the
# tenant-readable unit file. The gateway-bearer substitution is kept ONLY as a
# last resort for read-only/unwritable env files, and is always loudly warned.
#
# WI#423: both value reads go through read_tenant_env_value — root never
# resolves the tenant-writable env path itself, so a symlink swap cannot leak
# another tenant's worker (or gateway) bearer into this tenant's quadlet /
# `podman inspect` / config.toml. An unsafe path refuses loudly instead of
# falling back: the fallback read would traverse the same hostile path.
resolve_worker_auth_token() {  # <tenant> <env_path>
  local name="$1" env_path="$2" token fresh
  token="$(read_tenant_env_value "$name" "$env_path" WORKER_AUTH_TOKEN)" \
    || die "could not safely read WORKER_AUTH_TOKEN from $env_path as tenant '$name'"
  if [[ -n "$token" ]]; then
    printf '%s' "$token"
    return 0
  fi

  # Mint and persist the scoped token. Preserve the tenant's ownership when
  # replacing the file: _env_set commits through the tenant-side writer for a
  # tenant-owned env dir (the create_tenant_user shape), so a root-owned 0600
  # replacement — unreadable by the tenant's systemd user services — is never
  # produced.
  if [[ -w "$env_path" ]]; then
    fresh="$(generate_token)"
    if [[ -n "$fresh" ]]; then
      if _env_set "$env_path" WORKER_AUTH_TOKEN "$fresh"; then
        echo "WARNING: WORKER_AUTH_TOKEN was missing in $env_path; generated and persisted a scoped worker credential (WI#210)." >&2
        printf '%s' "$fresh"
        return 0
      fi
    fi
  fi

  # Last resort: fail open ONLY after an explicit, loud warning. Never silent.
  echo "WARNING: could not persist WORKER_AUTH_TOKEN for $env_path; falling back to GATEWAY_AUTH_TOKEN (WI#210 mitigations do NOT apply to this worker until the env file is written)." >&2
  token="$(read_tenant_env_value "$name" "$env_path" GATEWAY_AUTH_TOKEN)" \
    || die "could not safely read GATEWAY_AUTH_TOKEN from $env_path as tenant '$name'"
  # Run-166 LF-7: an empty read here (e.g. an untraversable ancestor that the
  # reader could not distinguish from absence before its ancestor walk) must
  # not become "success with no token" — the callers would start the worker
  # with AGENT_AUTH_TOKEN absent and its loopback bridge would accept
  # unauthenticated peers. An empty credential is a hard failure.
  [[ -n "$token" ]] || die "no worker credential available in $env_path for tenant '$name'"
  printf '%s' "$token"
}

# Rewrite one worker's `auth_token` when it drifts from the scoped credential.
# The writer can pass the credential it already resolved for this tenant.
#
# Return contract mirrors upgrade_external_worker_timeout: 0 upgraded,
# 1 no change needed, 2 failure.
upgrade_external_worker_auth_token() {
  local name="$1" worker="$2" config_path="$3" env_path="$4"
  local awk_status staged_in staged_out new_token="${5:-}"
  # Run-166 LF-2: the resolver's die only exits the $(...) subshell; a plain
  # assignment under suppressed errexit would continue with an empty token and
  # the `[[ -n ]] || return 1` below would misreport the refusal as "no change
  # needed". Report it as the failure leg of the 0/1/2 contract.
  if [[ -z "$new_token" ]] && ! new_token="$(resolve_worker_auth_token "$name" "$env_path")"; then
    return 2
  fi
  [[ -n "$new_token" ]] || return 1

  # WI#390 (review HH-3): never mktemp+redirect+chown as root inside the
  # tenant-writable state dir — a tenant watching the directory could swap the
  # temp file for a symlink between mktemp and the write, and the chown would
  # follow it. Stage root-private outside the tenant tree (read the current
  # config as the tenant) and commit through the tenant-side atomic writer,
  # exactly like the fresh-config branch of ensure_external_worker_config.
  staged_in="$(mktemp)" || return 2
  if ! _stage_external_worker_config "$name" "$config_path" "$staged_in"; then
    rm -f -- "$staged_in"
    return 2
  fi
  staged_out="$(mktemp)" || { rm -f -- "$staged_in"; return 2; }

  if awk \
    -v worker="$worker" \
    -v new_token="$new_token" '
      # Two-pass shape: first pass records whether the target block already has
      # a matching token (nothing to do) and which lines to rewrite; second pass
      # emits. Doing it in one pass risks inserting a duplicate ahead of the
      # existing key, which TOML rejects as a repeated key.
      FNR == NR {
        if ($0 ~ /^\[\[sandbox\.external_workers\]\][[:space:]]*$/) {
          in_block = 1
          target = 0
          next
        }
        if ($0 ~ /^\[/) {
          in_block = 0
          target = 0
          next
        }
        if (in_block && $0 == "name = \"" worker "\"") {
          target = 1
          next
        }
        if (!(in_block && target)) next
        if ($0 == "auth_token = \"" new_token "\"") { satisfied = 1 }
        if ($0 ~ /^auth_token[[:space:]]*=/) { has_token = 1 }
        next
      }
      {
        if ($0 ~ /^\[\[sandbox\.external_workers\]\][[:space:]]*$/) {
          in_block = 1
          target = 0
          print
          next
        }
        if ($0 ~ /^\[/) {
          in_block = 0
          target = 0
          print
          next
        }
        if (in_block && $0 == "name = \"" worker "\"") {
          target = 1
          print
          next
        }
        if (in_block && target) {
          if ($0 ~ /^auth_token[[:space:]]*=/) {
            if (!satisfied) { print "auth_token = \"" new_token "\""; changed = 1 }
            else { print }
            next
          }
          if (!has_token && $0 ~ /^url[[:space:]]*=/) {
            print
            print "auth_token = \"" new_token "\""
            changed = 1
            next
          }
        }
        print
      }
      END {
        if (satisfied) exit 42
        if (!changed && !has_token) exit 43
      }
    ' "$staged_in" "$staged_in" >"$staged_out"; then
    if ! _publish_external_worker_config "$name" "$config_path" "$staged_out"; then
      rm -f -- "$staged_in" "$staged_out"
      return 2
    fi
    rm -f -- "$staged_in" "$staged_out"
    say "scoped worker credential applied for '$worker' (WI#205)"
    return 0
  else
    awk_status=$?
    rm -f -- "$staged_in" "$staged_out"
    if [[ "$awk_status" -eq 42 ]]; then
      return 1
    fi
    return 2
  fi
}

upgrade_external_worker_timeout() {
  local name="$1" worker="$2" config_path="$3"
  local awk_status staged_in staged_out
  if [[ "$MIGRATE_LEGACY_EXTERNAL_WORKER_TIMEOUTS" != "true" ]] ||
     [[ "$DEFAULT_EXTERNAL_WORKER_TIMEOUT_MS" == "$LEGACY_EXTERNAL_WORKER_TIMEOUT_MS" ]]; then
    return 1
  fi

  # WI#390 (review HH-3): stage root-private outside the tenant-writable state
  # dir (read as the tenant) and commit through the tenant-side atomic writer —
  # a root mktemp+redirect+chown in the tenant dir could be redirected onto an
  # attacker-chosen path by a symlink swapped in between mktemp and the write.
  staged_in="$(mktemp)" || return 2
  if ! _stage_external_worker_config "$name" "$config_path" "$staged_in"; then
    rm -f -- "$staged_in"
    return 2
  fi
  staged_out="$(mktemp)" || { rm -f -- "$staged_in"; return 2; }

  if awk \
    -v worker="$worker" \
    -v old_timeout="$LEGACY_EXTERNAL_WORKER_TIMEOUT_MS" \
    -v new_timeout="$DEFAULT_EXTERNAL_WORKER_TIMEOUT_MS" '
      BEGIN {
        in_external_worker = 0
        target_worker = 0
        changed = 0
      }
      /^\[\[sandbox\.external_workers\]\][[:space:]]*$/ {
        in_external_worker = 1
        target_worker = 0
        print
        next
      }
      /^\[/ {
        in_external_worker = 0
        target_worker = 0
      }
      in_external_worker && $0 == "name = \"" worker "\"" {
        target_worker = 1
      }
      in_external_worker && target_worker && $0 == "timeout_ms = " old_timeout {
        print "timeout_ms = " new_timeout
        changed = 1
        next
      }
      { print }
      END { if (!changed) exit 42 }
    ' "$staged_in" >"$staged_out"; then
    if ! _publish_external_worker_config "$name" "$config_path" "$staged_out"; then
      rm -f -- "$staged_in" "$staged_out"
      return 2
    fi
    rm -f -- "$staged_in" "$staged_out"
    say "upgraded external worker '$worker' timeout to ${DEFAULT_EXTERNAL_WORKER_TIMEOUT_MS}ms"
    return 0
  else
    awk_status=$?
    rm -f -- "$staged_in" "$staged_out"
    if [[ "$awk_status" -eq 42 ]]; then
      return 1
    fi
    return 2
  fi
}

# OpenCode's separate serve process cannot consume task credentials. Converge
# existing managed entries too, before any hub can decrypt a useless grant.
# Stage outside the tenant tree and commit through the tenant-side writer,
# preserving the same untrusted-path boundary as the other config migrations.
upgrade_external_worker_credentials() {
  local name="$1" worker="$2" config_path="$3" staged_in staged_out edit_status=0
  [[ "$worker" == "opencode" || "$worker" == "opencode2" || "$worker" == "lunardepth" ]] || return 0
  staged_in="$(mktemp)" || return 2
  if ! _stage_external_worker_config "$name" "$config_path" "$staged_in"; then
    rm -f -- "$staged_in"
    return 2
  fi
  staged_out="$(mktemp)" || { rm -f -- "$staged_in"; return 2; }
  python3 -I - "$worker" "$staged_in" "$staged_out" <<'PY' || edit_status=$?
import copy
import re
import sys
import tomllib

worker, src, dst = sys.argv[1:]


def refuse():
    print("cannot safely disable worker credential grants; repair config.toml first", file=sys.stderr)
    sys.exit(2)


with open(src, encoding="utf-8") as handle:
    text = handle.read()
try:
    before = tomllib.loads(text)
except tomllib.TOMLDecodeError:
    refuse()
sandbox = before.get("sandbox", {})
if not isinstance(sandbox, dict):
    refuse()
workers = sandbox.get("external_workers", [])
if not isinstance(workers, list) or any(not isinstance(entry, dict) for entry in workers):
    refuse()
matches = [i for i, entry in enumerate(workers) if entry.get("name") == worker]
if len(matches) != 1:
    refuse()
idx = matches[0]
if workers[idx].get("supports_credentials") is False:
    sys.exit(42)
lines = text.splitlines(keepends=True)
headers = [i for i, line in enumerate(lines)
           if re.match(r"^\s*\[\[\s*sandbox\.external_workers\s*\]\]\s*(#.*)?$", line)]
if len(headers) != len(workers):
    refuse()
start = headers[idx] + 1
end = next((i for i in range(start, len(lines)) if re.match(r"^\s*\[", lines[i])), len(lines))
keys = [i for i in range(start, end) if re.match(r"^\s*supports_credentials\s*=", lines[i])]
if keys:
    lines[keys[0]] = "supports_credentials = false\n"
else:
    if not lines[start - 1].endswith("\n"):
        lines[start - 1] += "\n"
    lines.insert(start, "supports_credentials = false\n")
result = "".join(lines)
expected = copy.deepcopy(before)
expected["sandbox"]["external_workers"][idx]["supports_credentials"] = False
try:
    if tomllib.loads(result) != expected:
        refuse()
except tomllib.TOMLDecodeError:
    refuse()
with open(dst, "w", encoding="utf-8") as handle:
    handle.write(result)
PY
  case "$edit_status" in
    0)
      if ! _publish_external_worker_config "$name" "$config_path" "$staged_out"; then
        rm -f -- "$staged_in" "$staged_out"
        return 2
      fi
      say "disabled unsupported credential grants for '$worker' (WI#474)"
      ;;
    42) ;;
    *) rm -f -- "$staged_in" "$staged_out"; return 2 ;;
  esac
  rm -f -- "$staged_in" "$staged_out"
}

# Each migration can grow a valid input. Apply the same byte limit to every
# private snapshot before editing and again before the tenant writer commits it.
WORKER_CONFIG_MAX_BYTES=1048576
_check_external_worker_config_size() {  # <config path> <private copy>
  local path="$1" copy="$2" bytes
  bytes="$(stat -c %s -- "$copy")" || return 1
  if (( bytes > WORKER_CONFIG_MAX_BYTES )); then
    say "worker configuration for $path exceeds the 1 MiB limit; nothing written" >&2
    return 1
  fi
}

# A successful bounded read can be a prefix. Ask for one extra byte on both
# sides of the tenant boundary and check the private copy before any edit.
_stage_external_worker_config() {  # <tenant> <config path> <private copy>
  local name="$1" path="$2" copy="$3"
  if ! tenant_read_regular_file_bounded "$name" "$path" "$((WORKER_CONFIG_MAX_BYTES + 1))" >"$copy" 2>/dev/null; then
    say "could not read $path as tenant '$name' (not a regular file or unreadable); leaving it untouched" >&2
    return 1
  fi
  _check_external_worker_config_size "$path" "$copy"
}

_publish_external_worker_config() {  # <tenant> <config path> <private copy>
  _check_external_worker_config_size "$2" "$3" || return 1
  write_tenant_file_atomic "$1" "$2" 600 owned-parent <"$3"
}

# Edit only the private snapshot. A parsed match (42) takes the existing
# migration path. FD 3 carries the scoped credential outside process arguments.
_append_external_worker_config() {  # <snapshot> <worker> <port> <timeout_ms>
  python3 -I - "$@" <<'PY'
import json
import re
import sys
import tomllib

path, worker, port, timeout = sys.argv[1:]


def refuse():
    raise SystemExit("cannot safely add the external worker to config.toml; nothing written")


def parse(text):
    try:
        return tomllib.loads(text)
    except (ValueError, RecursionError):
        refuse()


with open(path, encoding="utf-8", newline="") as f:
    text = f.read()
expected = parse(text)
sandbox = expected.setdefault("sandbox", {})
if not isinstance(sandbox, dict):
    refuse()
entries = sandbox.get("external_workers")
if entries is None:
    entries = sandbox["external_workers"] = []
elif not isinstance(entries, list) or any(not isinstance(w, dict) for w in entries):
    refuse()
elif not entries:
    # /model serializes a zero-worker sandbox as a static array. TOML forbids
    # extending it with [[...]]. Only remove a unique empty assignment, and
    # prove below that this affected exactly the intended key.
    empty = re.compile(
        r'''(?m)^[ \t]*(?:(?:sandbox|"sandbox"|'sandbox')[ \t]*\.[ \t]*)?'''
        r'''(?:external_workers|"external_workers"|'external_workers')[ \t]*=[ \t]*'''
        r'\[[ \t\r\n]*\][ \t]*(?=#|\r?$)'
    )
    text, count = empty.subn("", text)
    if count != 1:
        refuse()
else:
    matches = sum(w.get("name") == worker for w in entries)
    if matches > 1:
        refuse()
    if matches:
        sys.exit(42)

if not text:
    text = """# LunarWing tenant configuration (auto-generated by lunarwing-mt-admin.sh).
#
# Priority: env var > this file > database settings > defaults.
# The external-worker blocks below wire create_job(mode: "<name>") to the
# per-tenant worker containers. Hand edits outside these blocks are preserved.
"""
with open(3, encoding="utf-8", newline="") as f:
    token = f.read().removesuffix("\n")
entry = {
    "name": worker,
    "url": f"ws://127.0.0.1:{port}/ws/agent",
    "auth_token": token,
    "timeout_ms": int(timeout),
}
if worker in ("opencode", "opencode2", "lunardepth"):
    entry["supports_credentials"] = False
entries.append(entry)
text += f'\n# External worker: {worker} — create_job(mode: "{worker}")\n[[sandbox.external_workers]]\n'
text += "".join(f"{key} = {json.dumps(value, ensure_ascii=False)}\n" for key, value in entry.items())
if parse(text) != expected:
    refuse()
with open(path, "w", encoding="utf-8", newline="") as f:
    f.write(text)
PY
}

ensure_external_worker_config() {
  local name="$1"      # tenant name
  local worker="$2"    # logical worker name, matches create_job mode
  local port_key="$3"  # ports-registry key for its WSS port

  local state_dir env_path config_path wss_port auth_token default_timeout_ms

  # WI#1257/WI#1288: every managed lane is gated on the tenant's persisted
  # selection, not just kimi/opencode2/lunardepth. Ports are reserved for all
  # five lanes regardless of selection (ports-registry keeps them independent),
  # so a reserved port alone used to be enough to write a pebble or opencode v1
  # entry — and `_start_tenant_workers` gates the *container* on selection. An
  # unselected lane therefore ended up configured in the daemon and advertised
  # for dispatch with nothing listening on its port: the daemon's boot liveness
  # probe reported it unreachable (os error 111) on every boot, forever.
  # Read selection BEFORE any port lookup, so an unselected lane never queries
  # or writes anything.
  local selection_rc=0
  tenant_worker_enabled "$name" "$worker" || selection_rc=$?
  if (( selection_rc == 1 )); then
    say "$worker worker not selected for $name (skipping external-worker config)"
    return 0
  elif (( selection_rc != 0 )); then
    say "cannot confirm $worker selection for tenant '$name' in the ports registry; skipping worker edit" >&2
    return 1
  fi
  state_dir="$(tenant_state_dir "$name")"
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  config_path="$state_dir/config.toml"

  wss_port="$(ports_get "$name" "$port_key")"
  if [[ -z "$wss_port" ]]; then
    say "no $port_key port allocated for $name (skipping $worker external-worker config)"
    return 0
  fi

  if [[ ! "$DEFAULT_EXTERNAL_WORKER_TIMEOUT_MS" =~ ^[1-9][0-9]*$ ]]; then
    die "LUNARWING_MT_EXTERNAL_WORKER_TIMEOUT_MS must be a positive integer"
  fi
  default_timeout_ms="$DEFAULT_EXTERNAL_WORKER_TIMEOUT_MS"
  # Keep the other worker lanes at their existing default. An explicitly set
  # fleet-wide timeout still takes precedence for newly generated entries.
  if [[ "$worker" == "kimi" && -z "${LUNARWING_MT_EXTERNAL_WORKER_TIMEOUT_MS:-}" ]]; then
    default_timeout_ms=14400000
  fi

  # WI#390: root edits a private snapshot only. Read and publish as the tenant.
  tenant_mkdir_p "$name" "$state_dir" || return 1
  local staged_cfg edit_status=0
  staged_cfg="$(mktemp)" || return 1
  if [[ -e "$config_path" || -L "$config_path" ]] &&
     ! _stage_external_worker_config "$name" "$config_path" "$staged_cfg"; then
    rm -f -- "$staged_cfg"
    return 1
  fi
  if ! auth_token="$(resolve_worker_auth_token "$name" "$env_path")" || [[ -z "$auth_token" ]]; then
    rm -f -- "$staged_cfg"
    return 1
  fi
  _append_external_worker_config "$staged_cfg" "$worker" "$wss_port" "$default_timeout_ms" \
    3<<<"$auth_token" || edit_status=$?
  if [[ "$edit_status" -eq 42 ]]; then
    rm -f -- "$staged_cfg"
    upgrade_external_worker_credentials "$name" "$worker" "$config_path" \
      || die "failed to disable unsupported credential grants for '$worker' in $config_path"
    local upgrade_status=0
    upgrade_external_worker_timeout "$name" "$worker" "$config_path" || upgrade_status=$?
    case "$upgrade_status" in
      0) ;;
      1) say "external worker '$worker' already configured in $config_path (skipping)" ;;
      *) die "failed to upgrade external worker '$worker' timeout in $config_path" ;;
    esac
    # Migrate a pre-WI#205 entry (gateway bearer) onto the scoped credential.
    # Runs on the skip path too, so an existing tenant converges without
    # re-provisioning; the worker units pick up the same value on their next
    # render because both read it through resolve_worker_auth_token().
    local auth_status=0
    upgrade_external_worker_auth_token "$name" "$worker" "$config_path" "$env_path" "$auth_token" \
      || auth_status=$?
    case "$auth_status" in
      0 | 1) ;;
      *) die "failed to apply the scoped worker credential for '$worker' in $config_path" ;;
    esac
    return 0
  fi

  if [[ "$edit_status" -ne 0 ]] ||
     ! _publish_external_worker_config "$name" "$config_path" "$staged_cfg"; then
    rm -f -- "$staged_cfg"
    return 1
  fi
  rm -f -- "$staged_cfg"

  say "wrote $worker external-worker config to $config_path"
}

# ── Worker proxied-tool grant (WI#324, KL-15(a)) ──────────────────────────────
#
# The daemon's tool proxy is deny-by-default: a `[[sandbox.external_workers]]`
# entry without `tool_allowlist` rejects every proxied `tool_call`. mt-admin
# never rendered the key, so a rebuilt worker image alone yielded only denials
# on multi-tenant hosts — the operator had no surface to make the explicit
# grant the design requires. This helper is that surface: it writes (or
# clears) the worker-level `tool_allowlist` for one already-provisioned
# worker entry in the tenant's config.toml.
#
# Validation is deliberately narrow: only names inside the daemon's WI#324
# phase-1 capability set (`PROXY_TOOL_ALLOWLIST` in
# ic/src/orchestrator/external_worker.rs) are accepted. The manager drops any
# other entry at load, so a broader grant would be a lying config — refuse it
# here where the operator sees it, not as silent denials on a live worker.
# Cron-mode workers are refused outright: their worker-level list is stripped
# at load (MR !1549 EF-1, one container = one authority domain); tick
# authority belongs to `cron.tool_allowlist`, which the daemon-side mission
# configuration owns — not this command.

# Mirrors PROXY_TOOL_ALLOWLIST (ic/src/orchestrator/external_worker.rs):
# the positive phase-1 set plus the legacy gitlab spelling the daemon keeps.
# Prefer gitlab_tool: it also resolves a tool registered as gitlab-tool.
EXTERNAL_WORKER_PROXY_TOOLS="memory_read memory_write knowledge_search knowledge_submit_note knowledge_get_topic gitlab_tool gitlab-tool"

set_external_worker_tool_allowlist() {  # <tenant> <worker> <csv|none>
  local name="$1" worker="$2" tools_arg="$3"
  local config_path staged_in staged_out edit_status tool tools_csv=""
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  require_worker_name "$worker"
  require_cmd python3

  # Validate the request before anything touches the tenant tree.
  local -a tools=()
  if [[ "$tools_arg" != "none" ]]; then
    IFS=',' read -r -a tools <<<"$tools_arg"
    [[ "${#tools[@]}" -gt 0 && -n "${tools[0]}" ]] \
      || die "configure-worker-tools: pass a comma-separated tool list or 'none'"
    for tool in "${tools[@]}"; do
      [[ " $EXTERNAL_WORKER_PROXY_TOOLS " == *" $tool "* ]] \
        || die "tool '$tool' is outside the WI#324 phase-1 proxied set (allowed: $(echo "$EXTERNAL_WORKER_PROXY_TOOLS" | tr ' ' ','))"
    done
    local -a seen=()
    for tool in "${tools[@]}"; do
      [[ " ${seen[*]-} " != *" $tool "* ]] || die "duplicate tool '$tool' in the grant"
      seen+=("$tool")
    done
    tools_csv="$(IFS=,; printf '%s' "${tools[*]}")"
  fi

  # WI#390 (run-171 LM-2): stage the config AS THE TENANT before any check
  # reads it — root never resolves the tenant-writable path itself, so a
  # symlink planted there cannot feed root a file of the tenant's choosing.
  # A missing, symlinked or foreign-owned config fails here, as the tenant.
  config_path="$(tenant_state_dir "$name")/config.toml"
  staged_in="$(mktemp)" || return 2
  if ! tenant_cat "$name" "$config_path" >"$staged_in" 2>/dev/null; then
    rm -f -- "$staged_in"
    die "could not read the tenant config $config_path as tenant '$name' (provision the tenant first; a symlinked or foreign-owned config is refused)"
  fi
  staged_out="$(mktemp)" || { rm -f -- "$staged_in"; return 2; }

  # Run-171 LM-1/LM-3: the edit runs on parsed TOML. The staged config is
  # parsed before the edit (the worker entry must exist once, must not be
  # mode = "cron", and must not share its endpoint with a cron worker, whose
  # worker-level list the daemon strips at load) and after it (the result
  # must parse and equal the input except for this entry's tool_allowlist).
  # The existing array is replaced as a whole span, so the multi-line shape
  # the daemon's own save_toml writes is handled instead of being torn.
  edit_status=0
  python3 -I - "$worker" "$tools_csv" "$staged_in" "$staged_out" <<'PY' || edit_status=$?
import copy
import json
import re
import sys
import tomllib

worker, tools_csv, src, dst = sys.argv[1:5]
want = tools_csv.split(",") if tools_csv else None  # None clears the grant


def refuse(message):
    print(message, file=sys.stderr)
    sys.exit(3)


with open(src, encoding="utf-8") as handle:
    text = handle.read()
try:
    before = tomllib.loads(text)
except tomllib.TOMLDecodeError as exc:
    refuse(f"the tenant config is not valid TOML ({exc}); repair it before changing a grant")

workers = before.get("sandbox", {}).get("external_workers")
if not isinstance(workers, list):
    refuse(f"external worker '{worker}' is not configured in the tenant config (enable the worker first)")
matches = [i for i, w in enumerate(workers) if isinstance(w, dict) and w.get("name") == worker]
if not matches:
    refuse(f"external worker '{worker}' is not configured in the tenant config (enable the worker first)")
if len(matches) > 1:
    refuse(f"external worker '{worker}' appears {len(matches)} times in the tenant config; repair it before changing a grant")
idx = matches[0]
target = workers[idx]
if target.get("mode") == "cron":
    refuse(f"worker '{worker}' is mode = \"cron\": its worker-level tool_allowlist is stripped at load; grant cron.tool_allowlist on the mission instead (MR !1549 EF-1)")
url = target.get("url")
for other in workers:
    if other is target or not isinstance(other, dict):
        continue
    if other.get("mode") == "cron" and url is not None and other.get("url") == url:
        refuse(f"worker '{worker}' shares its endpoint {url} with the cron-mode worker '{other.get('name', '?')}': a worker-level tool_allowlist there is stripped at load (MR !1561 EV-1); give the cron mission its own container")
current = target.get("tool_allowlist")
if (want is None and current is None) or (want is not None and current == want):
    sys.exit(42)

lines = text.splitlines(keepends=True)
header_re = re.compile(r"^\s*\[\[\s*sandbox\.external_workers\s*\]\]\s*(#.*)?$")
table_re = re.compile(r"^\s*\[")
key_re = re.compile(r"^\s*tool_allowlist\s*=")
headers = [i for i, line in enumerate(lines) if header_re.match(line)]
if len(headers) != len(workers):
    refuse("could not map the external worker entries onto the config text; edit the file by hand")
start = headers[idx] + 1
end = len(lines)
for j in range(start, len(lines)):
    if table_re.match(lines[j]):
        end = j
        break
body = range(start, end)


def array_end(first):
    """Index of the line on which the array that starts on line `first` closes."""
    depth = 0
    seen_open = False
    in_basic = in_literal = escape = False
    for j in range(first, end):
        line = lines[j]
        k = line.index("=") + 1 if j == first else 0
        while k < len(line):
            char = line[k]
            if in_basic:
                if escape:
                    escape = False
                elif char == "\\":
                    escape = True
                elif char == '"':
                    in_basic = False
            elif in_literal:
                if char == "'":
                    in_literal = False
            elif char == "#":
                break
            elif char == '"':
                in_basic = True
            elif char == "'":
                in_literal = True
            elif char == "[":
                depth += 1
                seen_open = True
            elif char == "]":
                depth -= 1
                if seen_open and depth == 0:
                    return j
            k += 1
    refuse("the existing tool_allowlist array does not close inside its worker entry; repair the config by hand")


new_line = None
if want is not None:
    new_line = "tool_allowlist = [" + ", ".join(json.dumps(t) for t in want) + "]\n"
key_lines = [j for j in body if key_re.match(lines[j])]
if key_lines:
    first = key_lines[0]
    last = array_end(first)
    lines[first:last + 1] = [new_line] if new_line else []
else:
    anchor = None
    for pattern in (r"^\s*timeout_ms\s*=", r"^\s*url\s*=", r"^\s*name\s*="):
        found = [j for j in body if re.match(pattern, lines[j])]
        if found:
            anchor = found[0]
            break
    if anchor is None:
        refuse(f"could not find a line to anchor tool_allowlist on in the '{worker}' entry; edit the file by hand")
    if not lines[anchor].endswith("\n"):
        lines[anchor] += "\n"
    lines.insert(anchor + 1, new_line)

result = "".join(lines)
try:
    after = tomllib.loads(result)
except tomllib.TOMLDecodeError as exc:
    refuse(f"the edited config would not be valid TOML ({exc}); nothing written")
expected = copy.deepcopy(before)
entry = expected["sandbox"]["external_workers"][idx]
if want is None:
    entry.pop("tool_allowlist", None)
else:
    entry["tool_allowlist"] = list(want)
if after != expected:
    refuse("the edited config differs from the intended change outside this worker's tool_allowlist; nothing written")
with open(dst, "w", encoding="utf-8") as handle:
    handle.write(result)
PY

  case "$edit_status" in
    0)
      if ! write_tenant_file_atomic "$name" "$config_path" 600 owned-parent <"$staged_out"; then
        rm -f -- "$staged_in" "$staged_out"
        return 2
      fi
      rm -f -- "$staged_in" "$staged_out"
      if [[ -n "$tools_csv" ]]; then
        say "proxied tool grant applied for '$worker' (${#tools[@]} tool(s)); restart the tenant daemon to load it (restart-tenant $name)"
      else
        say "proxied tool grant cleared for '$worker' (deny-by-default restored); restart the tenant daemon to load it (restart-tenant $name)"
      fi
      return 0
      ;;
    42)
      rm -f -- "$staged_in" "$staged_out"
      if [[ -n "$tools_csv" ]]; then
        say "worker '$worker' already carries exactly this tool_allowlist (no change)"
      else
        say "worker '$worker' carries no tool_allowlist (no change)"
      fi
      return 0
      ;;
    3)
      rm -f -- "$staged_in" "$staged_out"
      die "configure-worker-tools refused the change for worker '$worker' (see above); the tenant config was not modified"
      ;;
    *)
      rm -f -- "$staged_in" "$staged_out"
      die "configure-worker-tools: the config editor failed (exit $edit_status); the tenant config was not modified"
      ;;
  esac
}

# Remove one external-worker array entry plus any nested child tables. Preserve
# unrelated TOML text/comments, validate before and after, and retain one secure
# rollback copy. Returns success when no Nanocode entry exists.
remove_external_worker_config() {
  local name="$1" worker="$2" config_path temp_path backup_path rc=0
  config_path="$(tenant_state_dir "$name")/config.toml"
  [[ -f "$config_path" ]] || return 0
  [[ ! -L "$config_path" ]] || { say "refusing symlinked tenant config: $config_path" >&2; return 1; }
  require_cmd python3
  temp_path="$(mktemp "${config_path}.tmp.XXXXXX")"
  backup_path="${config_path}.pre-${worker}-retirement"

  python3 -I - "$config_path" "$temp_path" "$backup_path" "$worker" <<'PY' || rc=$?
import os
import re
import stat
import sys
import tomllib
from pathlib import Path

source, target, backup = map(Path, sys.argv[1:4])
worker = sys.argv[4]
source_fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
source_stat = os.fstat(source_fd)
if not stat.S_ISREG(source_stat.st_mode):
    os.close(source_fd)
    raise RuntimeError("tenant config is not a regular file")
with os.fdopen(source_fd, encoding="utf-8") as handle:
    text = handle.read()
tomllib.loads(text)
lines = text.splitlines(keepends=True)
root = "sandbox.external_workers"
header_re = re.compile(r"^\s*(\[\[?)([^\]]+)(\]\]?)\s*(?:#.*)?$")
name_re = re.compile(rf"^\s*name\s*=\s*(['\"]){re.escape(worker)}\1\s*(?:#.*)?$")

def header(line: str):
    match = header_re.match(line.rstrip("\r\n"))
    if not match or len(match.group(1)) != len(match.group(3)):
        return None
    return len(match.group(1)), "".join(match.group(2).split())

ranges = []
index = 0
while index < len(lines):
    info = header(lines[index])
    if info != (2, root):
        index += 1
        continue
    end = len(lines)
    scalar_end = len(lines)
    for cursor in range(index + 1, len(lines)):
        child = header(lines[cursor])
        if child is None:
            continue
        if scalar_end == len(lines):
            scalar_end = cursor
        if child[1] == root or not child[1].startswith(root + "."):
            end = cursor
            break
    if any(name_re.match(line.rstrip("\r\n")) for line in lines[index + 1:scalar_end]):
        start = index
        cursor = index - 1
        if cursor >= 0 and re.match(
            rf"^\s*#\s*External worker:\s*{re.escape(worker)}\b",
            lines[cursor],
            re.IGNORECASE,
        ):
            start = cursor
            if start > 0 and not lines[start - 1].strip():
                start -= 1
        ranges.append((start, end))
    index = end

if not ranges:
    raise SystemExit(3)

kept = []
cursor = 0
for start, end in ranges:
    kept.extend(lines[cursor:start])
    cursor = end
kept.extend(lines[cursor:])
result = "".join(kept)
parsed = tomllib.loads(result)
workers = parsed.get("sandbox", {}).get("external_workers", [])
if any(isinstance(item, dict) and item.get("name") == worker for item in workers):
    raise RuntimeError(f"failed to remove external worker {worker!r}")

def write_secure(path: Path, content: str, flags: int) -> None:
    fd = os.open(path, flags | os.O_NOFOLLOW, 0o600)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise RuntimeError(f"unsafe retirement output: {path}")
        os.fchmod(fd, 0o600)
        os.fchown(fd, source_stat.st_uid, source_stat.st_gid)
        with os.fdopen(fd, "w", encoding="utf-8", closefd=False) as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
    finally:
        os.close(fd)

if backup.exists() or backup.is_symlink():
    backup_stat = os.lstat(backup)
    if not stat.S_ISREG(backup_stat.st_mode):
        raise RuntimeError(f"unsafe retirement backup: {backup}")
else:
    write_secure(backup, text, os.O_WRONLY | os.O_CREAT | os.O_EXCL)
write_secure(target, result, os.O_WRONLY | os.O_TRUNC)
os.replace(target, source)
PY
  if [[ "$rc" -eq 3 ]]; then
    rm -f "$temp_path"
    return 0
  fi
  if [[ "$rc" -ne 0 ]]; then
    rm -f "$temp_path"
    say "failed to remove external worker '$worker' from $config_path" >&2
    return 1
  fi
  say "removed retired '$worker' route from $config_path"
}

# Edit a private snapshot and return only the lane names actually removed.
# Decisions use the complete parsed entries. The text scan only locates the
# lines to cut, and must agree with both the entry and the final document.
_remove_unselected_worker_entries() {  # <snapshot> <lane=generated_url>...
  python3 -I - "$@" <<'PY'
import re
import sys
import tomllib

path = sys.argv[1]
generated_urls = dict(arg.split("=", 1) for arg in sys.argv[2:])
fields = {"name": str, "url": str, "auth_token": str, "timeout_ms": int, "supports_credentials": bool}
header = re.compile(r"^\s*\[\[\s*sandbox\s*\.\s*external_workers\s*\]\]\s*(?:#.*)?$")


def parse(text):
    # Removing the last array-of-tables can also remove an implicit [sandbox].
    try:
        doc = tomllib.loads(text)
    except (ValueError, RecursionError):
        raise SystemExit("cannot parse worker configuration")
    sandbox = doc.setdefault("sandbox", {})
    if not isinstance(sandbox, dict):
        raise SystemExit("invalid sandbox configuration")
    workers = sandbox.setdefault("external_workers", [])
    if not isinstance(workers, list) or any(not isinstance(w, dict) for w in workers):
        raise SystemExit("invalid external worker list")
    return doc


def generated_lines(start, lane, entry):
    # Generated entries have one scalar per line. Keep standalone comments
    # (including notes for the next table) and all unrelated whitespace.
    body = []
    for i in range(start + 1, len(lines)):
        line = lines[i].strip()
        if line.startswith("["):
            break
        if line and not line.startswith("#"):
            body.append(i)
    try:
        if tomllib.loads("".join(lines[i] for i in body)) != entry:
            return None
    except (ValueError, RecursionError):
        return None
    body.append(start)
    if start and lines[start - 1].strip() in (
        f"# External worker: {lane}",
        f'# External worker: {lane} — create_job(mode: "{lane}")',
    ):
        body.append(start - 1)
    return body


with open(path, encoding="utf-8", newline="") as handle:
    text = handle.read()
expected = parse(text)
workers = expected["sandbox"]["external_workers"]
lines = text.splitlines(keepends=True)
headers = [i for i, line in enumerate(lines) if header.match(line)]
drop = set()
removed = {}
for lane, url in generated_urls.items():
    indices = [i for i, w in enumerate(workers) if w.get("name") == lane]
    if not indices:
        continue
    idx = indices[0]
    entry = workers[idx]
    if len(indices) != 1 or len(headers) != len(workers):
        reason = "ambiguous worker layout"
    elif not url or entry.get("url") != url:
        reason = "custom or unconfirmed endpoint"
    elif any(type(value) is not fields.get(key) for key, value in entry.items()):
        reason = "additional settings"
    elif "supports_credentials" in entry and (
        lane not in ("opencode", "opencode2", "lunardepth") or entry["supports_credentials"]
    ):
        reason = "custom credential policy"
    else:
        block = generated_lines(headers[idx], lane, entry)
        if block is not None:
            drop.update(block)
            removed[idx] = lane
            continue
        reason = "ambiguous worker layout"
    # Never echo a configured endpoint, credential, or arbitrary TOML value.
    print(f"preserved unselected external worker '{lane}': {reason}", file=sys.stderr)

if not removed:
    sys.exit(0)
result = "".join(line for i, line in enumerate(lines) if i not in drop)
expected["sandbox"]["external_workers"] = [w for i, w in enumerate(workers) if i not in removed]
if parse(result) != expected:
    raise SystemExit("reconciliation would change unrelated configuration")
with open(path, "w", encoding="utf-8", newline="") as handle:
    handle.write(result)
print(*removed.values())
PY
}

# WI#1257/WI#1288: drop the daemon entry of a lane this tenant no longer
# selects. A fresh write is gated on selection (see
# `ensure_external_worker_config`), but a tenant provisioned before that gate
# still carries a stale `[[sandbox.external_workers]]` block — the daemon keeps
# dialing a port no container answers, so every boot logs the lane unreachable
# (os error 111) with no `reachable again` line. This is the reconciliation
# path: it never enables a lane, never edits a selected lane's settings, and
# leaves operator-managed entries and unrelated TOML alone.
#
# Tenant-safe file handling, like every other writer in this module: the
# config is read AS THE TENANT into a root-private staging copy (WI#390 — root
# never opens the tenant-writable path), edited as root, and committed through
# the tenant-side atomic writer. A symlink, named pipe, unreadable or
# non-regular config is left untouched and reported.
#
# Return 0 on success, including preserved entries that need operator review.
# A refusal or failed write returns 1 and stops provisioning or patch-env.
reconcile_unselected_external_worker_config() {  # <tenant>
  local name="$1" lane wss_port config_path staged removed selection_rc
  local -a generated_urls=()

  # Each read must confirm the tenant and the lane. A failed lookup cancels
  # the whole removal pass, including any earlier candidates.
  for lane in pebble opencode kimi opencode2 lunardepth; do
    selection_rc=0
    tenant_worker_enabled "$name" "$lane" || selection_rc=$?
    if (( selection_rc == 0 )); then
      continue
    elif (( selection_rc != 1 )); then
      say "cannot confirm $lane selection for tenant '$name' in the ports registry; leaving its external-worker config untouched" >&2
      return 1
    fi
    # A missing reservation cannot establish ownership.
    if wss_port="$(ports_get "$name" "${lane}_wss" 2>/dev/null)" && [[ "$wss_port" =~ ^[1-9][0-9]*$ ]]; then
      generated_urls+=("${lane}=ws://127.0.0.1:${wss_port}/ws/agent")
    else
      generated_urls+=("${lane}=")
    fi
  done
  [[ "${#generated_urls[@]}" -gt 0 ]] || return 0

  config_path="$(tenant_state_dir "$name")/config.toml"
  # An absent config has nothing to reconcile; a present-but-unreadable one is
  # a refusal, not a clean pass (worker_config_consistency makes the same
  # distinction).
  [[ -e "$config_path" || -L "$config_path" ]] || return 0
  staged="$(mktemp)" || return 1
  if ! _stage_external_worker_config "$name" "$config_path" "$staged" ||
     ! removed="$(_remove_unselected_worker_entries "$staged" "${generated_urls[@]}")"; then
    rm -f -- "$staged"
    say "could not reconcile the unselected external-worker entries in $config_path; leaving it untouched" >&2
    return 1
  fi
  if [[ -z "$removed" ]]; then
    rm -f -- "$staged"
    return 0
  fi
  if ! _publish_external_worker_config "$name" "$config_path" "$staged"; then
    rm -f -- "$staged"
    say "could not safely write the reconciled $config_path for tenant '$name'" >&2
    return 1
  fi
  rm -f -- "$staged"
  say "removed unselected external-worker route(s) from $config_path: $removed"
}

_nanocode_openrc_service_known() {
  local svc="$1" link
  [[ -e "$OPENRC_INITD_DIR/$svc" || -e "$OPENRC_CONFD_DIR/$svc" ]] && return 0
  for link in "$OPENRC_RUNLEVELS_DIR"/*/"$svc"; do
    [[ -e "$link" || -L "$link" ]] && return 0
  done
  return 1
}

_stop_nanocode_supervision() {
  local name="$1"
  local unit="lunarwing-nanocode-${name}.service"
  local container="lunarwing-nanocode-${name}" load_state="" user_unit_dir
  ensure_init_system
  # Legacy unit files remain removable after the account is gone. Their stop
  # commands are unreachable, so require the former-identity proof instead of
  # refusing every such removal; live cgroups/processes still fail closed.
  if tenant_rootless_account_gone "$name"; then
    tenant_former_identity_idle "$name" || return 1
    say "skipped legacy Nanocode $INIT_SYSTEM supervision stop for $name: the tenant account is gone and its former identity is proven idle"
    return 0
  fi
  if [[ "$INIT_SYSTEM" == "systemd" ]]; then
    user_unit_dir="$(tenant_home "$name")/.config/systemd/user"
    # WI#731: a dead user manager owns no running unit (it took the tenant's
    # slice down with it), and its bus cannot answer LoadState/stop. The verb
    # already printed the one line naming the manager; skip the stop and let
    # the file removal below proceed.
    if id -u "$name" >/dev/null 2>&1 && ! _user_manager_usable "$name"; then
      return 0
    fi
    if id -u "$name" >/dev/null 2>&1; then
      load_state="$(_systemctl_user "$name" show --value -p LoadState "$unit" 2>/dev/null || true)"
      if [[ -e "$(tenant_quadlet_dir "$name")/${container}.container" \
          || -e "$user_unit_dir/$unit" || "$load_state" == "loaded" ]]; then
        _systemctl_user "$name" stop "$unit" >/dev/null 2>&1 \
          || { say "failed to stop legacy $unit" >&2; return 1; }
        if _systemctl_user "$name" is-active --quiet "$unit" 2>/dev/null; then
          say "legacy $unit remained active after stop" >&2
          return 1
        fi
      fi
    elif [[ -e "$(tenant_quadlet_dir "$name")/${container}.container" \
        || -e "$user_unit_dir/$unit" ]]; then
      say "tenant user '$name' absent; cannot stop legacy $unit" >&2
      return 1
    fi
    return 0
  fi

  local svc
  for svc in "${container}-sup" "$container"; do
    _nanocode_openrc_service_known "$svc" || continue
    _openrc_service "$svc" stop >/dev/null 2>&1 \
      || { say "failed to stop legacy OpenRC service $svc" >&2; return 1; }
  done
}

_stop_nanocode_container_store() {
  local label="$1" container="$2"
  shift 2
  local -a runtime=("$@")
  "${runtime[@]}" container inspect "$container" >/dev/null 2>&1 || return 0
  if ! "${runtime[@]}" stop --time 30 "$container" >/dev/null 2>&1; then
    say "failed to stop legacy $container in $label" >&2
    return 1
  fi
  if [[ "$("${runtime[@]}" container inspect -f '{{.State.Running}}' "$container" 2>/dev/null || true)" == "true" ]]; then
    say "legacy $container still running in $label" >&2
    return 1
  fi
  say "stopped legacy $container in $label"
}

_stop_nanocode_containers() {
  local name="$1"
  local container="lunarwing-nanocode-${name}" uid home
  if command -v docker >/dev/null 2>&1; then
    _stop_nanocode_container_store "root Docker store" "$container" docker || return 1
  fi
  if command -v podman >/dev/null 2>&1; then
    _stop_nanocode_container_store "root Podman store" "$container" podman || return 1
    if id -u "$name" >/dev/null 2>&1; then
      uid="$(id -u "$name")"
      home="$(getent passwd "$name" | cut -d: -f6)"
      _stop_nanocode_container_store "tenant $name rootless Podman store" "$container" \
        sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" podman || return 1
    fi
  fi
}

_remove_nanocode_supervision() {
  local name="$1"
  local container="lunarwing-nanocode-${name}" svc link runlevel
  rm -f -- \
    "$(tenant_quadlet_dir "$name")/${container}.container" \
    "$(tenant_home "$name")/.config/systemd/user/${container}.service" \
    "$(tenant_home "$name")/.config/systemd/user/default.target.wants/${container}.service" \
    "$(_hash_dir "$name")/${container}.hash"
  if [[ "$INIT_SYSTEM" == "systemd" ]] && id -u "$name" >/dev/null 2>&1; then
    # WI#731: with the tenant's user manager dead there is nothing loaded to
    # reload. A "could not reload" warning would only dilute the one line the
    # verb's gate printed, so skip the reload instead of warning about it.
    if _user_manager_usable "$name" \
        && ! _systemctl_user "$name" daemon-reload >/dev/null 2>&1; then
      say "WARNING: could not reload tenant user manager after Nanocode retirement (non-fatal)" >&2
    fi
  fi

  for svc in "${container}-sup" "$container"; do
    for link in "$OPENRC_RUNLEVELS_DIR"/*/"$svc"; do
      [[ -e "$link" || -L "$link" ]] || continue
      runlevel="$(basename "$(dirname "$link")")"
      if command -v rc-update >/dev/null 2>&1; then
        _openrc_update del "$svc" "$runlevel" >/dev/null 2>&1 \
          || { say "failed to remove $svc from OpenRC runlevel $runlevel" >&2; return 1; }
      else
        rm -f -- "$link"
      fi
    done
    rm -f -- "$OPENRC_INITD_DIR/$svc" "$OPENRC_CONFD_DIR/$svc"
  done
}

_archive_nanocode_env() {
  local name="$1" env_dir env_path legacy archive backup temp rc=0
  env_dir="$(tenant_env_dir "$name")"
  env_path="$env_dir/lunarwing.env"
  legacy="$env_dir/nanocode.env"
  require_cmd python3
  if [[ -e "$env_path" || -L "$env_path" ]]; then
    backup="$env_path.pre-nanocode-retirement"
    temp="$(mktemp "${env_path}.tmp.XXXXXX")"
    python3 -I - "$env_path" "$temp" "$backup" <<'PY' || rc=$?
import os
import stat
import sys
from pathlib import Path

source, target, backup = map(Path, sys.argv[1:4])
source_fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
source_stat = os.fstat(source_fd)
if not stat.S_ISREG(source_stat.st_mode):
    os.close(source_fd)
    raise RuntimeError("tenant env is not a regular file")
with os.fdopen(source_fd, encoding="utf-8") as handle:
    text = handle.read()
lines = text.splitlines(keepends=True)
if not any(line.startswith("NANOCODE_") for line in lines):
    raise SystemExit(3)
result = "".join(line for line in lines if not line.startswith("NANOCODE_"))

def write_secure(path: Path, content: str, flags: int) -> None:
    fd = os.open(path, flags | os.O_NOFOLLOW, 0o600)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise RuntimeError(f"unsafe retirement output: {path}")
        os.fchmod(fd, 0o600)
        os.fchown(fd, source_stat.st_uid, source_stat.st_gid)
        with os.fdopen(fd, "w", encoding="utf-8", closefd=False) as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
    finally:
        os.close(fd)

if backup.exists() or backup.is_symlink():
    if not stat.S_ISREG(os.lstat(backup).st_mode):
        raise RuntimeError(f"unsafe retirement backup: {backup}")
else:
    write_secure(backup, text, os.O_WRONLY | os.O_CREAT | os.O_EXCL)
write_secure(target, result, os.O_WRONLY | os.O_TRUNC)
os.replace(target, source)
PY
    if [[ "$rc" -eq 3 ]]; then
      rm -f -- "$temp"
    elif [[ "$rc" -ne 0 ]]; then
      rm -f -- "$temp"
      say "failed to remove retired NANOCODE_* settings from $env_path" >&2
      return 1
    else
      say "removed retired NANOCODE_* settings from $env_path"
    fi
  fi
  if [[ -e "$legacy" || -L "$legacy" ]]; then
    archive="$legacy.retired"
    [[ ! -e "$archive" ]] || archive="$archive.$(date -u +%Y%m%dT%H%M%SZ).$$"
    python3 -I - "$legacy" "$archive" <<'PY' || return 1
import os
import stat
import sys
from pathlib import Path

source, archive = map(Path, sys.argv[1:3])
fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
try:
    source_stat = os.fstat(fd)
    if not stat.S_ISREG(source_stat.st_mode):
        raise RuntimeError("legacy env is not a regular file")
    os.fchmod(fd, 0o600)
    current = os.lstat(source)
    if (current.st_dev, current.st_ino) != (source_stat.st_dev, source_stat.st_ino):
        raise RuntimeError("legacy env changed during retirement")
    os.link(source, archive, follow_symlinks=False)
    os.unlink(source)
finally:
    os.close(fd)
PY
    say "archived legacy Nanocode env as $archive"
  fi
}

_retire_tenant_nanocode() {
  local name="$1"
  _stop_nanocode_supervision "$name" || return 1
  _stop_nanocode_containers "$name" || return 1
  _remove_nanocode_supervision "$name" || return 1
  remove_external_worker_config "$name" nanocode || return 1
  _archive_nanocode_env "$name" || return 1
  ports_retire_nanocode "$name" || return 1
  say "Nanocode retired for tenant '$name' (data, stopped containers, and images preserved)"
}

retire_tenant_nanocode() {
  local name="$1"
  with_tenant_lifecycle_lock "$name" _retire_tenant_nanocode "$name"
}

# ── Pebble worker configuration ──────────────────────────────────────────────

configure_pebble() {
  local name="$1"
  local nanogpt_api_key="$2"
  local model="$3"
  local base_url="${4:-}"

  [[ "$nanogpt_api_key" != *$'\n'* && "$nanogpt_api_key" != *$'\r'* ]] \
    || die "configure-pebble: NANOGPT_API_KEY must be a single-line raw token"
  if [[ "$nanogpt_api_key" =~ ^[[:space:]] || "$nanogpt_api_key" =~ [[:space:]]$ ]]; then
    die "configure-pebble: pass the raw NANOGPT_API_KEY without leading/trailing whitespace"
  fi
  # OM-1: reject a pasted env-file line, not just a quoted value from one.
  if [[ "$nanogpt_api_key" == NANOGPT_API_KEY=* \
    || "$nanogpt_api_key" =~ ^export[[:blank:]]+NANOGPT_API_KEY= ]]; then
    die "configure-pebble: pass only the raw NANOGPT_API_KEY value, not an env-file assignment"
  fi
  local key_start="${nanogpt_api_key:0:1}" key_end="${nanogpt_api_key: -1}"
  if [[ "$key_start" == '"' || "$key_start" == "'" \
    || "$key_end" == '"' || "$key_end" == "'" ]]; then
    die "configure-pebble: pass the raw NANOGPT_API_KEY without literal quotes at either end"
  fi

  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"

  local env_dir env_path
  env_dir="$(tenant_env_dir "$name")"
  env_path="$env_dir/pebble.env"

  mkdir -p "$env_dir"

  # WI#506: pin the model backend into pebble.env. The worker egress filter
  # derives this tenant's allowlist from the same key, so the address the
  # worker dials and the address the firewall admits cannot drift apart. An
  # omitted --base-url preserves the configured backend (rotating a key must
  # not silently re-point the lane) and only a first configuration falls back
  # to the pebble binary's own NanoGPT default. Values are read tenant-side:
  # root never opens the tenant-writable env file.
  if [[ -z "$base_url" ]]; then
    base_url="$(read_tenant_env_value "$name" "$env_path" PEBBLE_BASE_URL)" \
      || die "configure-pebble: could not safely read $env_path"
    if [[ -z "$base_url" ]]; then
      base_url="$(read_tenant_env_value "$name" "$env_path" NANOGPT_BASE_URL)" \
        || die "configure-pebble: could not safely read $env_path"
    fi
    base_url="${base_url:-$PEBBLE_DEFAULT_BASE_URL}"
  fi
  validate_llm_url "$base_url" "--base-url"

  # WI#390: build the content off to the side and commit it as the tenant
  # through the atomic writer — root never opens pebble.env inside the
  # tenant-writable env dir.
  local staged
  staged="$(mktemp)" || return 1
  {
    if [[ -n "$nanogpt_api_key" ]]; then
      printf 'NANOGPT_API_KEY=%s\n' "$nanogpt_api_key"
    fi
    if [[ -n "$model" ]]; then
      printf 'PEBBLE_MODEL=%s\n' "$model"
    fi
    # PEBBLE_BASE_URL is the LunarWing-side declaration the egress derivation
    # reads; NANOGPT_BASE_URL is the same value in the key the pebble binary
    # honours, so the pinned backend is the one that is actually dialled.
    printf 'PEBBLE_BASE_URL=%s\n' "$base_url"
    printf 'NANOGPT_BASE_URL=%s\n' "$base_url"
  } >"$staged"

  if ! write_tenant_file_atomic "$name" "$env_path" 600 <"$staged"; then
    rm -f -- "$staged"
    return 1
  fi
  rm -f -- "$staged"
  say "pebble configured for tenant '$name' at $env_path (model backend $base_url)"
  if worker_egress_enabled "$name"; then
    say "worker egress: $base_url is derived into $name's allowlist; restart the tenant to apply the static host mapping"
  fi

  local container_name="lunarwing-pebble-$name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null 2>&1; then
    say "note: restart the pebble worker to pick up new config:"
    say "  sudo $0 stop-tenant $name && sudo $0 start-tenant $name"
  fi
}

# ── OpenCode worker container ──────────────────────────────────────────────────

configure_opencode() {
  local name="$1"
  local model="${2:-}"
  local base_url="${3:-}"

  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  [[ -n "$model" || -n "$base_url" ]] \
    || die "configure-opencode: pass --model <model> and/or --base-url <url>"
  [[ -z "$base_url" ]] || validate_llm_url "$base_url" "--base-url"

  local env_path
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path (run add-tenant first)"
  # WI#390 (IY-4): value reads come from ONE root-private snapshot taken as
  # the tenant — root never resolves the tenant-writable path, so a symlink
  # present for the read window dies here instead of leaking another
  # tenant's env into this tenant's render.
  local env_snapshot
  _snapshot_tenant_env "$name" "$env_path" env_snapshot

  # Preserve omitted values (configure-opencode2/configure-kimi already do):
  # stripping an unset flag's key used to be harmless while the image baked a
  # reachable default; with the WI#330 placeholder images it bricks the worker.
  local tmp existing_model existing_base_url base_url_source=""
  existing_model="$(_read_env_value "$env_snapshot" OPENCODE_MODEL)"
  existing_base_url="$(_read_env_value "$env_snapshot" OPENCODE_BASE_URL)"
  [[ -n "$model" ]] || model="$existing_model"
  if [[ -z "$base_url" ]]; then
    base_url="$existing_base_url"
    base_url_source="$(_read_env_value "$env_snapshot" OPENCODE_BASE_URL_SOURCE)"
  fi
  tmp="$(mktemp)"
  # Only an explicit URL becomes operator-owned; a model-only update preserves
  # URL provenance so later renders and exports still handle inheritance.
  grep -v -e '^OPENCODE_MODEL=' -e '^OPENCODE_BASE_URL=' -e '^OPENCODE_BASE_URL_SOURCE=' "$env_snapshot" >"$tmp" || true
  [[ -n "$model" ]]    && printf 'OPENCODE_MODEL=%s\n'    "$model"    >>"$tmp"
  [[ -n "$base_url" ]] && printf 'OPENCODE_BASE_URL=%s\n' "$(_quote_env_value "$base_url")" >>"$tmp"
  [[ "$base_url_source" != inherited ]] || printf 'OPENCODE_BASE_URL_SOURCE=inherited\n' >>"$tmp"
  # WI#390: commit through the tenant-side atomic writer — root never opens
  # the tenant-writable env file, so a pre-placed or raced symlink at the
  # destination cannot redirect the write onto an attacker-chosen path.
  if ! write_tenant_file_atomic "$name" "$env_path" 600 <"$tmp"; then
    rm -f -- "$tmp" "$env_snapshot"
    return 1
  fi
  rm -f "$tmp" "$env_snapshot"
  say "opencode LLM overrides written to $env_path for tenant '$name'"

  local container_name="lunarwing-opencode-$name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null 2>&1; then
    say "note: restart the opencode worker to pick up the new config:"
    say "  sudo $0 stop-tenant $name && sudo $0 start-tenant $name"
  fi
}

configure_opencode2() {
  local name="$1"
  local model="${2:-}"
  local base_url="${3:-}"

  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  [[ -n "$model" || -n "$base_url" ]] \
    || die "configure-opencode2: pass --model <model> and/or --base-url <url>"
  [[ -z "$base_url" ]] || validate_llm_url "$base_url" "--base-url"

  local env_path
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path (run add-tenant first)"
  # WI#390 (IY-4): value reads come from ONE root-private snapshot taken as
  # the tenant — see configure_opencode.
  local env_snapshot
  _snapshot_tenant_env "$name" "$env_path" env_snapshot

  local tmp existing_model existing_base_url base_url_source=""
  existing_model="$(_read_env_value "$env_snapshot" OPENCODE2_MODEL)"
  existing_base_url="$(_read_env_value "$env_snapshot" OPENCODE2_BASE_URL)"
  [[ -n "$model" ]] || model="$existing_model"
  if [[ -z "$base_url" ]]; then
    base_url="$existing_base_url"
    base_url_source="$(_read_env_value "$env_snapshot" OPENCODE2_BASE_URL_SOURCE)"
  fi
  tmp="$(mktemp)"
  # Only an explicit URL becomes operator-owned (WI#330).
  grep -v -e '^OPENCODE2_MODEL=' -e '^OPENCODE2_BASE_URL=' -e '^OPENCODE2_BASE_URL_SOURCE=' "$env_snapshot" >"$tmp" || true
  [[ -n "$model" ]]    && printf 'OPENCODE2_MODEL=%s\n'    "$model"    >>"$tmp"
  [[ -n "$base_url" ]] && printf 'OPENCODE2_BASE_URL=%s\n' "$(_quote_env_value "$base_url")" >>"$tmp"
  [[ "$base_url_source" != inherited ]] || printf 'OPENCODE2_BASE_URL_SOURCE=inherited\n' >>"$tmp"
  # WI#390: commit through the tenant-side atomic writer — root never opens
  # the tenant-writable env file, so a pre-placed or raced symlink at the
  # destination cannot redirect the write onto an attacker-chosen path.
  if ! write_tenant_file_atomic "$name" "$env_path" 600 <"$tmp"; then
    rm -f -- "$tmp" "$env_snapshot"
    return 1
  fi
  rm -f "$tmp" "$env_snapshot"
  say "opencode2 LLM overrides written to $env_path for tenant '$name'"

  local container_name="lunarwing-opencode2-$name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null 2>&1; then
    say "note: restart the opencode2 worker to pick up the new config:"
    say "  sudo $0 stop-tenant $name && sudo $0 start-tenant $name"
  fi
}

snapshot_sqlite_database() {  # <source> <destination>
  require_cmd python3
  python3 -I - "$1" "$2" <<'PY'
import sqlite3
import sys
from pathlib import Path

source_path = Path(sys.argv[1]).resolve(strict=True)
destination_path = Path(sys.argv[2])
source = sqlite3.connect(f"{source_path.as_uri()}?mode=ro", uri=True)
destination = sqlite3.connect(destination_path)
try:
    source.backup(destination)
    result = destination.execute("PRAGMA quick_check").fetchall()
    if result != [("ok",)]:
        raise RuntimeError(f"SQLite quick_check failed: {result}")
finally:
    destination.close()
    source.close()
PY
}

initialize_study_notes_state() {  # <tenant> <code home> <state home>
  local name="$1" home="$2" state_home="$3"
  validate_study_notes_path "$state_home" "Study Notes state home"

  local home_real state_real
  home_real="$(readlink -f -- "$home")"
  state_real="$(readlink -m -- "$state_home")"
  [[ "$state_real" != "$home_real" && "$state_real" != "$home_real/"* \
      && "$home_real" != "$state_real/"* ]] \
    || die "Study Notes code and state directories must not overlap"

  if [[ -e "$state_home" ]]; then
    [[ -d "$state_home" ]] || die "Study Notes state home is not a directory: $state_home"
    if [[ -e "$state_home/agent-notes.sqlite3" \
        || -e "$state_home/agent-notes-by-agent" ]]; then
      validate_study_notes_state_home "$state_home"
      return 0
    fi
    [[ -z "$(find "$state_home" -mindepth 1 -maxdepth 1 -print -quit)" ]] \
      || die "Study Notes state home is non-empty but uninitialized: $state_home"
  fi

  local state_parent staged
  state_parent="$(dirname -- "$state_home")"
  mkdir -p "$state_parent"
  staged="$(mktemp -d "$state_parent/.study-notes-state.XXXXXX")"
  if ! snapshot_sqlite_database \
      "$home/agent-notes.sqlite3" "$staged/agent-notes.sqlite3" \
      || ! chmod u+rw,go-rwx "$staged/agent-notes.sqlite3" \
      || ! cp -a "$home/agent-notes-by-agent" "$staged/agent-notes-by-agent" \
      || ! chown -R "$name:$name" "$staged" \
      || ! chmod u+rwx "$staged" \
      || ! find "$staged/agent-notes-by-agent" -type d -exec chmod u+rwx {} +; then
    rm -rf -- "$staged"
    die "failed to seed Study Notes state: $state_home"
  fi
  validate_study_notes_state_home "$staged"
  if [[ -d "$state_home" ]] && ! rmdir -- "$state_home"; then
    rm -rf -- "$staged"
    die "Study Notes state home changed while seeding: $state_home"
  fi
  if ! mv -T -- "$staged" "$state_home"; then
    rm -rf -- "$staged"
    die "failed to install seeded Study Notes state: $state_home"
  fi
}

validate_study_notes_tenant_access() {  # <tenant> <code home> [state home] <write bool>
  local name="$1" home="$2" state_home="$3" allow_write="$4"
  local required
  for required in \
    "$home/study_notes_mcp.py" \
    "$home/memorydb.py" \
    "$home/agent-notes.sqlite3" \
    "$home/skills/study-notes/SKILL.md"; do
    sudo -u "$name" test -r "$required" \
      || die "tenant '$name' cannot read Study Notes file: $required"
  done
  sudo -u "$name" test -x "$home/agent-notes-by-agent" \
    || die "tenant '$name' cannot traverse Study Notes directory: $home/agent-notes-by-agent"

  [[ -n "$state_home" ]] || return 0
  sudo -u "$name" test -r "$state_home/agent-notes.sqlite3" \
    || die "tenant '$name' cannot read Study Notes state database"
  sudo -u "$name" test -x "$state_home/agent-notes-by-agent" \
    || die "tenant '$name' cannot traverse Study Notes state notes"
  [[ "$allow_write" == "true" ]] || return 0
  sudo -u "$name" test -w "$state_home" \
    || die "tenant '$name' cannot write Study Notes state home: $state_home"
  local unwritable
  unwritable="$(sudo -u "$name" find "$state_home/agent-notes-by-agent" \
    -type d ! -writable -print -quit)"
  [[ -z "$unwritable" ]] \
    || die "tenant '$name' cannot write Study Notes state directory: $unwritable"
  if [[ -e "$state_home/agent-notes-by-agent/.study-notes.lock" ]]; then
    sudo -u "$name" test -w "$state_home/agent-notes-by-agent/.study-notes.lock" \
      || die "tenant '$name' cannot write Study Notes lock file"
  fi
}

configure_study_mcp() {  # <tenant> <code home> <allow-write bool> [state home]
  local name="$1" home="$2" allow_write_raw="$3" state_home="${4:-}"

  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  validate_study_notes_home "$home"

  local allow_write=false
  if study_notes_write_enabled "$allow_write_raw"; then
    allow_write=true
  fi
  if [[ -z "$state_home" ]]; then
    state_home="$(tenant_study_notes_state_home "$name")"
  fi
  if [[ "$allow_write" == "true" && -z "$state_home" ]]; then
    state_home="$(tenant_state_dir "$name")/study-notes"
  fi
  if [[ -n "$state_home" ]]; then
    initialize_study_notes_state "$name" "$home" "$state_home"
  fi
  validate_study_notes_tenant_access "$name" "$home" "$state_home" "$allow_write"

  # Rootless Podman cannot relabel a root-owned shared checkout itself.
  if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then
    require_cmd chcon
    chcon -R -t container_file_t -- "$home" \
      || die "failed to label Study Notes checkout for container access: $home"
    if [[ -n "$state_home" ]]; then
      chcon -R -t container_file_t -- "$state_home" \
        || die "failed to label Study Notes state for container access: $state_home"
    fi
  fi

  local env_path tmp env_snapshot
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path (run add-tenant first)"
  # WI#390 (IY-4): the carry-over read comes from ONE root-private snapshot
  # taken as the tenant — see configure_opencode.
  _snapshot_tenant_env "$name" "$env_path" env_snapshot
  tmp="$(mktemp)"
  grep -vE '^(# Shared .*Study Notes MCP|LW2STUDYMCP_(HOME|STATE_HOME|ALLOW_WRITE)=)' \
    "$env_snapshot" > "$tmp" || true
  printf '\n# Shared LunarWing Study Notes MCP\nLW2STUDYMCP_HOME=%s\n' \
    "$home" >> "$tmp"
  [[ -z "$state_home" ]] \
    || printf 'LW2STUDYMCP_STATE_HOME=%s\n' "$state_home" >> "$tmp"
  [[ "$allow_write" != "true" ]] \
    || printf 'LW2STUDYMCP_ALLOW_WRITE=1\n' >> "$tmp"
  # WI#390: commit through the tenant-side atomic writer — root never opens
  # the tenant-writable env file, so a pre-placed or raced symlink at the
  # destination cannot redirect the write onto an attacker-chosen path.
  if ! write_tenant_file_atomic "$name" "$env_path" 600 <"$tmp"; then
    rm -f -- "$tmp" "$env_snapshot"
    return 1
  fi
  rm -f "$tmp" "$env_snapshot"

  say "Study Notes MCP configured for tenant '$name' from $home (write=$allow_write)"
  say "restart tenant to seed core MCP config and recreate opencode worker mount:"
  say "  sudo $0 restart-tenant $name"
}

# Arm the one-shot knowledge seed for a NEWLY created tenant: the daemon
# imports the synced lw2studymcp checkout into the tenant's private knowledge
# store on first boot, then never runs again (state-file marker, existing
# notes skipped). Written only here — the add-tenant path — so existing
# tenants upgraded to a seed-capable binary are never populated, and a later
# configure-study-mcp re-run never (re)arms the seed.
arm_tenant_knowledge_seed() {  # <tenant>
  local name="$1" env_path
  name="$(sanitize_name "$name")"
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path"
  grep -qE '^KNOWLEDGE_SEED_FROM_STUDY_MCP=' "$env_path" && return 0
  # WI#390: append through the tenant-side writer — root never opens the
  # tenant-writable env file, and the commit lands tenant-owned at mode 600.
  printf '\n# One-shot knowledge seed from the synced Study Notes checkout (new tenants only)\nKNOWLEDGE_SEED_FROM_STUDY_MCP=1\n' \
    | _tenant_env_append "$name" "$env_path" \
    || die "could not safely update $env_path"
}

set_tenant_knowledge_sync() {  # <tenant> <true|false>
  local name="$1" enabled="$2" env_path
  name="$(sanitize_name "$name")"
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path"
  [[ -n "$(_env_existing "$env_path" LW2STUDYMCP_HOME)" ]] \
    || die "configure Study Notes MCP before enabling knowledge sync for '$name'"
  case "$enabled" in
    true|false) : ;;
    *) die "knowledge sync state must be true or false" ;;
  esac
  if [[ "$enabled" == "true" ]]; then
    # Install the root-owned source scheduler before committing the tenant
    # opt-in, so a failed scheduler install cannot leave a silently static source.
    ensure_knowledge_source_scheduler
    [[ -n "$(_env_existing "$env_path" KNOWLEDGE_SYNC_CADENCE_HOURS)" ]] \
      || _env_set "$env_path" KNOWLEDGE_SYNC_CADENCE_HOURS 6
    [[ -n "$(_env_existing "$env_path" KNOWLEDGE_SYNC_MAX_RECORDS_PER_RUN)" ]] \
      || _env_set "$env_path" KNOWLEDGE_SYNC_MAX_RECORDS_PER_RUN 500
    [[ -n "$(_env_existing "$env_path" KNOWLEDGE_SYNC_MAX_BYTES_PER_RUN)" ]] \
      || _env_set "$env_path" KNOWLEDGE_SYNC_MAX_BYTES_PER_RUN 10485760
  fi
  _env_set "$env_path" KNOWLEDGE_SYNC_ENABLED "$enabled"
  say "additive knowledge sync for tenant '$name': $enabled"
}

provision_tenant_study_mcp() {  # <tenant> [checkout home]
  # Auto-configuration used by add-tenant --with-study-mcp: always sync the
  # shared checkout to the latest upstream first, then wire it in read-only
  # (core writes stay opt-in via configure-study-mcp --allow-write).
  # Runs in a subshell so a die() inside sync/configure is contained and the
  # caller can treat auto-configuration failure as non-fatal for the tenant.
  local name="$1" home="${2:-}"
  [[ -n "$home" ]] || home="$STUDY_NOTES_DEFAULT_HOME"
  (
    sync_study_notes_checkout "$home"
    configure_study_mcp "$name" "$home" false ""
    arm_tenant_knowledge_seed "$name"
    set_tenant_knowledge_sync "$name" true
  )
}

start_tenant_opencode() {
  local name="$1"
  ensure_container_runtime

  # Record the mount/policy shape even for rootful/OpenRC imperative
  # containers; cap-trim records the WI#400 KW-3 capability trim so existing
  # containers force-recreate onto it.
  local opencode_launch_contract="ssh-agent-dir-ro;cap-trim;non-root-split-v1"
  local -a opencode_userns_args=()
  if [[ "$CONTAINER_RT" == "podman" && "$MT_ROOTLESS" == "true" ]]; then
    opencode_launch_contract="$OPENCODE_ROOTLESS_LAUNCH_CONTRACT"
    opencode_userns_args=(--userns "$OPENCODE_USERNS")
  fi

  local wss_port container_name opencode_dir
  # `|| true`: ports_get returns nonzero for a genuinely unallocated key; under
  # `set -euo pipefail` a bare assignment would abort the whole start-tenant run
  # before the `[[ -z "$wss_port" ]]` skip below (mirrors start_tenant_vision).
  wss_port="$(ports_get "$name" opencode_wss)" || true
  container_name="lunarwing-opencode-$name"
  opencode_dir="${LUNARWING_ROOT}/opencode4lunarwing"

  if [[ -z "$wss_port" ]]; then
    say "no opencode_wss port allocated for $name (skipping opencode worker)"
    return 0
  fi

  if ! _ensure_tenant_image "$name" lunarwing-worker-opencode:latest; then
    say "opencode worker image not available; run 'build-opencode-worker' first"
    return 3
  fi
  # Pin the tenant-store image ID into the container contract: a rebuilt image
  # must force-recreate the container (_worker_launch_contract).
  opencode_launch_contract="$(_worker_launch_contract "$name" lunarwing-worker-opencode:latest "$opencode_launch_contract")"
  prepare_worker_egress "$name" opencode
  local image_user
  image_user="$(_ctr "$name" image inspect --format '{{.Config.User}}' \
    lunarwing-worker-opencode:latest 2>/dev/null || true)"
  case "$image_user" in
    "$OPENCODE_CONTAINER_UID"|"$OPENCODE_CONTAINER_UID:$OPENCODE_CONTAINER_GID") ;;
    *)
      warn_err "opencode worker image has user '$(sanitize_display_value "${image_user:-unset}")', expected $OPENCODE_CONTAINER_UID:$OPENCODE_CONTAINER_GID (WI#454 task default); rebuild it"
      return 3  # WI#469: lane-local image-contract refusal, not fatal auth/runtime failure.
      ;;
  esac

  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
    _wait_user_manager "$name"
    local opencode_service="lunarwing-opencode-${name}.service"
    local quadlet_file
    quadlet_file="$(tenant_quadlet_dir "$name")/lunarwing-opencode-${name}.container"
    render_worker_quadlet "$name" opencode 8443
    _systemctl_user "$name" daemon-reload 2>/dev/null || true
    if ! reconcile_worker_task_quadlet "$name" opencode "$opencode_launch_contract"; then
      return 3
    fi
    if _container_config_changed "$name" "lunarwing-opencode-${name}" "$quadlet_file" "$opencode_launch_contract"; then
      _recreate_quadlet_container "$name" "$opencode_service" "lunarwing-opencode-${name}"
    fi
    # A bad pre-upgrade image can exhaust StartLimitBurst. Loading a fixed image
    # does not clear that systemd lockout, so reset it before the explicit retry.
    _systemctl_user "$name" reset-failed "$opencode_service" >/dev/null 2>&1 || true
    if _systemctl_user "$name" start "$opencode_service" >/dev/null 2>&1; then
      worker_egress_verify_after_start "$name" "lunarwing-opencode-${name}"
      _store_container_hash "$name" "lunarwing-opencode-${name}" "$quadlet_file" "$opencode_launch_contract"
      say "opencode worker ready via quadlet ($opencode_service, WSS port $wss_port)"
    else
      worker_quadlet_start_failed "$name" "$opencode_service" opencode
      return 5
    fi
    return 0
  fi

  prepare_worker_task_launch "$name" opencode
  start_worker_task_container "$name" opencode lunarwing-worker-opencode:latest \
    "$TASK_WORKSPACE_DIR" TASK_USERNS_ARGS TASK_ENV_FLAGS TASK_MOUNTS TASK_RESTART_ARG

  local -a healthcheck_args=()
  if _openrc_podman_uses_init_health; then
    _reconcile_openrc_podman_healthcheck "$name" "$container_name"
    healthcheck_args=(--no-healthcheck)
  fi

  worker_egress_reconcile_container "$name" "$container_name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null; then
    local env_file_for_hash
    env_file_for_hash="$(tenant_env_dir "$name")/lunarwing.env"
    if _container_config_changed \
        "$name" "$container_name" "$env_file_for_hash" "$opencode_launch_contract"; then
      say "config changed for $container_name; force-recreating"
      _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
      _ctr "$name" rm -f "$container_name" >/dev/null 2>&1 || true
    elif _ctr_inspect "$name" -f '{{.State.Running}}' "$container_name" 2>/dev/null | grep -q true; then
      say "opencode worker already running ($container_name, WSS port $wss_port)"
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$opencode_launch_contract"
      _register_worker_unit "$name" opencode
      return 0
    else
      say "starting existing opencode worker container $container_name"
      _ctr "$name" start "$container_name" >/dev/null
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$opencode_launch_contract"
      _register_worker_unit "$name" opencode
      say "opencode worker ready ($container_name, WSS port $wss_port)"
      return 0
    fi
  fi

  if ! _ctr_inspect "$name" "$container_name" &>/dev/null; then
    say "creating opencode worker container $container_name on WSS port $wss_port"

    local tenant_env_path
    tenant_env_path="$(tenant_env_dir "$name")/lunarwing.env"

    local opencode_env_path
    opencode_env_path="$(tenant_env_dir "$name")/opencode.env"

    local env_flags=()
    if [[ -f "$tenant_env_path" ]]; then
      # WI#423: these values cross into `podman inspect` — take them from one
      # tenant-side snapshot (the scoped-token resolver does its own per-key
      # tenant-side read) so a symlinked lunarwing.env cannot leak another
      # tenant's LLM key into this worker's container.
      local env_snapshot
      _snapshot_tenant_env "$name" "$tenant_env_path" env_snapshot
      local agent_token
      # Run-166 LF-2: a resolver refusal is fatal — without this check the
      # subshell die would leave agent_token empty, the env flag would be
      # dropped, and the opencode bridge would run with auth disabled on its
      # loopback port. The snapshot is released before dying.
      if ! agent_token="$(resolve_worker_auth_token "$name" "$tenant_env_path")"; then
        rm -f -- "$env_snapshot"
        die "could not resolve the scoped worker credential for tenant '$name'"
      fi
      [[ -n "$agent_token" ]] && env_flags+=(-e "AGENT_AUTH_TOKEN=$agent_token")

      local llm_api_key
      llm_api_key="$(_read_env_value "$env_snapshot" LLM_API_KEY)"
      [[ -n "$llm_api_key" ]] && env_flags+=(-e "TENSORZERO_API_KEY=$llm_api_key")

      local opencode_model opencode_base_url
      opencode_model="$(_read_env_value "$env_snapshot" OPENCODE_MODEL)"
      [[ -n "$opencode_model" ]] && env_flags+=(-e "OPENCODE_MODEL=$opencode_model")
      opencode_base_url="$(_read_env_value "$env_snapshot" OPENCODE_BASE_URL)"
      [[ -n "$opencode_base_url" ]] && env_flags+=(-e "OPENCODE_BASE_URL=$opencode_base_url")
      rm -f -- "$env_snapshot"
    fi

    if [[ -f "$opencode_env_path" ]]; then
      env_flags+=(--env-file "$opencode_env_path")
    fi

    local study_notes_home study_notes_state_home study_notes_allow_write
    local -a study_notes_mount=()
    study_notes_home="$(tenant_study_notes_home "$name")"
    if [[ -n "$study_notes_home" ]]; then
      validate_study_notes_home "$study_notes_home"
      if ! study_notes_sync_home_trusted "$study_notes_home"; then
        # WI#445 LV-8: on rootful runtimes root performs this bind mount (and
        # relabels the source with :z on SELinux hosts) under a path the
        # tenant account chose. An untrusted home mounts nothing — the worker
        # starts without Study Notes.
        say "WARNING: tenant '$name' LW2STUDYMCP_HOME is not trusted for the worker mount: $study_notes_home (expected the operator default or a root-owned directory); worker starts without Study Notes"
        study_notes_home=""
      fi
    fi
    if [[ -n "$study_notes_home" ]]; then
      study_notes_mount=(
        -v "${study_notes_home}:${STUDY_NOTES_CONTAINER_HOME}:ro,z"
        -e "LW2STUDYMCP_HOME=${STUDY_NOTES_CONTAINER_HOME}"
      )
      study_notes_state_home="$(tenant_study_notes_state_home "$name")"
      study_notes_allow_write="$(tenant_study_notes_allow_write "$name")"
      if study_notes_write_enabled "$study_notes_allow_write"; then
        [[ -n "$study_notes_state_home" ]] \
          || die "Study Notes write mode requires LW2STUDYMCP_STATE_HOME"
      fi
      if [[ -n "$study_notes_state_home" ]]; then
        validate_study_notes_state_home "$study_notes_state_home"
        study_notes_mount+=(
          -v "${study_notes_state_home}:${STUDY_NOTES_CONTAINER_STATE_HOME}:ro,z"
          -e "LW2STUDYMCP_STATE_HOME=${STUDY_NOTES_CONTAINER_STATE_HOME}"
        )
      fi
    fi

    local workspace_dir
    workspace_dir="$(prepare_worker_workspace "$name" opencode)" \
      || die "unsafe opencode workspace for tenant '$name'"

    local -a restart_arg=()
    [[ "$MT_ROOTLESS" == "true" ]] || restart_arg=(--restart unless-stopped)
    local -a health_publish=()
    local host_health_port
    host_health_port="$(ports_get "$name" opencode_health)" || true
    [[ -n "$host_health_port" ]] && health_publish=(-p "127.0.0.1:${host_health_port}:8443")
    _ctr "$name" run -d \
      --name "$container_name" \
      "${healthcheck_args[@]}" \
      "${opencode_userns_args[@]}" \
      --user "$(worker_bridge_uid opencode):$OPENCODE_CONTAINER_GID" \
      --security-opt no-new-privileges \
      --cap-drop ALL \
      -e LUNARWING_CONTAINER_ROLE=split-bridge \
      -e LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy \
      -e LUNARWING_WORKER_ID="worker-opencode-${name}" \
      -e WS_PORT="$wss_port" \
      -e HEALTH_PORT="8443" \
      -e OPENCODE_MODE=websocket \
      -e WS_ROLE=server \
      -e WS_BIND_HOST=0.0.0.0 \
      -e WS_PATH=/ws/agent \
      "${env_flags[@]}" \
      "${TASK_WORKSPACE_ARGS[@]}" \
      -p "127.0.0.1:${wss_port}:${wss_port}" \
      "${health_publish[@]}" \
      -v "$workspace_dir:/workspace:z" \
      -v "$(worker_ipc_volume_name opencode "$name"):/run/lunarwing-shared:z" \
      "${restart_arg[@]}" \
      "${WORKER_EGRESS_LAUNCH_ARGS[@]}" \
      --label "lunarwing.egress=$(worker_egress_network_name "$name")" \
      --label "lunarwing.worker-role=bridge" \
      lunarwing-worker-opencode:latest \
      --mode websocket >/dev/null
    _store_container_hash \
      "$name" "$container_name" "$(tenant_env_dir "$name")/lunarwing.env" \
      "$opencode_launch_contract"
  fi

  _register_worker_unit "$name" opencode
  say "opencode worker ready ($container_name, WSS port $wss_port)"
}

stop_tenant_opencode() {
  local name="$1"
  if _tenant_stop_skips_missing_account "$name" opencode; then
    return 0
  fi

  local container_name="lunarwing-opencode-$name"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "openrc" && -f "$OPENRC_INITD_DIR/${container_name}" ]]; then
    _openrc_stop_worker_nondestructive "$container_name"
    say "opencode worker stopped ($container_name)"
  elif [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    # Quadlet owns the container: stop the unit, not the container, or
    # Restart=on-failure resurrects it (goal #10; pebble parity from WI#128).
    if _systemctl_user "$name" stop "${container_name}.service" >/dev/null 2>&1 \
        || _ctr "$name" stop "$container_name" >/dev/null 2>&1; then
      say "opencode worker stopped ($container_name)"
    fi
  elif _ctr_inspect "$name" "$container_name" &>/dev/null; then
    _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
    say "opencode worker stopped ($container_name)"
  fi
  stop_worker_task_container "$name" opencode
}

start_tenant_opencode2() {
  local name="$1"
  ensure_container_runtime

  # Record the mount policy even for rootful/OpenRC imperative containers.
  local launch_contract="ssh-agent-dir-ro;non-root-split-v1"
  local -a userns_args=()
  if [[ "$CONTAINER_RT" == "podman" && "$MT_ROOTLESS" == "true" ]]; then
    launch_contract="$OPENCODE2_ROOTLESS_LAUNCH_CONTRACT"
    userns_args=(--userns "$OPENCODE2_USERNS")
  fi

  local wss_port container_name worker_dir
  wss_port="$(ports_get "$name" opencode2_wss)" || true
  container_name="lunarwing-opencode2-$name"
  worker_dir="${LUNARWING_ROOT}/opencode2.4lunarwing"

  if [[ -z "$wss_port" ]]; then
    say "no opencode2_wss port allocated for $name (skipping opencode2 worker)"
    return 0
  fi

  if ! _ensure_tenant_image "$name" lunarwing-worker-opencode2:latest; then
    say "opencode2 worker image not available; run 'build-opencode2-worker' first"
    return 3
  fi
  # Pin the tenant-store image ID into the container contract: a rebuilt image
  # must force-recreate the container (_worker_launch_contract).
  launch_contract="$(_worker_launch_contract "$name" lunarwing-worker-opencode2:latest "$launch_contract")"
  prepare_worker_egress "$name" opencode2
  local image_user
  image_user="$(_ctr "$name" image inspect --format '{{.Config.User}}' \
    lunarwing-worker-opencode2:latest 2>/dev/null || true)"
  case "$image_user" in
    "$OPENCODE2_CONTAINER_UID"|"$OPENCODE2_CONTAINER_UID:$OPENCODE2_CONTAINER_GID") ;;
    *)
      warn_err "opencode2 worker image has user '$(sanitize_display_value "${image_user:-unset}")', expected $OPENCODE2_CONTAINER_UID:$OPENCODE2_CONTAINER_GID (WI#454 task default); rebuild it"
      return 3
      ;;
  esac

  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
    _wait_user_manager "$name"
    local service="lunarwing-opencode2-${name}.service"
    local quadlet_file
    quadlet_file="$(tenant_quadlet_dir "$name")/lunarwing-opencode2-${name}.container"
    render_worker_quadlet "$name" opencode2 8443
    _systemctl_user "$name" daemon-reload 2>/dev/null || true
    if ! reconcile_worker_task_quadlet "$name" opencode2 "$launch_contract"; then
      return 3
    fi
    if _container_config_changed "$name" "lunarwing-opencode2-${name}" "$quadlet_file" "$launch_contract"; then
      _recreate_quadlet_container "$name" "$service" "lunarwing-opencode2-${name}"
    fi
    _systemctl_user "$name" reset-failed "$service" >/dev/null 2>&1 || true
    if _systemctl_user "$name" start "$service" >/dev/null 2>&1; then
      worker_egress_verify_after_start "$name" "lunarwing-opencode2-${name}"
      _store_container_hash "$name" "lunarwing-opencode2-${name}" "$quadlet_file" "$launch_contract"
      say "opencode2 worker ready via quadlet ($service, WSS port $wss_port)"
    else
      worker_quadlet_start_failed "$name" "$service" opencode2
      return 5
    fi
    return 0
  fi

  prepare_worker_task_launch "$name" opencode2
  start_worker_task_container "$name" opencode2 lunarwing-worker-opencode2:latest \
    "$TASK_WORKSPACE_DIR" TASK_USERNS_ARGS TASK_ENV_FLAGS TASK_MOUNTS TASK_RESTART_ARG

  local -a healthcheck_args=()
  if _openrc_podman_uses_init_health; then
    _reconcile_openrc_podman_healthcheck "$name" "$container_name"
    healthcheck_args=(--no-healthcheck)
  fi

  worker_egress_reconcile_container "$name" "$container_name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null; then
    local env_file_for_hash
    env_file_for_hash="$(tenant_env_dir "$name")/lunarwing.env"
    if _container_config_changed \
        "$name" "$container_name" "$env_file_for_hash" "$launch_contract"; then
      say "config changed for $container_name; force-recreating"
      _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
      _ctr "$name" rm -f "$container_name" >/dev/null 2>&1 || true
    elif _ctr_inspect "$name" -f '{{.State.Running}}' "$container_name" 2>/dev/null | grep -q true; then
      say "opencode2 worker already running ($container_name, WSS port $wss_port)"
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$launch_contract"
      _register_worker_unit "$name" opencode2
      return 0
    else
      say "starting existing opencode2 worker container $container_name"
      _ctr "$name" start "$container_name" >/dev/null
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$launch_contract"
      _register_worker_unit "$name" opencode2
      say "opencode2 worker ready ($container_name, WSS port $wss_port)"
      return 0
    fi
  fi

  if ! _ctr_inspect "$name" "$container_name" &>/dev/null; then
    say "creating opencode2 worker container $container_name on WSS port $wss_port"

    local tenant_env_path
    tenant_env_path="$(tenant_env_dir "$name")/lunarwing.env"

    local worker_env_path
    worker_env_path="$(tenant_env_dir "$name")/opencode2.env"

    local -a env_flags=()
    if [[ -f "$tenant_env_path" ]]; then
      # WI#423: same tenant-side snapshot as the opencode lane — the LLM key
      # and model values land in `podman inspect` for this container.
      local env_snapshot
      _snapshot_tenant_env "$name" "$tenant_env_path" env_snapshot
      local agent_token
      # Run-166 LF-2: same fail-closed shape as the opencode lane above —
      # refuse instead of starting the bridge without its credential.
      if ! agent_token="$(resolve_worker_auth_token "$name" "$tenant_env_path")"; then
        rm -f -- "$env_snapshot"
        die "could not resolve the scoped worker credential for tenant '$name'"
      fi
      [[ -n "$agent_token" ]] && env_flags+=(-e "AGENT_AUTH_TOKEN=$agent_token")

      local llm_api_key
      llm_api_key="$(_read_env_value "$env_snapshot" LLM_API_KEY)"
      [[ -n "$llm_api_key" ]] && env_flags+=(-e "TENSORZERO_API_KEY=$llm_api_key")

      local oc2_model oc2_base_url
      oc2_model="$(_read_env_value "$env_snapshot" OPENCODE2_MODEL)"
      [[ -n "$oc2_model" ]] && env_flags+=(-e "OPENCODE2_MODEL=$oc2_model")
      oc2_base_url="$(_read_env_value "$env_snapshot" OPENCODE2_BASE_URL)"
      [[ -n "$oc2_base_url" ]] && env_flags+=(-e "OPENCODE2_BASE_URL=$oc2_base_url")
      rm -f -- "$env_snapshot"
    fi

    if [[ -f "$worker_env_path" ]]; then
      env_flags+=(--env-file "$worker_env_path")
    fi

    local workspace_dir
    workspace_dir="$(prepare_worker_workspace "$name" opencode2)" \
      || die "unsafe opencode2 workspace for tenant '$name'"

    local -a restart_arg=()
    [[ "$MT_ROOTLESS" == "true" ]] || restart_arg=(--restart unless-stopped)
    local -a health_publish=()
    local host_health_port
    host_health_port="$(ports_get "$name" opencode2_health)" || true
    [[ -n "$host_health_port" ]] && health_publish=(-p "127.0.0.1:${host_health_port}:8443")
    _ctr "$name" run -d \
      --name "$container_name" \
      "${healthcheck_args[@]}" \
      "${userns_args[@]}" \
      --user "$(worker_bridge_uid opencode2):$OPENCODE2_CONTAINER_GID" \
      --security-opt no-new-privileges \
      --cap-drop ALL \
      -e LUNARWING_CONTAINER_ROLE=split-bridge \
      -e LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy \
      -e LUNARWING_WORKER_ID="worker-opencode2-${name}" \
      -e WS_PORT="$wss_port" \
      -e HEALTH_PORT="8443" \
      -e OPENCODE_MODE=websocket \
      -e WS_ROLE=server \
      -e WS_BIND_HOST=0.0.0.0 \
      -e WS_PATH=/ws/agent \
      "${env_flags[@]}" \
      "${TASK_WORKSPACE_ARGS[@]}" \
      -p "127.0.0.1:${wss_port}:${wss_port}" \
      "${health_publish[@]}" \
      -v "$workspace_dir:/workspace:z" \
      -v "$(worker_ipc_volume_name opencode2 "$name"):/run/lunarwing-shared:z" \
      "${restart_arg[@]}" \
      "${WORKER_EGRESS_LAUNCH_ARGS[@]}" \
      --label "lunarwing.egress=$(worker_egress_network_name "$name")" \
      --label "lunarwing.worker-role=bridge" \
      lunarwing-worker-opencode2:latest \
      --mode websocket >/dev/null
    _store_container_hash \
      "$name" "$container_name" "$(tenant_env_dir "$name")/lunarwing.env" \
      "$launch_contract"
  fi

  _register_worker_unit "$name" opencode2
  say "opencode2 worker ready ($container_name, WSS port $wss_port)"
}

stop_tenant_opencode2() {
  local name="$1"
  if _tenant_stop_skips_missing_account "$name" opencode2; then
    return 0
  fi

  local container_name="lunarwing-opencode2-$name"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "openrc" && -f "$OPENRC_INITD_DIR/${container_name}" ]]; then
    _openrc_stop_worker_nondestructive "$container_name"
    say "opencode2 worker stopped ($container_name)"
  elif [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    # Quadlet owns the container: stop the unit, not the container, or
    # Restart=on-failure resurrects it (goal #10; pebble parity from WI#128).
    if _systemctl_user "$name" stop "${container_name}.service" >/dev/null 2>&1 \
        || _ctr "$name" stop "$container_name" >/dev/null 2>&1; then
      say "opencode2 worker stopped ($container_name)"
    fi
  elif _ctr_inspect "$name" "$container_name" &>/dev/null; then
    _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
    say "opencode2 worker stopped ($container_name)"
  fi
  stop_worker_task_container "$name" opencode2
}
# ── Kimi Code worker container ────────────────────────────────────────────────

# WI#453 (WI#446 closeout): the workspace sits inside the tenant-controlled
# ~/lunarwing tree, so the historical root `mkdir -p` + unbounded `chown -R`
# followed a tenant-planted symlink at any owned component into arbitrary
# host territory — the same root-follows-tenant-path class WI#446 eliminated
# everywhere else. Validate the path first (darkirc_path_components_safe
# refuses non-absolute paths and any symlinked component outright), then
# create the directory AS the tenant (sudo -u <tenant> mkdir -p, or a plain
# mkdir -p when mt-admin already runs as the tenant), then refuse a
# symlinked or foreign-owned path here. Rootful runtimes still need the
# bind mount handed to the image uid, so the chown runs only after that
# validation, bounded with --no-dereference so the walk never follows a
# symlink (GNU chown: -h affects symlinks themselves; -R with it does not
# follow). Rootless keep-id maps the tenant identity, so no chown at all.
# NO-2/NO-3 (run-203 review of !1880) + NR-1/NR-2 (run-206 review of !1887):
# the leaf-uid gate accepts exactly two owners — the tenant root uid (a fresh
# leaf, and every rootless leaf) and, on rootful hosts only, this lane's
# container uid (a leaf handed over by an earlier rootful call, which never
# restores tenant ownership). Any other owner, such as another lane's
# workspace renamed into this slot, is refused before the chown. On rootful
# hosts, after `cd` enters the workspace and pins `.`, root re-verifies where
# it landed (`pwd -P` must equal `$workspace_dir` and `stat -c %u .` must
# still be one of the two accepted owners) before any chown or chmod runs,
# closing the swap window between the pre-cd path checks and `cd` (NR-1).
# The mode is then set by root on `.` inside that verified `cd`: the tenant
# no longer owns the leaf after the chown, so tenant_chmod would fail EPERM
# on its first call (NO-2). Rootless keeps tenant_chmod — chmod follows
# symlinks, and root has no business touching a mode under a tenant-writable
# parent (WI#390).
prepare_worker_workspace() {
  local name="$1" worker="$2" lw_root workspace_dir container_uid container_gid
  lw_root="$(tenant_lw_root "$name")"
  workspace_dir="$lw_root/${worker}-workspace"
  # The component walk runs FIRST: a symlinked ancestor (including lw_root
  # itself) must refuse before anything is created behind the link. Root
  # creating a directory through the tenant-controlled ~/lunarwing chain
  # follows a tenant-planted symlink component (WI#453, the WI#446 class);
  # creating AS the tenant owns the leaf outright instead.
  if ! darkirc_path_components_safe "$workspace_dir"; then
    printf 'error: unsafe %s workspace path: %s\n' "$worker" "$workspace_dir" >&2
    return 1
  fi
  if [[ "$(id -un)" == "$name" ]]; then
    mkdir -p -- "$workspace_dir" || return 1
  else
    sudo -u "$name" mkdir -p -- "$workspace_dir" || return 1
  fi
  if [[ ! -d "$workspace_dir" || -L "$workspace_dir" ]]; then
    printf 'error: %s workspace is not a plain directory: %s\n' "$worker" "$workspace_dir" >&2
    return 1
  fi

  case "$worker" in
    opencode)
      container_uid="$OPENCODE_CONTAINER_UID"
      container_gid="$OPENCODE_CONTAINER_GID"
      ;;
    kimi)
      container_uid="$KIMI_CONTAINER_UID"
      container_gid="$KIMI_CONTAINER_GID"
      ;;
    opencode2)
      container_uid="$OPENCODE2_CONTAINER_UID"
      container_gid="$OPENCODE2_CONTAINER_GID"
      ;;
    pebble)
      container_uid="$PEBBLE_CONTAINER_UID"
      container_gid="$PEBBLE_CONTAINER_GID"
      ;;
    lunardepth)
      container_uid="$LUNARDEPTH_CONTAINER_UID"
      container_gid="$LUNARDEPTH_CONTAINER_GID"
      ;;
    *) die "unsupported private worker workspace: $worker" ;;
  esac

  # Ownership is checked against the tenant root dir — provisioned
  # tenant-owned by create_tenant_user — rather than by resolving the
  # account's uid, so the check also holds for fixture tenants with no
  # passwd entry (same posture as prepare_pebble_workspace). NO-3: a
  # rootful leaf from an earlier call is container-uid-owned (the chown
  # below never restores tenant ownership), so exactly that second owner
  # is accepted there; anything else — e.g. another lane's workspace
  # renamed into this slot — is refused before any chown runs.
  local leaf_uid root_uid leaf_owner_ok=no
  leaf_uid="$(stat -c %u "$workspace_dir" 2>/dev/null || printf -- -1)"
  root_uid="$(stat -c %u "$lw_root" 2>/dev/null || printf -- -2)"
  if [[ "$leaf_uid" == "$root_uid" ]]; then
    leaf_owner_ok=yes
  elif [[ "$MT_ROOTLESS" != "true" && "$leaf_uid" == "$container_uid" ]]; then
    leaf_owner_ok=yes
  fi
  if [[ "$leaf_owner_ok" != yes ]]; then
    printf 'error: %s workspace not owned like the tenant root: %s\n' "$worker" "$workspace_dir" >&2
    return 1
  fi

  if [[ "$MT_ROOTLESS" != "true" ]]; then
    # Rootful runtimes do not apply keep-id, so bind mounts must use image
    # IDs. The directory is verified plain and owner-checked above. MI-3
    # (run-186 review) + NR-1/NR-2 (run-206 review): cd into the directory
    # to pin `.`, then verify the physical path entered (`pwd -P` equals
    # `$workspace_dir`) and re-check `.`'s owner before any chown or chmod
    # runs, so a symlink or foreign-dir swap between the pre-cd checks and
    # `cd` is refused. Use --no-dereference throughout. On first creation
    # the directory is empty, so chown only the top node (not -R); when
    # content exists, use a single batched find -exec (MV-3: the per-entry
    # stat+chown loop cost seconds per thousand entries; one find -exec
    # does the same skip rule in 0.1s on a 10K-entry tree). Skip regular
    # files with a link count above 1 so a tenant-planted hard link to an
    # outside file keeps its owner (the run-170 LP-9 class).
    # MV-4: save and restore the caller's working directory so the cd
    # into the workspace does not leak to the caller.
    local _save_pwd landed_uid
    _save_pwd="$PWD"
    if ! command cd -- "$workspace_dir" 2>/dev/null; then
      printf 'error: cannot enter %s workspace: %s\n' "$worker" "$workspace_dir" >&2
      return 1
    fi
    landed_uid="$(stat -c %u . 2>/dev/null || printf -- -1)"
    if [[ "$(pwd -P 2>/dev/null || true)" != "$workspace_dir" ]] \
        || { [[ "$landed_uid" != "$root_uid" ]] && [[ "$landed_uid" != "$container_uid" ]]; }; then
      command cd -- "$_save_pwd" 2>/dev/null || true
      printf 'error: %s workspace redirected or changed owner on enter: %s\n' "$worker" "$workspace_dir" >&2
      return 1
    fi
    # WI#461: both chown steps must be guarded. Bare commands under
    # set -euo pipefail are neither a clean refusal nor a guaranteed
    # abort: in a direct caller context a failure kills the whole
    # mt-admin run from inside the function, while in a suppressed-
    # errexit context (`cmd || status=$?`) the same failure is silently
    # swallowed and the bind mount reaches the container with the
    # wrong owner. Wrapping both makes every caller see a clean rc-1
    # refusal instead. Restore PWD on every exit path (MV-4).
    if ! chown --no-dereference "$container_uid:$container_gid" .; then
      command cd -- "$_save_pwd" 2>/dev/null || true
      printf 'error: cannot chown %s workspace root: %s\n' "$worker" "$workspace_dir" >&2
      return 1
    fi
    if ! find . -mindepth 1 ! \( -type f -links +1 \) \
      -exec chown --no-dereference "$container_uid:$container_gid" {} +; then
      command cd -- "$_save_pwd" 2>/dev/null || true
      printf 'error: cannot chown %s workspace contents: %s\n' "$worker" "$workspace_dir" >&2
      return 1
    fi
    # NO-2: the leaf is container-uid-owned now, so the tenant can no
    # longer chmod it (tenant_chmod would fail EPERM on the first call).
    # Root sets the mode on the directory it already entered and verified;
    # `.` is that directory itself, so no symlink can be followed.
    if ! chmod 2770 .; then
      command cd -- "$_save_pwd" 2>/dev/null || true
      printf 'error: cannot set %s workspace mode: %s\n' "$worker" "$workspace_dir" >&2
      return 1
    fi
    command cd -- "$_save_pwd" 2>/dev/null || true
  else
    tenant_chmod "$name" 2770 "$workspace_dir" || return 1
  fi
  printf '%s\n' "$workspace_dir"
}

# WI#390/WI#453 path validation is shared with the other worker lanes. WI#454
# additionally needs the setgid 2770 root so the non-root bridge and task
# containers can both create and write files through their shared group.
prepare_pebble_workspace() {
  prepare_worker_workspace "$1" pebble
}

write_kimi_runtime_env() {
  local name="$1" source_path target_path key value staged
  source_path="$(tenant_env_dir "$name")/lunarwing.env"
  target_path="$(tenant_env_dir "$name")/kimi-runtime.env"
  # Generate the complete runtime env in root-private staging first: a failed
  # source read or token resolution must leave any existing target untouched
  # instead of publishing the partial stream (die() only exits this subshell).
  staged="$(mktemp)" || return 1
  if ! (
    for key in KIMI_MODEL KIMI_BASE_URL KIMI_API_KEY KIMI_CODE_LLM_HEADERS_TIMEOUT_MS; do
      value="$(read_tenant_env_value "$name" "$source_path" "$key")" || exit 1
      [[ "$value" != *$'\n'* && "$value" != *$'\r'* ]] \
        || die "$key cannot contain a newline"
      [[ -z "$value" ]] || printf '%s=%s\n' "$key" "$value"
    done

    value="$(resolve_worker_auth_token "$name" "$source_path")" || exit 1
    [[ -n "$value" ]] \
      || die "Kimi worker requires WORKER_AUTH_TOKEN (or GATEWAY_AUTH_TOKEN)"
    # Worker bridge expects AGENT_AUTH_TOKEN, not the daemon's env variable name.
    printf 'AGENT_AUTH_TOKEN=%s\n' "$value"
  ) >"$staged" || ! write_tenant_file_atomic "$name" "$target_path" 600 <"$staged"; then
    rm -f -- "$staged"
    return 1
  fi
  rm -f -- "$staged"
  printf '%s\n' "$target_path"
}

configure_kimi() {
  local name="$1"
  local model="${2:-}"
  local base_url="${3:-}"
  local api_key="${4:-}"

  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  [[ -n "$model" || -n "$base_url" || -n "$api_key" ]] \
    || die "configure-kimi: pass --model <model>, --base-url <url>, or --api-key-file <path>"
  [[ -z "$base_url" ]] || validate_llm_url "$base_url" "--base-url"

  local env_path
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  [[ -f "$env_path" ]] || die "env file not found: $env_path (run add-tenant first)"
  # WI#390 (IY-4): value reads come from ONE root-private snapshot taken as
  # the tenant — see configure_opencode.
  local env_snapshot
  _snapshot_tenant_env "$name" "$env_path" env_snapshot

  local tmp existing_model existing_base_url existing_api_key base_url_source=""
  existing_model="$(_read_env_value "$env_snapshot" KIMI_MODEL)"
  existing_base_url="$(_read_env_value "$env_snapshot" KIMI_BASE_URL)"
  existing_api_key="$(_read_env_value "$env_snapshot" KIMI_API_KEY)"
  [[ -n "$model" ]] || model="$existing_model"
  if [[ -z "$base_url" ]]; then
    base_url="$existing_base_url"
    base_url_source="$(_read_env_value "$env_snapshot" KIMI_BASE_URL_SOURCE)"
  fi
  [[ -n "$api_key" ]] || api_key="$existing_api_key"
  tmp="$(mktemp)"
  # Model/API-key-only updates retain URL provenance; only --base-url takes
  # ownership of an inherited endpoint (WI#330).
  grep -v -e '^KIMI_MODEL=' -e '^KIMI_BASE_URL=' -e '^KIMI_BASE_URL_SOURCE=' -e '^KIMI_API_KEY=' "$env_snapshot" >"$tmp" || true
  [[ -n "$model" ]]    && printf 'KIMI_MODEL=%s\n'    "$model"    >>"$tmp"
  [[ -n "$base_url" ]] && printf 'KIMI_BASE_URL=%s\n' "$(_quote_env_value "$base_url")" >>"$tmp"
  [[ "$base_url_source" != inherited ]] || printf 'KIMI_BASE_URL_SOURCE=inherited\n' >>"$tmp"
  [[ -n "$api_key" ]] \
    && printf 'KIMI_API_KEY=%s\n' "$(_quote_env_value "$api_key")" >>"$tmp"
  # WI#390: commit through the tenant-side atomic writer — root never opens
  # the tenant-writable env file, so a pre-placed or raced symlink at the
  # destination cannot redirect the write onto an attacker-chosen path.
  if ! write_tenant_file_atomic "$name" "$env_path" 600 <"$tmp"; then
    rm -f -- "$tmp" "$env_snapshot"
    return 1
  fi
  rm -f "$tmp" "$env_snapshot"
  say "kimi LLM overrides written to $env_path for tenant '$name'"

  local container_name="lunarwing-kimi-$name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null 2>&1; then
    say "note: restart the kimi worker to pick up the new config:"
    say "  sudo $0 stop-tenant $name && sudo $0 start-tenant $name"
  fi
}

start_tenant_kimi() {
  local name="$1"
  ensure_container_runtime

  # cap-trim records the WI#400 KW-3 capability trim so existing rootful
  # containers force-recreate onto it.
  local kimi_launch_contract="cap-trim;non-root-split-v1"
  local -a kimi_userns_args=()
  if [[ "$CONTAINER_RT" == "podman" && "$MT_ROOTLESS" == "true" ]]; then
    kimi_launch_contract="$KIMI_ROOTLESS_LAUNCH_CONTRACT"
    kimi_userns_args=(--userns "$KIMI_USERNS")
  fi

  local wss_port container_name kimi_dir
  wss_port="$(ports_get "$name" kimi_wss)" || true
  container_name="lunarwing-kimi-$name"
  kimi_dir="${LUNARWING_ROOT}/kimicode4lunarwing"

  if [[ -z "$wss_port" ]]; then
    say "no kimi_wss port allocated for $name (skipping kimi worker)"
    return 0
  fi

  if ! _ensure_tenant_image "$name" lunarwing-worker-kimi:latest; then
    say "kimi worker image not available; run 'build-kimi-worker' first"
    return 3
  fi
  # Pin the tenant-store image ID into the container contract: a rebuilt image
  # must force-recreate the container (_worker_launch_contract).
  kimi_launch_contract="$(_worker_launch_contract "$name" lunarwing-worker-kimi:latest "$kimi_launch_contract")"
  prepare_worker_egress "$name" kimi
  local image_user
  image_user="$(_ctr "$name" image inspect --format '{{.Config.User}}' \
    lunarwing-worker-kimi:latest 2>/dev/null || true)"
  case "$image_user" in
    "$KIMI_CONTAINER_UID"|"$KIMI_CONTAINER_UID:$KIMI_CONTAINER_GID") ;;
    *)
      warn_err "kimi worker image has user '$(sanitize_display_value "${image_user:-unset}")', expected $KIMI_CONTAINER_UID:$KIMI_CONTAINER_GID (WI#454 task default); rebuild it"
      return 3
      ;;
  esac

  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
    _wait_user_manager "$name"
    local kimi_service="lunarwing-kimi-${name}.service"
    local quadlet_file
    quadlet_file="$(tenant_quadlet_dir "$name")/lunarwing-kimi-${name}.container"
    render_worker_quadlet "$name" kimi 8443
    _systemctl_user "$name" daemon-reload 2>/dev/null || true
    if ! reconcile_worker_task_quadlet "$name" kimi "$kimi_launch_contract"; then
      return 3
    fi
    if _container_config_changed "$name" "lunarwing-kimi-${name}" "$quadlet_file" "$kimi_launch_contract"; then
      _recreate_quadlet_container "$name" "$kimi_service" "lunarwing-kimi-${name}"
    fi
    _systemctl_user "$name" reset-failed "$kimi_service" >/dev/null 2>&1 || true
    if _systemctl_user "$name" start "$kimi_service" >/dev/null 2>&1; then
      worker_egress_verify_after_start "$name" "lunarwing-kimi-${name}"
      _store_container_hash "$name" "lunarwing-kimi-${name}" "$quadlet_file" "$kimi_launch_contract"
      say "kimi worker ready via quadlet ($kimi_service, WSS port $wss_port)"
    else
      worker_quadlet_start_failed "$name" "$kimi_service" kimi
      return 5
    fi
    return 0
  fi

  prepare_worker_task_launch "$name" kimi
  start_worker_task_container "$name" kimi lunarwing-worker-kimi:latest \
    "$TASK_WORKSPACE_DIR" TASK_USERNS_ARGS TASK_ENV_FLAGS TASK_MOUNTS TASK_RESTART_ARG

  local -a healthcheck_args=()
  if _openrc_podman_uses_init_health; then
    _reconcile_openrc_podman_healthcheck "$name" "$container_name"
    healthcheck_args=(--no-healthcheck)
  fi

  worker_egress_reconcile_container "$name" "$container_name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null; then
    local env_file_for_hash
    env_file_for_hash="$(tenant_env_dir "$name")/lunarwing.env"
    if _container_config_changed \
        "$name" "$container_name" "$env_file_for_hash" "$kimi_launch_contract"; then
      say "config changed for $container_name; force-recreating"
      _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
      _ctr "$name" rm -f "$container_name" >/dev/null 2>&1 || true
    elif _ctr_inspect "$name" -f '{{.State.Running}}' "$container_name" 2>/dev/null | grep -q true; then
      say "kimi worker already running ($container_name, WSS port $wss_port)"
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$kimi_launch_contract"
      _register_worker_unit "$name" kimi
      return 0
    else
      say "starting existing kimi worker container $container_name"
      _ctr "$name" start "$container_name" >/dev/null
      _store_container_hash \
        "$name" "$container_name" "$env_file_for_hash" "$kimi_launch_contract"
      _register_worker_unit "$name" kimi
      say "kimi worker ready ($container_name, WSS port $wss_port)"
      return 0
    fi
  fi

  if ! _ctr_inspect "$name" "$container_name" &>/dev/null; then
    say "creating kimi worker container $container_name on WSS port $wss_port"

    local kimi_env_path
    kimi_env_path="$(tenant_env_dir "$name")/kimi.env"

    local runtime_env_path
    runtime_env_path="$(write_kimi_runtime_env "$name")"
    local env_flags=(--env-file "$runtime_env_path")

    if [[ -f "$kimi_env_path" ]]; then
      env_flags+=(--env-file "$kimi_env_path")
    fi

    local workspace_dir
    workspace_dir="$(prepare_worker_workspace "$name" kimi)" \
      || die "unsafe kimi workspace for tenant '$name'"

    local -a restart_arg=()
    [[ "$MT_ROOTLESS" == "true" ]] || restart_arg=(--restart unless-stopped)
    local -a health_publish=()
    local host_health_port
    host_health_port="$(ports_get "$name" kimi_health)" || true
    [[ -n "$host_health_port" ]] && health_publish=(-p "127.0.0.1:${host_health_port}:8443")
    # WI#206 remediation 3: the kimi lane no longer mounts the tenant
    # SSH-agent socket. The worker is an auto-approved headless task executor —
    # forwarded host credentials turn prompt injection into credential use.
    # Tenants needing SSH from worker tasks should use a scoped credential
    # broker, not the shared tenant agent. Other worker lanes keep the mount.
    _ctr "$name" run -d \
      --name "$container_name" \
      "${healthcheck_args[@]}" \
      "${kimi_userns_args[@]}" \
      --user "$(worker_bridge_uid kimi):$KIMI_CONTAINER_GID" \
      --security-opt no-new-privileges \
      --cap-drop ALL \
      -e LUNARWING_CONTAINER_ROLE=split-bridge \
      -e LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy \
      -e LUNARWING_WORKER_ID="worker-kimi-${name}" \
      -e WS_PORT="$wss_port" \
      -e HEALTH_PORT="8443" \
      -e KIMI_MODE=websocket \
      -e WS_ROLE=server \
      -e WS_BIND_HOST=0.0.0.0 \
      -e WS_PATH=/ws/agent \
      "${env_flags[@]}" \
      "${TASK_WORKSPACE_ARGS[@]}" \
      -p "127.0.0.1:${wss_port}:${wss_port}" \
      "${health_publish[@]}" \
      -v "$workspace_dir:/workspace:z" \
      -v "$(worker_ipc_volume_name kimi "$name"):/run/lunarwing-shared:z" \
      "${restart_arg[@]}" \
      "${WORKER_EGRESS_LAUNCH_ARGS[@]}" \
      --label "lunarwing.egress=$(worker_egress_network_name "$name")" \
      --label "lunarwing.worker-role=bridge" \
      lunarwing-worker-kimi:latest \
      --mode websocket >/dev/null
    _store_container_hash \
      "$name" "$container_name" "$(tenant_env_dir "$name")/lunarwing.env" \
      "$kimi_launch_contract"
  fi

  _register_worker_unit "$name" kimi
  say "kimi worker ready ($container_name, WSS port $wss_port)"
}

stop_tenant_kimi() {
  local name="$1"
  if _tenant_stop_skips_missing_account "$name" kimi; then
    return 0
  fi

  local container_name="lunarwing-kimi-$name"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "openrc" && -f "$OPENRC_INITD_DIR/${container_name}" ]]; then
    _openrc_stop_worker_nondestructive "$container_name"
    say "kimi worker stopped ($container_name)"
  elif [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    # Quadlet owns the container: stop the unit, not the container, or
    # Restart=on-failure resurrects it (goal #10; pebble parity from WI#128).
    if _systemctl_user "$name" stop "${container_name}.service" >/dev/null 2>&1 \
        || _ctr "$name" stop "$container_name" >/dev/null 2>&1; then
      say "kimi worker stopped ($container_name)"
    fi
  elif _ctr_inspect "$name" "$container_name" &>/dev/null; then
    _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
    say "kimi worker stopped ($container_name)"
  fi
  stop_worker_task_container "$name" kimi
}

# ── Pebble worker container ──────────────────────────────────────────────────

start_tenant_pebble() {
  local name="$1"
  ensure_container_runtime

  local wss_port container_name
  wss_port="$(ports_get "$name" pebble_wss)" || true
  container_name="lunarwing-pebble-$name"

  if [[ -z "$wss_port" ]]; then
    say "no pebble_wss port allocated for $name (skipping pebble worker)"
    return 0
  fi

  if ! _ensure_tenant_image "$name" lunarwing-worker-pebble:latest; then
    say "pebble worker image not available; run 'build-pebble-worker' first"
    return 3
  fi
  # Pin the tenant-store image ID into the container contract: a rebuilt image
  # must force-recreate the container (_worker_launch_contract). WI#422: the
  # rootful base contract differs from the rootless one so every pre-fix
  # root-running container is recreated once on its next start-tenant, picking
  # up the tenant-uid --user launch below.
  local pebble_launch_contract
  if [[ "$MT_ROOTLESS" == "true" ]]; then
    pebble_launch_contract="$(_worker_launch_contract "$name" lunarwing-worker-pebble:latest "$PEBBLE_ROOTLESS_LAUNCH_CONTRACT")"
  else
    pebble_launch_contract="$(_worker_launch_contract "$name" lunarwing-worker-pebble:latest "$PEBBLE_ROOTFUL_LAUNCH_CONTRACT")"
  fi
  prepare_worker_egress "$name" pebble
  local image_user
  image_user="$(_ctr "$name" image inspect --format '{{.Config.User}}' \
    lunarwing-worker-pebble:latest 2>/dev/null || true)"
  case "$image_user" in
    "$PEBBLE_CONTAINER_UID"|"$PEBBLE_CONTAINER_UID:$PEBBLE_CONTAINER_GID") ;;
    *)
      warn_err "pebble worker image has user '$(sanitize_display_value "${image_user:-unset}")', expected $PEBBLE_CONTAINER_UID:$PEBBLE_CONTAINER_GID (WI#454 task default); rebuild it"
      return 3
      ;;
  esac

  # systemd + rootless podman: Quadlet .container owns the lifecycle (the unit's
  # [Container] spec creates+runs it), so skip the imperative `_ctr run` below.
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
    _wait_user_manager "$name"
    local quadlet_file pebble_service
    pebble_service="lunarwing-pebble-${name}.service"
    quadlet_file="$(tenant_quadlet_dir "$name")/lunarwing-pebble-${name}.container"
    render_worker_quadlet "$name" pebble 8443
    _systemctl_user "$name" daemon-reload 2>/dev/null || true
    if ! reconcile_worker_task_quadlet "$name" pebble "$pebble_launch_contract"; then
      return 3
    fi
    if _container_config_changed "$name" "lunarwing-pebble-${name}" "$quadlet_file" "$pebble_launch_contract"; then
      _recreate_quadlet_container "$name" "$pebble_service" "lunarwing-pebble-${name}"
    fi
    _systemctl_user "$name" reset-failed "$pebble_service" >/dev/null 2>&1 || true
    if _systemctl_user "$name" start "$pebble_service" >/dev/null 2>&1; then
      worker_egress_verify_after_start "$name" "lunarwing-pebble-${name}"
      _store_container_hash "$name" "lunarwing-pebble-${name}" "$quadlet_file" "$pebble_launch_contract"
      say "pebble worker ready via quadlet ($pebble_service, WSS port $wss_port)"
    else
      worker_quadlet_start_failed "$name" "$pebble_service" pebble
      return 5
    fi
    return 0
  fi

  prepare_worker_task_launch "$name" pebble
  start_worker_task_container "$name" pebble lunarwing-worker-pebble:latest \
    "$TASK_WORKSPACE_DIR" TASK_USERNS_ARGS TASK_ENV_FLAGS TASK_MOUNTS TASK_RESTART_ARG

  local -a healthcheck_args=()
  if _openrc_podman_uses_init_health; then
    _reconcile_openrc_podman_healthcheck "$name" "$container_name"
    healthcheck_args=(--no-healthcheck)
  fi

  worker_egress_reconcile_container "$name" "$container_name"
  if _ctr_inspect "$name" "$container_name" &>/dev/null; then
    local env_file_for_hash
    env_file_for_hash="$(tenant_env_dir "$name")/lunarwing.env"
    if _container_config_changed "$name" "$container_name" "$env_file_for_hash" "$pebble_launch_contract"; then
      say "config changed for $container_name; force-recreating"
      _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
      _ctr "$name" rm -f "$container_name" >/dev/null 2>&1 || true
    elif _ctr_inspect "$name" -f '{{.State.Running}}' "$container_name" 2>/dev/null | grep -q true; then
      say "pebble worker already running ($container_name, WSS port $wss_port)"
      _store_container_hash "$name" "$container_name" "$env_file_for_hash" "$pebble_launch_contract"
      _register_worker_unit "$name" pebble
      return 0
    else
      say "starting existing pebble worker container $container_name"
      _ctr "$name" start "$container_name" >/dev/null
      _store_container_hash "$name" "$container_name" "$env_file_for_hash" "$pebble_launch_contract"
      _register_worker_unit "$name" pebble
      say "pebble worker ready ($container_name, WSS port $wss_port)"
      return 0
    fi
  fi

  if ! _ctr_inspect "$name" "$container_name" &>/dev/null; then
    say "creating pebble worker container $container_name on WSS port $wss_port"

    local tenant_env_path
    tenant_env_path="$(tenant_env_dir "$name")/lunarwing.env"

    local pebble_env_path
    pebble_env_path="$(tenant_env_dir "$name")/pebble.env"

    local env_flags=()
    if [[ -f "$tenant_env_path" ]]; then
      local agent_token
      # Run-166 LF-2: fail closed — the pebble bridge runs with auth disabled
      # when AGENT_AUTH_TOKEN is absent (bridge.rs treats empty as disabled).
      if ! agent_token="$(resolve_worker_auth_token "$name" "$tenant_env_path")"; then
        die "could not resolve the scoped worker credential for tenant '$name'"
      fi
      [[ -n "$agent_token" ]] && env_flags+=(-e "AGENT_AUTH_TOKEN=$agent_token")
    fi

    if [[ -f "$pebble_env_path" ]]; then
      env_flags+=(--env-file "$pebble_env_path")
    fi

    local workspace_dir
    # WI#390 (HH-4): tenant-side create/verify/tighten — no root chown/chmod on
    # a tenant-writable path. The || die keeps a refusal fatal under the
    # lifecycle lock's suppressed errexit (the helper runs in a subshell, where
    # its own die would only kill the subshell).
    workspace_dir="$(prepare_pebble_workspace "$name")" \
      || die "unsafe pebble workspace for tenant '$name'"

    # HEALTH_PORT=8443 matches the image's baked HEALTHCHECK (in-container).
    # v8: also publish the tenant's dedicated pebble_health port -> container
    # 8443, so the host self-heal pipeline can probe /health directly.
    local -a restart_arg=()
    [[ "$MT_ROOTLESS" == "true" ]] || restart_arg=(--restart unless-stopped)
    local -a health_publish=()
    local host_health_port
    host_health_port="$(ports_get "$name" pebble_health)" || true
    [[ -n "$host_health_port" ]] && health_publish=(-p "127.0.0.1:${host_health_port}:8443")
    # Rootless keep-id maps the task identity to the tenant account. Rootful
    # hosts use the same image uid/group and setgid workspace instead.
    local -a pebble_userns_args=()
    if [[ "$CONTAINER_RT" == "podman" && "$MT_ROOTLESS" == "true" ]]; then
      pebble_userns_args=(--userns "$PEBBLE_USERNS")
    fi
    _ctr "$name" run -d \
      --name "$container_name" \
      "${healthcheck_args[@]}" \
      "${pebble_userns_args[@]}" \
      --user "$(worker_bridge_uid pebble):$PEBBLE_CONTAINER_GID" \
      --security-opt no-new-privileges \
      --cap-drop ALL \
      -e LUNARWING_CONTAINER_ROLE=split-bridge \
      -e LUNARWING_TOOL_PROXY_DIR=/run/lunarwing-shared/tool-proxy \
      -e LUNARWING_WORKER_ID="worker-pebble-${name}" \
      -e WS_PORT="$wss_port" \
      -e HEALTH_PORT="8443" \
      -e PEBBLE_MODE=websocket \
      -e WS_BIND_HOST=0.0.0.0 \
      -e WS_PATH=/ws/agent \
      "${env_flags[@]}" \
      "${TASK_WORKSPACE_ARGS[@]}" \
      -p "127.0.0.1:${wss_port}:${wss_port}" \
      "${health_publish[@]}" \
      -v "$workspace_dir:/workspace:z" \
      -v "$(worker_ipc_volume_name pebble "$name"):/run/lunarwing-shared:z" \
      "${restart_arg[@]}" \
      "${WORKER_EGRESS_LAUNCH_ARGS[@]}" \
      --label "lunarwing.egress=$(worker_egress_network_name "$name")" \
      --label "lunarwing.worker-role=bridge" \
      lunarwing-worker-pebble:latest >/dev/null
    _store_container_hash "$name" "$container_name" "$(tenant_env_dir "$name")/lunarwing.env" "$pebble_launch_contract"
  fi

  _register_worker_unit "$name" pebble
  say "pebble worker ready ($container_name, WSS port $wss_port)"
}

stop_tenant_pebble() {
  local name="$1"
  if _tenant_stop_skips_missing_account "$name" pebble; then
    return 0
  fi

  local container_name="lunarwing-pebble-$name"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "openrc" && -f "$OPENRC_INITD_DIR/${container_name}" ]]; then
    _openrc_stop_worker_nondestructive "$container_name"
    say "pebble worker stopped ($container_name)"
  elif [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    if _systemctl_user "$name" stop "${container_name}.service" >/dev/null 2>&1 \
        || _ctr "$name" stop "$container_name" >/dev/null 2>&1; then
      say "pebble worker stopped ($container_name)"
    fi
  elif _ctr_inspect "$name" "$container_name" &>/dev/null; then
    _ctr "$name" stop "$container_name" >/dev/null 2>&1 || true
    say "pebble worker stopped ($container_name)"
  fi
  stop_worker_task_container "$name" pebble
}

_remove_tenant_container() {
  local name="$1" container="$2" inspect_out rc=0
  inspect_out="$(_ctr_inspect "$name" "$container" 2>&1)" || rc=$?
  if ((rc != 0)); then
    if _worker_inspect_absent "$container" "$inspect_out"; then
      return 0
    fi
    say "ERROR: cannot inspect tenant container $container before removal: ${inspect_out//$'\n'/ }" >&2
    return 1
  fi
  _ctr "$name" rm -f "$container" >/dev/null 2>&1 \
    || { say "ERROR: failed to stop and remove tenant container $container" >&2; return 1; }
}

remove_tenant_worker_containers() {
  local name="$1" worker container volume volumes
  ensure_container_runtime
  # WI#688: a rootless store without its account cannot be asked; skipping it
  # is safe only once no process of the former uids is left.
  if tenant_rootless_account_gone "$name"; then
    tenant_former_identity_idle "$name" || return 1
    say "skipped worker container removal for $name: the tenant account is gone and no process of its former uids remains"
    return 0
  fi
  for worker in pebble opencode kimi opencode2 lunardepth; do
    _remove_tenant_container "$name" "lunarwing-${worker}-${name}" || return 1
    container="$(worker_task_container_name "$worker" "$name")"
    _remove_tenant_container "$name" "$container" || return 1
  done
  for worker in vision voice; do
    _remove_tenant_container "$name" "lunarwing-${worker}-${name}" || return 1
  done

  volumes="$(_ctr "$name" volume ls --format '{{.Name}}' 2>/dev/null)" \
    || { say "ERROR: cannot list worker IPC volumes for tenant '$name'" >&2; return 1; }
  for worker in pebble opencode kimi opencode2 lunardepth; do
    volume="$(worker_ipc_volume_name "$worker" "$name")"
    if grep -Fqx -- "$volume" <<<"$volumes"; then
      _ctr "$name" volume rm "$volume" >/dev/null 2>&1 \
        || { say "ERROR: failed to remove worker IPC volume $volume" >&2; return 1; }
    fi
  done
}

require_worker_name() {
  case "${1:-}" in
    nanocode) die "Nanocode worker is retired" ;;
    pebble|opencode|kimi|opencode2|lunardepth) ;;
    *) die "unknown worker '${1:-}'; expected pebble, opencode, kimi, opencode2, or lunardepth" ;;
  esac
}

prepare_worker_lifecycle() {
  local name worker
  name="$(sanitize_name "$1")"
  worker="$2"
  require_worker_name "$worker"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  printf '%s %s\n' "$name" "$worker"
}

# Stop both worker units and remove every boot path. Init scripts stay rendered
# so an explicit start-worker can re-enable them without reprovisioning.
openrc_worker_stop_disable() {
  local name="$1" worker="$2" container task_container svc
  container="lunarwing-${worker}-${name}"
  task_container="$(worker_task_container_name "$worker" "$name")"
  for svc in "${container}-sup" "$container" "${task_container}-sup" "$task_container"; do
    if [[ -x "$OPENRC_INITD_DIR/$svc" ]]; then
      _openrc_service "$svc" stop >/dev/null 2>&1 \
        || { say "failed to stop OpenRC service $svc" >&2; return 1; }
    fi
    openrc_service_remove_runlevels "$svc" || return 1
  done
}

start_worker() {
  local prepared name worker
  prepared="$(prepare_worker_lifecycle "$1" "$2")" || return
  read -r name worker <<<"$prepared"
  tenant_worker_enabled "$name" "$worker" \
    || die "worker '$worker' is not enabled for tenant '$name'"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == "openrc" ]]; then
    ports_set_worker_desired_running "$name" "$worker" true
  fi
  "start_tenant_${worker}" "$name"
}

stop_worker() {
  local prepared name worker container service
  prepared="$(prepare_worker_lifecycle "$1" "$2")" || return
  read -r name worker <<<"$prepared"
  container="lunarwing-${worker}-${name}"
  service="${container}.service"
  ensure_container_runtime
  ensure_init_system

  # Without its account a rootless store is unreachable; say so instead of
  # failing silently on the first runtime or user-manager call. The proof is
  # the same one the lane stops use, so a live former identity still refuses.
  if tenant_rootless_account_gone "$name"; then
    _tenant_stop_skips_missing_account "$name" "$worker" || return 1
    say "skipped $worker task container stop for $name: the tenant account is gone and its former identity is proven idle"
    return 0
  fi

  # WI#758 (AFK-1): a dead user manager owns no running unit, so the Unit half
  # of the stop below has nothing to do and no bus to ask. Only that half is
  # skipped: with MT_ROOTLESS=false (Docker or rootful podman) the container
  # was started by the system runtime and outlives the manager, so the runtime
  # stop still has to happen.
  local manager_ok=true
  if [[ "$INIT_SYSTEM" == "systemd" ]] && ! _user_manager_usable "$name"; then
    manager_ok=false
  fi

  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" && "$manager_ok" == "true" ]] \
      && podman_supports_quadlet; then
    _systemctl_user "$name" stop "$service" >/dev/null 2>&1 \
      || _ctr "$name" stop "$container" >/dev/null 2>&1 \
      || die "failed to stop $service"
  elif [[ "$INIT_SYSTEM" == "openrc" ]]; then
    ports_set_worker_desired_running "$name" "$worker" false
    openrc_worker_stop_disable "$name" "$worker" \
      || die "failed to stop and disable OpenRC worker $worker for tenant '$name'"
    # WI#1146: this is a pure existence check, so it must not be able to end
    # the process. A direct `_ctr_inspect` dies on a rootless tenant with no
    # account; the account-gone guard at the top of `stop_worker` only covers
    # tenants whose account is provably gone, and the probe keeps a store that
    # merely cannot be asked from aborting the stop here.
    if [[ ! -x "$OPENRC_INITD_DIR/$container" ]] \
        && _ctr_inspect_probe "$name" "$container"; then
      _ctr "$name" stop "$container" >/dev/null 2>&1 \
        || die "failed to stop container $container"
    fi
  elif _ctr_inspect "$name" "$container" &>/dev/null; then
    _ctr "$name" stop "$container" >/dev/null 2>&1 \
      || die "failed to stop container $container"
  fi
  stop_worker_task_container "$name" "$worker" || die "failed to stop $worker task container"
  say "$worker worker stopped for $name"
}

kill_worker() {
  local prepared name worker container service
  prepared="$(prepare_worker_lifecycle "$1" "$2")" || return
  read -r name worker <<<"$prepared"
  container="lunarwing-${worker}-${name}"
  service="${container}.service"
  ensure_container_runtime
  ensure_init_system

  # Stop supervision before the zero-grace container stop. Otherwise
  # Restart=on-failure/supervise-daemon can resurrect the worker immediately.
  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    _systemctl_user "$name" stop --no-block "$service" >/dev/null 2>&1 || true
  elif [[ "$INIT_SYSTEM" == "openrc" ]]; then
    ports_set_worker_desired_running "$name" "$worker" false
    _openrc_service "${container}-sup" stop >/dev/null 2>&1 || true
    openrc_service_remove_runlevels "${container}-sup" \
      || die "failed to disable OpenRC supervisor ${container}-sup"
    openrc_service_remove_runlevels "$container" \
      || die "failed to disable OpenRC service $container"
  fi

  if _ctr_inspect "$name" "$container" &>/dev/null; then
    _ctr "$name" stop --time 0 "$container" >/dev/null 2>&1 \
      || die "failed to kill container $container"
  fi

  if [[ "$INIT_SYSTEM" == "systemd" && "$MT_ROOTLESS" == "true" ]] \
      && podman_supports_quadlet; then
    _systemctl_user "$name" stop "$service" >/dev/null 2>&1 || true
  elif [[ "$INIT_SYSTEM" == "openrc" && -x "$OPENRC_INITD_DIR/${container}" ]]; then
    _openrc_service "$container" stop >/dev/null 2>&1 || true
  fi
  stop_worker_task_container "$name" "$worker" 0 || die "failed to kill $worker task container"
  say "$worker worker killed and left stopped for $name"
}

restart_worker() {
  stop_worker "$1" "$2"
  start_worker "$1" "$2"
}

# WI#357 control 9: audit listening sockets inside a tenant's running worker
# containers against the worker exposure contract ("workers must never
# self-expose"). In-container, non-loopback binds are expected only on the
# bridge WS port (registry <lane>_wss) and the health port (8443), and only
# as TCP LISTEN — those two are the ports mt-admin publishes to HOST loopback;
# any UDP bind stays an exposure (FC-2). Every published mapping must also
# carry a loopback HostIp. Anything else is reported and fails the
# audit. Read-only: no container or unit state is changed.
#
# Run-79 EI-6 hardening:
#   - an inspect FAILURE is a finding, never a "not running — skipped"
#     (only a genuinely absent container is skipped);
#   - a published mapping with an empty/missing HostIp is all-interfaces
#     (Docker records 0.0.0.0 publishes as "HostIp":""), never "nothing to
#     check";
#   - sockets are read HOST-side from /proc/<container pid>/net — running
#     `cat` inside the untrusted container let a root-in-container agent
#     (pebble) forge the audit output;
#   - UDP listeners are audited too, not only TCP.
_worker_listeners_read() {  # <tenant> <container pid> — host-side netns read
  local name="$1" pid="$2" uid home
  if [[ "$MT_ROOTLESS" == "true" ]]; then
    uid="$(id -u "$name" 2>/dev/null)" || return 1
    home="$(getent passwd "$name" | cut -d: -f6)"
    ( cd / && exec sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" \
        sh -c 'cat /proc/$1/net/tcp /proc/$1/net/tcp6 /proc/$1/net/udp /proc/$1/net/udp6 2>/dev/null' _sh "$pid" ) \
      || true
  else
    cat "/proc/${pid}/net/tcp" "/proc/${pid}/net/tcp6" \
        "/proc/${pid}/net/udp" "/proc/${pid}/net/udp6" 2>/dev/null || true
  fi
}

_worker_inspect_absent() {  # <container> <failed inspect output>
  local container="$1" line
  local absent_re="^(error: |error response from daemon: )*no such (object|container):?[[:space:]]+[\"']?${container}[\"']?[[:space:]]*$"
  while IFS= read -r line; do
    # Match a runtime's missing-container diagnostic, not e.g. an id/sudo
    # failure ('no such user') or a missing /run/user directory (FC-1).
    [[ "${line,,}" =~ $absent_re ]] && return 0
  done <<< "$2"
  return 1
}

worker_listeners() {  # <tenant>
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_container_runtime
  require_cmd jq

  local findings=0 lane container wss_port bindings bad listeners report rc published
  local inspect_out state pid bridge_running decision
  local health_port role
  local -a lanes=(pebble opencode opencode2 kimi lunardepth)
  for lane in "${lanes[@]}"; do
    # WI#994 review ASD-4: the audit's promise is "a published WSS port that
    # nothing in the container binds is a failure", so a lane with no running
    # bridge to inspect must be named unconfirmed — not read as clean.
    bridge_running=false
    for role in bridge task; do
    container="lunarwing-${lane}-${name}"
    [[ "$role" != "task" ]] || container="$(worker_task_container_name "$lane" "$name")"
    rc=0
    inspect_out="$(_ctr_inspect "$name" -f '{{.State.Running}} {{.State.Pid}}' "$container" 2>&1)" || rc=$?
    if ((rc != 0)); then
      if _worker_inspect_absent "$container" "$inspect_out"; then
        say "$lane: not present ($container) — skipped"
        continue
      fi
      say "$lane: $container — INSPECT FAILED (counted as a finding, never a silent skip): ${inspect_out//$'\n'/ }"
      findings=$((findings + 1))
      continue
    fi
    # Runtime warnings may precede the Go-template state line on stderr.
    state="$(grep -m 1 -E '^(true|false) [0-9]+$' <<< "$inspect_out" || true)"
    if [[ -z "$state" ]]; then
      say "$lane: $container — INSPECT FAILED (missing state): ${inspect_out//$'\n'/ }"
      findings=$((findings + 1))
      continue
    fi
    pid="${state#* }"
    state="${state%% *}"
    if [[ "$state" != "true" ]]; then
      say "$lane: not running ($container) — skipped"
      continue
    fi
    wss_port=""
    health_port=0
    if [[ "$role" == "bridge" ]]; then
      bridge_running=true
      wss_port="$(ports_get "$name" "${lane}_wss" 2>/dev/null || true)"
      health_port=8443
    fi
    say "$lane/$role: $container pid $pid"

    # Published mappings: every HostIp must be host loopback. Docker records
    # an all-interfaces publish as "HostIp":"" — treat empty/missing as
    # all-interfaces (run-79 EI-6), never as "nothing to check".
    if ! bindings="$(_ctr_inspect "$name" -f '{{json .HostConfig.PortBindings}}' "$container" 2>/dev/null)"; then
      say "  INSPECT FAILED: could not read PortBindings for $container"
      findings=$((findings + 1))
    elif [[ -n "$bindings" && "$bindings" != "null" ]] \
      || [[ "$bindings" == "null" && "$role" == "bridge" && -n "$wss_port" ]]; then
      # WI#994 review ASM-2: a running bridge whose container publishes no
      # ports reports `null` bindings. With a registry WSS port that is the
      # same quiet state as `{}` — nothing forwards the port — so audit it
      # rather than let the null guard skip it.
      [[ "$bindings" != "null" ]] || bindings='{}'
      bad="$(printf '%s' "$bindings" | jq -r '
        to_entries[] | .key as $port | .value[] |
        (.HostIp // "") as $ip |
        select($ip != "127.0.0.1" and $ip != "::1") |
        ($ip | if . == "" then "0.0.0.0 (empty HostIp — Docker all-interfaces publish)" else . end) as $display |
        "\($port) -> HostIp \($display)"' 2>/dev/null || echo JQ_PARSE_ERROR)"
      if [[ "$bad" == "JQ_PARSE_ERROR" ]]; then
        say "  WARNING: could not parse PortBindings for $container"
        findings=$((findings + 1))
      elif [[ -n "$bad" ]]; then
        while IFS= read -r line; do say "  EXPOSURE: published mapping off host loopback: $line"; done <<< "$bad"
        findings=$((findings + 1))
      fi
      # WI#994 ask #1: name the mapping itself, so "is the tenant's port
      # actually published to host loopback, and at which number?" is answered
      # by this audit instead of by guessing from the registry.
      published="$(printf '%s' "$bindings" | jq -r '
        to_entries[] | .key as $port | .value[] |
        (.HostIp // "") as $ip |
        (if ($ip | test(":")) then "[\($ip)]" else $ip end) as $shown |
        "  published: \($shown):\(.HostPort) -> \($port) (\(if $ip == "127.0.0.1" or $ip == "::1" then "host loopback" else "NOT loopback" end))"' 2>/dev/null || true)"
      if [[ -n "$published" ]]; then
        while IFS= read -r line; do say "$line"; done <<< "$published"
      elif [[ "$bindings" == "{}" ]]; then
        say "  published mappings: none"
      else
        say "  WARNING: could not list published mappings for $container"
        findings=$((findings + 1))
      fi
      # WI#994 review ASD-5/ASD-6: the registry port and the container's
      # published key can disagree (a stale container from an older port
      # block), and a key with an empty binding list publishes nothing —
      # neither may read as a confirmed loopback publish. Name the mismatch
      # directly, and only audit a listener for a port that is really
      # published; otherwise the report blames a bind for a port nobody
      # forwards.
      if [[ "$role" == "bridge" && -n "$wss_port" ]]; then
        local published_keys wss_addrs
        published_keys="$(printf '%s' "$bindings" | jq -r 'keys_unsorted[]' 2>/dev/null || true)"
        wss_addrs="$(printf '%s' "$bindings" | jq -r --arg key "${wss_port}/tcp" \
          '(.[$key] // [])[] | "\(.HostIp // ""):\(.HostPort // "")"' 2>/dev/null || true)"
        if ! grep -qxF "${wss_port}/tcp" <<< "$published_keys"; then
          say "  MISMATCH: registry ${lane}_wss ${wss_port} is not published by $container (published: ${published_keys//$'\n'/, })"
          findings=$((findings + 1))
          wss_port=""
        elif [[ -z "$wss_addrs" ]]; then
          say "  MISSING: published key ${wss_port}/tcp carries no host address (empty binding set) — nothing forwards this port"
          findings=$((findings + 1))
          wss_port=""
        fi
      fi
    fi

    # In-container listeners, read host-side from the container's netns via
    # /proc/<pid>/net (see _worker_listeners_read). State 0A is TCP LISTEN;
    # 07 is UDP UNCONN (the "listening" state for UDP). v4 hex is
    # little-endian (0100007F is 127.0.0.1); v6 loopback is ...01000000,
    # unspecified all zeros, and a v4-mapped loopback is
    # 0000000000000000FFFF00000100007F (::ffff:127.0.0.1).
    listeners="$(_worker_listeners_read "$name" "$pid")"
    if [[ -z "$listeners" ]]; then
      say "  WARNING: could not read /proc/$pid/net/{tcp,tcp6,udp,udp6} for $container"
      findings=$((findings + 1))
      continue
    fi
    report="$(printf '%s\n' "$listeners" | awk -v health="$health_port" -v wss="$wss_port" '
      function hex2dec(h,   i, n) {
        n = 0
        for (i = 1; i <= length(h); i++)
          n = n * 16 + index("0123456789ABCDEF", toupper(substr(h, i, 1))) - 1
        return n
      }
      $4 == "0A" || $4 == "07" {
        proto = ($4 == "0A") ? "tcp" : "udp"
        split($2, parts, ":")
        hex = parts[1]
        port = hex2dec(parts[2])
        loopback = 0
        if (length(hex) == 8) {
          if (hex == "0100007F") { loopback = 1; host = "127.0.0.1" }
          else host = (hex == "00000000") ? "0.0.0.0" : "ipv4-specific"
        } else {
          if (hex == "00000000000000000000000001000000") { loopback = 1; host = "::1" }
          else if (hex == "0000000000000000FFFF00000100007F") { loopback = 1; host = "::ffff:127.0.0.1" }
          else host = (hex == "00000000000000000000000000000000") ? "::" : "ipv6-specific"
        }
        # WI#994 ask #1: the published WSS port must be bound AND reachable
        # through the host forwarder, which dials the container address, not
        # the container loopback. Any TCP LISTEN proves the bind; a
        # loopback-only bind cannot answer the host and is reported.
        if (proto == "tcp" && wss != "" && port == wss) {
          seen_wss = 1
          if (loopback) {
            printf "  UNREACHABLE: published port %d is bound to container loopback only: %s:%d/tcp\n", port, host, port
            bad++
          } else {
            printf "  expected non-loopback bind (published on host loopback): %s:%d/%s\n", host, port, proto
          }
          next
        }
        if (loopback) next
        if ($4 == "0A" && port == health) {
          printf "  expected non-loopback bind (published on host loopback): %s:%d/%s\n", host, port, proto
          next
        }
        printf "  EXPOSURE: unexpected non-loopback listener: %s:%d/%s\n", host, port, proto
        bad++
      }
      END {
        # WI#994 ask #1: "clean" used to mean "no unexpected listeners", so a
        # bridge that is running and never bound its published port audited
        # clean. A published port with no TCP listener is a finding.
        if (wss != "" && !seen_wss) {
          printf "  MISSING: registry port %s (published on host loopback) has no TCP listener in the container (running bridge never bound it)\n", wss
          bad++
        }
        exit (bad > 0 ? 1 : 0)
      }
    ')" && rc=0 || rc=$?
    if [[ -n "$report" ]]; then
      while IFS= read -r line; do say "$line"; done <<< "$report"
    else
      say "  no non-loopback listeners"
    fi
    if [[ "$rc" -ne 0 ]]; then
      findings=$((findings + 1))
    fi
    done
    # WI#994 review ASD-4: a lane the tenant has selected whose bridge is
    # absent or stopped cannot confirm the bind, so it is a finding — a
    # crashed bridge read as clean otherwise, which is exactly the state this
    # item is diagnosing. An unselected lane has nothing to confirm.
    # WI#994 review ASM-3: an OpenRC lane whose desired state is stopped is
    # intentionally down (stop-worker), the same state the readiness pass
    # skips — not an unconfirmed bind.
    [[ "$bridge_running" != true ]] || continue
    if ! tenant_worker_decision "$name" "$lane" "${INIT_SYSTEM:-}" decision; then
      say "$lane: UNCONFIRMED: cannot determine whether the bridge should run for $name"
      findings=$((findings + 1))
    elif [[ "$decision" == paused ]]; then
      say "$lane: intentionally stopped (OpenRC desired_running=false) — skipped"
    elif [[ "$decision" == true ]]; then
      say "$lane: UNCONFIRMED: no running bridge container (lunarwing-${lane}-${name}) — cannot confirm the published WSS port is bound"
      findings=$((findings + 1))
    fi
  done

  if ((findings > 0)); then
    say "worker listener audit: $findings finding(s) — investigate before trusting this tenant's workers"
    return 1
  fi
  say "worker listener audit: clean"
}

# WI#424 control 6: run the lane's runtime exposure smoke suite inside a live
# container. The suite itself lives in the image (/app/scripts/runtime_smoke.py)
# and is also executed by the protected candidate build; this is the
# tenant-facing entry point the work item asks to document. The suite reads the
# container's own /proc/net and the installed wrapper, so it needs no host
# privileges beyond `podman exec` on the tenant store.
worker_runtime_smoke() {  # <tenant> [opencode2]
  local name worker container role failed=0 role_rc
  local -a role_failures=()
  name="$(sanitize_name "$1")"
  worker="${2:-opencode2}"
  require_worker_name "$worker"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_container_runtime
  [[ "$worker" == "opencode2" ]] \
    || die "runtime smoke is implemented for the opencode2 lane only (WI#424 control 6)"
  # WI#1339: each role runs separately and gets its own verdict line. The
  # roles have separate homes, so one role's clean result is not evidence about
  # the other, and a task pass must never override a bridge failure — every
  # role runs even after an earlier one fails, and the combined status is the
  # failure of any role.
  for role in bridge task; do
    container="lunarwing-${worker}-${name}"
    [[ "$role" != "task" ]] || container="$(worker_task_container_name "$worker" "$name")"
    if ! _ctr_inspect "$name" "$container" >/dev/null 2>&1; then
      say "worker-smoke[$role]: container $container is not running; start the $worker worker first" >&2
      role_failures+=("$role:not-running")
      failed=1
      continue
    fi
    # WI#1339: `--role` only exists in the fixed suite. A tenant still running
    # an older image would fail on an unknown flag (a usage error, not a
    # finding), so pass it only when the suite in the container advertises it.
    # The per-role lines below are printed either way.
    local -a role_args=() help_text
    help_text="$(_ctr "$name" exec "$container" \
      python3 /app/scripts/runtime_smoke.py --help 2>/dev/null || true)"
    if [[ "$help_text" == *--role* ]]; then
      role_args=(--role "$role")
    fi
    role_rc=0
    _ctr "$name" exec "$container" \
      python3 /app/scripts/runtime_smoke.py --profile container \
        --container "$container" --runtime "$CONTAINER_RT" "${role_args[@]}" || role_rc=$?
    if ((role_rc == 0)); then
      say "worker-smoke[$role]: PASS"
    else
      say "worker-smoke[$role]: FAIL (exit $role_rc)" >&2
      role_failures+=("$role:exit-$role_rc")
      failed=1
    fi
  done
  if ((failed != 0)); then
    say "worker-smoke: FAILED roles: ${role_failures[*]} — a pass in one role never clears another" >&2
  fi
  return "$failed"
}

# ── WI#1336: worker image identity audit ─────────────────────────────────────
#
# #1336 asks whether a promoted worker image is the one a tenant's lane
# actually serves. Nothing answered that read-only: `status` reports the
# revision of the image in the tenant STORE and `worker-listeners` reports
# binds, so a container still created from a pre-promotion image read as
# healthy.
#
# Each observation describes the role at inspection time. A later snapshot
# cannot attribute a past job. The configured model override is independent:
# an edit may be waiting for the pair to be recreated (WI#1321 F1).
#
# Read-only by construction: it inspects and prints, and never tags, removes,
# starts or stops anything. Promotion stays an explicit operator step.

# Resolve the mutable tag separately. Only use full Docker or Podman image
# IDs for label lookups, even if the tag moves during the audit.
_worker_store_image_id() {  # <tenant> <image ref>
  local image_id
  image_id="$(_ctr "$1" image inspect -f '{{.Id}}' "$2" 2>/dev/null)" || return 1
  [[ "$image_id" =~ ^(sha256:)?[0-9a-f]{64}$ ]] || return 1
  printf '%s' "$image_id"
}

_worker_image_label() {  # <tenant> <image id> <label>
  local name="$1" image_id="$2" label="$3" value
  value="$(_ctr "$name" image inspect \
    --format "{{index .Config.Labels \"$label\"}}" "$image_id" 2>/dev/null)" || value=""
  value="${value//$'\n'/ }"
  case "$value" in
    ""|"<no value>") printf 'unknown' ;;
    *) printf '%s' "$(sanitize_display_value "$value" 64)" ;;
  esac
}

# The upstream source pin a lane's image records, where its Dockerfile sets
# one. Returns non-zero for a lane with no such label.
_worker_image_pin_label() {  # <lane>
  case "$1" in
    pebble) printf 'org.lunarwing.pebble.revision' ;;
    lunardepth) printf 'org.lunarwing.lunardepth.revision' ;;
    kimi) printf 'org.opencontainers.image.kimi-source-ref' ;;
    *) return 1 ;;
  esac
}

# Only the Pebble override is in scope. Keep the file check and bounded read
# tenant-side (WI#390); the caller may be unable to stat a configured file.
# The private snapshot may contain credentials. Display only PEBBLE_MODEL.
_worker_model_override() (  # <tenant> <lane>
  local name="$1" lane="$2" override_env snapshot model bytes max_bytes=65536
  [[ "$lane" == pebble ]] \
    || { printf 'not read (Pebble only)'; return 0; }
  override_env="$(tenant_env_dir "$name")/pebble.env"
  snapshot="$(mktemp)" || { printf 'unknown (cannot stage pebble.env)'; return 0; }
  trap 'rm -f -- "$snapshot"' EXIT
  # A successful read may be a prefix. The last assignment wins, so even a
  # complete assignment in that prefix is inconclusive if the file is larger.
  if ! tenant_read_regular_file_bounded "$name" "$override_env" "$((max_bytes + 1))" 5 >"$snapshot" 2>/dev/null ||
     ! bytes="$(stat -c %s -- "$snapshot")"; then
    printf 'not readable (pebble.env absent or unreadable; a configured model cannot be ruled out)'
  elif (( bytes > max_bytes )); then
    printf 'unknown (pebble.env exceeds %s bytes)' "$max_bytes"
  elif ! model="$(_read_env_value "$snapshot" PEBBLE_MODEL)"; then
    printf 'unknown (cannot read PEBBLE_MODEL)'
  elif [[ -n "$model" ]]; then
    printf 'set: %s' "$(sanitize_display_value "$model" 64)"
  else
    printf 'unset (no non-empty PEBBLE_MODEL in pebble.env)'
  fi
)

# Print the identity labels of one image. Findings are never touched here: this
# only reports, so a caller cannot lose an earlier lane's count to it.
_worker_image_report_identity() {  # <tenant> <lane> <image id> <indent>
  local name="$1" lane="$2" image="$3" indent="$4" pin_label
  say "${indent}revision: $(_worker_image_label "$name" "$image" org.opencontainers.image.revision)"
  say "${indent}toolchain-profile: $(_worker_image_label "$name" "$image" org.opencontainers.image.toolchain-profile)"
  if pin_label="$(_worker_image_pin_label "$lane")"; then
    say "${indent}upstream pin ($pin_label): $(_worker_image_label "$name" "$image" "$pin_label")"
  fi
}

# Read state and image in one typed request: a stopped container retains its
# image, and Docker can report Running=true for paused or restarting roles.
_worker_image_report_role() {  # <tenant> <lane> <role> <container> <store_id>
  local name="$1" lane="$2" role="$3" container="$4" store_id="$5"
  local state running status running_id
  local fields='^(true|false) ([a-z]{1,32}) ((sha256:)?[0-9a-f]{64})$'
  if ! state="$(_ctr_inspect "$name" -f '{{.State.Running}} {{.State.Status}} {{.Image}}' "$container" 2>/dev/null)" ||
     [[ ! "$state" =~ $fields ]]; then
    say "  $role: UNCONFIRMED — cannot read container state and image ID for $container"
    return 1
  fi
  running="${BASH_REMATCH[1]}"
  status="${BASH_REMATCH[2]}"
  running_id="${BASH_REMATCH[3]}"
  if [[ "$running" != true || "$status" != running ]]; then
    say "  $role: NOT RUNNING (running=$running status=$status); last image id: $running_id"
    return 1
  fi
  say "  $role state: $status"
  say "  $role image id: $running_id"
  _worker_image_report_identity "$name" "$lane" "$running_id" "    "
  if [[ -z "$store_id" ]]; then
    return 0
  fi
  if [[ "${running_id#sha256:}" == "${store_id#sha256:}" ]]; then
    say "    matches the captured tenant store image"
    return 0
  fi
  say "    STALE: runs a different image than the captured tenant store image"
  return 1
}

# One lane's image identity block. Returns the number of findings it added.
_worker_image_audit_lane() {  # <tenant> <lane>
  local name="$1" lane="$2" image store_id current_id selection_rc=0 lane_findings=0
  image="$(worker_image_ref "$lane" latest)"

  # WI#1300: a lane the registry cannot confirm is not a deliberate
  # deselection, so it is reported as unconfirmable rather than skipped.
  tenant_worker_enabled "$name" "$lane" || selection_rc=$?
  if ((selection_rc == 1)); then
    say "$lane: not selected for tenant — skipped"
    return 0
  fi
  if ((selection_rc != 0)); then
    say "$lane: UNCONFIRMED: cannot confirm whether this lane is selected (ports registry read failed)"
    return 1
  fi

  say "$lane: image $image"
  if store_id="$(_worker_store_image_id "$name" "$image")"; then
    say "  store image id: $store_id"
    _worker_image_report_identity "$name" "$lane" "$store_id" "  "
  else
    say "  store: MISSING or unreadable — cannot confirm the image ID for $image"
    lane_findings=$((lane_findings + 1))
  fi

  # The task container runs the jobs; the bridge is reported alongside it
  # because a promotion can leave the pair on different images.
  _worker_image_report_role "$name" "$lane" task \
    "$(worker_task_container_name "$lane" "$name")" "$store_id" \
    || lane_findings=$((lane_findings + 1))
  _worker_image_report_role "$name" "$lane" bridge \
    "lunarwing-${lane}-${name}" "$store_id" \
    || lane_findings=$((lane_findings + 1))

  say "  configured override: $(_worker_model_override "$name" "$lane")"
  say "  runtime model: unknown"

  # The individual reads are snapshots. Detect a tag change between the
  # two samples without relabeling an earlier observation with a newer build.
  if [[ -n "$store_id" ]]; then
    if ! current_id="$(_worker_store_image_id "$name" "$image")"; then
      say "  store: UNCONFIRMED — could not recheck $image; repeat the audit"
      lane_findings=$((lane_findings + 1))
    elif [[ "${current_id#sha256:}" != "${store_id#sha256:}" ]]; then
      say "  store: UNCONFIRMED — $image changed to $current_id during the audit; repeat the audit"
      lane_findings=$((lane_findings + 1))
    fi
  fi
  return "$lane_findings"
}

# WI#1336: report, per selected lane, which image the tenant's worker
# containers actually run and whether it is the one in the tenant store.
# Exit 1 for an unconfirmed selection, a missing or changing store image,
# or a selected role that cannot be confirmed running on the captured ID.
worker_image_audit() {  # <tenant> [lane]
  local name lane findings=0 lane_rc=0
  name="$(sanitize_name "$1")"
  if [[ -n "${2:-}" ]]; then
    require_worker_name "$2"
    lane="$2"
  fi
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  ensure_container_runtime

  if [[ -n "${lane:-}" ]]; then
    _worker_image_audit_lane "$name" "$lane" || lane_rc=$?
    findings=$((findings + lane_rc))
  else
    for lane in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
      lane_rc=0
      _worker_image_audit_lane "$name" "$lane" || lane_rc=$?
      findings=$((findings + lane_rc))
    done
  fi

  if ((findings > 0)); then
    say "worker image audit: $findings finding(s)"
    return 1
  fi
  say "worker image audit: clean — no image or running-state findings for the selected lanes checked"
  return 0
}
