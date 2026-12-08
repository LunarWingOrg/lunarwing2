#!/usr/bin/env bash
# Opt-in periodic extension artifact refresh (WI#1085)
#
# Runs from cron-wrapper.sh before the health check. Disabled by default: a WASM
# rebuild is a memory-heavy host-wide operation, so scheduling one is an
# operator decision. When enabled, only tenants whose `verify-extensions` fails
# are refreshed (rebuild + reinstall + record), at most once per interval per
# tenant, so a tenant that stays on one daemon release cannot strand its
# installed artifacts on an older build identity.
#
# Never aborts the maintenance tick: every failure is logged and the script
# exits 0. See docs/guides/EXTENSION-ARTIFACT-REFRESH.md.
#
# Env vars:
#   HEALTH_EXTENSION_ARTIFACT_REFRESH            (default: false) — enable
#   HEALTH_EXTENSION_ARTIFACT_MT_ADMIN           mt-admin script path
#                                                (falls back to LUNARWING_MT_ADMIN)
#   HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS (default: 604800 = 7 days)
#     Minimum seconds between attempts per tenant; a failed attempt also stamps,
#     so a broken build is retried once per interval, never every tick.
#   HEALTH_EXTENSION_ARTIFACT_REFRESH_STATE_DIR  (default:
#     $LUNARWING_BASE_DIR/workspace/reports/extension-refresh)
#   SELF_HEAL_TENANTS_FILE / LUNARWING_TENANTS_FILE — ports registry path
set -uo pipefail

log() { printf '[%s] extension-refresh: %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" >&2; }

if [[ "${HEALTH_EXTENSION_ARTIFACT_REFRESH:-false}" != "true" ]]; then
  exit 0
fi

MT_ADMIN="${HEALTH_EXTENSION_ARTIFACT_MT_ADMIN:-${LUNARWING_MT_ADMIN:-}}"
if [[ -z "$MT_ADMIN" || ! -x "$MT_ADMIN" ]]; then
  log "HEALTH_EXTENSION_ARTIFACT_REFRESH=true but no executable mt-admin (set HEALTH_EXTENSION_ARTIFACT_MT_ADMIN or LUNARWING_MT_ADMIN); skipping"
  exit 0
fi

INTERVAL="${HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS:-604800}"
[[ "$INTERVAL" =~ ^[0-9]+$ ]] || INTERVAL=604800

resolve_registry() {
  local candidate base
  for candidate in \
    "${SELF_HEAL_TENANTS_FILE:-}" \
    "${LUNARWING_TENANTS_FILE:-}" \
    "${HEALTH_EXTENSION_ARTIFACT_REFRESH_TENANTS_FILE:-/etc/lunarwing/ports.json}"; do
    [[ -n "$candidate" && -f "$candidate" ]] || continue
    printf '%s\n' "$candidate"
    return 0
  done
  base="${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-}}"
  if [[ -n "$base" && -f "$base/tenants/ports.json" ]]; then
    printf '%s\n' "$base/tenants/ports.json"
    return 0
  fi
  return 1
}

registry="$(resolve_registry)" || exit 0
jq -e 'type == "object" and ((.tenants // {}) | type == "object")' "$registry" >/dev/null 2>&1 || exit 0

BASE="${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}"
STATE_DIR="${HEALTH_EXTENSION_ARTIFACT_REFRESH_STATE_DIR:-$BASE/workspace/reports/extension-refresh}"
mkdir -p "$STATE_DIR" 2>/dev/null || { log "cannot create $STATE_DIR; skipping"; exit 0; }

now="$(date +%s)"
refreshed=0 skipped=0 failed=0

while IFS= read -r tenant; do
  [[ -n "$tenant" ]] || continue
  safe="$(printf '%s' "$tenant" | tr -c 'A-Za-z0-9._-' '_')"
  stamp="$STATE_DIR/$safe.last"
  last="$(cat "$stamp" 2>/dev/null || echo 0)"
  [[ "$last" =~ ^[0-9]+$ ]] || last=0
  if ((now - last < INTERVAL)); then
    skipped=$((skipped + 1))
    continue
  fi

  if verify_output="$("$MT_ADMIN" verify-extensions "$tenant" 2>&1)"; then
    # Deliberately no stamp on a passing verify: only a rebuild attempt is
    # rate-limited. A tenant that verifies today can begin lagging tomorrow
    # (a daemon upgrade without a WASM rebuild), and the next tick must see
    # that immediately rather than wait out the interval.
    continue
  fi
  log "tenant $tenant needs an extension refresh:"
  printf '%s\n' "$verify_output" | sed 's/^/  /' >&2

  if "$MT_ADMIN" refresh-extensions "$tenant" >&2; then
    printf '%s\n' "$now" >"$stamp"
    refreshed=$((refreshed + 1))
    log "tenant $tenant extensions refreshed"
  else
    # Stamp the attempt even on failure: the health check keeps reporting the
    # lag on every tick, but a broken build must not turn the maintenance tick
    # into a memory-heavy WASM rebuild every hour. Retried after the interval.
    printf '%s\n' "$now" >"$stamp"
    failed=$((failed + 1))
    log "tenant $tenant extension refresh FAILED; the health check keeps reporting it and the attempt is retried after ${INTERVAL}s"
  fi
done < <(jq -r '(.tenants // {}) | keys[]' "$registry" 2>/dev/null)

log "done: $refreshed refreshed, $skipped within interval, $failed failed"
exit 0
