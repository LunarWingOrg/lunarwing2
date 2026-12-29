#!/usr/bin/env bash
# Migrate the multi-tenant port registry from v18 to v19.
#
# Records `vision.mode = "disabled"` for tenants that provably run no managed
# LunarVision sidecar (WI#1136).
#
# Why: migrate-ports-v10 reserved vision_service / vision_health ports for every
# tenant unconditionally, including tenants created before the sidecar became
# standard. The health pipeline only understood `local` and `external`, so a
# tenant with no vision stanza at all defaulted to `local` and was probed
# forever against a port nothing ever listens on — pinning the lunarvision
# component critical on every host holding such a tenant.
#
# The registry is the only thing this script changes. It consults the filesystem
# once, here, to decide which tenants are sidecar-less; the health pipeline
# never infers intent from disk state and keeps probing any tenant that is not
# explicitly disabled.
#
# No ports move and no tenant's running services are touched.

set -euo pipefail

PORTS_REGISTRY="${PORTS_REGISTRY:-/etc/lunarwing/ports.json}"
OPENRC_INITD_DIR="${LUNARWING_MT_OPENRC_INITD_DIR:-/etc/init.d}"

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
if [[ "$current_version" -ge 19 ]]; then
  echo "already at v${current_version}, nothing to do"
  exit 0
fi
if [[ "$current_version" -lt 18 ]]; then
  echo "error: registry at v${current_version}; migrate through v18 first" >&2
  exit 1
fi

backup="${PORTS_REGISTRY}.bak.$(date -u +%Y%m%d%H%M%S)"
cp -p "$PORTS_REGISTRY" "$backup"
echo "backed up registry to $backup"

# True only when the tenant provably has NO managed sidecar: no OpenRC init
# script, no systemd user Quadlet or fallback unit, and no container.
#
# Anything that cannot be positively ruled out counts as "has a sidecar", so an
# unreadable path or an unavailable container runtime leaves the tenant on its
# current `local` default rather than silently silencing a real service.
has_vision_sidecar() { # <tenant>
  local name="$1" container="lunarwing-vision-${1}" home="$2" path rt uid
  for path in \
    "$OPENRC_INITD_DIR/$container" \
    "$OPENRC_INITD_DIR/${container}-sup" \
    "$home/.config/containers/systemd/${container}.container" \
    "$home/.config/systemd/user/${container}.service"; do
    [[ -e "$path" || -L "$path" ]] && return 0
  done

  rt="$(command -v podman || command -v docker || true)"
  [[ -n "$rt" ]] || return 0
  uid="$(id -u "$name" 2>/dev/null || true)"
  [[ -n "$uid" ]] || return 0

  # A rootless tenant keeps its own container store under its own account, so
  # root's store is NOT the tenant's — asking root returns an empty list with a
  # success status, which would read as "no sidecar" for a tenant that has one.
  # Query as the tenant (mirroring mt-admin's _ctr), and treat any failure to
  # ask as "present".
  local -a as_tenant=()
  if [[ "$EUID" -eq 0 ]]; then
    as_tenant=(sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid")
  fi
  local names
  if ! names="$("${as_tenant[@]}" "$rt" ps -a --format '{{.Names}}' 2>/dev/null)"; then
    return 0
  fi
  grep -qx "$container" <<<"$names" && return 0
  return 1
}

tmp="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
cp "$PORTS_REGISTRY" "$tmp"
changed=0
while IFS= read -r name; do
  [[ -n "$name" ]] || continue
  # An explicit mode is operator-declared and is never rewritten.
  [[ -z "$(jq -r --arg name "$name" '.tenants[$name].vision.mode // empty' "$tmp")" ]] || continue
  if has_vision_sidecar "$name" "/home/$name"; then
    echo "  $name: sidecar present; leaving vision mode unset (local)"
    continue
  fi
  next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
  jq --arg name "$name" '.tenants[$name].vision = {mode: "disabled"}' "$tmp" >"$next"
  mv "$next" "$tmp"
  changed=$((changed + 1))
  echo "  $name: no sidecar; recorded vision.mode=disabled"
done < <(jq -r '.tenants // {} | keys[]' "$tmp")

next="$(mktemp "$PORTS_REGISTRY.tmp.XXXXXX")"
jq '.version = 19' "$tmp" >"$next"
rm -f "$tmp"
chmod 0644 "$next"
mv "$next" "$PORTS_REGISTRY"
echo "port registry migrated to v19 (${changed} tenant(s) recorded as vision disabled)"
echo "rollback if needed: cp $backup $PORTS_REGISTRY"
