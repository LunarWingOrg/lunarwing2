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

refuse() {  # <message>
  echo "error: $1; registry unchanged. LUNARDEPTH_RANGE_START only seeds a missing lunardepth_range." >&2
  exit 1
}

# The environment seeds a 1000-port range only when there is no stored range.
tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
trap 'rm -f -- "$tmp"' EXIT
jq -e --arg seed "$LUNARDEPTH_RANGE_START" '
    .version = 18
    | .lunardepth_range //= ($seed | tonumber | {start: ., end: (. + 999)})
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
  ' "$PORTS_REGISTRY" >"$tmp" || refuse "could not derive LunarDepth ports; check tenant bases and lunardepth_range"

effective_start="$(jq -r '.lunardepth_range.start' "$tmp")"
effective_end="$(jq -r '.lunardepth_range.end' "$tmp")"
# Keep in sync with ports_migrate_v18. Legacy repair entries without a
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
  refuse "a LunarDepth pair is missing, contains invalid ports (expected integers in 1024-65535), or would fall outside the configured range ${effective_start}-${effective_end}. Check prefilled pairs and allow enough space for the highest tenant offset"
fi

# Compare quoted legacy reservations numerically without rewriting them.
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
' "$tmp")"
health_metrics_conflict="$(jq -r '
  (.health_metrics_port | tonumber? // 0) as $port
  | $port >= .lunardepth_range.start and $port <= .lunardepth_range.end
' "$tmp")"
if [[ "$collisions" -ne 0 ]]; then
  refuse "migration would create $collisions colliding port(s)"
fi
if [[ "$health_metrics_conflict" == "true" ]]; then
  refuse "lunardepth range ${effective_start}-${effective_end} overlaps the health_metrics slot"
fi

chmod 0644 "$tmp"
mv "$tmp" "$PORTS_REGISTRY"
trap - EXIT
echo "port registry migrated to v18 (lunardepth range ${effective_start}-${effective_end})"
echo "rollback if needed: cp $backup $PORTS_REGISTRY"
