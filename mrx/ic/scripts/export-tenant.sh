#!/usr/bin/env bash
#
# export-tenant.sh — package one multi-tenant tenant into a portable bundle for
# MACHINE MIGRATION to a fresh LunarWing host (see docs/ops/MT-MACHINE-MIGRATION.md).
#
# Runs on the OLD (source) host. Init-specific lifecycle work is delegated to the
# source mt-admin's retained `migration-export-boundary` contract; the script also
# needs the container runtime, jq, and tar.
#
# IMPORTANT — this is the START OF CUTOVER, not a read-only snapshot. To capture a
# CONSISTENT and FINAL picture (so nothing is written after the snapshot and the
# OMEMO double-ratchet store isn't torn mid-write), it STOPS all tenant writers
# first (PostgreSQL stays up only for pg_dump). Plan a maintenance window.
#
# Bundle (a single 0600, AES-256 encrypted 7z archive):
#   meta.txt                 tenant, source version/runtime, pg role/db, timestamp
#   db.dump                  pg_dump -Fc of the tenant DB
#   manifest-lunarwing.env   carry-over keys for lunarwing.env (0600) — see CARRY below
#   manifest-bridge.env      carry-over keys for xmpp-bridge.env (0600)
#   manifest-vision.env      optional carry-over keys for vision.env (0600)
#   state.tar.gz             state dir (OMEMO store + workspace + tool storage),
#                            EXCLUDING sockets, host-specific config.toml, *.wasm,
#                            and the secret-bearing state/darkirc subtree
#   darkirc-contacts-v1.json optional structured contact-only migration manifest
#   volume-<name>.tar.gz    OPTIONAL exported mounted volumes (WI#312), one per
#                           selected catalog volume — see kawarimi-volumes.sh
#   manifest-volumes.env    OPTIONAL list of the carried volumes
#
# CARRY policy: only values that MUST match the source are carried — SECRETS_MASTER_KEY
# (the AES-256-GCM vault key, without which the DB's encrypted secret rows are
# unrecoverable), the XMPP identity (JID + password), and operator config (XMPP
# rooms/allowlist/OMEMO + LLM model/key). Intra-host tokens (gateway/bridge/webhook/
# relay) are intentionally NOT carried — the new host mints fresh, self-consistent
# ones (gateway UI / external webhook senders re-auth after cutover). Host-specific
# LLM/worker base URLs are carried ONLY when they point at non-loopback custom
# endpoints; obsolete host-local proxy URLs are discarded. Vision sidecar ports and
# its host-local auth token are regenerated; only custom VL_URL/VL_MODEL values move.
#
# SECURITY: the bundle contains SECRETS_MASTER_KEY + the XMPP password. It is 0600,
# root-owned, in a 0700 dir. Transfer over ssh; delete from both hosts after verify.
#
# Usage (run as root on the source host):
#   sudo ic/scripts/export-tenant.sh <tenant> [--out-dir DIR] [--no-quiesce] [--dry-run]
#     --out-dir DIR   where to write the bundle (default /var/lib/lunarwing-migrate)
#     --no-quiesce    do NOT stop the daemon/bridge (you stopped them already);
#                     the script still verifies the daemon is not running
#     --dry-run       show what would happen; make no changes
#     --no-encrypt    testing only: write a sensitive legacy plaintext tar
#     --with-volume SPEC  ALSO carry mounted volumes (WI#312). SPEC is `all`, one
#                     catalog volume name, or a comma-separated list; repeatable.
#                     A plain export now omits both skills trees. To retain
#                     the old behavior use --with-volume skills,installed-skills.
#                     Known volumes:
#                       opencode-workspace opencode2-workspace kimi-workspace
#                       pebble-workspace lunardepth-workspace
#                       skills installed-skills
#
# Non-interactive passphrase sources, in precedence order: KAWARIMI_PASS_FD,
# KAWARIMI_PASS, KAWARIMI_PASS_FILE. Interactive use prompts and confirms before
# any tenant service is stopped. The passphrase is fed to 7z over stdin.
set -euo pipefail
umask 077

OUT_DIR="${LUNARWING_MIGRATE_DIR:-/var/lib/lunarwing-migrate}"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MT="${LUNARWING_MT_ADMIN:-$SCRIPT_DIR/lunarwing-mt-admin.sh}"
PORTS_REGISTRY="${LUNARWING_PORTS_REGISTRY:-/etc/lunarwing/ports.json}"
NO_QUIESCE=false
DRY_RUN=false
NO_ENCRYPT=false
TENANT=""
# WI#312: volumes are OPTIONAL and per-volume; this stays empty for a plain
# export so existing bundles are byte-for-byte unaffected.
SELECTED_VOLUMES=()

# The Rust helper owns all DarkIRC secret parsing and structured migration.  The
# shell wrapper only handles the fixed, owner-only manifest path and metadata.
DARKIRC_MANIFEST_NAME="darkirc-contacts-v1.json"
DARKIRC_MANIFEST_REL="key-exchange/$DARKIRC_MANIFEST_NAME"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out-dir)    OUT_DIR="$2"; shift 2 ;;
    --no-quiesce) NO_QUIESCE=true; shift ;;
    --dry-run)    DRY_RUN=true; shift ;;
    --no-encrypt) NO_ENCRYPT=true; shift ;;
    --with-volume)
      [[ $# -ge 2 ]] || { printf 'error: --with-volume requires a value\n' >&2; exit 2; }
      [[ -n "$2" ]] || { printf 'error: --with-volume requires a non-empty value\n' >&2; exit 2; }
      # A value that looks like a flag means the real value was forgotten; never
      # silently swallow the next flag as a volume name.
      case "$2" in
        --*) printf 'error: --with-volume requires a value (found flag: %s)\n' "$2" >&2; exit 2 ;;
      esac
      SELECTED_VOLUMES+=("$2"); shift 2 ;;
    -*)           printf 'unknown arg: %s\n' "$1" >&2; exit 2 ;;
    *)            TENANT="$1"; shift ;;
  esac
done

say()    { printf '%s\n' "$*"; }
die()    { printf 'error: %s\n' "$*" >&2; exit 1; }

# WI#312: the exportable-volume catalog lives in a standalone library shared with
# import-tenant.sh. Route its refusals through this script's die() so an unknown
# volume name aborts before any tenant service is stopped.
KAWARIMI_VOLUME_DIE() { die "$1"; }
# shellcheck source=kawarimi-volumes.sh
source "$SCRIPT_DIR/kawarimi-volumes.sh"

# Normalize the raw --with-volume specs into a de-duplicated catalog-name list.
# An unknown name dies HERE, before quiescence, so a typo can never produce a
# silently smaller bundle after the tenant's writers are already stopped.
RESOLVED_VOLUMES=()
for spec in ${SELECTED_VOLUMES+"${SELECTED_VOLUMES[@]}"}; do
  kawarimi_volume_select_add RESOLVED_VOLUMES "$spec"
