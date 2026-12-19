#!/usr/bin/env bash
#
# import-tenant.sh — recreate a tenant on a FRESH LunarWing host from a bundle made
# by export-tenant.sh (see docs/ops/MT-MACHINE-MIGRATION.md). MACHINE MIGRATION.
#
# Runs on the NEW (target) host with a v1.1.4-class mt-admin. Init-system agnostic:
# all init/runtime-specific work is delegated to lunarwing-mt-admin.sh, which
# auto-detects systemd vs OpenRC and rootless-podman vs rootful-docker. The new
# host's init system need not match the old host's.
#
# Flow:
#   add-tenant --no-health (fresh: clone, ports, THROWAWAY secrets, empty PG, units;
#     NO daemon) -> build-tenant + workers -> INJECT carried secrets/config (incl.
#     SECRETS_MASTER_KEY — without it the restored DB's encrypted secrets are dead;
#     verified verbatim before restore) -> restore-tenant (DB) -> verify/rekey
#     owner scope -> restore state dir (OMEMO/workspace) -> install-wasm
#     (fresh v1.1.4 artifacts) -> [--start] start.
#
# Intra-host tokens (gateway/bridge/webhook/relay) are NOT carried — add-tenant minted
# fresh, self-consistent ones (so config.toml's worker auth matches the gateway token).
# Gateway-UI / external-webhook clients re-authenticate after cutover.
#
# CUTOVER: the new daemon uses the SAME XMPP JID as the old one; two simultaneous
# logins conflict. Import STAGES without starting by default. Starting requires you
# to confirm the old side is stopped (export already stops it) — this confirmation is
# NOT satisfied by --yes alone; pass --old-stopped for an unattended start.
#
# Usage (run as root on the new host):
#   sudo ic/scripts/import-tenant.sh <bundle.7z|bundle.tar> [--name <t>] [--start] [--old-stopped]
#        [--with-pebble] [--with-opencode] [--with-kimi] [--with-opencode2] [--with-toolchains]
#        [--opencode2-model <model>] [--opencode2-base-url <url>]
#        [--with-lunardepth --lunardepth-model <model> --lunardepth-base-url <url> --lunardepth-api-key-file <path>]
#        [--with-vision] [--docker-group]
#        [--owner-scope <old_scope>] [--dry-run] [--yes] [--resume] [--force]
#
# Mounted volumes (WI#312) need no import flag: every volume-<name>.tar.gz member
# the bundle carries is restored, and every catalog volume the bundle omits is
# left empty. Selecting volumes is an EXPORT-side decision (--with-volume), so
# the bundle alone is the record of what the migrating agent packed.
#
# Encrypted bundles read their passphrase from KAWARIMI_PASS_FD, KAWARIMI_PASS,
# KAWARIMI_PASS_FILE, or an interactive prompt, in that order. The passphrase is
# fed to 7z over stdin and never placed in command argv.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DARKIRC_MANIFEST_NAME="darkirc-contacts-v1.json"
DARKIRC_SCOPE_RE='^[0-9a-f]{32}$'
BUNDLE_HAS_DARKIRC_MANIFEST=false
BUNDLE_DARKIRC_MANIFEST_MEMBER=""
BUNDLE_DARKIRC_MANIFEST_MODE_OK=false
BUNDLE_FORMAT=""
KAWARIMI_ARCHIVE_PASS=""
# WI#312: optional mounted volumes. Populated while validating the bundle's
# top-level members, so an unknown or malformed volume member is refused before
# anything is extracted or restored.
BUNDLE_HAS_VOLUME_MANIFEST=false
BUNDLE_VOLUME_MANIFEST_MEMBER=""
BUNDLE_VOLUME_MEMBERS=()

# Import treats the bundle as untrusted input. Only the keys below are accepted.
# The tenant-side merge ignores legacy Nanocode and LunarDepth entries.
IMPORT_LUNARWING_KEYS=(
  SECRETS_MASTER_KEY XMPP_JID XMPP_PASSWORD XMPP_DM_POLICY XMPP_ALLOW_FROM
  XMPP_ALLOW_ROOMS XMPP_ENCRYPTED_ROOMS XMPP_ALLOW_PLAINTEXT_FALLBACK
  XMPP_OMEMO_DEVICE_ID LLM_API_KEY LLM_MODEL NANOCODE_MODEL OPENCODE_MODEL KIMI_MODEL OPENCODE2_MODEL
  KIMI_API_KEY GOTIFY_URL GATEWAY_HOST MASCOT_ENABLED HTTP_HOST LLM_BASE_URL NANOCODE_BASE_URL
  OPENCODE_BASE_URL KIMI_BASE_URL OPENCODE2_BASE_URL
  LUNARDEPTH_BASE_URL LUNARDEPTH_MODEL LUNARDEPTH_ALLOW_INSECURE_HTTP
  LUNARDEPTH_ALLOW_PLACEHOLDER_KEY LUNARDEPTH_API_KEY
)
IMPORT_BRIDGE_KEYS=(
  XMPP_JID XMPP_PASSWORD XMPP_DM_POLICY XMPP_ALLOW_FROM_JSON
  XMPP_ALLOW_ROOMS_JSON XMPP_ENCRYPTED_ROOMS_JSON XMPP_DEVICE_ID
  XMPP_ALLOW_PLAINTEXT_FALLBACK
)
IMPORT_VISION_KEYS=(VL_URL VL_MODEL LUNARWING_AUTH_TOKEN)
INJECTED_MASTER_KEY_VERIFIED=false

BUNDLE=""
NAME_OVERRIDE=""
DO_START=false
OLD_STOPPED=false
WITH_DOCKER_GROUP=false
WITH_PEBBLE=false
WITH_OPENCODE=false
WITH_KIMI=false
WITH_OPENCODE2=false
OPENCODE2_MODEL_OVERRIDE=""
OPENCODE2_BASE_URL_OVERRIDE=""
WITH_LUNARDEPTH=false
LUNARDEPTH_MODEL=""
LUNARDEPTH_BASE_URL=""
LUNARDEPTH_API_KEY=""
LUNARDEPTH_API_KEY_FILE=""
LUNARDEPTH_ALLOW_INSECURE=false
LUNARDEPTH_ALLOW_PLACEHOLDER=false
WITH_TOOLCHAINS=false
WITH_VISION=false
OWNER_SCOPE=""
DRY_RUN=false
AUTO_YES=false
FORCE=false
RESUME=false
MAX_BUNDLE_BYTES="${KAWARIMI_MAX_BUNDLE_BYTES:-107374182400}"
MAX_STATE_BYTES="${KAWARIMI_MAX_STATE_BYTES:-107374182400}"
MAX_STATE_ENTRIES="${KAWARIMI_MAX_STATE_ENTRIES:-1000000}"
# WI#312: mounted volumes are separate from the state archive, so they get their
# own ceilings. A worker workspace can be far larger than the daemon state dir.
MAX_VOLUME_BYTES="${KAWARIMI_MAX_VOLUME_BYTES:-107374182400}"
MAX_VOLUME_ENTRIES="${KAWARIMI_MAX_VOLUME_ENTRIES:-1000000}"
IMPORT_STAGE_ROOT="${KAWARIMI_IMPORT_STAGE_ROOT:-/var/lib/lunarwing-import-stage}"

say()    { printf '%s\n' "$*"; }
die()    { printf 'error: %s\n' "$*" >&2; exit 1; }
# need_value "$@" — the same function as in mt-admin-lib/00-common.sh, which
# this stand-alone script does not source (WI#637). A flag needs a value, and
# a value that has the shape of a flag (two dashes, then lowercase letters,
# digits and hyphens, with or without =value) is refused, so a forgotten
# value never swallows the next flag. Keep the body identical to the
# library's; the rule is described there, and
# test-mt-admin-flag-value-guards.sh compares the two.
need_value() {
  local flag="$1" name
  [[ $# -ge 2 ]] || die "$flag requires a value"
  name="${2%%=*}"
  case "$name" in
    --[abcdefghijklmnopqrstuvwxyz0123456789]*) ;;
    *) return 0 ;;
  esac
  [[ -z "${name//[abcdefghijklmnopqrstuvwxyz0123456789-]/}" ]] || return 0
  case "$flag" in
    --xmpp-password | --llm-api-key | --nanogpt-api-key)
      die "$flag requires a value, and a value cannot look like a flag (the value given is not shown)"
      ;;
  esac
  die "$flag requires a value, and a value cannot look like a flag (found: $name)"
}
_read_secret_file() {
  local path="$1" value
  [[ -f "$path" && ! -L "$path" ]] || die "secret file must be a regular non-symlink file: $2"
  value="$(<"$path")"
  [[ -n "$value" && "$value" != *$'\n'* && "$value" != *$'\r'* ]] || die "secret file must contain one nonempty line: $2"
  printf '%s' "$value"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --name)          need_value "$@"; NAME_OVERRIDE="$2"; shift 2 ;;
    --start)         DO_START=true; shift ;;
    --old-stopped)   OLD_STOPPED=true; shift ;;
    --docker-group)  WITH_DOCKER_GROUP=true; shift ;;
    --with-nanocode) printf 'error: Nanocode worker is retired; remove --with-nanocode\n' >&2; exit 2 ;;
    --with-pebble)   WITH_PEBBLE=true; shift ;;
    --with-opencode)   WITH_OPENCODE=true; shift ;;
    --with-kimi)       WITH_KIMI=true; shift ;;
    --with-opencode2)  WITH_OPENCODE2=true; shift ;;
    --opencode2-model) need_value "$@"; OPENCODE2_MODEL_OVERRIDE="$2"; shift 2 ;;
    --opencode2-base-url) need_value "$@"; OPENCODE2_BASE_URL_OVERRIDE="$2"; shift 2 ;;
    --with-lunardepth) WITH_LUNARDEPTH=true; shift ;;
    --lunardepth-model) need_value "$@"; LUNARDEPTH_MODEL="$2"; shift 2 ;;
    --lunardepth-base-url) need_value "$@"; LUNARDEPTH_BASE_URL="$2"; shift 2 ;;
    --lunardepth-api-key-file) need_value "$@"; LUNARDEPTH_API_KEY_FILE="$2"; LUNARDEPTH_API_KEY="$(_read_secret_file "$2" "LunarDepth API key")"; shift 2 ;;
    --lunardepth-allow-insecure-http) LUNARDEPTH_ALLOW_INSECURE=true; shift ;;
    --lunardepth-allow-unauthenticated-gateway) LUNARDEPTH_ALLOW_PLACEHOLDER=true; shift ;;
    --with-toolchains) WITH_TOOLCHAINS=true; shift ;;
    --with-vision)     WITH_VISION=true; shift ;;
    --owner-scope)      need_value "$@"; OWNER_SCOPE="$2"; shift 2 ;;
    --dry-run)       DRY_RUN=true; shift ;;
    --yes|-y)        AUTO_YES=true; shift ;;
    --force)         FORCE=true; shift ;;
    --resume)        RESUME=true; shift ;;
    -*)              printf 'unknown arg: %s\n' "$1" >&2; exit 2 ;;
    *)               BUNDLE="$1"; shift ;;
  esac
