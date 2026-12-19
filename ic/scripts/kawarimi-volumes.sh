#!/usr/bin/env bash
#
# kawarimi-volumes.sh — the shared catalog of EXPORTABLE MOUNTED VOLUMES for
# Kawarimi machine migration (WI#312).
#
# Sourced by BOTH ic/scripts/export-tenant.sh (source host) and
# ic/scripts/import-tenant.sh (target host). Neither script sources mt-admin, so
# this file must stay standalone: it defines the volume catalog, the selection
# grammar, and the bundle-member naming contract, and nothing else.
#
# ## What a "volume" is here
#
# The tenant's database + secret store are the creature; the mounted volumes are
# its territory — the bind-mounted state an agent actually works in and that
# `state.tar.gz` deliberately does NOT carry. Today that means the per-worker
# workspace bind mounts under `<tenant home>/lunarwing/`:
#
#   lunarwing/opencode-workspace    -> /workspace (opencode lane)
#   lunarwing/opencode2-workspace   -> /workspace (opencode2 lane)
#   lunarwing/kimi-workspace        -> /workspace (kimi lane)
#   lunarwing/pebble-workspace      -> /workspace (pebble lane)
#   lunarwing/lunardepth-workspace  -> /workspace (lunardepth lane)
#   lunarwing/state/skills          -> SKILLS_DIR (user-placed skills, Trusted)
#   lunarwing/state/installed_skills-> SKILLS_INSTALLED_DIR (registry-installed)
#
# Each is a DISPOSABLE-by-default piece: excluding one must leave the target
# tenant fully functional, just without that lane's working files.
#
# ## Optional, per-volume inclusion
#
# Selection is explicit and per volume. There is NO implicit "all": a plain
# export (`export-tenant.sh <tenant>`) carries NO volumes. Older bundles can
# still restore both skills trees from their generic state archive.
#
#   --with-volume all          every catalog volume
#   --with-volume <name>       one catalog volume (repeatable)
#   --with-volume <name>,<name> comma-separated, repeatable
#
# An unknown name is a hard error on BOTH sides — an operator typo must never
# silently degrade into a smaller bundle, and an import must never accept a
# member it cannot map to a catalog entry.
#
# ## Bundle contract
#
# Each selected volume becomes exactly one top-level bundle member named
#   volume-<name>.tar.gz
# containing the volume's tree rooted at a single top-level directory `<name>/`
# (the catalog entry's `archive_root`). Ownership, modes, and mtimes are
# preserved by tar with `--numeric-owner`; the importer restores them as the
# target tenant.
#
# `manifest-volumes.env` lists the carried volumes, one `name` per line-key:
#   VOLUME_<NAME>=<archive_root>
# so an importer can validate the manifest against the catalog without trusting
# the member filenames alone.

# Guard against double-sourcing (export re-enters itself through mt-admin's
# migration-export-boundary; the child must see the same catalog).
if [[ -n "${KAWARIMI_VOLUMES_SOURCED:-}" ]]; then
  return 0 2>/dev/null || true
fi
KAWARIMI_VOLUMES_SOURCED=1

# A bundle member name is `volume-<name>.tar.gz`; keep both halves in one place
# so the exporter and the importer's allowlist cannot drift.
KAWARIMI_VOLUME_MEMBER_PREFIX="volume-"
KAWARIMI_VOLUME_MEMBER_SUFFIX=".tar.gz"
# shellcheck disable=SC2034  # consumed by the scripts that source this file
KAWARIMI_VOLUME_MANIFEST_NAME="manifest-volumes.env"

# Catalog: <name>|<path relative to the tenant's lunarwing root>|<kind>
#
# kind is `workspace` (a worker lane's /workspace bind mount) or `skills`
# (a skills directory the daemon discovers). The kind is descriptive only —
# selection, archiving, and restore are identical for both.
KAWARIMI_VOLUME_CATALOG=(
  "opencode-workspace|opencode-workspace|workspace"
  "opencode2-workspace|opencode2-workspace|workspace"
  "kimi-workspace|kimi-workspace|workspace"
  "pebble-workspace|pebble-workspace|workspace"
  "lunardepth-workspace|lunardepth-workspace|workspace"
  "skills|state/skills|skills"
  "installed-skills|state/installed_skills|skills"
)

# kawarimi_volume_catalog_has <name> — 0 when <name> is a catalog entry.
kawarimi_volume_catalog_has() {
  local want="$1" entry name
  for entry in "${KAWARIMI_VOLUME_CATALOG[@]}"; do
    name="${entry%%|*}"
    [[ "$name" == "$want" ]] && return 0
  done
  return 1
}

# kawarimi_volume_catalog_list — print every catalog name, one per line.
kawarimi_volume_catalog_list() {
  local entry
  for entry in "${KAWARIMI_VOLUME_CATALOG[@]}"; do
    printf '%s\n' "${entry%%|*}"
  done
}

# kawarimi_volume_relpath <name> — the volume's path relative to the tenant's
# lunarwing root, or return 1 when the name is not in the catalog.
kawarimi_volume_relpath() {
  local want="$1" entry name rest
  for entry in "${KAWARIMI_VOLUME_CATALOG[@]}"; do
    name="${entry%%|*}"
    rest="${entry#*|}"
    if [[ "$name" == "$want" ]]; then
      printf '%s' "${rest%%|*}"
      return 0
    fi
  done
  return 1
}