done
if (( ${#RESOLVED_VOLUMES[@]} > 0 )); then
  kawarimi_volume_select_dedupe RESOLVED_VOLUMES
fi
banner() { printf '\n========== %s ==========\n' "$*"; }
note()   { printf '  · %s\n' "$*"; }
run()    { if $DRY_RUN; then printf '  [dry-run] %s\n' "$*"; return 0; fi; printf '  + %s\n' "$*"; "$@"; }

validate_passphrase() {
  [[ -n "$1" ]] || die "encryption passphrase must not be empty"
  [[ "${#1}" -ge 12 ]] || die "encryption passphrase must be at least 12 characters"
  [[ "${#1}" -le 1024 ]] || die "encryption passphrase must be at most 1024 characters"
  [[ "$1" != *$'\n'* && "$1" != *$'\r'* ]] \
    || die "encryption passphrase must not contain line breaks"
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

acquire_export_passphrase() {
  local fd confirm=""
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
      || die "encryption passphrase required via KAWARIMI_PASS_FD, KAWARIMI_PASS_FILE, KAWARIMI_PASS, or an interactive terminal"
    read -r -s -p "Enter encryption passphrase: " KAWARIMI_ARCHIVE_PASS
    printf '\n'
    read -r -s -p "Confirm passphrase: " confirm
    printf '\n'
    [[ "$KAWARIMI_ARCHIVE_PASS" == "$confirm" ]] || die "passphrases do not match"
  fi
  unset KAWARIMI_PASS KAWARIMI_PASS_FILE KAWARIMI_PASS_FD
  validate_passphrase "$KAWARIMI_ARCHIVE_PASS"
}

read_env_value() {  # <file> <key>
  local file="$1" key="$2" value
  [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || die "invalid environment key"
  [[ -f "$file" && ! -L "$file" ]] || return 0
  value="$(LC_ALL=C awk -v prefix="${key}=" '
    index($0, prefix) == 1 {
      if (++seen > 1) exit 2
      value = substr($0, length(prefix) + 1)
      sub(/$/, "", value)
    }
    END { if (seen == 1) printf "%s", value }
  ' "$file")" || die "duplicate or unreadable environment key '$key' in $file"
  # The web/CLI provisioner writes double-quoted EnvironmentFile values.
  # Decode its quoting for validation/comparison without sourcing tenant data;
  # the original lines are still copied verbatim into the encrypted manifests.
  if [[ "$value" =~ ^\"(.*)\"$ ]]; then
    value="${BASH_REMATCH[1]}"
    value="${value//\\\"/\"}"
    value="${value//\\\\/\\}"
  elif [[ "$value" =~ ^\'(.*)\'$ ]]; then
    value="${BASH_REMATCH[1]}"
  fi
  printf '%s' "$value"
}

is_loopback_url() {
  local lower="${1,,}"
  [[ "$lower" =~ ^https?://(localhost|127\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}|\[::1\]|\[0:0:0:0:0:0:0:1\])(:[0-9]+)?(/|$) ]]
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

validate_export_output_dir() {
  local parent owner mode parent_owner parent_mode current rest component component_owner component_mode
  [[ "$OUT_DIR" == /* && "$OUT_DIR" != / ]] \
    || die "export output directory must be an absolute path"
  path_components_no_symlink "$OUT_DIR" \
    || die "unsafe export output path: $OUT_DIR"
  if [[ "$EUID" -eq 0 ]]; then
    # Every existing ancestor must be root-owned.  Otherwise its owner could
    # rename the validated directory between this check and bundle creation.
    current=/
    rest="${OUT_DIR#/}"
    while [[ -n "$rest" ]]; do
      component="${rest%%/*}"
      if [[ "$rest" == */* ]]; then
        rest="${rest#*/}"
      else
        rest=""
      fi
      current="${current%/}/$component"
      [[ -e "$current" ]] || continue
      component_owner="$(stat -c '%u' "$current" 2>/dev/null || true)"
      component_mode="$(stat -c '%a' "$current" 2>/dev/null || true)"
      [[ "$component_owner" == 0 && "$component_mode" =~ ^[0-7]+$ ]] \
        || die "root export path has an untrusted owner: $current"
      (( (8#$component_mode & 07022) == 0 )) \
        || die "root export path has unsafe permissions: $current"
    done
  fi
  if [[ -e "$OUT_DIR" || -L "$OUT_DIR" ]]; then
    [[ -d "$OUT_DIR" && ! -L "$OUT_DIR" ]] \
      || die "export output path is not a regular directory: $OUT_DIR"
    owner="$(stat -c '%u' "$OUT_DIR" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$OUT_DIR" 2>/dev/null || true)"
    [[ "$owner" =~ ^[0-9]+$ && "$mode" =~ ^[0-7]+$ ]] \
      || die "could not validate export output directory: $OUT_DIR"
    (( (8#$mode & 0022) == 0 )) \
      || die "export output directory is group/world writable: $OUT_DIR"
    if [[ "$EUID" -eq 0 && "$owner" != 0 ]]; then
      die "root export output directory must be root-owned: $OUT_DIR"
    fi
  else
    parent="${OUT_DIR%/*}"
    [[ -n "$parent" ]] || parent=/
    path_components_no_symlink "$parent" \
      || die "unsafe export output parent: $parent"
    [[ -d "$parent" && ! -L "$parent" ]] \
      || die "export output parent is not a regular directory: $parent"
    parent_owner="$(stat -c '%u' "$parent" 2>/dev/null || true)"
    parent_mode="$(stat -c '%a' "$parent" 2>/dev/null || true)"
    [[ "$parent_owner" =~ ^[0-9]+$ && "$parent_mode" =~ ^[0-7]+$ ]] \
      || die "could not validate export output parent: $parent"
    if [[ "$EUID" -eq 0 && "$parent_owner" != 0 ]]; then
      die "root export output parent must be root-owned: $parent"
    fi
    (( (8#$parent_mode & 0022) == 0 )) \
      || die "export output parent is group/world writable: $parent"
    mkdir -- "$OUT_DIR" \
      || die "could not create export output directory: $OUT_DIR"
  fi
  chmod 0700 -- "$OUT_DIR" \
    || die "could not secure export output directory: $OUT_DIR"
  owner="$(stat -c '%u' "$OUT_DIR" 2>/dev/null || true)"
  mode="$(stat -c '%a' "$OUT_DIR" 2>/dev/null || true)"
  [[ "$mode" == 700 ]] || die "export output directory must be mode 0700: $OUT_DIR"
  if [[ "$EUID" -eq 0 && "$owner" != 0 ]]; then
    die "root export output directory must remain root-owned: $OUT_DIR"
  fi
}

stage_protected_file() {  # <validated-source> <destination>
  local source="$1" destination="$2" links
  ( umask 077; cp --no-dereference -- "$source" "$destination" ) \
    || die "failed to stage protected migration file"
  chmod 0600 "$destination"
  [[ -f "$destination" && ! -L "$destination" ]] \
    || die "protected migration file changed type while staging"
  links="$(stat -c '%h' "$destination" 2>/dev/null || true)"
  [[ "$links" == 1 ]] || die "protected migration file must have one link"
}

validate_tenant_source_paths() {
  local uid path owner mode links
  uid="$(id -u "$TENANT" 2>/dev/null || true)"
  [[ "$uid" =~ ^[0-9]+$ ]] || die "could not resolve tenant UID"
  for path in "$HOME_T" "$LWROOT" "$LWROOT/env" "$STATE_DIR"; do
    path_components_no_symlink "$path" \
      || die "unsafe tenant path component: $path"
    [[ -d "$path" && ! -L "$path" ]] \
      || die "tenant path is not a regular directory: $path"
    owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
    [[ "$owner" == "$uid" && "$mode" =~ ^[0-7]+$ ]] \
      || die "tenant directory has unexpected ownership: $path"
    (( (8#$mode & 07022) == 0 )) \
      || die "tenant directory has unsafe permissions: $path"
  done

  for path in "$ENVF" "$BRIDGE_ENVF" "$VISION_ENVF"; do
    [[ "$path" == "$ENVF" || -e "$path" || -L "$path" ]] || continue
    path_components_no_symlink "$path" \
      || die "unsafe tenant environment path: $path"
    [[ -f "$path" && ! -L "$path" ]] \
      || die "tenant environment file is missing or unsafe: $path"
    owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
    links="$(stat -c '%h' "$path" 2>/dev/null || true)"
    [[ "$owner" == "$uid" && "$mode" == 600 && "$links" == 1 ]] \
      || die "tenant environment file must be owner-controlled, single-link mode 0600: $path"
  done

  if [[ -e "$DARKIRC_DIR" || -L "$DARKIRC_DIR" ]]; then
    path_components_no_symlink "$DARKIRC_DIR" \
      || die "unsafe DarkIRC state path: $DARKIRC_DIR"
    [[ -d "$DARKIRC_DIR" && ! -L "$DARKIRC_DIR" ]] \
      || die "unsafe DarkIRC state path: $DARKIRC_DIR"
    owner="$(stat -c '%u' "$DARKIRC_DIR" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$DARKIRC_DIR" 2>/dev/null || true)"
    [[ "$owner" == "$uid" && "$mode" == 700 ]] \
      || die "DarkIRC state directory must be tenant-owned mode 0700"
  fi
}

[[ -n "$TENANT" ]] || die "usage: $0 <tenant> [--out-dir DIR] [--no-quiesce] [--dry-run]"
[[ "$TENANT" =~ ^[a-z0-9][a-z0-9-]{0,63}$ ]] \
  || die "unsafe tenant name '$TENANT' (use lowercase letters, digits, and hyphens)"
[[ "$(id -u)" -eq 0 ]] || die "run as root (sudo): stops the tenant services, reads its home/state, execs its DB container"
command -v jq  >/dev/null 2>&1 || die "jq required"
command -v tar >/dev/null 2>&1 || die "tar required"
if ! $NO_ENCRYPT; then
  command -v 7z >/dev/null 2>&1 || die "7z (p7zip) required for encrypted bundles"
fi

[[ -x "$MT" ]] || die "mt-admin not found/executable at $MT"
grep -qE '^\s*stop-writers\)' "$MT" \
  || die "mt-admin at $MT lacks stop-writers (required for migration quiesce)"
grep -qE '^\s*writers-active\)' "$MT" \
  || die "mt-admin at $MT lacks writers-active (required for migration safety checks)"
grep -qE '^\s*migration-export-boundary\)' "$MT" \
  || die "mt-admin at $MT lacks migration-export-boundary (required for atomic export)"
grep -qE '^\s*validate-migration-export-boundary\)' "$MT" \
  || die "mt-admin at $MT lacks validate-migration-export-boundary (required for inherited lock validation)"

id "$TENANT" >/dev/null 2>&1 || die "OS user '$TENANT' not found"
HOME_T="$(getent passwd "$TENANT" | cut -d: -f6)"
LWROOT="$HOME_T/lunarwing"
ENVF="$LWROOT/env/lunarwing.env"
BRIDGE_ENVF="$LWROOT/env/xmpp-bridge.env"
VISION_ENVF="$LWROOT/env/vision.env"
STATE_DIR="$LWROOT/state"
DARKIRC_DIR="$STATE_DIR/darkirc"
REGISTRY_TENANT_JSON=""
DARKIRC_ENABLED=false
DARKIRC_SCOPE_ID=""
validate_tenant_source_paths

if [[ -f "$PORTS_REGISTRY" ]]; then
  REGISTRY_TENANT_JSON="$(jq -c --arg tenant "$TENANT" '.tenants[$tenant] // empty' "$PORTS_REGISTRY" 2>/dev/null || true)"
  if [[ -n "$REGISTRY_TENANT_JSON" ]]; then
    DARKIRC_ENABLED="$(jq -r '.enable_darkirc // false' <<<"$REGISTRY_TENANT_JSON" 2>/dev/null || printf 'false')"
    DARKIRC_SCOPE_ID="$(jq -r '.darkirc_scope_id // empty' <<<"$REGISTRY_TENANT_JSON" 2>/dev/null || true)"
  fi
fi

# A DarkIRC directory outside the registry is still migration-relevant.  It may
# contain manually-managed contacts from an older registry, so never silently
# discard it merely because enable_darkirc is false/missing.
if [[ -e "$DARKIRC_DIR" ]]; then
  [[ -d "$DARKIRC_DIR" && ! -L "$DARKIRC_DIR" ]] \
    || die "unsafe DarkIRC state path: $DARKIRC_DIR"
fi

[[ "$DARKIRC_ENABLED" == true || "$DARKIRC_ENABLED" == false ]] \
  || die "invalid enable_darkirc value for '$TENANT'"
if $DARKIRC_ENABLED; then
  [[ "$DARKIRC_SCOPE_ID" =~ ^[0-9a-f]{32}$ && ! "$DARKIRC_SCOPE_ID" =~ ^0+$ ]] \
    || die "DarkIRC tenant '$TENANT' has no valid darkirc_scope_id"
fi

darkirc_contacts_present() {
  local config="$DARKIRC_DIR/darkirc_config.toml"
  [[ -f "$config" && ! -L "$config" ]] || return 1
  # The shell deliberately treats any active config as migration-relevant. It
  # must not guess whether dotted/quoted TOML keys contain contacts and then
  # silently discard a manually managed contact from the generic archive.
}

darkirc_transactional_state_present() {
  local rel path
  [[ -d "$DARKIRC_DIR" ]] || return 1
  for rel in key-exchange/candidates key-exchange/transactions key-exchange/rollback; do
    path="$DARKIRC_DIR/$rel"
    if [[ -e "$path" || -L "$path" ]] && [[ ! -d "$path" || -L "$path" ]]; then
      return 0
    fi
    [[ -d "$path" ]] || continue
    if find "$path" -mindepth 1 -print -quit 2>/dev/null | grep -q .; then
      return 0
    fi
  done
  for rel in key-exchange/darkirc-contacts-v1.json.next \
             key-exchange/darkirc-contacts-v1.staged.json \
             key-exchange/darkirc-contacts-v1.staged.json.next; do
    path="$DARKIRC_DIR/$rel"
    if [[ -e "$path" || -L "$path" ]]; then
      return 0
    fi
  done
  # A ledger is metadata-only, but its presence means contacts require the
  # structured migration path rather than generic state.tar.gz.
  return 1
}

# A non-empty key-exchange/pending is NOT decidable here. Whether it blocks a
# migration depends on whether every record reached Stage A's terminal state
# with a matching durable reservation and active config, which only the Rust key
# manager can prove (ensure_pending_directory_settled). The shell used to refuse
# any non-empty pending directory, which left a settled Stage-A tenant
# unexportable even though the helper accepts it. Defer to the authoritative
# verdict instead of re-deriving it, and fail closed whenever that verdict is
# unavailable or negative.
darkirc_pending_state_unsettled() {
  local path="$DARKIRC_DIR/key-exchange/pending"
  [[ -e "$path" || -L "$path" ]] || return 1
  [[ -d "$path" && ! -L "$path" ]] || return 0
  find "$path" -mindepth 1 -print -quit 2>/dev/null | grep -q . || return 1
  # Even a readiness probe can migrate the ports registry and create locks.
  if $DRY_RUN; then
    note "[dry-run] DarkIRC pending state: darkirc-contact migration-ready deferred until export"
    return 1
  fi
  mt_has_darkirc_migration || return 0
  "$MT" darkirc-contact migration-ready "$TENANT" >/dev/null 2>&1 || return 0
  return 1
}

darkirc_ledger_unresolved() {
  local ledger="$DARKIRC_DIR/key-exchange/ledger.json"
  if [[ -L "$ledger" ]]; then
    return 0
  fi
  [[ -f "$ledger" ]] || return 1
  # The ledger contains fingerprints and state only; jq validates it without
  # emitting contact keys. Unknown states fail closed because they may represent
  # an unfinished verification/activation decision.
  jq -e '.schema == "lunarwing.darkirc-ledger/v1" and (.contacts | type == "object")' \
    "$ledger" >/dev/null 2>&1 \
    || return 0
  # The settled vocabulary is owned by the Rust key manager's
  # SETTLED_LEDGER_CONTACT_STATES, which validate_ledger reads through
  # ledger_contact_state_permits_migration. This list must not diverge from it
  # again: the previous copy omitted Installed (Stage A's terminal state,
  # refused here while the helper accepts it) and listed four later states that
  # cleared this friendly preflight and then failed inside the helper with a
  # generic invalid-ledger error.
  #
  # Stage B added LocallyActivated: a contact whose local activation passed the
  # strict health gate carries no unfinished Stage B decision. RolledBack is
  # writable but stays refused here, because a rolled-back activation is an
  # unfinished decision the operator must retry or cancel.
  #
  # Stage C added PeerVerified: an attested bidirectional round trip bound to
  # this tenant's own transcript and full peer fingerprint leaves no unfinished
  # Stage C decision. VerificationOverdue and VerificationFailed are writable but
  # stay refused here for the same reason RolledBack does — the operator must
  # retire them first.
  jq -e '
    [.contacts[]?.state]
    | any(.[];
        . as $state
        | ["legacy-active", "legacy-noncompliant", "Installed", "LocallyActivated", "PeerVerified"]
        | index($state) | not)
  ' "$ledger" >/dev/null 2>&1
}

darkirc_manifest_required() {
  $DARKIRC_ENABLED && return 0
  darkirc_contacts_present && return 0
  [[ -L "$DARKIRC_DIR/$DARKIRC_MANIFEST_REL" ]] && return 0
  [[ -f "$DARKIRC_DIR/$DARKIRC_MANIFEST_REL" ]] && return 0
  [[ -L "$DARKIRC_DIR/key-exchange/ledger.json" ]] && return 0
  [[ -f "$DARKIRC_DIR/key-exchange/ledger.json" ]] && return 0
  return 1
}

mt_has_darkirc_migration() {
  grep -qE 'export-migration' "$MT"
}

if darkirc_transactional_state_present; then
  die "DarkIRC has candidate/transaction/rollback state; resolve it before export"
fi
if darkirc_pending_state_unsettled; then
  die "DarkIRC has unsettled pending key-exchange state; complete/cancel it before export"
fi
if darkirc_ledger_unresolved; then
  die "DarkIRC ledger has an unresolved or invalid state; complete/cancel it before export"
fi
if darkirc_manifest_required; then
  $DARKIRC_ENABLED \
    || die "legacy DarkIRC contacts/state found while DarkIRC is disabled; enable and explicitly adopt contacts before export (source unchanged, writers not stopped)"
  mt_has_darkirc_migration \
    || die "mt-admin lacks darkirc-contact export-migration; refusing to export contact secrets generically"
fi

# Validate critical source secrets before prompting or stopping tenant services.
SOURCE_MASTER_KEY="$(read_env_value "$ENVF" SECRETS_MASTER_KEY)"
[[ "$SOURCE_MASTER_KEY" =~ ^[0-9a-fA-F]{64}$ ]] \
  || die "SECRETS_MASTER_KEY is missing or invalid in $ENVF — refusing export before quiescence"
DAEMON_XMPP_PASSWORD="$(read_env_value "$ENVF" XMPP_PASSWORD)"
BRIDGE_XMPP_PASSWORD="$(read_env_value "$BRIDGE_ENVF" XMPP_PASSWORD)"
if [[ -n "$DAEMON_XMPP_PASSWORD" || -n "$BRIDGE_XMPP_PASSWORD" ]]; then
  [[ -n "$DAEMON_XMPP_PASSWORD" && "$DAEMON_XMPP_PASSWORD" == "$BRIDGE_XMPP_PASSWORD" ]] \
    || die "XMPP_PASSWORD differs between lunarwing.env and xmpp-bridge.env — reconcile the source tenant before export"
fi

DB_BACKEND="$(sed -n 's/^DATABASE_BACKEND=//p' "$ENVF" | head -1)"; DB_BACKEND="${DB_BACKEND:-postgres}"
[[ "$DB_BACKEND" == "postgres" ]] || die "DATABASE_BACKEND=$DB_BACKEND: machine migration supports postgres only (libSQL would need a manual DB-file copy + a libSQL target). Aborting rather than risk a silent empty import."

# Parse role + db from DATABASE_URL (handles a pre-rename source named ironclaw).
# In-process parameter expansion — the password never reaches argv/logs.
DBURL="$(sed -n 's/^DATABASE_URL=//p' "$ENVF" | head -1)"
PG_ROLE="lunarwing"; PG_DB="lunarwing"
if [[ "$DBURL" == postgres://* ]]; then
  _u="${DBURL#postgres://}"; PG_ROLE="${_u%%:*}"; PG_ROLE="${PG_ROLE:-lunarwing}"
  _d="${DBURL##*/}"; _d="${_d%%\?*}"; PG_DB="${_d:-lunarwing}"
fi

# Find which runtime actually owns the container (don't assume podman-first).
# For rootless podman, containers live in the tenant user's storage — root
# can't see them, so we must probe as the tenant user (matching mt-admin's
# _ctr pattern).
PG="lunarwing-pg-$TENANT"

# Run a container command as the tenant user when rootless podman is in use.
_ctr() {
  local name="$TENANT"
  local uid home
  uid="$(id -u "$name")" || die "cannot resolve uid for tenant '$name'"
  home="$(getent passwd "$name" | cut -d: -f6)"
  ( cd / && exec sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" "$@" )
}

pick_runtime() {
  if [[ -n "${LUNARWING_CONTAINER_RUNTIME:-}" ]]; then echo "$LUNARWING_CONTAINER_RUNTIME"; return 0; fi
  local rt
  # First try root-visible containers (rootful docker/podman)
  for rt in podman docker; do
    command -v "$rt" >/dev/null 2>&1 || continue
    "$rt" container inspect "$PG" >/dev/null 2>&1 && { echo "$rt"; return 0; }
  done
  # Fall back to rootless podman as the tenant user
  if command -v podman >/dev/null 2>&1; then
    _ctr podman container inspect "$PG" >/dev/null 2>&1 && { echo "podman"; return 0; }
  fi
  return 1
}
RUNTIME="$(pick_runtime || true)"
[[ -n "$RUNTIME" ]] || die "could not find container '$PG' in podman or docker — is the tenant's PostgreSQL container present on this host? (set LUNARWING_CONTAINER_RUNTIME to force)"

# Re-enter through mt-admin before lifecycle mutation or snapshot writes.
# mt-admin owns both locks and validates their inherited descriptors in this child.
EXPORT_BOUNDARY_HELD=false
if ! $DRY_RUN && [[ -n "${LUNARWING_MT_EXPORT_BOUNDARY_TENANT:-}" ]]; then
  [[ "$LUNARWING_MT_EXPORT_BOUNDARY_TENANT" == "$TENANT" \
    && "${LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_TENANT:-}" == "$TENANT" \
    && "${LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD:-}" =~ ^[0-9]+$ \
    && -e "/proc/self/fd/$LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD" ]] \
    || die "invalid inherited migration export boundary"
  "$MT" validate-migration-export-boundary "$TENANT" >/dev/null \
    || die "inherited migration export locks failed authoritative validation"
  EXPORT_BOUNDARY_HELD=true
fi
if ! $DRY_RUN && ! $EXPORT_BOUNDARY_HELD; then
  # Collect before locking. Repackage any supported source, including legacy
  # KAWARIMI_PASS, into an anonymous pipe; only its descriptor number crosses
  # mt-admin. Passphrase never enters child argv/environment or disk staging.
  if ! $NO_ENCRYPT; then
    acquire_export_passphrase
    exec {EXPORT_PASS_FD}< <(printf '%s\n' "$KAWARIMI_ARCHIVE_PASS")
    unset KAWARIMI_ARCHIVE_PASS
  fi
  boundary_args=(--out-dir "$OUT_DIR")
  $NO_QUIESCE && boundary_args+=(--no-quiesce)
  $NO_ENCRYPT && boundary_args+=(--no-encrypt)
  # WI#312: forward the RAW specs, not the resolved names. The re-entered child
  # re-resolves them against the same catalog, so a selection can never drift
  # between the lock-holding parent and the child that does the archiving.
  for spec in ${SELECTED_VOLUMES+"${SELECTED_VOLUMES[@]}"}; do
    boundary_args+=(--with-volume "$spec")
  done
  if $NO_ENCRYPT; then
    exec "$MT" migration-export-boundary "$TENANT" "${boundary_args[@]}"
  else
    exec env KAWARIMI_PASS_FD="$EXPORT_PASS_FD" \
      "$MT" migration-export-boundary "$TENANT" "${boundary_args[@]}"
  fi
fi

# Refuse a missing or malformed passphrase before stopping any tenant service.
if ! $DRY_RUN && ! $NO_ENCRYPT; then
  acquire_export_passphrase
fi

# Determine if the tenant's containers are rootless (need _ctr wrapper).
_is_rootless() {
  "$RUNTIME" container inspect "$PG" >/dev/null 2>&1 && return 1 || return 0
}

SRC_VER="$(sudo -u "$TENANT" git -C "$LWROOT" describe --tags --always 2>/dev/null || echo unknown)"
STAMP="$(date +%Y%m%d-%H%M%S)"

banner "Export tenant '$TENANT' (source $SRC_VER, runtime $RUNTIME, db $PG_DB/$PG_ROLE) — CUTOVER"
$DRY_RUN && say "*** DRY RUN — no changes will be made ***"

if $DRY_RUN; then
  WORK="$(mktemp -d)"
else
  validate_export_output_dir
  WORK="$(mktemp -d "$OUT_DIR/.${TENANT}-bundle-stage.XXXXXX")"
fi
DARKIRC_PIN_DIR=""
PARTIAL_BUNDLE=""
# FL-5/GR-2 stderr capture must live OUTSIDE $WORK: in a real export $WORK is
# the bundle staging directory, so a scratch file there would leak into the
# bundle and fail the importer's top-level-entry validation. Cleared before
# the trap (WI#393 HF-5/HF-7): an inherited value is never deleted, and a
# failing mktemp below still leaves the trap to clean up $WORK.
WRITERS_ERRF=""
trap 'rm -rf "$WORK" "${DARKIRC_PIN_DIR:-}"; [[ -z "${PARTIAL_BUNDLE:-}" ]] || rm -f -- "$PARTIAL_BUNDLE"; [[ -z "$WRITERS_ERRF" ]] || rm -f -- "$WRITERS_ERRF"' EXIT
WRITERS_ERRF="$(mktemp)"
chmod 0700 "$WORK"

# ---- 1. quiesce the writers (consistent + final snapshot) --------------------
banner "1/7  Quiesce tenant writers"
# FL-5 (WI#393): the writers-active arm's contract is 0:active / 1:stopped /
# 2:unknown, but its precondition failures (root, usage, registry, name, lock
# dir) also exit 1 — the exit code alone cannot say "stopped". Require the rc
# AND the stdout state word together so an error is never misread as a
# quiesced tenant (which would let a snapshot race live writers).
writers_active() {
  local rc=0 out="" err=""
  : >"$WRITERS_ERRF"
  out="$("$MT" writers-active "$TENANT" 2>"$WRITERS_ERRF")" || rc=$?
  # The refusal must carry the arm's stderr cause (root/usage/registry errors,
  # the EQ-1 refusal with its render-units repair text) — otherwise operators
  # stall on a bare rc (WI#393 GR-2). Bounded so a pathological subprocess
  # cannot flood the terminal; multi-line stdout stays refused by the *) arm.
  err="$(head -c 1000 "$WRITERS_ERRF" 2>/dev/null || true)"
  case "$rc:$out" in
    0:active) return 0 ;;
    1:stopped) return 1 ;;
    *) die "mt-admin writers-active could not confirm writer state for '$TENANT' (rc=$rc${err:+: $err})" ;;
  esac
}
if $NO_QUIESCE; then
  if $DRY_RUN; then
    note "--no-quiesce: [dry-run] would verify tenant writers are already stopped"
  elif writers_active; then
    die "--no-quiesce given but '$TENANT' still has active writers — stop them first for a consistent snapshot"
  else
    note "--no-quiesce: verified tenant writers are already stopped"
  fi
else
  run "$MT" stop-writers "$TENANT"
  if ! $DRY_RUN && writers_active; then
    die "mt-admin stop-writers returned but '$TENANT' writers are still active; refusing snapshot"
  fi
  note "tenant writers stopped (PostgreSQL left running for the dump)"
fi

# ---- 2. database (PG container must still be up) -----------------------------
banner "2/7  Database (pg_dump -Fc)"
if $DRY_RUN; then
  note "[dry-run] would: $RUNTIME exec $PG pg_dump -U $PG_ROLE -Fc $PG_DB > db.dump (then verify PGDMP)"
else
  ROOTLESS="$(_is_rootless && echo true || echo false)"
  if [[ "$ROOTLESS" == "true" ]]; then
    _ctr podman container inspect -f '{{.State.Running}}' "$PG" 2>/dev/null | grep -q true \
      || die "DB container $PG is not running — start just the PG container so pg_dump can run, then re-export"
    ( umask 077; _ctr podman exec "$PG" pg_dump -U "$PG_ROLE" -Fc "$PG_DB" > "$WORK/db.dump" ) \
      || die "pg_dump failed (role=$PG_ROLE db=$PG_DB) — check the names parsed from DATABASE_URL"
  else
    "$RUNTIME" container inspect -f '{{.State.Running}}' "$PG" 2>/dev/null | grep -q true \
      || die "DB container $PG is not running — start just the PG container so pg_dump can run, then re-export"
    ( umask 077; "$RUNTIME" exec "$PG" pg_dump -U "$PG_ROLE" -Fc "$PG_DB" > "$WORK/db.dump" ) \
      || die "pg_dump failed (role=$PG_ROLE db=$PG_DB) — check the names parsed from DATABASE_URL"
  fi
  [[ "$(head -c5 "$WORK/db.dump")" == "PGDMP" ]] || die "pg_dump output is not a valid PGDMP archive"
  [[ "$(stat -c%s "$WORK/db.dump")" -gt 0 ]] || die "pg_dump produced an empty file"
  say "  db.dump: $(du -h "$WORK/db.dump" | cut -f1) (verified PGDMP)"
fi

# ---- 3. carry-over manifests (secrets + operator config) ---------------------
banner "3/7  Secrets + config manifest"
LW_KEYS=(SECRETS_MASTER_KEY XMPP_JID XMPP_PASSWORD XMPP_DM_POLICY XMPP_ALLOW_FROM
         XMPP_ALLOW_ROOMS XMPP_ENCRYPTED_ROOMS XMPP_ALLOW_PLAINTEXT_FALLBACK
         XMPP_OMEMO_DEVICE_ID LLM_API_KEY LLM_MODEL OPENCODE_MODEL OPENCODE2_MODEL KIMI_MODEL KIMI_API_KEY GOTIFY_URL
         GATEWAY_HOST MASCOT_ENABLED HTTP_HOST) # Gateway preferences and bind addresses are carried;
                                               # ports are regenerated by add-tenant.
                                               # Local proxy URLs are handled specially below.
BRIDGE_KEYS=(XMPP_JID XMPP_PASSWORD XMPP_DM_POLICY XMPP_ALLOW_FROM_JSON
             XMPP_ALLOW_ROOMS_JSON XMPP_ENCRYPTED_ROOMS_JSON XMPP_DEVICE_ID
             XMPP_ALLOW_PLAINTEXT_FALLBACK)
VISION_KEYS=(VL_URL VL_MODEL)

# Append KEY=line from <src> to <dest> if present (CR-stripped). The `if` form (not
# `&& printf`) keeps a missing last key from making the function return non-zero
# under set -e.
copy_key() {  # <src> <dest> <key>
  local line; line="$(grep -m1 "^${3}=" "$1" 2>/dev/null || true)"
  if [[ -n "$line" ]]; then printf '%s\n' "${line%$'\r'}" >> "$2"; fi
}

if $DRY_RUN; then
  note "[dry-run] would extract ${#LW_KEYS[@]}+ keys from lunarwing.env (incl. SECRETS_MASTER_KEY) and ${#BRIDGE_KEYS[@]} from xmpp-bridge.env; intra-host tokens are NOT carried"
  if [[ -f "$VISION_ENVF" ]]; then
    note "[dry-run] would extract ${#VISION_KEYS[@]} keys from vision.env (VL_URL, VL_MODEL; auth token regenerated on target)"
  else
    note "[dry-run] no vision.env at $VISION_ENVF — no vision manifest would be written"
  fi
else
  ( umask 077; : > "$WORK/manifest-lunarwing.env"; : > "$WORK/manifest-bridge.env" )
  for k in "${LW_KEYS[@]}"; do copy_key "$ENVF" "$WORK/manifest-lunarwing.env" "$k"; done
  # LLM_BASE_URL: carry ONLY a non-local custom endpoint; a local proxy URL is
  # host-specific (its port differs on the new host, which sets its own).
  llm_url="$(sed -n 's/^LLM_BASE_URL=//p' "$ENVF" | head -1)"; llm_url="${llm_url%$'\r'}"
  if [[ -n "$llm_url" ]] && ! is_loopback_url "$llm_url"; then
    printf 'LLM_BASE_URL=%s\n' "$llm_url" >> "$WORK/manifest-lunarwing.env"
    note "carrying custom LLM_BASE_URL"
  else
    note "LLM_BASE_URL is host-local ($llm_url) — NOT carried"
  fi
  # WI#330: a worker base URL marked <KEY>_SOURCE=inherited was derived from
  # the tenant's own endpoint, not chosen by the operator — skip it so the
  # target host re-derives it from ITS tenant endpoint (carried LLM_BASE_URL
  # or --tensorzero-url) instead of pinning the source host's address.
  for key in OPENCODE_BASE_URL KIMI_BASE_URL OPENCODE2_BASE_URL; do
    worker_url="$(read_env_value "$ENVF" "$key")"
    if [[ "$(read_env_value "$ENVF" "${key}_SOURCE")" == "inherited" ]]; then
      note "$key is inherited from the tenant's endpoint (re-derived on the target) — NOT carried"
    elif [[ -n "$worker_url" ]] && ! is_loopback_url "$worker_url"; then
      printf '%s=%s\n' "$key" "$worker_url" >> "$WORK/manifest-lunarwing.env"
      note "carrying custom $key"
    elif [[ -n "$worker_url" ]]; then
      note "$key is host-local — NOT carried"
    fi
  done
  for k in "${BRIDGE_KEYS[@]}"; do copy_key "$BRIDGE_ENVF" "$WORK/manifest-bridge.env" "$k"; done
  if [[ -f "$VISION_ENVF" ]]; then
    ( umask 077; : > "$WORK/manifest-vision.env" )
    for k in "${VISION_KEYS[@]}"; do copy_key "$VISION_ENVF" "$WORK/manifest-vision.env" "$k"; done
    if [[ -s "$WORK/manifest-vision.env" ]]; then
      say "  manifest-vision.env:    $(grep -c '=' "$WORK/manifest-vision.env" 2>/dev/null || echo 0) keys"
    else
      rm -f "$WORK/manifest-vision.env"
      note "vision.env had no carried keys — no vision manifest written"
    fi
  else
    note "no vision.env at $VISION_ENVF — vision sidecar config not carried"
  fi
  grep -q '^SECRETS_MASTER_KEY=' "$WORK/manifest-lunarwing.env" \
    || die "SECRETS_MASTER_KEY not found in $ENVF — refusing to export a bundle that can't decrypt the DB. Locate the key first."
  say "  manifest-lunarwing.env: $(grep -c '=' "$WORK/manifest-lunarwing.env") keys (incl. SECRETS_MASTER_KEY)"
  say "  manifest-bridge.env:    $(grep -c '=' "$WORK/manifest-bridge.env" 2>/dev/null || echo 0) keys"
fi

# ---- 4. on-disk state (OMEMO store + workspace) ------------------------------
banner "4/7  State directory"
if [[ -d "$STATE_DIR" ]]; then
  if $DRY_RUN; then
    note "[dry-run] would: tar czf state.tar.gz -C $LWROOT state (excluding *.sock, state/config.toml, *.wasm, state/darkirc, state/skills, state/installed_skills)"
    if [[ -d "$STATE_DIR/xmpp" ]]; then
      note "  includes OMEMO store state/xmpp"
    else
      note "  (no OMEMO store present yet)"
    fi
  else
    # Exclude: sockets; the host-specific config.toml (the new host's add-tenant
    # writes the correct external-worker ports); *.wasm (rebuilt by install-wasm
    # — carrying stale v1.1.0 artifacts would linger past the never-cleaning overlay);
    # and the complete DarkIRC subtree. DarkIRC contacts/private keys and its
    # transactional state have a separate structured migration contract.
    # Skills travel only as selected volumes, never twice via generic state.
    tar czf "$WORK/state.tar.gz" -C "$LWROOT" \
      --exclude='*.sock' --exclude='state/config.toml' \
      --exclude='state/tools/*.wasm' --exclude='state/channels/*.wasm' \
      --anchored --exclude='state/skills' --exclude='state/installed_skills' --no-anchored \
      --exclude='state/darkirc' --exclude='state/darkirc/**' state
    say "  state.tar.gz: $(du -h "$WORK/state.tar.gz" | cut -f1)$( [[ -d "$STATE_DIR/xmpp" ]] && echo ' (incl. OMEMO store)' )"
  fi
else
  note "no state dir at $STATE_DIR — nothing to bundle (OMEMO/workspace start fresh on import)"
fi

# ---- 5. optional mounted volumes (WI#312) ---------------------------------
# Each SELECTED volume becomes one volume-<name>.tar.gz member plus a line in
# manifest-volumes.env. A volume that is absent on the source is skipped with a
# note, never fabricated: an empty archive would import as a directory that
# "restored" nothing while implying the territory came across.
VOLUMES_CARRIED=()
if (( ${#RESOLVED_VOLUMES[@]} > 0 )); then
  banner "5/7  Mounted volumes (optional)"
  for vname in "${RESOLVED_VOLUMES[@]}"; do
    vrel="$(kawarimi_volume_relpath "$vname")" \
      || die "volume '$vname' vanished from the catalog"
    vsrc="$LWROOT/$vrel"
    vmember="$(kawarimi_volume_member_name "$vname")"
    if [[ -L "$vsrc" ]]; then
      die "volume '$vname' is a symlink; refusing to archive it: $vsrc"
    fi
    if [[ ! -d "$vsrc" ]]; then
      note "volume '$vname' is absent at $vsrc — not carried"
      continue
    fi
    # Store hard-linked files independently. Never follow symbolic links.
    if $DRY_RUN; then
      note "[dry-run] would: tar czf $vmember -C $LWROOT $vrel (numeric-owner, hard-dereference)"
    else
      ( umask 077; tar czf "$WORK/$vmember" -C "$LWROOT" \
        --numeric-owner --hard-dereference --exclude='*.sock' -- "$vrel" ) \
        || die "failed to archive volume '$vname' from $vsrc"
      # Check the actual archive, not a potentially stale source listing. Match
      # validate_volume_archive: only directories and regular files can restore.
      tar --numeric-owner -tvzf "$WORK/$vmember" | awk '/^[^d-]/ { bad=1 } END { exit bad }' \
        || die "volume '$vname' contains a link or special file, or could not be inspected"
      say "  $vmember: $(du -h "$WORK/$vmember" | cut -f1) ($vrel)"
    fi
    VOLUMES_CARRIED+=("$vname")
  done

  if (( ${#VOLUMES_CARRIED[@]} > 0 )); then
    if $DRY_RUN; then
      note "[dry-run] would write $KAWARIMI_VOLUME_MANIFEST_NAME (${#VOLUMES_CARRIED[@]} volume(s))"
    else
      ( umask 077; : > "$WORK/$KAWARIMI_VOLUME_MANIFEST_NAME" )
      for vname in "${VOLUMES_CARRIED[@]}"; do
        printf '%s=%s\n' "$(kawarimi_volume_manifest_key "$vname")" "$vname" \
          >> "$WORK/$KAWARIMI_VOLUME_MANIFEST_NAME"
      done
      say "  $KAWARIMI_VOLUME_MANIFEST_NAME: ${#VOLUMES_CARRIED[@]} volume(s)"
    fi
  else
    note "no selected volume exists on this host — nothing carried"
  fi
fi

# ---- 6. structured DarkIRC contact migration -------------------------------
DARKIRC_MIGRATION_INCLUDED=false
if darkirc_manifest_required; then
  banner "6/7  DarkIRC contact-only manifest"
  if $DRY_RUN; then
    note "[dry-run] would: $MT darkirc-contact export-migration $TENANT"
  else
    "$MT" darkirc-contact export-migration "$TENANT" >/dev/null \
      || die "DarkIRC contact-only migration export failed; no generic archive was sealed"
    # A legacy tenant may have a DarkIRC state tree but no enablement flag yet.
    # Once its settled contacts are exported through the structured path, carry
    # the explicit enablement/scope metadata so the destination provisions the
    # same protected contact contract instead of treating it as generic state.
    DARKIRC_ENABLED=true
    DARKIRC_SCOPE_ID="$(jq -r ".tenants[\"$TENANT\"].darkirc_scope_id // empty" "$PORTS_REGISTRY" 2>/dev/null || true)"
    [[ "$DARKIRC_SCOPE_ID" =~ ^[0-9a-f]{32}$ && ! "$DARKIRC_SCOPE_ID" =~ ^0+$ ]] \
      || die "DarkIRC migration did not produce a valid tenant scope ID"
    DARKIRC_MANIFEST_PATH="$DARKIRC_DIR/$DARKIRC_MANIFEST_REL"
    [[ -f "$DARKIRC_MANIFEST_PATH" && ! -L "$DARKIRC_MANIFEST_PATH" ]] \
      || die "DarkIRC migration helper did not create $DARKIRC_MANIFEST_PATH"
    manifest_owner="$(stat -c '%u' "$DARKIRC_MANIFEST_PATH" 2>/dev/null || true)"
    manifest_mode="$(stat -c '%a' "$DARKIRC_MANIFEST_PATH" 2>/dev/null || true)"
    manifest_links="$(stat -c '%h' "$DARKIRC_MANIFEST_PATH" 2>/dev/null || true)"
    [[ "$manifest_owner" == "$(id -u "$TENANT")" \
       && "$manifest_mode" == 600 && "$manifest_links" == 1 ]] \
      || die "DarkIRC migration manifest must be tenant-owned, single-link mode 0600"
    DARKIRC_PIN_DIR="$(mktemp -d "$OUT_DIR/.${TENANT}-darkirc-manifest.XXXXXX")"
    chmod 0700 "$DARKIRC_PIN_DIR"
    DARKIRC_PINNED_MANIFEST="$DARKIRC_PIN_DIR/$DARKIRC_MANIFEST_NAME"
    ( umask 077; cp --no-dereference -- "$DARKIRC_MANIFEST_PATH" "$DARKIRC_PINNED_MANIFEST" ) \
      || die "failed to pin DarkIRC migration manifest"
    [[ -f "$DARKIRC_PINNED_MANIFEST" && ! -L "$DARKIRC_PINNED_MANIFEST" ]] \
      || die "DarkIRC migration manifest changed type while being pinned"
    chmod 0600 "$DARKIRC_PINNED_MANIFEST"
    pinned_links="$(stat -c '%h' "$DARKIRC_PINNED_MANIFEST" 2>/dev/null || true)"
    [[ "$pinned_links" == 1 ]] \
      || die "pinned DarkIRC migration manifest must have one link"
    "$MT" darkirc-contact validate-migration --in - --json \
      <"$DARKIRC_PINNED_MANIFEST" >/dev/null \
      || die "pinned DarkIRC migration manifest failed typed validation"
    DARKIRC_MIGRATION_INCLUDED=true
    say "  $DARKIRC_MANIFEST_NAME: structured contact-only migration (0600)"
  fi
fi

# ---- 6. seal the bundle ------------------------------------------------------
banner "7/7  Seal bundle"
if $DRY_RUN; then
  if $NO_ENCRYPT; then
    note "[dry-run] would write meta.txt and seal -> $OUT_DIR/${TENANT}-migrate-${STAMP}.tar (0600, UNENCRYPTED)"
  else
    note "[dry-run] would write meta.txt and seal -> $OUT_DIR/${TENANT}-migrate-${STAMP}.7z (0600, AES-256 encrypted)"
  fi
  say ""; say "DRY RUN complete — no bundle written, services NOT stopped."
  exit 0
fi
validate_export_output_dir
{
  printf 'tenant=%s\n' "$TENANT"
  printf 'source_version=%s\n' "$SRC_VER"
  printf 'source_runtime=%s\n' "$RUNTIME"
  printf 'pg_role=%s\n' "$PG_ROLE"
  printf 'pg_db=%s\n' "$PG_DB"
  printf 'db_backend=%s\n' "$DB_BACKEND"
  printf 'darkirc_enabled=%s\n' "$DARKIRC_ENABLED"
  printf 'darkirc_scope_id=%s\n' "$DARKIRC_SCOPE_ID"
  printf 'darkirc_migration=%s\n' "$DARKIRC_MIGRATION_INCLUDED"
  # WI#312: comma-separated carried volume names, empty for a plain export.
  printf 'volumes=%s\n' "$(IFS=,; printf '%s' "${VOLUMES_CARRIED[*]:-}")"
  printf 'source_quiesced=true\n'
  printf 'created=%s\n' "$STAMP"
} > "$WORK/meta.txt"
if $DARKIRC_MIGRATION_INCLUDED; then
  # Bundle staging lives inside the validated 0700 credential output directory,
  # never /tmp. Copy only the already-pinned and revalidated settled manifest.
  stage_protected_file "$DARKIRC_PINNED_MANIFEST" "$WORK/$DARKIRC_MANIFEST_NAME"
  rm -rf "$DARKIRC_PIN_DIR"
  DARKIRC_PIN_DIR=""
fi

if $NO_ENCRYPT; then
  BUNDLE="$OUT_DIR/${TENANT}-migrate-${STAMP}.tar"
  [[ ! -e "$BUNDLE" && ! -L "$BUNDLE" ]] || die "refusing to overwrite existing migration bundle: $BUNDLE"
  PARTIAL_BUNDLE="$BUNDLE"
  ( umask 077; tar cf "$BUNDLE" -C "$WORK" . )
  chmod 0600 "$BUNDLE"
  PARTIAL_BUNDLE=""
  say "  WARNING: bundle is UNENCRYPTED (--no-encrypt)" >&2
else
  BUNDLE="$OUT_DIR/${TENANT}-migrate-${STAMP}.7z"
  [[ ! -e "$BUNDLE" && ! -L "$BUNDLE" ]] || die "refusing to overwrite existing migration bundle: $BUNDLE"
  PARTIAL_BUNDLE="$BUNDLE"
  # Bare -p reads the password from stdin and keeps it out of process argv.
  { printf '%s\n%s\n' "$KAWARIMI_ARCHIVE_PASS" "$KAWARIMI_ARCHIVE_PASS"; } | 7z a -t7z \
    -mhe=on -p -mx=5 "$BUNDLE" "$WORK"/* \
    >/dev/null 2>&1 || die "7z encryption failed"
  chmod 0600 "$BUNDLE"
  PARTIAL_BUNDLE=""
  unset KAWARIMI_ARCHIVE_PASS
fi

banner "Done — bundle written (tenant is STOPPED — cutover in progress)"
say "  $BUNDLE ($(du -h "$BUNDLE" | cut -f1))"
say ""
if $NO_ENCRYPT; then
  say "WARNING: bundle is UNENCRYPTED. Contains SECRETS_MASTER_KEY + XMPP password."
  say "         Transfer over ssh (0600), delete from both hosts after verify."
else
  say "The '$TENANT' writers are now STOPPED on this host (PG still up for the dump;"
  say "you may stop it too). The 7z bundle is AES-256 encrypted and requires its"
  say "passphrase even to list contents. Transfer over ssh; delete after verify."
fi
if $DARKIRC_MIGRATION_INCLUDED; then
  say "DarkIRC contacts are carried only in the structured $DARKIRC_MANIFEST_NAME manifest."
fi
if (( ${#VOLUMES_CARRIED[@]} > 0 )); then
  say "Mounted volumes carried (WI#312): ${VOLUMES_CARRIED[*]}"
  say "  Import restores exactly these; every other volume starts empty on the target."
fi
say ""
say "Next, on the NEW host:  sudo ic/scripts/import-tenant.sh $(basename "$BUNDLE") --start"
say "Rollback: this host is intact — restart '$TENANT' here to abort the migration."