done

# WI#312: the exportable-volume catalog is shared with export-tenant.sh so the
# two sides cannot drift on which volumes exist or how they are named. Route its
# refusals through this script's die().
KAWARIMI_VOLUME_DIE() { die "$1"; }
# shellcheck source=kawarimi-volumes.sh
source "$SCRIPT_DIR/kawarimi-volumes.sh"

banner() { printf '\n========== %s ==========\n' "$*"; }
note()   { printf '  · %s\n' "$*"; }
confirm() { $AUTO_YES && return 0; local a; read -r -p "$1 [y/N] " a; [[ "$a" == y || "$a" == Y ]]; }
run()    { if $DRY_RUN; then printf '  [dry-run] %s\n' "$*"; return 0; fi; printf '  + %s\n' "$*"; "$@"; }

bundle_owner_is_trusted() {
  local owner="$1" sudo_uid="${SUDO_UID:-}" sudo_user="${SUDO_USER:-}" resolved_uid
  [[ "$owner" == 0 ]] && return 0
  [[ "$sudo_uid" =~ ^[0-9]+$ && "$sudo_uid" != 0 && -n "$sudo_user" ]] || return 1
  resolved_uid="$(id -u -- "$sudo_user" 2>/dev/null || true)"
  [[ "$resolved_uid" == "$sudo_uid" && "$owner" == "$sudo_uid" ]]
}

prepare_resume_marker_dir() {
  RESUME_MARKER_DIR="$IMPORT_STAGE_ROOT/resume"
  [[ ! -L "$RESUME_MARKER_DIR" ]] || die "Kawarimi resume marker directory is a symlink"
  if [[ ! -e "$RESUME_MARKER_DIR" ]]; then
    (umask 077; mkdir -- "$RESUME_MARKER_DIR") \
      || die "could not create Kawarimi resume marker directory"
  fi
  [[ -d "$RESUME_MARKER_DIR" && ! -L "$RESUME_MARKER_DIR" \
    && "$(stat -c '%u:%a' "$RESUME_MARKER_DIR" 2>/dev/null)" == "$EUID:700" ]] \
    || die "unsafe Kawarimi resume marker directory"
}

write_resume_marker() {
  local marker="$RESUME_MARKER_DIR/$TENANT" tmp
  tmp="$(mktemp "$RESUME_MARKER_DIR/.${TENANT}.XXXXXX")" \
    || die "could not create import resume marker"
  chmod 0600 "$tmp"
  printf 'schema=lunarwing.kawarimi-resume/v1\ntenant=%s\nscope_id=%s\nbundle_sha256=%s\n' \
    "$TENANT" "$DARKIRC_SCOPE_ID" "$BUNDLE_SHA256" >"$tmp"
  mv -f -- "$tmp" "$marker" || die "could not publish import resume marker"
}

validate_resume_marker() {
  local marker="$RESUME_MARKER_DIR/$TENANT" owner mode links
  [[ -f "$marker" && ! -L "$marker" ]] || die "no trusted partial-import marker for '$TENANT'"
  owner="$(stat -c '%u' "$marker" 2>/dev/null || true)"
  mode="$(stat -c '%a' "$marker" 2>/dev/null || true)"
  links="$(stat -c '%h' "$marker" 2>/dev/null || true)"
  [[ "$owner" == "$EUID" && "$mode" == 600 && "$links" == 1 ]] \
    || die "unsafe partial-import marker for '$TENANT'"
  grep -Fqx 'schema=lunarwing.kawarimi-resume/v1' "$marker" \
    && grep -Fqx "tenant=$TENANT" "$marker" \
    && grep -Fqx "scope_id=$DARKIRC_SCOPE_ID" "$marker" \
    && grep -Fqx "bundle_sha256=$BUNDLE_SHA256" "$marker" \
    || die "partial-import marker does not match tenant, scope, and bundle"
}

clear_resume_marker() {
  rm -f -- "$RESUME_MARKER_DIR/$TENANT"
}

stream_bundle_manifest() {
  if [[ "$BUNDLE_FORMAT" == 7z ]]; then
    { printf '%s\n' "$KAWARIMI_ARCHIVE_PASS"; } \
      | 7z x -so "$BUNDLE" "$BUNDLE_DARKIRC_MANIFEST_MEMBER" 2>/dev/null
  else
    tar -xOf "$BUNDLE" "$BUNDLE_DARKIRC_MANIFEST_MEMBER"
  fi
}

run_bundle_manifest_stdin() {  # <command> [args...]
  if $DRY_RUN; then
    printf '  [dry-run] %s < %s\n' "$*" "$DARKIRC_MANIFEST_NAME"
    return 0
  fi
  printf '  + %s < %s\n' "$*" "$DARKIRC_MANIFEST_NAME"
  stream_bundle_manifest | "$@"
}

normalize_bundle_member() {
  BUNDLE_MEMBER="$1"
  while [[ "$BUNDLE_MEMBER" == ./* ]]; do BUNDLE_MEMBER="${BUNDLE_MEMBER#./}"; done
  [[ -n "$BUNDLE_MEMBER" && "$BUNDLE_MEMBER" != /* ]] \
    || die "bundle contains an absolute or empty path"
  case "/$BUNDLE_MEMBER/" in
    */../*) die "bundle contains parent-directory traversal: $1" ;;
  esac
}

validate_bundle_member_name() {
  normalize_bundle_member "$1"
  case "$BUNDLE_MEMBER" in
    meta.txt|db.dump|manifest-lunarwing.env|manifest-bridge.env|manifest-vision.env|state.tar.gz) ;;
    "$KAWARIMI_VOLUME_MANIFEST_NAME")
      BUNDLE_HAS_VOLUME_MANIFEST=true
      BUNDLE_VOLUME_MANIFEST_MEMBER="$1"
      ;;
    "$KAWARIMI_VOLUME_MEMBER_PREFIX"*"$KAWARIMI_VOLUME_MEMBER_SUFFIX")
      # WI#312: a volume member is accepted only when its name maps to a catalog
      # entry, so a hostile or hand-made bundle cannot smuggle an arbitrary
      # archive past the allowlist under a volume-looking filename.
      volume_name="$(kawarimi_volume_name_from_member "$BUNDLE_MEMBER")" \
        || die "bundle contains a malformed volume member '$BUNDLE_MEMBER'"
      kawarimi_volume_valid_name "$volume_name" \
        || die "bundle contains an unsafe volume member name '$BUNDLE_MEMBER'"
      kawarimi_volume_catalog_has "$volume_name" \
        || die "bundle contains volume member '$BUNDLE_MEMBER' that is not in the volume catalog"
      BUNDLE_VOLUME_MEMBERS+=("$volume_name")
      ;;
    "$DARKIRC_MANIFEST_NAME")
      BUNDLE_HAS_DARKIRC_MANIFEST=true
      BUNDLE_DARKIRC_MANIFEST_MEMBER="$1"
      ;;
    *) die "bundle contains unexpected top-level entry '$BUNDLE_MEMBER'" ;;
  esac
}

validate_7z_archive() {
  local listing in_entries=false line path="" normalized="" size attrs mode count=0 total=0
  declare -A seen=()
  listing="$({ printf '%s\n' "$KAWARIMI_ARCHIVE_PASS"; } | 7z l -slt "$BUNDLE" 2>/dev/null)" \
    || die "failed to inspect encrypted bundle (wrong passphrase or corrupted archive?)"
  while IFS= read -r line; do
    if [[ "$line" == "----------" ]]; then in_entries=true; continue; fi
    [[ "$in_entries" == true ]] || continue
    case "$line" in
      "Path = "*)
        path="${line#Path = }"
        validate_bundle_member_name "$path"
        normalized="$BUNDLE_MEMBER"
        [[ -z "${seen[$normalized]+present}" ]] \
          || die "bundle contains duplicate path '$normalized'"
        seen["$normalized"]=1
        count=$((count + 1))
        (( count <= 17 )) || die "bundle contains too many top-level entries"
        ;;
      "Size = "*)
        size="${line#Size = }"
        [[ "$size" =~ ^[0-9]+$ ]] || die "bundle contains an invalid member size"
        total=$((total + size))
        (( total <= MAX_BUNDLE_BYTES )) || die "bundle expands beyond KAWARIMI_MAX_BUNDLE_BYTES"
        ;;
      "Attributes = "*)
        attrs="${line#Attributes = }"
        mode="${attrs##* }"
        [[ "$mode" == -* ]] || die "bundle entry '$path' is not a regular file"
        if [[ "$normalized" == "$DARKIRC_MANIFEST_NAME" ]]; then
          [[ "$mode" == -rw------- ]] \
            || die "$DARKIRC_MANIFEST_NAME must be mode 0600"
          BUNDLE_DARKIRC_MANIFEST_MODE_OK=true
        fi
        ;;
      "Symbolic Link = "*|"Hard Link = "*)
        die "bundle entry '$path' is a link"
        ;;
    esac
  done <<<"$listing"
  [[ -n "${seen[meta.txt]+present}" && -n "${seen[db.dump]+present}" \
     && -n "${seen[manifest-lunarwing.env]+present}" ]] \
    || die "bundle is missing required files"
}

validate_tar_archive() {
  local names verbose line normalized type owner size count=0 total=0
  declare -A seen=()
  names="$(tar tf "$BUNDLE")" || die "failed to inspect legacy tar bundle"
  while IFS= read -r line; do
    [[ "$line" == "." || "$line" == "./" ]] && continue
    validate_bundle_member_name "$line"
    normalized="$BUNDLE_MEMBER"
    [[ -z "${seen[$normalized]+present}" ]] \
      || die "bundle contains duplicate path '$normalized'"
    seen["$normalized"]=1
    count=$((count + 1))
    (( count <= 17 )) || die "bundle contains too many top-level entries"
  done <<<"$names"
  [[ -n "${seen[meta.txt]+present}" && -n "${seen[db.dump]+present}" \
     && -n "${seen[manifest-lunarwing.env]+present}" ]] \
    || die "bundle is missing required files"

  verbose="$(tar --numeric-owner -tvf "$BUNDLE")" \
    || die "failed to inspect legacy tar metadata"
  while IFS= read -r line; do
    type="${line:0:1}"
    if [[ "$type" == d && "$line" == *" ./" ]]; then continue; fi
    [[ "$type" == - ]] || die "legacy bundle contains a link or special file"
    read -r _ owner size _ <<<"$line"
    [[ "$owner" == */* && "$size" =~ ^[0-9]+$ ]] \
      || die "legacy bundle contains invalid metadata"
    total=$((total + size))
    (( total <= MAX_BUNDLE_BYTES )) || die "bundle expands beyond KAWARIMI_MAX_BUNDLE_BYTES"
    if [[ "$line" == *" $DARKIRC_MANIFEST_NAME" || "$line" == *" ./$DARKIRC_MANIFEST_NAME" ]]; then
      [[ "${line:0:10}" == -rw------- ]] \
        || die "$DARKIRC_MANIFEST_NAME must be mode 0600"
      BUNDLE_DARKIRC_MANIFEST_MODE_OK=true
    fi
  done <<<"$verbose"
}