# kawarimi_volume_kind <name> — the descriptive kind, or return 1.
kawarimi_volume_kind() {
  local want="$1" entry name rest
  for entry in "${KAWARIMI_VOLUME_CATALOG[@]}"; do
    name="${entry%%|*}"
    if [[ "$name" == "$want" ]]; then
      rest="${entry#*|}"
      printf '%s' "${rest#*|}"
      return 0
    fi
  done
  return 1
}

# kawarimi_volume_member_name <name> — the bundle member for a catalog volume.
kawarimi_volume_member_name() {
  printf '%s%s%s' "$KAWARIMI_VOLUME_MEMBER_PREFIX" "$1" "$KAWARIMI_VOLUME_MEMBER_SUFFIX"
}

# kawarimi_volume_name_from_member <member> — the catalog name a bundle member
# claims to carry, or return 1 when the member is not a volume member at all.
kawarimi_volume_name_from_member() {
  local member="$1" name
  [[ "$member" == "$KAWARIMI_VOLUME_MEMBER_PREFIX"*"$KAWARIMI_VOLUME_MEMBER_SUFFIX" ]] \
    || return 1
  name="${member#"$KAWARIMI_VOLUME_MEMBER_PREFIX"}"
  name="${name%"$KAWARIMI_VOLUME_MEMBER_SUFFIX"}"
  [[ -n "$name" ]] || return 1
  printf '%s' "$name"
}

# kawarimi_volume_valid_name <name> — the name is safe to interpolate into a
# path and into the manifest. Catalog names satisfy this by construction; the
# check exists so a hand-written manifest or a hostile bundle member cannot
# smuggle a traversal, a separator, or a control character through.
kawarimi_volume_valid_name() {
  local name="$1"
  [[ -n "$name" ]] || return 1
  [[ "$name" =~ ^[a-z0-9][a-z0-9-]{0,63}$ ]] || return 1
  [[ "$name" != *..* ]] || return 1
  return 0
}

# kawarimi_volume_manifest_key <name> — the manifest key for a catalog volume.
kawarimi_volume_manifest_key() {
  local name="$1" upper
  upper="${name//-/_}"
  printf 'VOLUME_%s' "${upper^^}"
}

# kawarimi_volume_select_add <array-name> <spec> — append every catalog volume
# named by <spec> to the named array, de-duplicating repeats.
#
# <spec> is `all`, one catalog name, or a comma-separated list of names. An
# unknown name is fatal via the caller-supplied KAWARIMI_VOLUME_DIE function
# (defaulting to a plain stderr message + exit 1), because both exporters and
# importers must refuse a volume they cannot place.
kawarimi_volume_select_add() {
  local array_name="$1" spec="$2" item name
  local -n _kawarimi_volume_out="$array_name"
  local -a _kawarimi_volume_items=()
  local IFS=','
  read -r -a _kawarimi_volume_items <<<"$spec" || true
  unset IFS
  (( ${#_kawarimi_volume_items[@]} > 0 )) \
    || kawarimi_volume_refuse "empty --with-volume selection"
  for item in "${_kawarimi_volume_items[@]}"; do
    # Trim surrounding whitespace so `--with-volume "a, b"` behaves like two
    # separate selections instead of failing on a stray space.
    item="${item#"${item%%[![:space:]]*}"}"
    item="${item%"${item##*[![:space:]]}"}"
    [[ -n "$item" ]] || kawarimi_volume_refuse "empty entry in --with-volume '$spec'"
    if [[ "$item" == "all" ]]; then
      for name in $(kawarimi_volume_catalog_list); do
        _kawarimi_volume_out+=("$name")
      done
      continue
    fi
    kawarimi_volume_catalog_has "$item" \
      || kawarimi_volume_refuse "unknown volume '$item' (known: $(kawarimi_volume_catalog_list | tr '\n' ' '))"
    _kawarimi_volume_out+=("$item")
  done
}

# kawarimi_volume_select_dedupe <array-name> — collapse repeats in place.
kawarimi_volume_select_dedupe() {
  local array_name="$1" name
  local -n _kawarimi_volume_in="$array_name"
  local -a _kawarimi_volume_seen=() _kawarimi_volume_unique=()
  for name in "${_kawarimi_volume_in[@]}"; do
    local already=false existing
    for existing in "${_kawarimi_volume_seen[@]}"; do
      [[ "$existing" == "$name" ]] && { already=true; break; }
    done
    $already && continue
    _kawarimi_volume_seen+=("$name")
    _kawarimi_volume_unique+=("$name")
  done
  _kawarimi_volume_in=("${_kawarimi_volume_unique[@]}")
}

# kawarimi_volume_refuse <message> — the failure path shared by both scripts.
# Callers may override KAWARIMI_VOLUME_DIE to route through their own die().
kawarimi_volume_refuse() {
  if declare -F KAWARIMI_VOLUME_DIE >/dev/null 2>&1; then
    KAWARIMI_VOLUME_DIE "$1"
    return 1
  fi
  printf 'error: %s\n' "$1" >&2
  exit 1
}
