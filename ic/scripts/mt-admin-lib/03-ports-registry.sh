#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 03-ports-registry.sh — part of the lunarwing-mt-admin library.
#
# The /etc/lunarwing/ports.json port registry: schema init, the v2..v16
# migration ladder, allocation/deallocation, feature slots, and registry
# queries. Pure data layer.
#
# Sourced by ic/scripts/lunarwing-mt-admin.sh; do not execute directly. The
# composition root defines all constants and `set -euo pipefail` before any
# library is sourced.
#
# Extracted from the v2.0.8.0 monolith (goals item #9), keeping the library
# structure of ref2/sunburst/mtadmin-refactor-v2.0.6.0 per
# docs/proposals/MT-ADMIN-DECOMPOSITION.md. Pure line-range move: no function
# body was rewritten.


# ── Port registry ────────────────────────────────────────────────────────────

ports_registry_init() {
  local registry_version="" registry_needs_repair="false"
  # NY-10 (!1907 review): a freshly-seeded registry has no prior live state to
  # roll back to, so the v8 migration's backup + rollback hint would be
  # confusing litter on every new host. Track whether the file pre-existed
  # this call; ports_migrate_v8 skips the backup when it did not.
  if [[ -f "$PORTS_REGISTRY" ]]; then
    ports_migrate_registry_preexisted=1
    registry_version="$(jq -r '.version // 0' "$PORTS_REGISTRY" 2>/dev/null || true)"
    if jq -e '.tenants | to_entries[] | select(.value.extended_ports | has("darkirc_adapter") | not)' \
        "$PORTS_REGISTRY" >/dev/null 2>&1; then
      registry_needs_repair="true"
    fi
  else
    ports_migrate_registry_preexisted=0
  fi
  if [[ ! -f "$PORTS_REGISTRY" || "$registry_version" != "19" || "$registry_needs_repair" == "true" ]]; then
    acquire_ports_lock
  fi

  if [[ ! -d /etc/lunarwing ]]; then
    mkdir -p /etc/lunarwing
    chmod 0755 /etc/lunarwing
  fi

  if [[ ! -f "$PORTS_REGISTRY" ]]; then
    local tmp
    tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    cat >"$tmp" <<'ENDJSON'
{
  "version": 3,
  "range": { "start": 10000, "end": 19999 },
  "block_size": 10,
  "tenants": {}
}
ENDJSON
    chmod 0644 "$tmp"
    mv "$tmp" "$PORTS_REGISTRY"
    say "initialized port registry: $PORTS_REGISTRY"
  fi

  ports_migrate
  # ports_migrate may have bumped to the current version; verify and release.
  release_ports_lock
}

# Inspection commands must not create or migrate host state.
ports_registry_require_readonly() {
  require_cmd jq
  [[ -f "$PORTS_REGISTRY" && ! -L "$PORTS_REGISTRY" ]] \
    || die "port registry not found: $PORTS_REGISTRY"
  jq -e '.tenants | type == "object"' "$PORTS_REGISTRY" >/dev/null 2>&1 \
    || die "invalid port registry: $PORTS_REGISTRY"
}

ports_migrate_v2() {
  say "migrating port registry v1 -> v2 (reserved_0 -> orchestrator) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 2 |
    .tenants |= with_entries(
      .value.ports |= (
        if .reserved_0 then
          .orchestrator = .reserved_0 | del(.reserved_0)
        else
          .
        end
      )
    )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v2"
}

ports_migrate_v3() {
  say "migrating port registry v2 -> v3 (reserved_1 -> nanocode_wss) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 3 |
    .tenants |= with_entries(
      .value.ports |= (
        if .reserved_1 then
          .nanocode_wss = .reserved_1 | del(.reserved_1)
        else
          . + { nanocode_wss: (.orchestrator + 1) }
        end
      )
    )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v3"
}

ports_migrate_v4() {
  say "migrating port registry v3 -> v4 (reserved_2 -> pebble_wss) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 4 |
    .tenants |= with_entries(
      .value.ports |= (
        if .reserved_2 then
          .pebble_wss = .reserved_2 | del(.reserved_2)
        else
          . + { pebble_wss: (.orchestrator + 2) }
        end
      )
    )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v4"
}

ports_migrate_v5() {
  say "migrating port registry v4 -> v5 (reserved_3 -> weechat_adapter) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 5 |
    .tenants |= with_entries(
      .value.ports |= (
        if .reserved_3 then
          .weechat_adapter = .reserved_3 | del(.reserved_3)
        else
          . + { weechat_adapter: (.orchestrator + 3) }
        end
      )
    )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v5"
}

ports_migrate_v6() {
  say "migrating port registry v${current_version} -> v6 (add extended port range for overflow services) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 6
    | .extended_range = { "start": 20000, "end": 29999 }
    | .extended_block_size = (.block_size // 10)
    | ( .range.start // 10000 ) as $rstart
    | ( .extended_range.start ) as $estart
    | ( .extended_block_size ) as $bs
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $estart ) as $eb
            | .extended_base = $eb
            | .extended_ports = (
                reduce range(0; $bs) as $i ({}; . + { ("reserved_\($i)"): ($eb + $i) })
              )
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v6"
}

ports_migrate_v6_1() {
  # v6.1: assign darkirc_adapter to existing tenants from extended_ports[0].
  # Idempotent: detected by the absence of darkirc_adapter in extended_ports.
  if ! jq -e '.tenants | to_entries[] | select(.value.extended_ports | has("darkirc_adapter") | not)' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    return 0
  fi

  say "migrating port registry -> v6.1 (assign darkirc_adapter from extended slot 0) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .tenants |= with_entries(
      .value |= (
        if (.extended_ports | has("darkirc_adapter") | not) and (.extended_ports | type == "object") then
          .extended_ports.darkirc_adapter = .extended_ports.reserved_0
          | if (.extended_ports.reserved_0) then .extended_ports |= del(.reserved_0) else . end
        else . end
      )
    )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v6.1 (darkirc_adapter added)"
}