validate_manifest() {
  local file="$1" kind="$2" line key
  declare -A seen=()
  [[ -f "$file" && ! -L "$file" ]] || die "bundle contains an unsafe $kind manifest"
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    [[ -z "$line" || "$line" == \#* ]] && continue
    [[ "$line" == *=* ]] || die "$kind manifest contains a malformed line"
    key="${line%%=*}"
    [[ "$key" =~ ^[A-Z][A-Z0-9_]*$ ]] || die "$kind manifest contains an invalid key name"
    [[ -z "${seen[$key]+x}" ]] || die "$kind manifest contains duplicate key '$key'"
    seen["$key"]=1
    case "$kind:$key" in
      lunarwing:SECRETS_MASTER_KEY|lunarwing:XMPP_JID|lunarwing:XMPP_PASSWORD|lunarwing:XMPP_DM_POLICY|lunarwing:XMPP_ALLOW_FROM|lunarwing:XMPP_ALLOW_ROOMS|lunarwing:XMPP_ENCRYPTED_ROOMS|lunarwing:XMPP_ALLOW_PLAINTEXT_FALLBACK|lunarwing:XMPP_OMEMO_DEVICE_ID|lunarwing:LLM_API_KEY|lunarwing:LLM_MODEL|lunarwing:LLM_BASE_URL|lunarwing:NANOCODE_MODEL|lunarwing:NANOCODE_BASE_URL|lunarwing:OPENCODE_MODEL|lunarwing:OPENCODE_BASE_URL|lunarwing:KIMI_MODEL|lunarwing:KIMI_BASE_URL|lunarwing:KIMI_API_KEY|lunarwing:GOTIFY_URL|lunarwing:GATEWAY_HOST|lunarwing:MASCOT_ENABLED|lunarwing:HTTP_HOST) ;;
      lunarwing:OPENCODE2_MODEL|lunarwing:OPENCODE2_BASE_URL) ;;
      bridge:XMPP_JID|bridge:XMPP_PASSWORD|bridge:XMPP_DM_POLICY|bridge:XMPP_ALLOW_FROM_JSON|bridge:XMPP_ALLOW_ROOMS_JSON|bridge:XMPP_ENCRYPTED_ROOMS_JSON|bridge:XMPP_DEVICE_ID|bridge:XMPP_ALLOW_PLAINTEXT_FALLBACK) ;;
      vision:VL_URL|vision:VL_MODEL|vision:LUNARWING_AUTH_TOKEN) ;;
      *) die "$kind manifest contains unsupported key '$key'" ;;
    esac
  done <"$file"
}

validate_bundle_layout() {
  local entry name unsafe_link
  unsafe_link="$(find "$WORK" -type l -print -quit 2>/dev/null || true)"
  [[ -z "$unsafe_link" ]] || die "bundle contains symbolic links: $unsafe_link"
  shopt -s nullglob dotglob
  for entry in "$WORK"/*; do
    name="${entry##*/}"
    case "$name" in
      meta.txt|db.dump|manifest-lunarwing.env|manifest-bridge.env|manifest-vision.env|state.tar.gz) ;;
      "$KAWARIMI_VOLUME_MANIFEST_NAME") ;;
      "$KAWARIMI_VOLUME_MEMBER_PREFIX"*"$KAWARIMI_VOLUME_MEMBER_SUFFIX")
        volume_name="$(kawarimi_volume_name_from_member "$name")" \
          || die "bundle contains a malformed volume member '$name'"
        kawarimi_volume_catalog_has "$volume_name" \
          || die "bundle contains volume member '$name' that is not in the volume catalog"
        ;;
      *) die "bundle contains unexpected top-level entry '$name'" ;;
    esac
    [[ -f "$entry" ]] || die "bundle entry '$name' is not a regular file"
  done
  [[ -f "$WORK/meta.txt" && -f "$WORK/db.dump" && -f "$WORK/manifest-lunarwing.env" ]] \
    || die "bundle is missing required regular files"
}

validate_state_archive_paths() {
  local names verbose member normalized line type owner size count=0 total=0
  names="$(tar tzf "$WORK/state.tar.gz")" || die "failed to inspect state archive"
  while IFS= read -r member; do
    normalized="${member#./}"
    [[ -n "$normalized" && "$normalized" != /* ]] \
      || die "state archive contains an absolute or empty path"
    case "/$normalized/" in
      */../*) die "state archive contains parent-directory traversal: $member" ;;
    esac
    [[ "$normalized" == "state" || "$normalized" == state/* ]] \
      || die "state archive contains an entry outside state/: $member"
    count=$((count + 1))
    (( count <= MAX_STATE_ENTRIES )) || die "state archive contains too many entries"
  done <<<"$names"

  verbose="$(tar --numeric-owner -tvzf "$WORK/state.tar.gz")" || die "failed to inspect state archive metadata"
  while IFS= read -r line; do
    type="${line:0:1}"
    [[ "$type" == "-" || "$type" == "d" ]] \
      || die "state archive contains a link or special file"
    read -r _ owner size _ <<<"$line"
    [[ "$owner" == */* && "$size" =~ ^[0-9]+$ ]] || die "state archive contains invalid metadata"
    total=$((total + size))
    (( total <= MAX_STATE_BYTES )) || die "state archive expands beyond KAWARIMI_MAX_STATE_BYTES"
  done <<<"$verbose"
}

# WI#312: validate one volume-<name>.tar.gz member before it is ever extracted.
#
# The bundle is untrusted input, so this mirrors validate_state_archive's
# posture and adds two volume-specific rules:
#   * every member must live under the single archive root the catalog assigns
#     to that volume, so a member cannot write outside its own directory;
#   * links and special files are refused outright — a worker workspace may
#     legitimately hold hard links, but a hard link in a migration bundle is an
#     aliasing primitive across the tenant boundary, so it is rejected here and
#     archived away on the export side instead.
validate_volume_archive() {  # <archive> <volume-name>
  local archive="$1" vname="$2" member normalized root size count=0 total=0
  local -a names=()
  root="$(kawarimi_volume_relpath "$vname")" \
    || die "volume '$vname' is not in the volume catalog"
  # Strip a leading ./ so the comparison below sees the same shape tar stores.
  root="${root#./}"
  while IFS= read -r member || [[ -n "$member" ]]; do
    [[ -n "$member" ]] || continue
    normalized="$member"
    while [[ "$normalized" == ./* ]]; do normalized="${normalized#./}"; done
    while [[ "$normalized" == */ ]]; do normalized="${normalized%/}"; done
    [[ -n "$normalized" ]] || continue
    [[ "$normalized" != /* && "$normalized" != ../* && "$normalized" != */../* \
       && "$normalized" != '..' && "$normalized" != *'//'* \
       && "$normalized" != */./* && "$normalized" != */. ]] \
      || die "volume archive '$vname' contains unsafe path '$member'"
    [[ "$normalized" == "$root" || "$normalized" == "$root"/* ]] \
      || die "volume archive '$vname' contains an entry outside '$root/': $member"
    count=$((count + 1))
    (( count <= MAX_VOLUME_ENTRIES )) \
      || die "volume archive '$vname' exceeds KAWARIMI_MAX_VOLUME_ENTRIES"
  done < <(tar -tzf "$archive")

  while IFS= read -r member; do
    case "$member" in
      -*)
        read -r _ _ size _ <<<"$member"
        [[ "$size" =~ ^[0-9]+$ ]] || die "volume archive '$vname' contains invalid metadata"
        total=$((total + size))
        (( total <= MAX_VOLUME_BYTES )) \
          || die "volume archive '$vname' expands beyond KAWARIMI_MAX_VOLUME_BYTES"
        ;;
      d*) ;;
      *) die "volume archive '$vname' contains a link or special file; refusing extraction" ;;
    esac
  done < <(tar -tvzf "$archive" 2>/dev/null)
}

# WI#312: validate manifest-volumes.env and cross-check it against the members
# actually present. The manifest is advisory metadata, not an authority: the
# members are what get restored, and a member without a manifest line is still
# restored (a bundle assembled by hand from two exports must not lose data),
# while a manifest line without a member is a truncated bundle and is refused.
validate_volume_manifest() {  # <manifest> <present-volume> ...
  local manifest="$1" line key value declared
  shift
  local -a present=("$@")
  local -A seen=()
  [[ -f "$manifest" && ! -L "$manifest" ]] \
    || die "bundle contains an unsafe $KAWARIMI_VOLUME_MANIFEST_NAME"
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    [[ -z "$line" || "$line" == \#* ]] && continue
    [[ "$line" == *=* ]] || die "$KAWARIMI_VOLUME_MANIFEST_NAME contains a malformed line"
    key="${line%%=*}"
    value="${line#*=}"
    [[ "$key" =~ ^VOLUME_[A-Z0-9_]+$ ]] \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME contains an invalid key '$key'"
    [[ -z "${seen[$key]+present}" ]] \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME contains duplicate key '$key'"
    seen["$key"]=1
    kawarimi_volume_valid_name "$value" \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME names an unsafe volume '$value'"
    kawarimi_volume_catalog_has "$value" \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME names unknown volume '$value'"
    [[ "$(kawarimi_volume_manifest_key "$value")" == "$key" ]] \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME key '$key' does not match volume '$value'"
    declared=false
    local present_name
    for present_name in ${present+"${present[@]}"}; do
      [[ "$present_name" == "$value" ]] && { declared=true; break; }
    done
    $declared \
      || die "$KAWARIMI_VOLUME_MANIFEST_NAME declares volume '$value' but the bundle has no such member"
  done <"$manifest"
}

validate_passphrase() {
  [[ -n "$1" ]] || die "bundle passphrase must not be empty"
  [[ "${#1}" -le 1024 ]] || die "bundle passphrase must be at most 1024 characters"
  [[ "$1" != *$'\n'* && "$1" != *$'\r'* ]] \
    || die "bundle passphrase must not contain line breaks"
}

load_passphrase_file() {
  local path="$1" mode owner
  [[ -f "$path" && ! -L "$path" ]] \
    || die "passphrase file must be a regular, non-symlink file: $path"
  owner="$(stat -c '%u' "$path")" || die "cannot inspect passphrase file owner: $path"
  [[ "$owner" == "$(id -u)" ]] \
    || die "passphrase file must be owned by the current user: $path"
  mode="$(stat -c '%a' "$path")" || die "cannot inspect passphrase file mode: $path"
  (( (8#$mode & 077) == 0 )) \
    || die "passphrase file must not be accessible by group or others: $path"
  KAWARIMI_ARCHIVE_PASS="$(<"$path")"
}

acquire_import_passphrase() {
  local fd
  if [[ -n "${KAWARIMI_PASS_FD:-}" ]]; then
    [[ "$KAWARIMI_PASS_FD" =~ ^[0-9]+$ ]] \
      || die "KAWARIMI_PASS_FD must be a file descriptor number"
    fd="$KAWARIMI_PASS_FD"
    if ! IFS= read -r KAWARIMI_ARCHIVE_PASS <&"$fd"; then
      [[ -n "$KAWARIMI_ARCHIVE_PASS" ]] \
        || die "failed to read passphrase from KAWARIMI_PASS_FD"
    fi
    eval "exec ${fd}<&-"
  elif [[ -n "${KAWARIMI_PASS:-}" ]]; then
    KAWARIMI_ARCHIVE_PASS="$KAWARIMI_PASS"
  elif [[ -n "${KAWARIMI_PASS_FILE:-}" ]]; then
    load_passphrase_file "$KAWARIMI_PASS_FILE"
  else
    [[ -t 0 ]] \
      || die "bundle passphrase required via KAWARIMI_PASS_FD, KAWARIMI_PASS_FILE, KAWARIMI_PASS, or an interactive terminal"
    read -r -s -p "Enter bundle passphrase: " KAWARIMI_ARCHIVE_PASS
    printf '\n'
  fi
  unset KAWARIMI_PASS KAWARIMI_PASS_FILE KAWARIMI_PASS_FD
  validate_passphrase "$KAWARIMI_ARCHIVE_PASS"
}

path_components_no_symlink() {
  local path="$1" rest component current="/"
  [[ "$path" == /* ]] || return 1
  rest="${path#/}"
  while [[ -n "$rest" ]]; do
    component="${rest%%/*}"
    if [[ "$rest" == */* ]]; then
      rest="${rest#*/}"
    else
      rest=""
    fi
    [[ -n "$component" && "$component" != . && "$component" != .. ]] || return 1
    current="${current%/}/$component"
    [[ ! -L "$current" ]] || return 1
    if [[ -n "$rest" ]]; then
      [[ -d "$current" ]] || return 1
    fi
  done
}

