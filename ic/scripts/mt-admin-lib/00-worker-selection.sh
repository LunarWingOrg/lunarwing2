#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2317  # functions here are only reached via their callers
#
# 00-worker-selection.sh — part of the lunarwing-mt-admin library.
#
# THE single definition of the per-tenant external-worker selection gate.
#
# WI#1293: `tenant_worker_enabled` used to exist twice — once here (three-state,
# fail-closed) and once verbatim in `ic/scripts/lunarwing-port-drift-preflight.sh`
# (two-state, fail-open). Every consumer that read the two-state copy collapsed
# an unconfirmable registry into "not selected", so the drift preflight reported
# a clean tenant, the worker-container refresh skipped its lanes and
# `build-worker-candidates --enabled` built nothing — the audit tools went green
# on a registry they could not read.
#
# This module is sourced by `mt-admin-lib/00-common.sh` (so every existing
# consumer of that module keeps working) and directly by the standalone drift
# preflight. No caller may re-declare the gate: source this file instead.
#
# Sourced only; do not execute directly. It defines functions and nothing else,
# so it is safe to source from a script with its own `set -euo pipefail`, its
# own `say`/`die`, and its own `PORTS_REGISTRY` override.

# Whether a supported external worker is selected for this tenant.
# The selection is persisted at add-tenant into
# .tenants[<name>].workers.<worker> and gates start_tenant_<worker> — otherwise a
# tenant would start every worker whose SHARED host image happens to exist,
# regardless of what was chosen (see docs/proposals/PER_TENANT_WORKER_GATING.md).
# Absent key = false (OFF): a tenant provisioned before this flag existed does not
# auto-start workers until re-selected via `add-tenant <name> --with-<worker>`.
# Return 0 for selected, 1 for unselected, 2 for unknown. OpenRC callers can
# request the selected lane's runtime intent (running/paused) from the SAME
# document. An absent intent defaults to running; malformed intent is unknown.
tenant_worker_enabled() {  # <tenant> <worker> [intent_out]
  local name="$1" worker="$2" val
  val="$(jq -rs --arg name "$name" --arg worker "$worker" --arg intent "${3:+yes}" '
    def field($key; $default):
      select(type == "object") | if has($key) then .[$key] else $default end;
    select(length == 1)
    | .[0].tenants[$name] | select(type == "object")
    | . as $tenant
    | field("workers"; {}) | field($worker; false) | select(type == "boolean")
    | if . and $intent == "yes" then
        $tenant | field("worker_runtime"; {}) | field($worker; {})
        | field("desired_running"; true) | select(type == "boolean")
        | if . then "running" else "paused" end
      else . end
  ' "$PORTS_REGISTRY" 2>/dev/null)" || return 2
  case "$val" in
    true) return 0 ;;
    false) return 1 ;;
    running|paused)
      local -n _intent_out="$3"
      _intent_out="$val"
      return 0 ;;
    *) return 2 ;;
  esac
}

# The managed lanes this gate knows about, in the order every caller iterates
# them. Kept next to the reader so a new lane cannot be gated by one call site
# and forgotten by another.
LUNARWING_MANAGED_WORKER_LANES=(pebble opencode kimi opencode2 lunardepth)

# Translate the gate into a build flag, or a runtime decision when an init
# system is supplied. Paused workers still need candidate images.
tenant_worker_decision() {  # <tenant> <worker> <init system or empty> <decision_out>
  local -n _decision="$4"
  local rc=0 intent=running
  if [[ "$3" == openrc ]]; then
    tenant_worker_enabled "$1" "$2" intent || rc=$?
  else
    tenant_worker_enabled "$1" "$2" || rc=$?
  fi
  case "$rc:$intent" in
    0:running) _decision=true ;;
    0:paused)  _decision=paused ;;
    1:*)       _decision=false ;;
    *)         _decision=unknown; return 2 ;;
  esac
}

# Resolve every lane before taking action. Consumers use the resulting flags
# directly; a second query can fail even after a successful first one.
tenant_worker_selection() {  # <tenant> <associative array> <error_out> [init system]
  local name="$1" lane decision subject="external-worker selection"
  local -n _choices="$2" _error="$3"
  local -a unknown=()
  _choices=()
  _error=""
  for lane in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    if tenant_worker_decision "$name" "$lane" "${4:-}" decision; then
      _choices[$lane]="$decision"
    else
      unknown+=("$lane")
    fi
  done
  if (( ${#unknown[@]} )); then
    _choices=()
    if [[ "${4:-}" == openrc ]]; then subject+=" or OpenRC runtime intent"; fi
    _error="cannot confirm the $subject for tenant '$name' in the ports registry (unconfirmable lane(s): ${unknown[*]})"
    return 2
  fi
  return 0
}