ports_migrate_v7() {
  say "migrating port registry v${current_version} -> v7 (assign darkirc_irc + darkirc_rpc from extended slots) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 7
    | .tenants |= with_entries(
        .value.extended_ports |= (
          if type == "object" then
            .darkirc_irc = ((.darkirc_irc) // (.reserved_1) // (.darkirc_adapter + 1))
            | .darkirc_rpc = ((.darkirc_rpc) // (.reserved_2) // (.darkirc_adapter + 2))
            | del(.reserved_1, .reserved_2)
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  current_version=7
  say "port registry migrated to v7 (darkirc_irc + darkirc_rpc added)"
}

# v7 -> v8: dedicate extended_ports.reserved_3 -> nanocode_health and
# reserved_4 -> pebble_health (pure rename). Mirrors the standalone
# scripts/migrate-ports-v8.sh's safety net (WI#379): back the live registry up
# first, then refuse to swap a candidate that leaves any numeric port assigned
# to more than one slot — on refusal the backup stays and the live registry is
# untouched.
ports_migrate_v8() {
  say "migrating port registry v${current_version} -> v8 (dedicate nanocode_health + pebble_health) ..."
  local backup="" tmp collisions
  # NY-10 (!1907 review): only back up and offer a rollback hint when the
  # registry pre-existed this invocation. A freshly-seeded v3 registry has no
  # prior live state; backing up its intermediate v7 form would leave a
  # confusing `.bak.*` next to a file that never existed as a live state.
  if [[ "${ports_migrate_registry_preexisted:-1}" == "1" ]]; then
    backup="${PORTS_REGISTRY}.bak.$(date -u +%Y%m%d%H%M%S)"
    cp -p "$PORTS_REGISTRY" "$backup" \
      || die "failed to back up port registry to $backup; v8 migration aborted"
    say "backed up port registry to $backup"
  fi

  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 8
    | .tenants |= with_entries(
        .value |= (
          .extended_base as $eb
          | .extended_ports |= (
              if type == "object" then
                .nanocode_health = ((.nanocode_health) // (.reserved_3) // ($eb + 3))
                | .pebble_health = ((.pebble_health) // (.reserved_4) // ($eb + 4))
                | del(.reserved_3, .reserved_4)
              else . end
            )
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp" \
    || { rm -f "$tmp"; die "failed to migrate port registry to v8; registry unchanged (backup: $backup)"; }

  collisions="$(ports_registry_collision_list "$tmp")" || {
    rm -f "$tmp"
    die "v8 migration aborted: could not verify port uniqueness; registry unchanged (backup: $backup)"
  }
  if [[ -n "$collisions" ]]; then
    rm -f "$tmp"
    die "v8 migration aborted: port(s) $collisions assigned to more than one slot; registry unchanged (backup: $backup)"
  fi

  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  current_version=8
  say "port registry migrated to v8 (nanocode_health + pebble_health dedicated)"
  # Not a bare `&&` chain: that would make the no-backup case the function's
  # exit status and abort the `set -e` caller.
  if [[ -n "$backup" ]]; then
    say "rollback if needed: cp $backup $PORTS_REGISTRY"
  fi
}

ports_migrate() {
  [[ -f "$PORTS_REGISTRY" ]] || return 0
  require_cmd jq

  local current_version
  current_version="$(jq -r '.version // 0' "$PORTS_REGISTRY")"

  if [[ "$current_version" -lt 2 ]]; then ports_migrate_v2; current_version=2; fi
  if [[ "$current_version" -lt 3 ]]; then ports_migrate_v3; current_version=3; fi
  if [[ "$current_version" -lt 4 ]]; then ports_migrate_v4; current_version=4; fi
  if [[ "$current_version" -lt 5 ]]; then ports_migrate_v5; current_version=5; fi
  if [[ "$current_version" -lt 6 ]]; then ports_migrate_v6; current_version=6; fi
  ports_migrate_v6_1
  if [[ "$current_version" -lt 7 ]]; then ports_migrate_v7; fi
  if [[ "$current_version" -lt 8 ]]; then ports_migrate_v8; fi
  if [[ "$current_version" -lt 9 ]]; then ports_migrate_v9; fi
  if [[ "$current_version" -lt 10 ]]; then ports_migrate_v10; fi
  if [[ "$current_version" -lt 11 ]]; then ports_migrate_v11; fi
  if [[ "$current_version" -lt 12 ]]; then ports_migrate_v12; fi
  if [[ "$current_version" -lt 13 ]]; then ports_migrate_v13; fi
  if [[ "$current_version" -lt 14 ]]; then ports_migrate_v14; fi
  if [[ "$current_version" -lt 15 ]]; then ports_migrate_v15; fi
  if [[ "$current_version" -lt 16 ]]; then ports_migrate_v16; fi
  if [[ "$current_version" -lt 17 ]]; then ports_migrate_v17; fi
  if [[ "$current_version" -lt 18 ]]; then ports_migrate_v18; fi
  if [[ "$current_version" -lt 19 ]]; then ports_migrate_v19; fi
}

# v15 -> v16: allocate a host-global `health_metrics` slot for the optional
# loopback-only LunarWing healthpoint metrics listener (proposal
# HEALTHPOINT_METRICS_EXPORTER.md Phase 2). Tenant-scoped listeners are
# explicitly NOT planned — one host-global exporter carries per-tenant labels —
# so this is a single top-level port, allocated above every existing range
# (voice ends at 49999) so no live tenant port can move.
ports_migrate_v16() {
  local tmp existing
  existing="$(jq -r '.health_metrics_port // empty' "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ -n "$existing" ]] && jq -e --argjson p "$existing" '
      [ .tenants[]
        | ((.ports // {}) | to_entries[] | .value),
          ((.extended_ports // {}) | to_entries[] | .value),
          ((.kimi_ports // {}) | to_entries[] | .value),
          ((.voice_ports // {}) | to_entries[] | .value)
      ] | any(. == $p)
    ' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    # Pre-existing slot collides with a tenant port (hand-edited registry).
    # Refuse rather than silently moving a live port; operator must resolve.
    die "health_metrics_port $existing collides with a tenant port; fix $PORTS_REGISTRY manually"
  fi
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '.version = 16 | .health_metrics_port = ((.health_metrics_port) // 50000)' \
    "$PORTS_REGISTRY" >"$tmp" \
    || { rm -f "$tmp"; die "failed to migrate port registry to v16"; }
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v16 (host-global health_metrics slot: $(jq -r '.health_metrics_port' "$PORTS_REGISTRY"))"
}

# v16 -> v17: add a dedicated two-port range for the OpenCode 2 worker
# (opencode2_wss + opencode2_health). Every existing range is full (the
# extended block exhausted its slots at v13, kimi took 30000-39999 at v12,
# voice took 40000-49999 at v15, health_metrics took 50000 at v16), so a new
# range starting at 51000 keeps every live tenant port stable — same
# non-disruptive pattern as the kimi (v12) and voice (v15) migrations.
# v2 is opt-in per tenant; the worker stays disabled (.workers.opencode2 =
# false) until explicitly selected.
ports_migrate_v17() {
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 17
    | .opencode2_range = ((.opencode2_range) // {"start": 51000, "end": 51999})
    | .opencode2_block_size = ((.opencode2_block_size) // 2)
    | ( .range.start // 10000 ) as $rstart
    | ( .opencode2_range.start ) as $ostart
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $ostart ) as $obase
            | .opencode2_base = ((.opencode2_base) // $obase)
            | .opencode2_ports = ((.opencode2_ports) // {
                opencode2_wss: ($obase + 0),
                opencode2_health: ($obase + 1)
              })
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v17 (opencode2_wss + opencode2_health dedicated in range 51000-51999)"
}

ports_migrate_v18() {
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq -e '
    .version = 18
    | .lunardepth_range = ((.lunardepth_range) // {"start": 52000, "end": 52999})
    | .lunardepth_block_size = ((.lunardepth_block_size) // 2)
    | ( .range.start // 10000 ) as $rstart
    | ( .lunardepth_range.start ) as $lstart
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $lstart ) as $lbase
            | .lunardepth_base = ((.lunardepth_base) // $lbase)
            | if .lunardepth_ports == null then .lunardepth_ports = {
                lunardepth_wss: ($lbase + 0),
                lunardepth_health: ($lbase + 1)
              } else . end
            | .workers.lunardepth = ((.workers.lunardepth) // false)
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"; then
    rm -f -- "$tmp"
    die "could not derive LunarDepth ports for v18; check the tenant bases and lunardepth_range in $PORTS_REGISTRY; the registry is unchanged"
  fi
  # Keep in sync with migrate-ports-v18.sh. Legacy repair entries without a
  # primary base receive no pair, but always validate a prefilled map.
  if ! jq -e '
    def integer: type == "number" and . == floor;
    def port($r): integer and . >= 1024 and . <= 65535 and . >= $r.start and . <= $r.end;
    .lunardepth_range as $r
    | ($r.start | integer) and ($r.end | integer) and $r.start < $r.end
      and all(.tenants[] | select(.base_port != null or .lunardepth_ports != null); .lunardepth_ports
        | type == "object" and length == 2
          and (.lunardepth_wss | port($r)) and (.lunardepth_health | port($r)))
  ' "$tmp" >/dev/null; then
    rm -f -- "$tmp"
    die "port registry v18 migration refused: each LunarDepth pair must contain two integer ports in 1024-65535 within lunardepth_range; the registry is unchanged. Check prefilled pairs and allow enough space for the highest tenant offset. A stored range takes precedence over the standalone script's LUNARDEPTH_RANGE_START."
  fi
  # Compare quoted legacy reservations numerically without rewriting them.
  local collisions health_metrics_conflict
  collisions="$(jq -r '
    [ .tenants[]
      | ((.ports // {}) | to_entries[] | .value),
        ((.extended_ports // {}) | to_entries[] | .value),
        ((.kimi_ports // {}) | to_entries[] | .value),
        ((.voice_ports // {}) | to_entries[] | .value),
        ((.opencode2_ports // {}) | to_entries[] | .value),
        ((.lunardepth_ports // {}) | to_entries[] | .value)
    ]
    | group_by(tonumber? // .) | map(select(length > 1)) | length
  ' "$tmp")" || collisions=""
  health_metrics_conflict="$(jq -r '
    (.health_metrics_port | tonumber? // 0) as $port
    | $port >= .lunardepth_range.start and $port <= .lunardepth_range.end
  ' "$tmp")" || health_metrics_conflict=""
  if [[ "$collisions" != "0" || "$health_metrics_conflict" != "false" ]]; then
    rm -f -- "$tmp"
    die "port registry v18 migration refused (collisions=${collisions:-?}, health-metrics overlap=${health_metrics_conflict:-?}); the registry is unchanged. Check existing reservations and keep lunardepth_range disjoint from other ranges and health_metrics_port. LUNARDEPTH_RANGE_START only seeds a missing range in migrate-ports-v18.sh."
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v18 (lunardepth_wss + lunardepth_health dedicated in range $(jq -r '.lunardepth_range.start' "$PORTS_REGISTRY")-$(jq -r '.lunardepth_range.end' "$PORTS_REGISTRY"))"
}

# True only when the tenant provably has NO managed LunarVision sidecar: no
# OpenRC init script, no systemd user Quadlet or fallback unit, and no container.
#
# This is the ONE place that consults the filesystem to decide a vision mode,
# and only during the one-shot v19 migration. The health pipeline never calls
# it — it reads the declared registry mode, so a sidecar that is installed but
# stopped still probes (and still reports critical) as it should (WI#1136).
# Anything that cannot be positively ruled out counts as "has a sidecar", so an
# unreadable path or an unavailable container runtime leaves the tenant on its
# current default (`local`) rather than silently silencing a real service. The
# one exception is a rootless tenant whose account is gone AND whose former
# identity is proven idle (WI#1142, WI#1147): nothing can own a container store
# for an account that does not exist, so the sidecar is provably absent.
_tenant_has_vision_sidecar() {  # <tenant>
  local name="$1" container="lunarwing-vision-${1}" home path
  home="$(tenant_home "$name")"
  for path in \
    "$OPENRC_INITD_DIR/$container" \
    "$OPENRC_INITD_DIR/${container}-sup" \
    "$home/.config/containers/systemd/${container}.container" \
    "$home/.config/systemd/user/${container}.service"; do
    [[ -e "$path" || -L "$path" ]] && return 0
  done
  # A container with no surviving unit is not something mt-admin produces, but
  # check the store when a runtime answers; an uninspectable store is treated
  # as "present" (return 0) so the migration stays conservative.
  #
  # WI#1142: the container leg must be able to fail without ending the process.
  # `_ctr` dies when a rootless tenant has no account, and `die` is a bare
  # `exit 1`, so a direct call exited mt-admin here — and since
  # `ports_registry_init` runs on every subcommand, one registry tenant with no
  # OS account made every command exit 1 and pinned the registry at v18.
  #
  # A rootless tenant whose account is gone owns no store anything can ask
  # about, so the sidecar is recorded disabled instead of probing a dead port
  # forever. The account half of that proof is WI#688's
  # `tenant_rootless_account_gone` — absent from the local files database AND
  # not found by the full lookup — so an account that merely cannot be resolved
  # (NSS down) still counts as present below.
  #
  # WI#1147: a gone account is NOT proof that the workloads are gone. A
  # container of the former uid — or of its subordinate range — can outlive
  # `userdel` and keep serving OCR, and the registry says `disabled` for good:
  # `health-lunarvision.sh` drops the tenant from its targets (WI#1136) and
  # `start_tenant_vision` short-circuits, so a live sidecar loses health
  # coverage permanently and silently. Every other account-gone lane pairs the
  # same two predicates (`_tenant_stop_skips_missing_account`, `stop_worker`,
  # `stop_tenant_openrc`, `remove_tenant`); this one now does too.
  # `tenant_former_identity_idle` returns 1 for a live former-uid process, for a
  # missing or malformed identity record, and for an unreadable process table or
  # cgroup tree — each of which must fall through to the conservative
  # container-store leg below, which answers "present" whenever it cannot ask.
  #
  # Both proofs run in one subshell for the same reason the probes do: they
  # call `ensure_container_runtime`, which `die`s when the host has no runtime
  # at all, and a predicate must not be able to end the process. A false result
  # means "not provably gone", so the container leg below still decides.
  if ( tenant_rootless_account_gone "$name" && tenant_former_identity_idle "$name" ); then
    return 1
  fi
  local rt
  rt="$(detect_container_runtime 2>/dev/null || true)"
  if [[ -n "$rt" ]]; then
    CONTAINER_RT="$rt"
    _ctr_inspect_probe "$name" "$container" && return 0
    # Distinguish "absent" from "could not ask": only a clean inspect of an
    # existing store that lacks the container proves absence.
    _ctr_probe "$name" ps -a --format '{{.Names}}' || return 0
  else
    return 0
  fi
  return 1
}

# v18 -> v19: record "this tenant runs no LunarVision sidecar" as an explicit
# `vision.mode = "disabled"` (WI#1136).
#
# Tenants provisioned before the sidecar became standard still carry the
# vision_service / vision_health ports that migrate-ports-v10 reserved for them,
# and nothing has ever listened there. With no vision stanza at all, the health
# pipeline defaulted them to `local` and probed those dead ports forever,
# pinning the lunarvision component critical on every host holding such a
# tenant.
#
# Only tenants with NO vision stanza are candidates — an explicit local,
# external, or disabled mode is operator-declared and is never rewritten. A
# tenant that still has any trace of a sidecar keeps the `local` default, so a
# genuinely broken sidecar is still probed and still reports critical.
ports_migrate_v19() {
  local tmp next name
  require_cmd jq
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  cp "$PORTS_REGISTRY" "$tmp" || { rm -f -- "$tmp"; die "failed to stage port registry for v19 migration"; }

  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    # jq's `//` treats null as empty too; an explicit mode always wins.
    [[ -z "$(jq -r --arg name "$name" '.tenants[$name].vision.mode // empty' "$tmp")" ]] || continue
    if _tenant_has_vision_sidecar "$name"; then
      say "v19: tenant '$name' has a LunarVision sidecar; leaving vision mode unset (local)"
      continue
    fi
    next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    if ! jq --arg name "$name" '.tenants[$name].vision = {mode: "disabled"}' "$tmp" >"$next"; then
      rm -f -- "$tmp" "$next"
      die "failed to mark LunarVision disabled for tenant '$name'; registry unchanged"
    fi
    mv "$next" "$tmp"
    say "v19: tenant '$name' has no LunarVision sidecar; recorded vision.mode=disabled"
  done < <(jq -r '.tenants // {} | keys[]' "$tmp")

  next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq '.version = 19' "$tmp" >"$next"; then
    rm -f -- "$tmp" "$next"
    die "failed to migrate port registry to v19; registry unchanged"
  fi
  rm -f -- "$tmp"
  chmod 0644 "$next"
  mv "$next" "$PORTS_REGISTRY"
  say "port registry migrated to v19 (vision.mode=disabled recorded for tenants with no sidecar)"
}

# v8 -> v9: rename extended_ports.reserved_5 -> vision_service.
ports_migrate_v9() {
  if jq -e '.tenants | to_entries[] | select(.value.extended_ports | has("vision_service") | not) | select(.value.extended_ports | has("reserved_5"))' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    say "migrating port registry -> v9 (assign vision_service from reserved_5 slot) ..."
    local tmp
    tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    jq '
      .tenants |= with_entries(
          .value |= (
            if (.extended_ports | type == "object") then
              .extended_ports |= (
                .vision_service = ((.vision_service) // (.reserved_5) // ((.extended_base // 0) + 5))
                | del(.reserved_5)
              )
            else . end
          )
        )
    ' "$PORTS_REGISTRY" >"$tmp"
    chmod 0644 "$tmp"
    mv "$tmp" "$PORTS_REGISTRY"
    say "port registry migrated to v9 (vision_service dedicated at extended_base+5)"
  fi

  # Always bump the version when the dispatcher calls v9, even if there were
  # no tenants to migrate (e.g. empty registry) — otherwise .version stays
  # stale and ports_allocate writes v9-shaped tenants into a v8-labeled file.
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '.version = 9' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
}

# v9 -> v10: dedicate extended_ports.reserved_6 -> vision_health.
# The vision sidecar now listens on two internal ports: 8088 (OCR_PORT) for
# API traffic and 8089 (OCR_HEALTH_PORT) for /health only. This dedicates a
# host-side port (extended_base+6) mapped to 8089 so the host self-heal
# pipeline can probe /health independently of OCR traffic — mirroring the
# nanocode_health / pebble_health pattern (v8).
ports_migrate_v10() {
  if jq -e '.tenants | to_entries[] | select(.value.extended_ports | has("vision_health") | not) | select(.value.extended_ports | has("reserved_6"))' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    say "migrating port registry -> v10 (assign vision_health from reserved_6 slot) ..."
    local tmp
    tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    jq '
      .tenants |= with_entries(
          .value |= (
            if (.extended_ports | type == "object") then
              .extended_ports |= (
                .vision_health = ((.vision_health) // (.reserved_6) // ((.extended_base // 0) + 6))
                | del(.reserved_6)
              )
            else . end
          )
        )
    ' "$PORTS_REGISTRY" >"$tmp"
    chmod 0644 "$tmp"
    mv "$tmp" "$PORTS_REGISTRY"
    say "port registry migrated to v10 (vision_health dedicated at extended_base+6)"
  fi

  # Always bump the version when the dispatcher calls v10, even if there were
  # no tenants to migrate (e.g. empty registry) — otherwise .version stays
  # stale and ports_allocate writes v10-shaped tenants into a v9-labeled file.
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '.version = 10' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
}

# v10 -> v11: dedicate extended_ports.reserved_7 -> opencode_wss,
# extended_ports.reserved_8 -> opencode_health.
ports_migrate_v11() {
  if jq -e '.tenants | to_entries[] | select(.value.extended_ports | has("opencode_wss") | not) | select(.value.extended_ports | has("reserved_7"))' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    say "migrating port registry -> v11 (assign opencode_wss from reserved_7 slot) ..."
    local tmp
    tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    jq '
      .tenants |= with_entries(
          .value |= (
            if (.extended_ports | type == "object") then
              .extended_ports |= (
                .opencode_wss = ((.opencode_wss) // (.reserved_7) // ((.extended_base // 0) + 7))
                | .opencode_health = ((.opencode_health) // (.reserved_8) // ((.extended_base // 0) + 8))
                | del(.reserved_7, .reserved_8)
              )
            else . end
          )
        )
    ' "$PORTS_REGISTRY" >"$tmp"
    chmod 0644 "$tmp"
    mv "$tmp" "$PORTS_REGISTRY"
    say "port registry migrated to v11 (opencode_wss + opencode_health dedicated at extended_base+7/+8)"
  fi

  # Always bump the version when the dispatcher calls v11, even if there were
  # no tenants to migrate (e.g. empty registry) — otherwise .version stays
  # stale and ports_allocate writes v11-shaped tenants into a v10-labeled file.
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '.version = 11' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
}

# v11 -> v12: add a dedicated kimi port range (30000-39999, block_size 2)
# with per-tenant kimi_ports {kimi_wss, kimi_health}. The existing extended
# block (20000-29999, block_size 10) has only one free slot (reserved_9), which
# is insufficient for two ports. Using a separate range avoids re-spacing
# existing tenants' extended blocks (which would require re-render + restart
# of every running tenant) and is fully non-disruptive.
ports_migrate_v12() {
  if ! jq -e '.tenants | to_entries[] | select(.value.kimi_ports | has("kimi_wss") | not)' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    # No tenants need kimi_ports; just bump the version.
    local tmp
    tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    jq '.version = 12
      | .kimi_range = ((.kimi_range) // {"start": 30000, "end": 39999})
      | .kimi_block_size = ((.kimi_block_size) // 2)' "$PORTS_REGISTRY" >"$tmp"
    chmod 0644 "$tmp"
    mv "$tmp" "$PORTS_REGISTRY"
    return 0
  fi

  say "migrating port registry -> v12 (add kimi_wss + kimi_health from dedicated range) ..."
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 12
    | .kimi_range = ((.kimi_range) // {"start": 30000, "end": 39999})
    | .kimi_block_size = ((.kimi_block_size) // 2)
    | ( .range.start // 10000 ) as $rstart
    | ( .kimi_range.start ) as $kstart
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $kstart ) as $kbase
            | .kimi_base = $kbase
            | .kimi_ports = {
                kimi_wss: ($kbase + 0),
                kimi_health: ($kbase + 1)
              }
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v12 (kimi_wss + kimi_health dedicated in kimi_range 30000-39999)"
}

# v12 -> v13: dedicate the final extended slot to the per-tenant coordination
# admin server. Existing units are unaffected until coordination is enabled.
ports_migrate_v13() {
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 13
    | .tenants |= with_entries(
        .value |= (
          if (.extended_base | type) == "number" and ((.extended_ports | type) != "object" or (.extended_ports | has("coord_admin") | not)) then
            .extended_ports = (if (.extended_ports | type) == "object" then .extended_ports else {} end)
            | .extended_ports.coord_admin = (.extended_ports.reserved_9 // (.extended_base + 9))
            | .extended_ports |= del(.reserved_9)
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v13 (coord_admin dedicated at extended_base+9)"
}

# v13 -> v14: stable non-secret identity for every DarkIRC-enabled tenant.
ports_migrate_v14() {
  local name tmp next scope
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  cp "$PORTS_REGISTRY" "$tmp"
  if ! jq -e '
      [(.tenants // {}) | to_entries[]
        | select(.value.enable_darkirc == true)
        | (.value.darkirc_scope_id // "")
        | select(length > 0)] as $ids
      | all($ids[]; test("^[0-9a-f]{32}$") and . != "00000000000000000000000000000000")
      and (($ids | unique | length) == ($ids | length))
    ' "$tmp" >/dev/null; then
    rm -f "$tmp"
    die "failed to migrate port registry to v14: invalid or duplicate scope ID"
  fi
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    scope="$(jq -r --arg name "$name" '.tenants[$name].darkirc_scope_id // empty' "$tmp")"
    [[ -z "$scope" ]] || continue
    while :; do
      scope="$(generate_darkirc_scope_id)"
      if ! jq -e --arg scope "$scope" \
        '.tenants // {} | to_entries | any(.value.darkirc_scope_id == $scope)' \
        "$tmp" >/dev/null; then
        break
      fi
    done
    next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
    jq --arg name "$name" --arg scope "$scope" \
      '.tenants[$name].darkirc_scope_id = $scope' "$tmp" >"$next" \
      || { rm -f "$tmp" "$next"; die "failed to assign DarkIRC scope ID"; }
    mv "$next" "$tmp"
  done < <(jq -r '.tenants // {} | to_entries[] | select(.value.enable_darkirc == true) | .key' "$tmp")
  next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '.version = 14' "$tmp" >"$next" \
    || { rm -f "$tmp" "$next"; die "failed to migrate port registry to v14"; }
  mv "$next" "$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v14 (stable DarkIRC scope IDs)"
}

# v14 -> v15: add an isolated two-port range for LunarVoice. Existing base and
# extended ranges are full; a separate range keeps every live tenant port stable.
ports_migrate_v15() {
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq '
    .version = 15
    | .voice_range = ((.voice_range) // {"start": 40000, "end": 49999})
    | .voice_block_size = ((.voice_block_size) // 2)
    | ( .range.start // 10000 ) as $rstart
    | ( .voice_range.start ) as $vstart
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $vstart ) as $vbase
            | .enable_voice = ((.enable_voice) // false)
            | .voice_base = ((.voice_base) // $vbase)
            | .voice_ports = ((.voice_ports) // {
                voice_service: ($vbase + 0),
                voice_health: ($vbase + 1)
              })
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  say "port registry migrated to v15 (LunarVoice service + health ports)"
}

# ── WI#1250: worker-range capacity and reservation uniqueness ────────────────
#
# The primary range holds 1000 aligned 10-port slots (10000..19990), but the
# OpenCode 2 (51000-51999) and LunarDepth (52000-52999) ranges are 1000 ports
# wide and their bases advance by 10 per primary slot, so each of those ranges
# can represent only 100 consecutive primary bases. A tenant at slot 101
# (base 11000) derives opencode2 52000/52001 — outside 51000-51999 and
# identical to tenant 1's LunarDepth pair — and lunardepth 53000/53001,
# outside 52000-52999. Both pairs are reserved even when the worker is
# disabled, so a live-listener probe cannot catch it.
#
# The helpers below let ports_allocate() refuse such a block *before* the
# registry is published, and report which range ran out.

# Slot names are in offset order. Construct the candidate, check the staged
# maps and explain capacity from the same layout. Only fixed jq filters are
# passed here; caller data is supplied via --arg/--argjson.
_ports_layout_jq() {  # <registry-file> <filter> [jq options...]
  local registry="$1" filter="$2"
  shift 2
  jq "$@" --argjson stride "$PORT_BLOCK_SIZE" --argjson lo "$PORT_RANGE_START" --argjson hi "$PORT_RANGE_END" '
    def integer: type == "number" and . == floor;
    def usable: integer and . >= 1024 and . <= 65535;
    def block($name; $range; $default_start; $default_end; $slots):
      {name: $name, slots: $slots,
       field: (if $name == "primary" then "ports" else $name + "_ports" end),
       base: (if $name == "primary" then "base_port" else $name + "_base" end),
       start: ($range.start // $default_start), end: ($range.end // $default_end)}
      | if (.start | usable) and (.end | integer) then .
        else error("invalid \(.name) port range") end
      | (([.end, 65535] | min) - .start + 1 - ($slots | length)) as $spare
      | .capacity = (if $spare < 0 then 0 else 1 + ($spare / $stride | floor) end);
    def layout:
      (.extended_block_size // 10) as $size
      | if ($size | integer) and $size <= 65535 then .
        else error("invalid extended_block_size") end
      | [block("primary"; .range; $lo; $hi;
            ["gateway", "http", "bridge", "postgres", "proxy", "weechat",
             "orchestrator", "nanocode_wss", "pebble_wss", "weechat_adapter"]),
         block("extended"; .extended_range; 20000; 29999;
            ["darkirc_adapter", "darkirc_irc", "darkirc_rpc", "nanocode_health",
             "pebble_health", "vision_service", "vision_health", "opencode_wss",
             "opencode_health", "coord_admin"] + [range(10; $size) | "reserved_\(.)"]),
         block("kimi"; .kimi_range; 30000; 39999; ["kimi_wss", "kimi_health"]),
         block("voice"; .voice_range; 40000; 49999; ["voice_service", "voice_health"]),
         block("opencode2"; .opencode2_range; 51000; 51999; ["opencode2_wss", "opencode2_health"]),
         block("lunardepth"; .lunardepth_range; 52000; 52999; ["lunardepth_wss", "lunardepth_health"])];
    def candidate($blocks; $offset):
      reduce $blocks[] as $b ({};
        ($b.start + $offset) as $base
        | .[$b.base] = $base
        | .[$b.field] = ($b.slots | to_entries
            | map({key: .value, value: ($base + .key)}) | from_entries));
    def ports($blocks):
      . as $t | $blocks[] as $b | ($t[$b.field] // {})[];
    # Include primary bases even for sparse entries. Normalize numeric strings
    # and decimal spellings before using port numbers as object keys.
    def reservations($blocks):
      reduce ((.health_metrics_port, (.tenants[] | .base_port, ports($blocks)))
              | tonumber? | . + 0 | tostring) as $p ({}; .[$p] = true);
    def in_range($b): usable and . >= $b.start and . <= $b.end;
    def distinct($blocks):
      [ports($blocks)] as $ports | ($ports | length) == ($ports | unique | length);
    def fits($blocks; $taken):
      . as $t
      | distinct($blocks) and all($blocks[];
          . as $b | $t[$b.field] as $map
          | ($map | length) == ($b.slots | length)
            and all($b.slots[]; $map[.] | in_range($b) and ($taken[tostring] | not)));
    layout as $blocks
    | '"$filter" "$registry"
}

_ports_registry_range_violations() {  # <registry-file>
  _ports_layout_jq "$1" '
    (.tenants[] as $t | $blocks[] as $b | ($t[$b.field] // {})[]
     | select(in_range($b) | not)
     | if usable then "out-of-range:\(.)" else "unassignable:\(.)" end),
    (($blocks[] | select(.name == "lunardepth")) as $depth
     | .health_metrics_port | select(in_range($depth)) | "health_metrics:\(.)")
  ' -r
}

ports_explain_no_capacity() {  # <tenant>
  local report
  report="$(_ports_layout_jq "$PORTS_REGISTRY" '
    ($blocks | map(.capacity) | min) as $count
    | ($blocks | map(select(.capacity == $count) | "\(.name) \(.start)-\(.end)") | join(", ")) as $limits
    | if $count == 0 then "no complete block fits. Widen \($limits)"
      elif (candidate($blocks; 0) | distinct($blocks) | not) then
        "configured blocks overlap within each tenant. Separate the overlapping blocks"
      else "all \($count) slots are taken or conflict with existing reservations. "
           + "Resolve conflicts, retire a tenant with remove-tenant, or widen all limiting ranges: \($limits)"
      end
  ' -r)"
  die "no free port block for tenant '$1': $report. Keep ranges in $PORTS_REGISTRY disjoint and clear of health_metrics_port; existing tenants are never renumbered."
}

# Write the first complete free allocation to stdout, or nothing on exhaustion.
_ports_stage_allocation() {  # <name> <darkirc> <proxy> <workers-json> <scope> [backend]
  local name="$1" enable_darkirc="$2" enable_proxy="$3" workers_json="$4" requested_darkirc_scope="$5"
  local database_backend="${6:-postgres}"
  local darkirc_json="false" proxy_json="false" darkirc_scope=""
  if [[ "$enable_darkirc" == true ]]; then
    darkirc_json="true"
    darkirc_scope="${requested_darkirc_scope:-$(generate_unique_darkirc_scope_id)}" || return 1
  fi
  [[ "$enable_proxy" == "true" ]] && proxy_json="true"
  # Keep the retired nanocode field false so existing registry consumers retain
  # a stable shape and no historical port or worker slot gets reused.
  local workers_norm
  workers_norm="$(jq -c '{
      nanocode: false,
      pebble:   (.pebble   // false),
      opencode: (.opencode // false),
      kimi:     (.kimi     // false),
      opencode2: (.opencode2 // false),
      lunardepth: (.lunardepth // false)
    }' <<<"$workers_json" 2>/dev/null || echo '{"nanocode":false,"pebble":false,"opencode":false,"kimi":false,"opencode2":false,"lunardepth":false}')"

  # Index all reservations once, including disabled workers and the host slot.
  # Every block advances by the primary stride, even the two-port pairs.
  _ports_layout_jq "$PORTS_REGISTRY" '
    reservations($blocks) as $taken
    | ($blocks | map(.capacity) | min) as $count
    | first(range(0; $count) as $i
            | candidate($blocks; $i * $stride)
            | select(fits($blocks; $taken))) as $candidate
    | .tenants[$name] = ($candidate + {
        user: $name,
        created_at: $ts,
        database_backend: $backend,
        enable_darkirc: $darkirc,
        darkirc_scope_id: (if $darkirc then $scope else null end),
        enable_proxy: $proxy,
        enable_voice: false,
        enable_weechat: true,
        workers: $workers
      })
  ' --arg name "$name" --arg ts "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --argjson darkirc "$darkirc_json" --arg scope "$darkirc_scope" \
    --argjson proxy "$proxy_json" --argjson workers "$workers_norm" \
    --arg backend "$database_backend"
}

ports_allocate() {
  local name="$1"
  local enable_darkirc="${2:-false}"
  local enable_proxy="${3:-false}"
  # Selected external workers, as a JSON object literal. Persisted so
  # start_tenant_<worker> can gate on the tenant's choice; see
  # tenant_worker_enabled. NOTE: assign in two steps — `${4:-{}}` mis-parses
  # (bash closes the ${...} at the first `}`, appending a stray `}` and
  # corrupting the JSON), so default explicitly instead.
  local workers_json="${4:-}"
  local requested_darkirc_scope="${5:-}"
  # WI#1318: the tenant's database backend, persisted so the env writer, the
  # lifecycle verbs and the importer all read ONE deliberate choice. An empty
  # value means PostgreSQL (see ports_set_database_backend).
  local database_backend="${6:-}"
  [[ -n "$workers_json" ]] || workers_json='{}'
  require_cmd jq
  acquire_ports_lock
  # Reject an unprovisionable backend before the registry is touched at all.
  local backend_canonical
  backend_canonical="$(mt_database_backend_canonical "$database_backend")" \
    || die "unsupported database backend '${database_backend}'; choose one of: ${MT_DATABASE_BACKENDS[*]}"
  database_backend="$backend_canonical"
  if [[ -n "$requested_darkirc_scope" ]]; then
    [[ "$enable_darkirc" == "true" ]] \
      || die "DarkIRC import scope requires --enable-darkirc"
    validate_darkirc_scope_id "$requested_darkirc_scope"
    jq -e --arg scope "$requested_darkirc_scope" --arg name "$name" \
      '.tenants // {} | to_entries | any(.key != $name and .value.darkirc_scope_id == $scope)' \
      "$PORTS_REGISTRY" >/dev/null 2>&1 \
      && die "DarkIRC import scope is already assigned"
  fi

  # Resumable (F4): if this tenant already has a block, reuse it (echo its
  # base_port) instead of dying — so re-running add-tenant after a mid-flow failure
  # resumes cleanly (clone/env/pg/render/pipeline are idempotent, and
  # tenant_pg_password is stable). Use `remove-tenant` to truly start over.
  local existing
  existing="$(jq -r ".tenants[\"$name\"].base_port // empty" "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ -n "$existing" ]]; then
    if [[ -n "$requested_darkirc_scope" ]]; then
      local existing_scope
      existing_scope="$(jq -r --arg name "$name" '.tenants[$name].darkirc_scope_id // empty' "$PORTS_REGISTRY")"
      [[ "$existing_scope" == "$requested_darkirc_scope" ]] \
        || die "existing tenant has a different DarkIRC scope"
    fi
    say "tenant '$name' already has ports allocated (base $existing); reusing for resume" >&2
    # Reconcile the darkirc flag on resume (H2): add_tenant()'s env/unit writers
    # (write_tenant_lunarwing_env, render_tenant_*_units, start_tenant_*) gate on
    # tenant_darkirc_enabled (a registry read), but the adapter env/TOML writers
    # at add_tenant() use the in-memory flag. Without this flip, re-running
    # `add-tenant <existing> --enable-darkirc` leaves the tenant half-configured.
    # One-directional (false -> true): disabling darkirc post-provision is a
    # manual teardown (see docs/ops/DARKIRC-MULTITENANT.md).
    [[ "$enable_darkirc" == "true" ]] && ports_enable_darkirc "$name"
    [[ "$enable_proxy" == "true" ]] && ports_enable_proxy "$name"
    # Reconcile worker selection on resume, same one-directional false->true rule
    # as darkirc/proxy: re-running `add-tenant <existing> --with-<worker>` turns a
    # worker on; omitting the flag never turns one off (disabling is manual).
    local _w
    for _w in pebble opencode kimi opencode2; do
      if [[ "$(jq -r --arg w "$_w" '.[$w] // false' <<<"$workers_json" 2>/dev/null)" == "true" ]]; then
        ports_enable_worker "$name" "$_w"
      fi
    done
    # WI#1318: a resume must not move a tenant between backends. Recording the
    # same choice is a no-op; a different one is refused by the setter.
    ports_set_database_backend "$name" "$database_backend"
    printf '%s' "$existing"
    release_ports_lock
    return 0
  fi

  local tmp base
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! _ports_stage_allocation "$name" "$enable_darkirc" "$enable_proxy" "$workers_json" "$requested_darkirc_scope" "$database_backend" >"$tmp"; then
    rm -f -- "$tmp"
    die "could not allocate ports for '$name': check the ranges and reservations in $PORTS_REGISTRY; the registry is unchanged"
  fi
  if [[ ! -s "$tmp" ]]; then
    rm -f -- "$tmp"
    ports_explain_no_capacity "$name"
  fi

  # Recheck the written maps against every other owner. An old duplicate is
  # harmless to an unrelated allocation, but must never acquire a third owner.
  if ! base="$(_ports_layout_jq "$tmp" '
    (del(.tenants[$name]) | reservations($blocks)) as $taken
    | .tenants[$name] | select(fits($blocks; $taken))
    | .base_port | select(usable)
  ' -er --arg name "$name")" || [[ ! "$base" =~ ^[0-9]+$ ]]; then
    rm -f -- "$tmp"
    die "refusing to allocate ports for '$name': staged ports are invalid, out of range or already reserved; $PORTS_REGISTRY is unchanged"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"

  say "allocated port block $base-$((base + PORT_BLOCK_SIZE - 1)) for tenant '$name'" >&2
  # ISSUE-65: the registry only tracks what mt-admin itself allocated, so a
  # fresh block can still collide with a live listener mt-admin does not know
  # about (stale container from a removed tenant, dev server, hand-started
  # service). Surface that now, as a warning, instead of later as an opaque
  # EADDRINUSE unit failure. Non-fatal by design.
  ports_warn_block_in_use "$name"
  printf '%s' "$base"
  release_ports_lock
}

# True if a process is accepting TCP connections on 127.0.0.1:<port>. Same
# /dev/tcp idiom as doctor's sshd check; on loopback a closed port refuses
# instantly, so the 2s timeout is only a defensive bound.
_port_in_use() {
  local port="$1"
  timeout 2 bash -c "exec 3<>/dev/tcp/127.0.0.1/$port" 2>/dev/null
}

# Warn (stderr, non-fatal) for every port assigned to tenant '$name' in the
# registry that is already accepting connections on 127.0.0.1. Reads all five
# per-tenant port maps so extended/kimi/voice/opencode2 slots are covered too.
# Only meaningful right after a fresh ports_allocate() — on a running tenant
# its own services legitimately hold its ports, so callers must not probe those.
ports_warn_block_in_use() {
  local name="$1"
  require_cmd jq
  [[ -f "$PORTS_REGISTRY" ]] || return 0
  local entry port in_use=""
  while IFS=$'\t' read -r entry port; do
    # Skip blank and non-numeric values (hand-edited registry): the port is
    # interpolated into a bash -c probe command line, so validate first.
    [[ "$port" =~ ^[0-9]+$ ]] || continue
    if _port_in_use "$port"; then
      in_use+="${in_use:+, }$entry=$port"
    fi
  done < <(jq -r --arg name "$name" '
    .tenants[$name] // {}
    | [ ((.ports // {}) | to_entries[]),
        ((.extended_ports // {}) | to_entries[]),
        ((.kimi_ports // {}) | to_entries[]),
        ((.voice_ports // {}) | to_entries[]),
        ((.opencode2_ports // {}) | to_entries[]),
        ((.lunardepth_ports // {}) | to_entries[]) ]
    | sort_by(.value)[]
    | "\(.key)\t\(.value)"' "$PORTS_REGISTRY" 2>/dev/null)
  if [[ -n "$in_use" ]]; then
    say "WARNING: port collision for tenant '$name': freshly allocated port(s) already in use on 127.0.0.1: $in_use" >&2
    say "         another process is listening there (stale container, dev server, or a removed tenant's leftover);" >&2
    say "         units for '$name' will fail to bind until those ports are freed or the registry is repaired." >&2
  fi
  return 0
}

# List numeric port numbers assigned to more than one slot in <registry-file>
# (all per-tenant port maps plus the host-global health_metrics slot) as a
# comma-separated string; empty output means no collisions. Non-numeric hand
# edits are ignored. Shared by the post-allocation warning / doctor query and
# the v8 migration's pre-swap guard (WI#379) so both define "collision"
# identically.
#
# Returns jq's status (NY-9, !1907 review): a corrupt or unreadable registry
# surfaces as a non-zero exit with empty output, NOT a silent "no collisions".
# Callers that only care about the collision string must either tolerate a
# non-zero status (set +e around the capture) or branch on it like the v8
# migration guard and doctor do.
ports_registry_collision_list() {  # <registry-file>
  require_cmd jq
  jq -r '
    [ .tenants[]
      | ((.ports // {}) | to_entries[] | .value),
        ((.extended_ports // {}) | to_entries[] | .value),
        ((.kimi_ports // {}) | to_entries[] | .value),
        ((.voice_ports // {}) | to_entries[] | .value),
        ((.opencode2_ports // {}) | to_entries[] | .value),
        ((.lunardepth_ports // {}) | to_entries[] | .value)
    ] + [(.health_metrics_port // empty)]
    | map(select(type == "number"))
    | group_by(.)
    | map(select(length > 1) | .[0] | tostring)
    | join(", ")
  ' "$1" 2>/dev/null
}

# List port numbers assigned to more than one slot across the whole registry.
# Empty output means no collisions. Pure read — used by doctor; also handy for
# operators debugging a hand-edited or migrated registry. Propagates the
# collision-list status (non-zero on an unparseable registry) so doctor can
# distinguish "no collisions" from "could not parse".
ports_registry_duplicate_ports() {
  [[ -f "$PORTS_REGISTRY" ]] || return 0
  ports_registry_collision_list "$PORTS_REGISTRY"
}

# Mark darkirc enabled for a tenant in the registry (one-directional: false -> true).
# Idempotent: no-op if already enabled. Used by ports_allocate()'s resume path so
# `add-tenant <existing> --enable-darkirc` flips the registry (H2). Does NOT tear
# down darkirc (disabling is a manual operation; see DARKIRC-MULTITENANT.md).
ports_enable_darkirc() {
  local name="$1"
  require_cmd jq
  # ISSUE-012 (follow-up): registry read-modify-rename must run under the shared
  # ports lock, same as ports_set_weechat. Reentrancy-safe: when called from
  # ports_allocate() (which already holds the lock) acquire is a no-op and we
  # must NOT release the caller's lock — only release if we acquired it here.
  local had_lock="$PORTS_LOCK_HELD"
  acquire_ports_lock
  if ! jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  local current
  current="$(jq -r ".tenants[\"$name\"].enable_darkirc // false" "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ "$current" == "true" ]]; then
    ensure_darkirc_scope_id "$name" >/dev/null
    [[ "$had_lock" == "true" ]] || release_ports_lock
    return 0
  fi

  local tmp scope_id
  scope_id="$(generate_unique_darkirc_scope_id)"
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --arg scope "$scope_id" \
      '.tenants[$name].enable_darkirc = true | .tenants[$name].darkirc_scope_id = $scope' \
      "$PORTS_REGISTRY" >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "failed to enable darkirc flag for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  [[ "$had_lock" == "true" ]] || release_ports_lock
  say "darkirc for tenant '$name': disabled -> enabled" >&2
}

# Mark proxy enabled for a tenant in the registry (one-directional: false -> true).
# Idempotent. Used by ports_allocate()'s resume path and by the --enable-proxy flag.
ports_enable_proxy() {
  local name="$1"
  require_cmd jq
  # ISSUE-012 (follow-up): same locked read-modify-rename pattern as
  # ports_enable_darkirc — see comment there for the reentrancy contract.
  local had_lock="$PORTS_LOCK_HELD"
  acquire_ports_lock
  if ! jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  local current
  current="$(jq -r ".tenants[\"$name\"].enable_proxy // false" "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ "$current" == "true" ]]; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    return 0
  fi

  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" '.tenants[$name].enable_proxy = true' \
      "$PORTS_REGISTRY" >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "failed to enable proxy flag for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  [[ "$had_lock" == "true" ]] || release_ports_lock
  say "proxy for tenant '$name': disabled -> enabled" >&2
}

ports_set_voice() {
  local name="$1" enabled="$2" tmp
  require_cmd jq
  case "$enabled" in true|false) ;; *) die "ports_set_voice: enabled must be true or false" ;; esac
  acquire_ports_lock
  if ! jq -e --arg name "$name" '.tenants[$name]' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --argjson enabled "$enabled" \
      '.tenants[$name].enable_voice = $enabled' "$PORTS_REGISTRY" >"$tmp"; then
    rm -f "$tmp"
    release_ports_lock
    die "failed to set LunarVoice flag for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  release_ports_lock
}

tenant_vision_mode() {
  jq -r --arg name "$1" '.tenants[$name].vision.mode // "local"' \
    "$PORTS_REGISTRY" 2>/dev/null
}

tenant_vision_external() {
  [[ "$(tenant_vision_mode "$1")" == "external" ]]
}

# True when the tenant has explicitly declared that it runs NO LunarVision
# sidecar (WI#1136). An absent vision stanza still means "local", so this is
# never inferred — only an explicit `vision.mode == "disabled"` counts.
tenant_vision_disabled() {
  [[ "$(tenant_vision_mode "$1")" == "disabled" ]]
}

# True when the tenant runs a managed LOCAL sidecar — the single predicate
# every managed-sidecar consumer (unit rendering, writer container sets, status
# service lists, image builds) must branch on, so neither `external` nor
# `disabled` can be mistaken for `local` (WI#1136).
tenant_vision_local() {
  [[ "$(tenant_vision_mode "$1")" == "local" ]]
}

tenant_vision_external_url() {
  jq -r --arg name "$1" '.tenants[$name].vision.external_url // empty' \
    "$PORTS_REGISTRY" 2>/dev/null
}

# Select the tenant's LunarVision deployment. The external URL is operational
# metadata, not a credential; health tooling reads it from the registry while
# the bearer token remains only in the tenant's mode-0600 environment files.
# An absent vision object means local, preserving older registries.
#
# `disabled` (WI#1136) expresses "this tenant has no vision service at all".
# Tenants provisioned before the sidecar became standard carry reserved
# vision_service/vision_health ports that nothing ever listens on; without this
# mode the health pipeline probed those dead ports forever and pinned the
# lunarvision component critical on every host with a pre-vision tenant.
ports_set_vision_mode() {
  local name="$1" mode="$2" external_url="${3:-}" tmp
  require_cmd jq
  case "$mode" in
    local|disabled) external_url="" ;;
    external) [[ -n "$external_url" ]] || die "external LunarVision URL is required" ;;
    *) die "ports_set_vision_mode: mode must be local, external, or disabled" ;;
  esac
  acquire_ports_lock
  if ! jq -e --arg name "$name" '.tenants[$name]' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --arg mode "$mode" --arg url "$external_url" '
      .tenants[$name].vision = if $mode == "external" then
        {mode: "external", external_url: $url}
      else
        {mode: $mode}
      end
    ' "$PORTS_REGISTRY" >"$tmp"; then
    rm -f "$tmp"
    release_ports_lock
    die "failed to set LunarVision mode for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  release_ports_lock
}

# Set the per-tenant WeeChat health-gate flag in the registry (bidirectional).
# enable_weechat=false tells the infrastructure health checks (health-openrc.sh /
# health-systemd.sh) to classify the tenant's OPTIONAL lunarwing-weechat-<t> and
# lunarwing-weechat-adapter-<t> units as `skipped` when down, so an intentionally
# unused WeeChat backend no longer reads critical and self-heal does not
# restart-storm (flap) a unit that cannot come up. Absent flag == enabled, so
# tenants created before this field existed keep the old behavior.
# The flag is authoritative for lifecycle too (ISSUE-006): the
# disable-weechat / enable-weechat verbs stop/disable resp. enable/start the
# units after flipping it, and start-tenant respects it on both init systems.
# This function only mutates the registry (under the shared ports lock).
# ISSUE-012: runs under the shared ports lock like every other registry
# mutation, and revalidates tenant existence while holding it — two unlocked
# read-modify-rename writers could drop each other's updates, and a concurrent
# remove-tenant could be followed by recreation of a partial tenant object.
ports_set_weechat() {
  local name="$1" enabled="$2"
  require_cmd jq
  case "$enabled" in true|false) ;; *) die "ports_set_weechat: enabled must be true or false" ;; esac
  acquire_ports_lock
  local current
  if ! jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
    release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  # Explicit ==false test: jq's `//` treats false as empty, so
  # `.enable_weechat // true` would misread a disabled tenant as enabled and
  # `enable-weechat` could never flip it back.
  current="$(jq -r --arg name "$name" 'if .tenants[$name].enable_weechat == false then "false" else "true" end' "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ "$current" == "$enabled" ]]; then
    say "weechat for tenant '$name': already $enabled" >&2
    release_ports_lock
    return 0
  fi
  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --argjson enabled "$enabled" '.tenants[$name].enable_weechat = $enabled' \
      "$PORTS_REGISTRY" >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    release_ports_lock
    die "failed to set weechat flag for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  release_ports_lock
  say "weechat for tenant '$name': $current -> $enabled" >&2
}

# Mark a supported external worker (pebble|opencode|kimi|opencode2|lunardepth) enabled for a tenant
# (one-directional: false -> true). Idempotent. Used by ports_allocate()'s resume
# path so `add-tenant <existing> --with-<worker>` flips the registry, mirroring
# ports_enable_darkirc/proxy. Ensures a .workers object exists on older tenant
# entries that predate the workers map.
ports_enable_worker() {
  local name="$1" worker="$2"
  require_cmd jq
    case "$worker" in
    pebble|opencode|kimi|opencode2|lunardepth) ;;
    *) die "ports_enable_worker: unknown worker '$worker'" ;;
  esac
  # ISSUE-012 (follow-up): same locked read-modify-rename pattern as
  # ports_enable_darkirc — see comment there for the reentrancy contract.
  local had_lock="$PORTS_LOCK_HELD"
  acquire_ports_lock
  if ! jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  local current
  current="$(jq -r ".tenants[\"$name\"].workers[\"$worker\"] // false" "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ "$current" == "true" ]]; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    return 0
  fi

  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --arg w "$worker" '
      .tenants[$name].workers = ((.tenants[$name].workers // {}) + { ($w): true })
    ' "$PORTS_REGISTRY" >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "failed to enable worker '$worker' for tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  [[ "$had_lock" == "true" ]] || release_ports_lock
  say "worker '$worker' for tenant '$name': disabled -> enabled" >&2
}

# Persist OpenRC worker runtime intent without changing worker selection.
# Optional field: enabled workers without it retain historical auto-start.
ports_set_worker_desired_running() {
  local name="$1" worker="$2" desired="$3"
  require_cmd jq
  case "$worker" in
    pebble|opencode|kimi|opencode2|lunardepth) ;;
    *) die "ports_set_worker_desired_running: unknown worker '$worker'" ;;
  esac
  case "$desired" in true|false) ;; *) die "worker desired_running must be true or false" ;; esac

  acquire_ports_lock
  if ! jq -e --arg name "$name" '.tenants[$name]' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    release_ports_lock
    die "tenant '$name' not in port registry"
  fi

  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" --arg worker "$worker" --argjson desired "$desired" '
      .tenants[$name].worker_runtime = (.tenants[$name].worker_runtime // {})
      | .tenants[$name].worker_runtime[$worker] =
          ((.tenants[$name].worker_runtime[$worker] // {}) + {desired_running: $desired})
    ' "$PORTS_REGISTRY" >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    release_ports_lock
    die "failed to set desired state for worker '$worker' on tenant '$name'"
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  release_ports_lock
}

# WI#1318: the database backends mt-admin can provision. "postgres" is the
# default and the only one the Hermes importer populated until now;
# "libsql-local" is an embedded libSQL file the daemon itself owns, with no
# container, no port and no separate lifecycle. Remote replicas are NOT here:
# they need the non-default libsql-remote-replica cargo feature (WI#331) and
# an out-of-band primary/replica comparison, so mt-admin refuses them instead
# of rendering an env no default build can use.
MT_DATABASE_BACKENDS=(postgres libsql-local)

# Canonical backend name, or empty when *raw* is not provisionable.
mt_database_backend_canonical() {  # <raw>
  case "${1:-}" in
    ""|postgres) printf 'postgres' ;;
    libsql-local) printf 'libsql-local' ;;
    *) return 1 ;;
  esac
}

# The tenant's provisioned database backend. An absent field (every tenant
# created before WI#1318) reads as PostgreSQL, so existing tenants keep their
# behaviour and only a deliberate add-tenant --database-backend marks a tenant
# as libSQL. An unreadable registry answers the same default rather than
# failing a lifecycle verb that only wants to skip a PostgreSQL container.
tenant_database_backend() {  # <tenant>
  local val
  val="$(jq -r --arg name "$1" \
    '.tenants[$name].database_backend // "postgres"' "$PORTS_REGISTRY" 2>/dev/null)"
  case "$val" in
    postgres|libsql-local) printf '%s' "$val" ;;
    *) printf 'postgres' ;;
  esac
}

tenant_uses_libsql() {  # <tenant>
  [[ "$(tenant_database_backend "$1")" == "libsql-local" ]]
}

# Record the tenant's backend choice. Called from ports_allocate's resume path
# (which already holds the ports lock) so a re-run of add-tenant cannot silently
# move a populated tenant to the other backend: recording the same choice is a
# no-op and any other one is refused. A tenant allocated before WI#1318 has no
# field and therefore already owns PostgreSQL data, which must never be orphaned
# by a resume that happens to pass --database-backend libsql-local; removing and
# re-adding the tenant is the only way to change its backend.
ports_set_database_backend() {  # <tenant> <backend>
  local name="$1" backend="$2" had_lock current
  require_cmd jq
  had_lock="$PORTS_LOCK_HELD"
  acquire_ports_lock
  if ! jq -e --arg name "$name" '.tenants[$name]' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    die "tenant '$name' not in port registry"
  fi
  current="$(jq -r --arg name "$name" \
    '.tenants[$name].database_backend // "postgres"' "$PORTS_REGISTRY")"
  if [[ "$current" == "$backend" ]]; then
    [[ "$had_lock" == "true" ]] || release_ports_lock
    return 0
  fi
  [[ "$had_lock" == "true" ]] || release_ports_lock
  die "tenant '$name' is already provisioned with database_backend='$current'; remove it and re-add to use '$backend'"
}

# Preserve the legacy registry field while making retirement explicit. This runs
# only after supervision and containers are confirmed stopped.
ports_retire_nanocode() {
  local name="$1" tmp
  require_cmd jq
  acquire_ports_lock
  if ! jq -e --arg name "$name" '.tenants[$name]' "$PORTS_REGISTRY" >/dev/null 2>&1; then
    release_ports_lock
    return 0
  fi
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  if ! jq --arg name "$name" '
      .tenants[$name].workers = ((.tenants[$name].workers // {}) + {nanocode: false})
    ' "$PORTS_REGISTRY" >"$tmp"; then
    rm -f "$tmp"
    release_ports_lock
    return 1
  fi
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"
  release_ports_lock
}

ports_deallocate() {
  local name="$1"
  require_cmd jq
  acquire_ports_lock

  if ! jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
    say "tenant '$name' not in port registry (already removed?)"
    release_ports_lock
    return 0
  fi

  local tmp
  tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq --arg name "$name" 'del(.tenants[$name])' "$PORTS_REGISTRY" >"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" "$PORTS_REGISTRY"

  say "deallocated ports for tenant '$name'"
  release_ports_lock
}

ports_get() {
  local name="$1" port_name="$2"
  require_cmd jq
  local port
  port="$(jq -r ".tenants[\"$name\"].ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  port="$(jq -r ".tenants[\"$name\"].extended_ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  port="$(jq -r ".tenants[\"$name\"].kimi_ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  port="$(jq -r ".tenants[\"$name\"].voice_ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  port="$(jq -r ".tenants[\"$name\"].opencode2_ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  port="$(jq -r ".tenants[\"$name\"].lunardepth_ports.$port_name // empty" "$PORTS_REGISTRY")"
  if [[ -n "$port" ]]; then
    printf '%s' "$port"
    return 0
  fi
  # Back-compat: pre-v9 registries had `reserved_5` where `vision_service` now
  # lives. Read either name; new tenants only ever carry `vision_service`.
  if [[ "$port_name" == "vision_service" ]]; then
    port="$(jq -r ".tenants[\"$name\"].extended_ports.reserved_5 // empty" "$PORTS_REGISTRY")"
    [[ -n "$port" ]] && { printf '%s' "$port"; return 0; }
  fi
  # Back-compat: pre-v10 registries had `reserved_6` where `vision_health` now
  # lives. The migration normally renames it, but direct callers must remain safe.
  if [[ "$port_name" == "vision_health" ]]; then
    port="$(jq -r ".tenants[\"$name\"].extended_ports.reserved_6 // empty" "$PORTS_REGISTRY")"
    [[ -n "$port" ]] && { printf '%s' "$port"; return 0; }
  fi
  # Back-compat: pre-v11 registries had `reserved_7`/`reserved_8` where
  # `opencode_wss`/`opencode_health` now live (renamed by ports_migrate_v11).
  # Read either name so an unmigrated tenant's opencode worker still resolves
  # its port instead of being skipped — mirrors the vision_service case above.
  if [[ "$port_name" == "opencode_wss" ]]; then
    port="$(jq -r ".tenants[\"$name\"].extended_ports.reserved_7 // empty" "$PORTS_REGISTRY")"
    [[ -n "$port" ]] && { printf '%s' "$port"; return 0; }
  fi
  if [[ "$port_name" == "opencode_health" ]]; then
    port="$(jq -r ".tenants[\"$name\"].extended_ports.reserved_8 // empty" "$PORTS_REGISTRY")"
    [[ -n "$port" ]] && { printf '%s' "$port"; return 0; }
  fi
  if [[ "$port_name" == "coord_admin" ]]; then
    port="$(jq -r ".tenants[\"$name\"].extended_ports.reserved_9 // empty" "$PORTS_REGISTRY")"
    [[ -n "$port" ]] && { printf '%s' "$port"; return 0; }
    port="$(jq -r ".tenants[\"$name\"].extended_base // empty" "$PORTS_REGISTRY")"
    [[ "$port" =~ ^[0-9]+$ ]] && { printf '%s' "$((port + 9))"; return 0; }
  fi
  return 1
}

ports_list() {
  require_cmd jq
  if [[ ! -f "$PORTS_REGISTRY" ]]; then
    say "no port registry found; run add-tenant first"
    return 0
  fi
  jq -r '.tenants | to_entries[] | "\(.key)\t\(.value.ports.gateway)\t\(.value.ports.http)\t\(.value.ports.bridge)\t\(.value.ports.postgres)\t\(.value.ports.proxy)\t\(.value.ports.weechat)\t\(.value.ports.weechat_adapter // "-")\t\(.value.extended_ports.darkirc_adapter // "-")\t\(.value.extended_ports.darkirc_irc // "-")\t\(.value.extended_ports.darkirc_rpc // "-")\t\(.value.ports.orchestrator)\t\(.value.ports.nanocode_wss // "-")\t\(.value.ports.pebble_wss // "-")\t\(.value.extended_ports.vision_service // "-")\t\(.value.extended_ports.vision_health // "-")\t\(.value.voice_ports.voice_service // "-")\t\(.value.voice_ports.voice_health // "-")\t\(.value.opencode2_ports.opencode2_wss // "-")\t\(.value.opencode2_ports.opencode2_health // "-")\t\(.value.lunardepth_ports.lunardepth_wss // "-")\t\(.value.lunardepth_ports.lunardepth_health // "-")"' "$PORTS_REGISTRY" \
    | column -t -N "TENANT,GATEWAY,HTTP,BRIDGE,PG,PROXY,WEECHAT,WS_ADPT,DARKIRC_ADPT,DARKIRC_IRC,DARKIRC_RPC,ORCH,NC_RSVD,PEBBLE,VISION_SVC,VISION_HLTH,VOICE_SVC,VOICE_HLTH,OC2_WSS,OC2_HLTH,LD_WSS,LD_HLTH"
}

tenant_exists_in_registry() {
  local name="$1"
  require_cmd jq
  jq -e ".tenants[\"$name\"]" "$PORTS_REGISTRY" >/dev/null 2>&1
}

all_tenant_names() {
  require_cmd jq
  jq -r '.tenants | keys[]' "$PORTS_REGISTRY" 2>/dev/null
}