prepare_import_stage_root() {
  local path="$IMPORT_STAGE_ROOT" rest component current=/ owner mode expected_uid="$EUID"
  [[ "$path" == /* && "$path" != / && "$path" != /tmp && "$path" != /tmp/* ]] \
    || die "Kawarimi import stage must be an absolute non-/tmp path"
  rest="${path#/}"
  while [[ -n "$rest" ]]; do
    component="${rest%%/*}"
    if [[ "$rest" == */* ]]; then rest="${rest#*/}"; else rest=""; fi
    [[ -n "$component" && "$component" != . && "$component" != .. ]] \
      || die "unsafe Kawarimi import stage component"
    current="${current%/}/$component"
    [[ ! -L "$current" ]] || die "Kawarimi import stage path contains a symlink"
    [[ -e "$current" ]] || break
    [[ -d "$current" ]] || die "Kawarimi import stage ancestor is not a directory"
    owner="$(stat -c '%u' "$current" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$current" 2>/dev/null || true)"
    [[ ( "$owner" == 0 || "$owner" == "$expected_uid" ) && "$mode" =~ ^[0-7]+$ ]] \
      || die "Kawarimi import stage ancestor has an untrusted owner"
    (( (8#$mode & 0022) == 0 )) \
      || die "Kawarimi import stage ancestor is group/world writable"
  done
  if [[ ! -e "$path" ]]; then
    (umask 077; mkdir -- "$path") || die "could not create Kawarimi import stage root"
  fi
  path_components_no_symlink "$path" \
    || die "unsafe Kawarimi import stage root: $path"
  [[ -d "$path" && ! -L "$path" ]] \
    || die "Kawarimi import stage root is not a regular directory"
  owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
  mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
  [[ "$owner" == "$expected_uid" && "$mode" == 700 ]] \
    || die "Kawarimi import stage root must be owner-controlled mode 0700"
}

validate_dotenv_manifest() {  # <manifest> <allowed-key> ...
  local manifest="$1" manifest_name line key
  shift
  manifest_name="$(basename -- "$manifest")"
  local -A allowed=() seen=()
  for key in "$@"; do
    allowed["$key"]=1
  done
  [[ -f "$manifest" && ! -L "$manifest" ]] \
    || die "manifest is missing or not a regular file: $manifest"
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    case "$line" in
      ''|'#'*) continue ;;
    esac
    [[ "$line" =~ ^([A-Za-z_][A-Za-z0-9_]*)=.*$ ]] \
      || die "malformed dotenv line in $manifest_name"
    key="${BASH_REMATCH[1]}"
    [[ -n "${allowed[$key]+present}" ]] \
      || die "unsupported key '$key' in $manifest_name"
    [[ -z "${seen[$key]+present}" ]] \
      || die "duplicate dotenv key '$key' in $manifest_name"
    seen["$key"]=1
  done <"$manifest"
}

validate_import_target_roots() {
  local uid path owner mode links
  uid="$(id -u "$TENANT" 2>/dev/null || true)"
  [[ "$uid" =~ ^[0-9]+$ ]] || die "could not resolve target tenant UID"
  for path in "$HOME_T" "$LWROOT" "$LWROOT/env" "$LWROOT/state"; do
    path_components_no_symlink "$path" \
      || die "unsafe target path component (symlink or missing directory): $path"
    [[ -d "$path" && ! -L "$path" ]] \
      || die "target path is not a regular directory: $path"
    owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
    [[ "$owner" == "$uid" && "$mode" =~ ^[0-7]+$ ]] \
      || die "target directory has unexpected ownership: $path"
    (( (8#$mode & 022) == 0 )) \
      || die "target directory is group/world writable: $path"
  done
  for path in "$ENVF" "$BRIDGE_ENVF"; do
    [[ -f "$path" && ! -L "$path" ]] \
      || die "target environment file is missing or unsafe: $path"
    path_components_no_symlink "$path" \
      || die "unsafe target environment path: $path"
    owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
    links="$(stat -c '%h' "$path" 2>/dev/null || true)"
    [[ "$owner" == "$uid" && "$links" == 1 && "$mode" =~ ^[0-7]+$ ]] \
      || die "target environment file has unexpected ownership or link count: $path"
    (( (8#$mode & 077) == 0 && (8#$mode & 0400) != 0 )) \
      || die "target environment file has unsafe permissions: $path"
  done
  if [[ -e "$VISION_ENVF" ]]; then
    [[ -f "$VISION_ENVF" && ! -L "$VISION_ENVF" ]] \
      || die "target vision environment file is unsafe: $VISION_ENVF"
    path_components_no_symlink "$VISION_ENVF" \
      || die "unsafe target vision environment path: $VISION_ENVF"
  fi
}

validate_state_archive() {  # <state.tar.gz> <list-file>
  local archive="$1" list_file="$2" member normalized first size count=0 total=0
  tar -tzf "$archive" >"$list_file" \
    || die "bundle contains an unreadable state.tar.gz"
  declare -A seen=()
  while IFS= read -r member || [[ -n "$member" ]]; do
    [[ -n "$member" ]] || continue
    normalized="$member"
    while [[ "$normalized" == ./* ]]; do
      normalized="${normalized#./}"
    done
    while [[ "$normalized" == */ ]]; do
      normalized="${normalized%/}"
    done
    [[ -n "$normalized" ]] || continue
    [[ "$normalized" != /* && "$normalized" != ../* && "$normalized" != */../* \
       && "$normalized" != '..' && "$normalized" != *'//'* \
       && "$normalized" != */./* && "$normalized" != */. ]] \
      || die "state archive contains unsafe path '$member'"
    case "$normalized" in
      state|state/*) ;;
      *) die "state archive member is outside state/: '$member'" ;;
    esac
    case "$normalized" in
      state/darkirc|state/darkirc/*)
        die "generic state archive contains secret-bearing state/darkirc"
        ;;
    esac
    [[ -z "${seen[$normalized]+present}" ]] \
      || die "state archive contains duplicate path '$member'"
    seen["$normalized"]=1
    count=$((count + 1))
    (( count <= MAX_STATE_ENTRIES )) \
      || die "state archive exceeds KAWARIMI_MAX_STATE_ENTRIES"
  done <"$list_file"
  while IFS= read -r first; do
    case "$first" in
      -*)
        read -r _ _ size _ <<<"$first"
        [[ "$size" =~ ^[0-9]+$ ]] || die "state archive contains invalid metadata"
        total=$((total + size))
        (( total <= MAX_STATE_BYTES )) \
          || die "state archive exceeds KAWARIMI_MAX_STATE_BYTES"
        ;;
      d*) ;;
      *) die "state archive contains a link or special file; refusing extraction" ;;
    esac
  done < <(tar -tvzf "$archive" 2>/dev/null)
}

valid_scope_id() {
  local value="$1"
  [[ "$value" =~ $DARKIRC_SCOPE_RE && ! "$value" =~ ^0+$ ]]
}

# Inject KEY=value lines from a manifest through a tenant-side atomic merge. Values
# stay on stdin/a same-directory temporary file; they are never placed in argv or
# an environment variable. The tenant child preserves the live file's mode/owner.
inject_keys() {  # <manifest> <live_env> <allowed-key> ...
  local man="$1" live="$2" verify_key="" skip_key="${INJECT_SKIP_KEY:-}"
  shift 2
  validate_dotenv_manifest "$man" "$@"
  path_components_no_symlink "$live" \
    || die "unsafe target environment path: $live"
  [[ -f "$live" && ! -L "$live" ]] \
    || die "target environment file is missing or unsafe: $live"

  # The manifest is secret-bearing, so feed it over stdin to a tenant-owned
  # merge. The child never receives secret values in argv/environment and the
  # root wrapper never reopens the mutable tenant pathname after the merge.
  [[ "$live" == "$ENVF" ]] && verify_key="SECRETS_MASTER_KEY"
  cat "$man" | sudo -u "$TENANT" env \
    TARGET_PATH="$live" TARGET_VERIFY_KEY="$verify_key" TARGET_SKIP_KEY="$skip_key" bash -c '
    set -euo pipefail
    target="$TARGET_PATH"
    parent="${target%/*}"
    base="${target##*/}"
    uid="$(id -u)"
    [[ -d "$parent" && ! -L "$parent" ]] || exit 73
    parent_owner="$(stat -c %u "$parent" 2>/dev/null || printf -1)"
    parent_mode="$(stat -c %a "$parent" 2>/dev/null || true)"
    [[ "$parent_owner" == "$uid" && "$parent_mode" =~ ^[0-7]+$ ]] || exit 73
    (( (8#$parent_mode & 077) == 0 )) || exit 73
    [[ -f "$target" && ! -L "$target" ]] || exit 73
    owner="$(stat -c %u "$target" 2>/dev/null || printf -1)"
    mode="$(stat -c %a "$target" 2>/dev/null || true)"
    links="$(stat -c %h "$target" 2>/dev/null || printf 0)"
    [[ "$owner" == "$uid" && "$links" == 1 && "$mode" =~ ^[0-7]+$ ]] || exit 73
    (( (8#$mode & 077) == 0 && (8#$mode & 0400) != 0 )) || exit 73

    umask 077
    patch="$(mktemp "$parent/.${base}.import.XXXXXX")"
    tmp="$(mktemp "$parent/.${base}.next.XXXXXX")"
    trap '\''rm -f -- "$patch" "$tmp"'\'' EXIT
    cat >"$patch"
    if ! awk -v patch="$patch" '\''
      BEGIN {
        while ((getline line < patch) > 0) {
          sub(/\r$/, "", line)
          if (line == "" || line ~ /^#/) continue
          if (line !~ /^[A-Za-z_][A-Za-z0-9_]*=.*$/) exit 74
          key = line
          sub(/=.*/, "", key)
          if (key == ENVIRON["TARGET_SKIP_KEY"] || key == "NANOCODE_MODEL" || key == "NANOCODE_BASE_URL") continue
          # Worker routes were supplied to add-tenant. Ignore legacy LunarDepth manifest entries.
          if (key ~ /^LUNARDEPTH_/ || key == "OPENCODE2_MODEL" || key == "OPENCODE2_BASE_URL") continue
          if (key in replacement) exit 74
          replacement[key] = line
          order[++count] = key
        }
        close(patch)
      }
      {
        key = $0
        if (key ~ /^[A-Za-z_][A-Za-z0-9_]*=/) {
          sub(/=.*/, "", key)
          if (key in replacement) {
            if (seen[key]++) exit 74
            print replacement[key]
            next
          }
        }
        print
      }
      END {
        if (count < 0) exit 74
        for (i = 1; i <= count; i++) {
          key = order[i]
          if (!(key in seen)) print replacement[key]
        }
      }
    '\'' "$target" >"$tmp"; then
      rm -f -- "$patch" "$tmp"
      trap - EXIT
      exit 74
    fi
    chmod "$mode" "$tmp" || {
      rm -f -- "$patch" "$tmp"
      trap - EXIT
      exit 74
    }
    if [[ -n "${TARGET_VERIFY_KEY:-}" ]]; then
      if ! awk -v key="${TARGET_VERIFY_KEY}=" '\''
        FNR == NR {
          if (index($0, key) == 1) expected = $0
          next
        }
        {
          if (index($0, key) == 1) actual = $0
        }
        END {
          if (expected == "" || actual != expected) exit 74
        }
      '\'' "$patch" "$tmp"; then
        rm -f -- "$patch" "$tmp"
        trap - EXIT
        exit 74
      fi
    fi
    mv -f -- "$tmp" "$target"
    rm -f -- "$patch"
    trap - EXIT
    exit 0
  ' >/dev/null || die "could not safely inject manifest into $live"
  [[ "$live" == "$ENVF" ]] && INJECTED_MASTER_KEY_VERIFIED=true
  note "validated and atomically injected manifest keys into $live"
}

non_target_owner_scopes() {  # <scope-summary> <target-scope>
  local summary="$1" target="$2" line scope _count
  while IFS=$' \t' read -r scope _count _; do
    [[ -n "$scope" ]] || continue
    [[ "$scope" == "$target" ]] && continue
    printf '%s\n' "$scope"
  done <<< "$summary" | sort -u
}

show_owner_scope_summary() {  # <summary>
  local summary="$1"
  if [[ -z "$summary" ]]; then
    note "no owner-scoped rows detected"
    return 0
  fi
  say "  owner scopes:"
  printf '%s\n' "$summary" | sed 's/^/    /'
}

reconcile_owner_scope() {
  banner "5/8  Owner scope"

  if $DRY_RUN; then
    if [[ -n "$OWNER_SCOPE" ]]; then
      note "[dry-run] would: $MT migrate-owner-scope $TENANT --from $OWNER_SCOPE"
    else
      note "[dry-run] would inspect restored owner scopes and rekey default -> $TENANT if needed"
    fi
    return 0
  fi

  local summary
  summary="$("$MT" owner-scopes "$TENANT")" \
    || die "failed to inspect owner scopes after restore"
  show_owner_scope_summary "$summary"
  [[ -n "$summary" ]] || return 0

  local -a non_targets
  mapfile -t non_targets < <(non_target_owner_scopes "$summary" "$TENANT")
  if [[ "${#non_targets[@]}" -eq 0 ]]; then
    note "owner-scoped rows already use '$TENANT'"
    return 0
  fi
  if [[ "${#non_targets[@]}" -gt 1 ]]; then
    die "multiple non-target owner scopes detected: ${non_targets[*]} — inspect the DB and re-run with a clean bundle"
  fi

  local source_scope="${non_targets[0]}"
  if [[ -n "$OWNER_SCOPE" && "$OWNER_SCOPE" != "$source_scope" ]]; then
    die "--owner-scope '$OWNER_SCOPE' was requested, but restored data has '$source_scope'"
  fi
  if [[ "$source_scope" != "default" && -z "$OWNER_SCOPE" ]]; then
    die "non-target owner scope '$source_scope' detected; re-run with --owner-scope '$source_scope' to rekey it explicitly"
  fi

  run "$MT" migrate-owner-scope "$TENANT" --from "$source_scope"

  local verify_summary
  verify_summary="$("$MT" owner-scopes "$TENANT")" \
    || die "failed to verify owner scopes after rekey"
  local -a remaining
  mapfile -t remaining < <(non_target_owner_scopes "$verify_summary" "$TENANT")
  [[ "${#remaining[@]}" -eq 0 ]] \
    || die "owner-scope rekey incomplete; remaining non-target scopes: ${remaining[*]}"
  note "owner-scope continuity verified for '$TENANT'"
}

[[ -n "$BUNDLE" ]] || die "usage: $0 <bundle.7z|bundle.tar> [--name <t>] [--start] [--old-stopped] [--resume]
  [--with-pebble] [--with-opencode] [--with-kimi] [--with-opencode2] [--with-toolchains]
  [--opencode2-model <model>] [--opencode2-base-url <url>]
  [--with-lunardepth --lunardepth-model <model> --lunardepth-base-url <url> --lunardepth-api-key-file <path>]
  [--with-vision] [--docker-group] [--owner-scope <old_scope>] [--dry-run] [--yes] [--force]"
[[ -f "$BUNDLE" ]] || die "bundle not found: $BUNDLE"
[[ ! -L "$BUNDLE" ]] || die "bundle path must not be a symlink"
[[ "$(id -u)" -eq 0 ]] || die "run as root (sudo) — mt-admin needs root"
command -v jq  >/dev/null 2>&1 || die "jq required"
command -v tar >/dev/null 2>&1 || die "tar required"

case "$BUNDLE" in
  *.7z) BUNDLE_FORMAT=7z; command -v 7z >/dev/null 2>&1 || die "7z required" ;;
  *.tar) BUNDLE_FORMAT=tar ;;
  *) die "bundle must end in .7z or .tar" ;;
esac

BUNDLE_SOURCE="$BUNDLE"
exec {BUNDLE_SOURCE_FD}<"$BUNDLE_SOURCE" \
  || die "could not open bundle source"
bundle_owner="$(stat -Lc '%u' "/proc/self/fd/$BUNDLE_SOURCE_FD" 2>/dev/null || true)"
bundle_mode="$(stat -Lc '%a' "/proc/self/fd/$BUNDLE_SOURCE_FD" 2>/dev/null || true)"
bundle_links="$(stat -Lc '%h' "/proc/self/fd/$BUNDLE_SOURCE_FD" 2>/dev/null || true)"
bundle_owner_is_trusted "$bundle_owner" \
  && [[ "$bundle_mode" =~ ^[0-7]+$ && "$bundle_links" == 1 ]] \
  || die "bundle source must be an owner-controlled single-link regular file"
(( (8#$bundle_mode & 077) == 0 && (8#$bundle_mode & 0400) != 0 )) \
  || die "bundle source must be owner-readable and inaccessible to group or others"

MT="${LUNARWING_MT_ADMIN:-$SCRIPT_DIR/lunarwing-mt-admin.sh}"
WEECHAT_PREFLIGHT="$SCRIPT_DIR/lunarwing-weechat-preflight.sh"
PORTS_REGISTRY="${LUNARWING_PORTS_REGISTRY:-/etc/lunarwing/ports.json}"
[[ -x "$MT" ]] || die "mt-admin not found/executable at $MT"
[[ -x "$WEECHAT_PREFLIGHT" ]] || die "WeeChat preflight not found/executable at $WEECHAT_PREFLIGHT"
grep -qE '^\s*restore-tenant)' "$MT" || die "mt-admin at $MT predates restore-tenant (need a v1.1.4-class host)"
grep -qE '^\s*owner-scopes)' "$MT" || die "mt-admin at $MT predates owner-scopes (need current Kawarimi owner-scope checks)"

prepare_import_stage_root
WORK="$(mktemp -d "$IMPORT_STAGE_ROOT/import.XXXXXX")"
chmod 0700 "$WORK"
# Cleared BEFORE the trap (WI#393 HF-5): WRITERS_ERRF is assigned only on the
# --resume path, so an inherited value (e.g. via sudo -E) must never be
# deleted as root on an early exit.
WRITERS_ERRF=""
trap 'rm -rf "$WORK"; [[ -z "$WRITERS_ERRF" ]] || rm -f -- "$WRITERS_ERRF"' EXIT
# Pin the caller-supplied credential bundle before any validation. Validation
# and every later extraction then operate on the same owner-only non-/tmp copy,
# so a writable source directory cannot swap archive contents between checks.
bundle_size="$(stat -Lc '%s' "/proc/self/fd/$BUNDLE_SOURCE_FD" 2>/dev/null || true)"
[[ "$bundle_size" =~ ^[0-9]+$ ]] || die "could not inspect bundle size"
(( bundle_size <= MAX_BUNDLE_BYTES )) \
  || die "bundle exceeds KAWARIMI_MAX_BUNDLE_BYTES"
BUNDLE="$WORK/input.$BUNDLE_FORMAT"
( umask 077; cat <&"$BUNDLE_SOURCE_FD" >"$BUNDLE" ) \
  || die "could not pin bundle contents for validation"
exec {BUNDLE_SOURCE_FD}<&-
[[ -f "$BUNDLE" && ! -L "$BUNDLE" ]] \
  || die "bundle source changed to a non-regular file while being pinned"
chmod 0600 "$BUNDLE"
BUNDLE_SHA256="$(sha256sum "$BUNDLE" | cut -d' ' -f1)"
[[ "$BUNDLE_SHA256" =~ ^[0-9a-f]{64}$ ]] || die "could not hash pinned bundle"
if [[ "$BUNDLE_FORMAT" == 7z ]]; then
  acquire_import_passphrase
  validate_7z_archive
  { printf '%s\n' "$KAWARIMI_ARCHIVE_PASS"; } \
    | 7z x -o"$WORK" -y \
      "-x!$DARKIRC_MANIFEST_NAME" "-x!./$DARKIRC_MANIFEST_NAME" \
      "$BUNDLE" >/dev/null 2>&1 \
    || die "failed to unpack encrypted bundle (wrong passphrase or corrupted archive?)"
else
  validate_tar_archive
  tar xf "$BUNDLE" -C "$WORK" --no-same-owner --no-same-permissions \
    --exclude="$DARKIRC_MANIFEST_NAME" --exclude="./$DARKIRC_MANIFEST_NAME" \
    || die "failed to unpack bundle $BUNDLE"
fi
[[ -f "$WORK/meta.txt" ]] || die "bundle missing meta.txt — not an export-tenant.sh bundle?"
[[ ! -L "$WORK/meta.txt" ]] || die "bundle meta.txt is a symlink"
validate_dotenv_manifest "$WORK/manifest-lunarwing.env" "${IMPORT_LUNARWING_KEYS[@]}"
if [[ -f "$WORK/manifest-bridge.env" ]]; then
  validate_dotenv_manifest "$WORK/manifest-bridge.env" "${IMPORT_BRIDGE_KEYS[@]}"
fi
if [[ -f "$WORK/manifest-vision.env" ]]; then
  validate_dotenv_manifest "$WORK/manifest-vision.env" "${IMPORT_VISION_KEYS[@]}"
fi
if [[ -f "$WORK/state.tar.gz" ]]; then
  [[ ! -L "$WORK/state.tar.gz" ]] || die "state.tar.gz is a symlink"
  validate_state_archive "$WORK/state.tar.gz" "$WORK/state-archive.list"
  rm -f "$WORK/state-archive.list"
fi

# WI#312: validate every carried volume archive before any of them is restored,
# so a malformed member cannot land half-extracted in the target tenant.
if (( ${#BUNDLE_VOLUME_MEMBERS[@]} > 0 )); then
  for volume_name in "${BUNDLE_VOLUME_MEMBERS[@]}"; do
    volume_member="$(kawarimi_volume_member_name "$volume_name")"
    [[ ! -L "$WORK/$volume_member" ]] || die "$volume_member is a symlink"
    [[ -f "$WORK/$volume_member" ]] || die "bundle is missing volume member $volume_member"
    validate_volume_archive "$WORK/$volume_member" "$volume_name"
  done
fi
if $BUNDLE_HAS_VOLUME_MANIFEST; then
  validate_volume_manifest "$WORK/$KAWARIMI_VOLUME_MANIFEST_NAME" \
    ${BUNDLE_VOLUME_MEMBERS+"${BUNDLE_VOLUME_MEMBERS[@]}"}
fi

meta() { sed -n "s/^$1=//p" "$WORK/meta.txt" | head -1; }
manifest_value() {
  local key="$1" file="${2:-$WORK/manifest-lunarwing.env}" value
  value="$(sed -n "s/^${key}=//p" "$file" 2>/dev/null | head -1)"
  value="${value%$'\r'}"
  if [[ "$value" =~ ^\"(.*)\"$ ]]; then
    value="${BASH_REMATCH[1]}"
    value="${value//\\\"/\"}"
    value="${value//\\\\/\\}"
  elif [[ "$value" =~ ^\'(.*)\'$ ]]; then
    value="${BASH_REMATCH[1]}"
    value="${value//\\\'/\'}"
    value="${value//\\\\/\\}"
  fi
  printf '%s' "$value"
}
SOURCE_TENANT="$(meta tenant)"
[[ "$SOURCE_TENANT" =~ ^[a-z0-9][a-z0-9-]{0,63}$ ]] \
  || die "bundle has an unsafe source tenant name '$SOURCE_TENANT'"
RAW_NAME="${NAME_OVERRIDE:-$SOURCE_TENANT}"
[[ "$RAW_NAME" =~ ^[a-z0-9][a-z0-9-]{0,63}$ ]] \
  || die "unsafe target tenant name '$RAW_NAME' (use lowercase letters, digits, and hyphens)"
TENANT="$RAW_NAME"
SRC_VER="$(meta source_version)"; DB_BACKEND="$(meta db_backend)"; DB_BACKEND="${DB_BACKEND:-postgres}"

DARKIRC_ENABLED_META="$(meta darkirc_enabled)"
DARKIRC_ENABLED="$DARKIRC_ENABLED_META"
DARKIRC_SCOPE_ID="$(meta darkirc_scope_id)"
DARKIRC_MIGRATION_META="$(meta darkirc_migration)"
DARKIRC_MIGRATION="$DARKIRC_MIGRATION_META"
SOURCE_QUIESCED="$(meta source_quiesced)"
SOURCE_QUIESCED="${SOURCE_QUIESCED:-false}"
HAS_DARKIRC_MANIFEST="$BUNDLE_HAS_DARKIRC_MANIFEST"

# Older structured bundles may predate the explicit metadata lines. Presence of
# the fixed manifest is enough to opt into the strict DarkIRC path; explicit
# false metadata remains an integrity error below.
if $HAS_DARKIRC_MANIFEST; then
  [[ -n "$DARKIRC_ENABLED" ]] || DARKIRC_ENABLED=true
  [[ -n "$DARKIRC_MIGRATION" ]] || DARKIRC_MIGRATION=true
fi
DARKIRC_ENABLED="${DARKIRC_ENABLED:-false}"
DARKIRC_MIGRATION="${DARKIRC_MIGRATION:-false}"

[[ "$DARKIRC_ENABLED" == true || "$DARKIRC_ENABLED" == false ]] \
  || die "bundle has invalid darkirc_enabled metadata"
[[ "$DARKIRC_MIGRATION" == true || "$DARKIRC_MIGRATION" == false ]] \
  || die "bundle has invalid darkirc_migration metadata"
if $DARKIRC_MIGRATION && ! $HAS_DARKIRC_MANIFEST; then
  die "bundle declares DarkIRC contact migration but lacks $DARKIRC_MANIFEST_NAME"
fi
if $HAS_DARKIRC_MANIFEST; then
  $DARKIRC_ENABLED \
    || die "$DARKIRC_MANIFEST_NAME is present but DarkIRC is not enabled in bundle metadata"
  $DARKIRC_MIGRATION \
    || die "$DARKIRC_MANIFEST_NAME is present without darkirc_migration=true metadata"
  [[ "$BUNDLE_DARKIRC_MANIFEST_MODE_OK" == true ]] \
    || die "$DARKIRC_MANIFEST_NAME must be a mode-0600 regular file"
  prepare_resume_marker_dir
fi
if $DARKIRC_ENABLED; then
  valid_scope_id "$DARKIRC_SCOPE_ID" \
    || die "bundle has no valid DarkIRC scope ID"
  [[ "$TENANT" == "$SOURCE_TENANT" ]] \
    || die "refusing to clone DarkIRC keys from '$SOURCE_TENANT' into '$TENANT'; verified rotation is required"
  [[ "$SOURCE_QUIESCED" == true ]] \
    || die "DarkIRC scope may be preserved only from a quiesced source export"
  $OLD_STOPPED \
    || die "DarkIRC scope preservation requires --old-stopped before target provisioning"
  $FORCE && die "--force is not allowed for a DarkIRC migration; use a fresh target"

  grep -qE 'darkirc-scope-id' "$MT" \
    || die "target mt-admin lacks --darkirc-scope-id; refusing a late scope mismatch"
  if $HAS_DARKIRC_MANIFEST; then
    grep -qE 'stage-migration' "$MT" \
      || die "target mt-admin lacks structured DarkIRC migration support"
    grep -qE 'import-migration' "$MT" \
      || die "target mt-admin lacks structured DarkIRC import support"
    # The destination binary is not installed until after tenant provisioning;
    # this preflight validates the manifest's frozen profile/key codec and
    # checksums without accepting it into tenant state.  mt-admin revalidates
    # the measured target binary immediately before stage/import.
    if $DRY_RUN; then
      note "[dry-run] would typed-validate $DARKIRC_MANIFEST_NAME without staging it"
    else
      manifest_validation="$(stream_bundle_manifest | \
        "$MT" darkirc-contact validate-migration --in - --json --unbound)" \
        || die "$DARKIRC_MANIFEST_NAME failed typed validation"
      validated_scope="$(jq -r '.scope_id // empty' <<<"$manifest_validation")"
      [[ "$validated_scope" == "$DARKIRC_SCOPE_ID" ]] \
        || die "$DARKIRC_MANIFEST_NAME scope does not match bundle metadata"
    fi
  fi

  if [[ -f "$PORTS_REGISTRY" ]]; then
    jq -e '.tenants | type == "object"' "$PORTS_REGISTRY" >/dev/null 2>&1 \
      || die "ports registry '$PORTS_REGISTRY' is invalid; refusing DarkIRC scope import"
    SCOPE_OWNER="$(jq -r --arg scope "$DARKIRC_SCOPE_ID" \
      '.tenants // {} | to_entries[] | select(.value.darkirc_scope_id == $scope) | .key' \
      "$PORTS_REGISTRY" 2>/dev/null | head -1)"
    [[ -z "$SCOPE_OWNER" || ( "$RESUME" == true && "$SCOPE_OWNER" == "$TENANT" ) ]] \
      || die "DarkIRC scope ID is already registered to '$SCOPE_OWNER'; refusing clone/import"
  else
    # A pristine destination has no registry yet. add-tenant will initialize it
    # and atomically reserve the validated source scope before any contact state
    # is staged.
    SCOPE_OWNER=""
  fi
fi

if [[ -n "$OWNER_SCOPE" ]]; then
  [[ "$OWNER_SCOPE" =~ ^[A-Za-z0-9_.:@-]+$ ]] \
    || die "unsafe --owner-scope value '$OWNER_SCOPE'"
  [[ "$OWNER_SCOPE" != "$TENANT" ]] \
    || die "--owner-scope must not equal target tenant '$TENANT'"
fi

banner "Import tenant '$TENANT' (from source $SRC_VER, db $DB_BACKEND)"
$DRY_RUN && say "*** DRY RUN — no changes will be made ***"

# ---- preconditions ----
[[ "$DB_BACKEND" == "postgres" ]] || die "bundle db_backend=$DB_BACKEND: only postgres is supported"
[[ -f "$WORK/db.dump" && ! -L "$WORK/db.dump" ]] || die "bundle missing safe db.dump"
SOURCE_MASTER_KEY="$(manifest_value SECRETS_MASTER_KEY)"
[[ "$SOURCE_MASTER_KEY" =~ ^[0-9a-fA-F]{64}$ ]] \
  || die "bundle has a missing or invalid SECRETS_MASTER_KEY — the restored DB's encrypted secrets would be unrecoverable; abort"
if jq -e ".tenants[\"$TENANT\"]" "$PORTS_REGISTRY" >/dev/null 2>&1; then
  if $RESUME; then
    $DARKIRC_ENABLED && $HAS_DARKIRC_MANIFEST \
      || die "--resume is supported only for structured DarkIRC migrations"
    existing_scope="$(jq -r --arg tenant "$TENANT" '.tenants[$tenant].darkirc_scope_id // empty' "$PORTS_REGISTRY")"
    existing_enabled="$(jq -r --arg tenant "$TENANT" '.tenants[$tenant].enable_darkirc // false' "$PORTS_REGISTRY")"
    [[ "$existing_enabled" == true && "$existing_scope" == "$DARKIRC_SCOPE_ID" ]] \
      || die "existing tenant does not match resumable DarkIRC scope and enablement"
    validate_resume_marker
    HOME_T="$(getent passwd "$TENANT" | cut -d: -f6 2>/dev/null || true)"
    [[ -n "$HOME_T" ]] || die "resumable tenant '$TENANT' has no OS account"
    LWROOT="$HOME_T/lunarwing"
    ENVF="$LWROOT/env/lunarwing.env"
    BRIDGE_ENVF="$LWROOT/env/xmpp-bridge.env"
    VISION_ENVF="$LWROOT/env/vision.env"
    validate_import_target_roots
    # FL-5 (WI#393): rc 1 alone is not "stopped" — the writers-active arm's
    # precondition failures (root, usage, registry, name, lock dir) share that
    # exit code. Only rc 1 carrying the stdout state word confirms quiescence;
    # anything else is unverifiable and must refuse the resume.
    resume_writers_rc=0
    resume_writers_out=""
    resume_writers_err=""
    # The capture file lives outside $WORK, which is the import staging dir.
    WRITERS_ERRF="$(mktemp)"
    resume_writers_out="$("$MT" writers-active "$TENANT" 2>"$WRITERS_ERRF")" || resume_writers_rc=$?
    # WI#393 GR-2: the refusal must carry the arm's stderr cause (the EQ-1
    # refusal text names the render-units repair command), not a bare refusal.
    resume_writers_err="$(head -c 1000 "$WRITERS_ERRF" 2>/dev/null || true)"
    case "$resume_writers_rc:$resume_writers_out" in
      1:stopped) ;;
      0:active) die "cannot resume while tenant '$TENANT' has active writers" ;;
      *) die "cannot verify stopped writers for resumable tenant '$TENANT' (rc=$resume_writers_rc${resume_writers_err:+: $resume_writers_err})" ;;
    esac
    say "resuming interrupted DarkIRC import for matching tenant '$TENANT'"
  else
    $FORCE || die "tenant '$TENANT' already exists in $PORTS_REGISTRY — refusing (use --resume for a matching interrupted DarkIRC import)"
    say "WARNING: tenant '$TENANT' already exists — proceeding due to --force"
  fi
elif $RESUME; then
  die "--resume requires an existing partially imported tenant"
fi
XMPP_JID="$(sed -n 's/^XMPP_JID=//p' "$WORK/manifest-lunarwing.env" | head -1)"; XMPP_JID="${XMPP_JID%$'\r'}"
XMPP_ALLOW_FROM="$(manifest_value XMPP_ALLOW_FROM)"
GATEWAY_HOST="$(manifest_value GATEWAY_HOST)"
[[ -n "$GATEWAY_HOST" ]] || GATEWAY_HOST="$(manifest_value HTTP_HOST)"
LLM_MODEL="$(manifest_value LLM_MODEL)"
LLM_BASE_URL="$(manifest_value LLM_BASE_URL)"
OPENCODE_MODEL="$(manifest_value OPENCODE_MODEL)"
OPENCODE_BASE_URL="$(manifest_value OPENCODE_BASE_URL)"
KIMI_MODEL="$(manifest_value KIMI_MODEL)"
KIMI_BASE_URL="$(manifest_value KIMI_BASE_URL)"
OPENCODE2_MODEL="${OPENCODE2_MODEL_OVERRIDE:-$(manifest_value OPENCODE2_MODEL)}"
OPENCODE2_BASE_URL="${OPENCODE2_BASE_URL_OVERRIDE:-$(manifest_value OPENCODE2_BASE_URL)}"
[[ "$OPENCODE2_MODEL" != *[[:cntrl:]]* ]] || die "OpenCode 2 model must not contain control characters"
if [[ -n "$OPENCODE2_BASE_URL" ]]; then
  [[ "$OPENCODE2_BASE_URL" =~ ^https?:// && "${OPENCODE2_BASE_URL#*://}" != *@* ]] \
    || die "OpenCode 2 base URL must be an HTTP(S) URL without userinfo"
  [[ "$OPENCODE2_BASE_URL" != *[[:space:][:cntrl:]]* ]] \
    || die "OpenCode 2 base URL must not contain whitespace or control characters"
fi
GOTIFY_URL="$(manifest_value GOTIFY_URL)"
if $WITH_LUNARDEPTH; then
  [[ -n "$LUNARDEPTH_BASE_URL" && -n "$LUNARDEPTH_MODEL" ]] \
    || die "--with-lunardepth requires --lunardepth-base-url and --lunardepth-model"
  [[ -n "$LUNARDEPTH_API_KEY" || "$LUNARDEPTH_ALLOW_PLACEHOLDER" == "true" ]] \
    || die "--with-lunardepth requires --lunardepth-api-key-file or explicit --lunardepth-allow-unauthenticated-gateway"
  # mt-admin refuses the pair; say so here, before the import has done any work.
  [[ -z "$LUNARDEPTH_API_KEY" || "$LUNARDEPTH_ALLOW_PLACEHOLDER" != "true" ]] \
    || die "--lunardepth-api-key-file and --lunardepth-allow-unauthenticated-gateway cannot be combined: no key would be stored"
fi

confirm "Stage tenant '$TENANT' on THIS host from the bundle?" || die "aborted by user"

# ---- 1. provision fresh (no daemon, no health) -------------------------------
banner "1/8  Provision (add-tenant --no-health)"
add_args=(add-tenant "$TENANT" --no-health)
$WITH_DOCKER_GROUP && add_args+=(--docker-group)
$DARKIRC_ENABLED && add_args+=(--enable-darkirc --darkirc-scope-id "$DARKIRC_SCOPE_ID")
[[ -n "$XMPP_JID" ]] && add_args+=(--xmpp-jid "$XMPP_JID")
[[ -n "$XMPP_ALLOW_FROM" ]] && add_args+=(--xmpp-allow-from "$XMPP_ALLOW_FROM")
[[ -n "$GATEWAY_HOST" ]] && add_args+=(--gateway-host "$GATEWAY_HOST")
[[ -n "$LLM_MODEL" ]] && add_args+=(--llm-model "$LLM_MODEL")
[[ -n "$LLM_BASE_URL" ]] && add_args+=(--llm-base-url "$LLM_BASE_URL")
[[ -n "$OPENCODE_MODEL" ]] && add_args+=(--opencode-model "$OPENCODE_MODEL")
[[ -n "$OPENCODE_BASE_URL" ]] && add_args+=(--opencode-base-url "$OPENCODE_BASE_URL")
[[ -n "$KIMI_MODEL" ]] && add_args+=(--kimi-model "$KIMI_MODEL")
[[ -n "$KIMI_BASE_URL" ]] && add_args+=(--kimi-base-url "$KIMI_BASE_URL")
[[ -n "$OPENCODE2_MODEL" ]] && add_args+=(--opencode2-model "$OPENCODE2_MODEL")
[[ -n "$OPENCODE2_BASE_URL" ]] && add_args+=(--opencode2-base-url "$OPENCODE2_BASE_URL")
# KIMI_API_KEY is secret-bearing. add-tenant generates placeholder config;
# manifest injection below replaces it without exposing value through argv/logs.
[[ -n "$GOTIFY_URL" ]] && add_args+=(--gotify-url "$GOTIFY_URL")
# Persist the operator's worker selection at add-tenant (not just build-tenant):
# start-tenant now gates on the per-tenant registry flag, so an imported tenant
# started with --start would build its workers but never start them unless the
# selection is recorded here too. Mirrors the --with-* flags passed to
# build-tenant below. See PER_TENANT_WORKER_GATING.md.
$WITH_PEBBLE  && add_args+=(--with-pebble)
$WITH_OPENCODE && add_args+=(--with-opencode)
$WITH_KIMI && add_args+=(--with-kimi)
$WITH_OPENCODE2 && add_args+=(--with-opencode2)
$WITH_LUNARDEPTH && add_args+=(--with-lunardepth --lunardepth-model "$LUNARDEPTH_MODEL" --lunardepth-base-url "$LUNARDEPTH_BASE_URL")
[[ -z "$LUNARDEPTH_API_KEY_FILE" ]] || add_args+=(--lunardepth-api-key-file "$LUNARDEPTH_API_KEY_FILE")
[[ "$LUNARDEPTH_ALLOW_INSECURE" != "true" ]] || add_args+=(--lunardepth-allow-insecure-http)
[[ "$LUNARDEPTH_ALLOW_PLACEHOLDER" != "true" ]] || add_args+=(--lunardepth-allow-unauthenticated-gateway)
if $RESUME; then
  note "trusted matching partial import found; skipping add-tenant"
else
  if ! $DRY_RUN && $HAS_DARKIRC_MANIFEST; then
    # Publish recovery intent before provisioning: add-tenant may fail after
    # reserving the scope, and that partial state must remain safely resumable.
    write_resume_marker
  fi
  run "$MT" "${add_args[@]}"
fi

HOME_T="$(getent passwd "$TENANT" | cut -d: -f6 2>/dev/null || echo "/home/$TENANT")"
LWROOT="$HOME_T/lunarwing"
ENVF="$LWROOT/env/lunarwing.env"
BRIDGE_ENVF="$LWROOT/env/xmpp-bridge.env"
VISION_ENVF="$LWROOT/env/vision.env"

# ---- 2. build daemon + workers -----------------------------------------------
banner "2/8  Build"
build_args=(build-tenant "$TENANT" --with-wasm)
$WITH_PEBBLE  && build_args+=(--with-pebble)
$WITH_OPENCODE && build_args+=(--with-opencode)
$WITH_KIMI && build_args+=(--with-kimi)
$WITH_OPENCODE2 && build_args+=(--with-opencode2)
$WITH_LUNARDEPTH && build_args+=(--with-lunardepth)
$WITH_TOOLCHAINS && build_args+=(--with-toolchains)
run "$MT" "${build_args[@]}"
$WITH_VISION && run "$MT" build-vision-sidecar

# ---- 3. inject carried secrets + config (CRITICAL: SECRETS_MASTER_KEY) -------
banner "3/8  Inject carried secrets + config"
if $DRY_RUN; then
  note "[dry-run] would inject manifest-lunarwing.env -> $ENVF and manifest-bridge.env -> $BRIDGE_ENVF (incl. SECRETS_MASTER_KEY, XMPP password, XMPP/LLM config)"
  [[ -s "$WORK/manifest-vision.env" ]] && note "[dry-run] would inject manifest-vision.env -> $VISION_ENVF (VL_URL and VL_MODEL; target-generated auth token retained)"
else
  validate_import_target_roots
  inject_keys "$WORK/manifest-lunarwing.env" "$ENVF" "${IMPORT_LUNARWING_KEYS[@]}"
  [[ -f "$WORK/manifest-bridge.env" ]] && \
    inject_keys "$WORK/manifest-bridge.env" "$BRIDGE_ENVF" "${IMPORT_BRIDGE_KEYS[@]}"
  if [[ -s "$WORK/manifest-vision.env" ]]; then
    [[ -f "$VISION_ENVF" ]] || die "bundle carries vision config, but target mt-admin did not render $VISION_ENVF"
    INJECT_SKIP_KEY=LUNARWING_AUTH_TOKEN \
      inject_keys "$WORK/manifest-vision.env" "$VISION_ENVF" "${IMPORT_VISION_KEYS[@]}"
    note "vision.env carried config injected (target-generated auth retained)"
  fi
  # The tenant-side merge compares the master-key line internally and returns
  # only a boolean, so the secret never enters a root shell variable.
  [[ "$INJECTED_MASTER_KEY_VERIFIED" == true ]] \
    || die "SECRETS_MASTER_KEY did not land in $ENVF after injection — abort before restore (the DB's secrets would be undecryptable)"
  note "SECRETS_MASTER_KEY confirmed in place (verbatim)"
fi

# ---- 4. restore the database (PG up from step 1, daemon not started) ---------
banner "4/8  Restore database"
if $DRY_RUN; then note "[dry-run] would: $MT restore-tenant $TENANT <bundle db.dump> --yes"
else "$MT" restore-tenant "$TENANT" "$WORK/db.dump" --yes; fi

reconcile_owner_scope

# ---- 6. structured DarkIRC contacts (never via generic state archive) --------
if $HAS_DARKIRC_MANIFEST; then
  banner "6/8  DarkIRC contacts"
  run_bundle_manifest_stdin \
    "$MT" darkirc-contact restore-migration "$TENANT"
  note "DarkIRC contacts imported through the target baseline and scope contract"
fi
unset KAWARIMI_ARCHIVE_PASS

# ---- 7. restore on-disk state (OMEMO/workspace), then fresh WASM -------------
banner "7/8  Restore state + install WASM"
if [[ -f "$WORK/state.tar.gz" ]]; then
  if $DRY_RUN; then note "[dry-run] would: tar xzf state.tar.gz into $LWROOT (OMEMO + workspace; excluding state/darkirc), chown to $TENANT"
  else
    # Defensive excludes (export already strips these): never let a stale config.toml
    # or old *.wasm overwrite the fresh host-specific ones. DarkIRC is always
    # structured separately so stale ports or transactional secrets cannot land.
    validate_import_target_roots
    # Root opens the protected bundle member; tar itself runs unprivileged and
    # receives archive bytes only over stdin.
    # shellcheck disable=SC2024
    sudo -u "$TENANT" tar xzf - -C "$LWROOT" \
      --no-same-owner --no-same-permissions \
      --keep-old-files \
      --exclude='state/config.toml' --exclude='state/tools/*.wasm' \
      --exclude='state/channels/*.wasm' --exclude='state/darkirc' \
      --exclude='state/darkirc/**' <"$WORK/state.tar.gz"
    note "restored state dir$( [[ -d "$LWROOT/state/xmpp" ]] && echo ' (incl. OMEMO store)' )"
  fi
else
  note "bundle has no state.tar.gz — OMEMO/workspace start fresh"
fi
# ---- 7b. restore optional mounted volumes (WI#312) -------------------------
# Only the volumes the bundle actually carries are restored; every other
# catalog volume is left exactly as add-tenant provisioned it, so excluding a
# volume on export really does mean it starts empty on the target.
if (( ${#BUNDLE_VOLUME_MEMBERS[@]} > 0 )); then
  banner "7b/8  Restore mounted volumes"
  for volume_name in "${BUNDLE_VOLUME_MEMBERS[@]}"; do
    volume_member="$(kawarimi_volume_member_name "$volume_name")"
    volume_rel="$(kawarimi_volume_relpath "$volume_name")" \
      || die "volume '$volume_name' is not in the volume catalog"
    if $DRY_RUN; then
      note "[dry-run] would: restore $volume_member into $LWROOT/$volume_rel, chown to $TENANT"
      continue
    fi
    validate_import_target_roots
    volume_target="$LWROOT/$volume_rel"
    # The archive root must be a plain directory, never a symlink planted by
    # the tenant account between validation and extraction.
    if [[ -e "$volume_target" || -L "$volume_target" ]]; then
      [[ -d "$volume_target" && ! -L "$volume_target" ]] \
        || die "target volume path is not a regular directory: $volume_target"
      path_components_no_symlink "$volume_target" \
        || die "unsafe target volume path: $volume_target"
    else
      ( umask 077; mkdir -p -- "$volume_target" ) \
        || die "could not create target volume directory: $volume_target"
    fi
    # Root extracts with the archived numeric ownership and modes intact, then
    # the tree is re-owned to the target tenant below. --no-same-permissions is
    # deliberately NOT used: a workspace's modes are part of what the worker
    # lane expects.
    tar xzf "$WORK/$volume_member" -C "$LWROOT" \
      || die "failed to restore volume '$volume_name' from $volume_member"
    # Host uid numbering is not portable: the source tenant's uid and the
    # source host's container uids mean nothing on this host. Re-own the whole
    # restored tree to the target tenant, which is correct for every lane:
    #   * rootless podman maps the tenant into the container via keep-id, so
    #     tenant-owned content is what the lane expects;
    #   * rootful runtimes are reconciled by mt-admin's prepare_worker_workspace,
    #     which accepts a tenant-owned leaf and chowns leaf + contents to the
    #     lane's container uid at start-worker;
    #   * the daemon reads the skills volumes as the tenant user.
    # The archive keeps the source ownership metadata so it stays inspectable.
    # Resolve the target tenant's uid once and chown by NUMBER: the archive
    # carries the source host's numeric ownership, and a name lookup here would
    # silently fall back to a wrong account on a host where the tenant has no
    # passwd entry yet.
    volume_target_uid="$(id -u "$TENANT" 2>/dev/null || true)"
    [[ "$volume_target_uid" =~ ^[0-9]+$ ]] \
      || die "could not resolve target tenant UID for volume restore"
    chown -R --no-dereference "$volume_target_uid" "$volume_target" \
      || die "could not set ownership on restored volume '$volume_name'"
    note "restored volume '$volume_name' ($(du -sh "$volume_target" 2>/dev/null | cut -f1))"
  done
  say "  Volumes restored: ${BUNDLE_VOLUME_MEMBERS[*]}"
  say "  Every other catalog volume was not in the bundle and starts empty."
fi
run "$MT" install-wasm "$TENANT"   # lay down current v1.1.4 .wasm artifacts

banner "WeeChat migration preflight"
run "$WEECHAT_PREFLIGHT" "$TENANT"

if ! $DRY_RUN && $HAS_DARKIRC_MANIFEST; then
  clear_resume_marker
fi

# ---- 8. cutover ---------------------------------------------------------------
banner "8/8  Cutover"
stage_msg() {
  say "Tenant '$TENANT' is STAGED (DB + secrets + state restored, units rendered) but NOT started."
  say ""
  say "To cut over:"
  say "  1. Ensure '$TENANT' is stopped on the OLD host (export already stops it; same"
  say "     XMPP JID '${XMPP_JID:-?}' — avoid a double login)."
  say "  2. sudo $MT start-tenant $TENANT"
  say "  3. Verify, then once ALL agents are migrated enable self-heal fleet-wide:"
  say "     sudo ic/scripts/enable-health-fleet.sh --gotify-url <url> --gotify-token-file <path>"
  say ""
  say "Rollback: the OLD host is intact — restart '$TENANT' there."
}
if ! $DO_START; then stage_msg; exit 0; fi

# --start: the double-login gate is NOT satisfied by --yes alone.
if ! $OLD_STOPPED; then
  if [[ -t 0 ]]; then
    say "⚠  The new daemon will log into XMPP JID '${XMPP_JID:-?}'. Two simultaneous logins on one JID conflict."
    confirm "Confirm the OLD host's '$TENANT' is STOPPED — start it here now?" \
      || { say ""; stage_msg; exit 0; }
  else
    die "refusing to start unattended without --old-stopped (would risk a double login on JID '${XMPP_JID:-?}'). Re-run with --old-stopped once the old host is stopped, or omit --start to stage."
  fi
fi
run "$MT" start-tenant "$TENANT"
if ! $DRY_RUN; then
  if $DARKIRC_ENABLED; then
    "$MT" darkirc-health "$TENANT" --strict --json \
      || { "$MT" stop-tenant "$TENANT" >/dev/null 2>&1 || true; die "DarkIRC strict health failed after import; tenant was stopped"; }
  fi
  run "$MT" status "$TENANT"
  note "Smoke-test: a message round-trips, history present, routines + channels load, OMEMO decrypts."
fi
say ""
say "Rollback: the OLD host is intact — stop '$TENANT' here and restart it there."
