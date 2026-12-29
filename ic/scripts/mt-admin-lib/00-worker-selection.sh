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
# Return 0 for selected, 1 for unselected, 2 for unknown. Only 1 permits cleanup.
tenant_worker_enabled() {
  local name="$1" worker="$2" val
  # Require one registry document and an existing tenant on this very read.
  # Default only absent keys; explicit nulls and strings are invalid flags.
  val="$(jq -s --arg name "$name" --arg worker "$worker" '
    select(length == 1)
    | .[0].tenants[$name] | select(type == "object")
    | if has("workers") then .workers else {} end
    | select(type == "object")
    | if has($worker) then .[$worker] else false end
    | select(type == "boolean")
  ' "$PORTS_REGISTRY" 2>/dev/null)" || return 2
  case "$val" in
    true) return 0 ;;
    false) return 1 ;;
    *) return 2 ;;
  esac
}

# The managed lanes this gate knows about, in the order every caller iterates
# them. Kept next to the reader so a new lane cannot be gated by one call site
# and forgotten by another.
LUNARWING_MANAGED_WORKER_LANES=(pebble opencode kimi opencode2 lunardepth)

# Print every managed lane whose selection this read could NOT confirm, one per
# line. Returns 0 when at least one lane is unconfirmable, 1 when every lane read
# as a definite selected/unselected.
#
# A caller that acts on a subset of lanes must run this FIRST: confirming kimi
# must never let an indeterminate pebble selection ride along inside a pass that
# reports success (WI#1293 mixed-lane regression).
tenant_worker_unconfirmed_lanes() {  # <name>
  local name="$1" lane rc found=1
  for lane in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    rc=0
    tenant_worker_enabled "$name" "$lane" || rc=$?
    if (( rc == 2 )); then
      printf '%s\n' "$lane"
      found=0
    fi
  done
  return "$found"
}

# The refusal text for an unconfirmable selection. Takes the lane list produced
# by tenant_worker_unconfirmed_lanes and names the lanes, so the operator sees
# which read failed instead of a generic failure.
tenant_worker_selection_refusal() {  # <name> <lanes>
  printf 'cannot confirm the external-worker selection for tenant %s in the ports registry (unconfirmable lane(s): %s); refusing to treat an unconfirmable registry as "no workers selected"' \
    "$1" "$(tr '\n' ' ' <<<"$2" | sed 's/[[:space:]]*$//')"
}
