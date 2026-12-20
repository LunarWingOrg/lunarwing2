#!/usr/bin/env bash
# Migrate the multi-tenant port registry from v17 to v18, adding opt-in LunarDepth ports.
#
# Validation must agree with the in-library migration
# (ic/scripts/mt-admin-lib/03-ports-registry.sh: ports_migrate_v18), which
# checks collisions, out-of-range results and the health_metrics overlap and
# refuses before touching the registry. WI#1250 found this script missing the
# out-of-range check and validating the host slot against the environment
# range instead of the registry's configured one, so it accepted results the
# library refuses.

set -euo pipefail

PORTS_REGISTRY="${PORTS_REGISTRY:-/etc/lunarwing/ports.json}"
LUNARDEPTH_RANGE_START="${LUNARDEPTH_RANGE_START:-52000}"

if [[ "$PORTS_REGISTRY" == "/etc/lunarwing/ports.json" && $EUID -ne 0 ]]; then
  echo "error: must run as root" >&2
  exit 1
fi
[[ -f "$PORTS_REGISTRY" ]] || { echo "error: $PORTS_REGISTRY not found" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "error: jq is required" >&2; exit 1; }
command -v flock >/dev/null 2>&1 || { echo "error: flock is required" >&2; exit 1; }

exec 199<"$(dirname "$PORTS_REGISTRY")"
flock -x 199
current_version="$(jq -r '.version // 0' "$PORTS_REGISTRY")"
if [[ "$current_version" -ge 18 ]]; then
  echo "already at v${current_version}, nothing to do"
  exit 0
fi
if [[ "$current_version" -lt 17 ]]; then
  echo "error: registry at v${current_version}; migrate through v17 first" >&2
  exit 1
fi
[[ "$LUNARDEPTH_RANGE_START" =~ ^[0-9]+$ ]] || { echo "error: LUNARDEPTH_RANGE_START must be numeric" >&2; exit 1; }

backup="${PORTS_REGISTRY}.bak.$(date -u +%Y%m%d%H%M%S)"
cp -p "$PORTS_REGISTRY" "$backup"
echo "backed up registry to $backup"

# The registry's own lunardepth_range wins when it is already configured; the
# environment override only seeds a registry that has none (same precedence as
# the in-library migration). range_end is only the fallback for that seed.
range_end=$((LUNARDEPTH_RANGE_START + 999))
tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
jq --argjson lstart "$LUNARDEPTH_RANGE_START" --argjson lend "$range_end" '
    .version = 18
    | .lunardepth_range = ((.lunardepth_range) // {"start": $lstart, "end": $lend})
    | .lunardepth_block_size = ((.lunardepth_block_size) // 2)
    | ( .range.start // 10000 ) as $rstart
    | ( .lunardepth_range.start ) as $lstart
    | .tenants |= with_entries(
        .value |= (
          if .base_port then
            ( .base_port - $rstart + $lstart ) as $lbase
            | .lunardepth_base = ((.lunardepth_base) // $lbase)
            | .lunardepth_ports = ((.lunardepth_ports) // {
                lunardepth_wss: ($lbase + 0),
                lunardepth_health: ($lbase + 1)
              })
            | .workers.lunardepth = ((.workers.lunardepth) // false)
          else . end
        )
      )
  ' "$PORTS_REGISTRY" >"$tmp"

collisions="$(jq -r '
  [ .tenants[]
    | ((.ports // {}) | to_entries[] | .value),
      ((.extended_ports // {}) | to_entries[] | .value),
      ((.kimi_ports // {}) | to_entries[] | .value),
      ((.voice_ports // {}) | to_entries[] | .value),
      ((.opencode2_ports // {}) | to_entries[] | .value),
      ((.lunardepth_ports // {}) | to_entries[] | .value)
  ]
  | group_by(.) | map(select(length > 1)) | length
' "$tmp")"
# Every derived LunarDepth port must stay inside the *effective* range — the
# registry's configured one when present, the environment seed otherwise. A
# tenant whose base sits past the range would otherwise be handed ports that
# another range already owns.
out_of_range="$(jq -r '
  (.lunardepth_range.start) as $lstart | (.lunardepth_range.end) as $lend
  | [ .tenants[] | (.lunardepth_ports // {}) | to_entries[] | .value
      | select(type == "number") | select(. < $lstart or . > $lend) ] | length
' "$tmp")"
health_metrics_conflict="$(jq -r '
  ((.health_metrics_port // 0) >= .lunardepth_range.start and (.health_metrics_port // 0) <= .lunardepth_range.end) | tostring
' "$tmp")"
effective_start="$(jq -r '.lunardepth_range.start' "$tmp")"
effective_end="$(jq -r '.lunardepth_range.end' "$tmp")"
refuse() {  # <message>
  echo "error: $1; registry unchanged" >&2
  rm -f -- "$tmp"
  exit 1
}
if [[ "$collisions" -ne 0 ]]; then
  refuse "migration would create $collisions colliding port(s)"
fi
if [[ "$out_of_range" -ne 0 ]]; then
  refuse "$out_of_range LunarDepth port(s) would fall outside the configured range ${effective_start}-${effective_end}"
fi
if [[ "$health_metrics_conflict" == "true" ]]; then
  refuse "lunardepth range ${effective_start}-${effective_end} overlaps the health_metrics slot"
fi

chmod 0644 "$tmp"
mv "$tmp" "$PORTS_REGISTRY"
echo "port registry migrated to v18 (lunardepth range ${effective_start}-${effective_end})"
echo "rollback if needed: cp $backup $PORTS_REGISTRY"
