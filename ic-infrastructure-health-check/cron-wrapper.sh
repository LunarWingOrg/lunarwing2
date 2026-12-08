#!/bin/bash
# LunarWing Infrastructure Health Check + Self-Healing Cron Wrapper
#
# Called by systemd timer, cron.hourly, or fcron to run the full
# health-check → self-heal pipeline. Detects its own location so
# it works regardless of where the infrastructure health-check
# directory is installed.
#
# Any arguments are forwarded verbatim to lunarwing-self-heal.sh, so
# `./cron-wrapper.sh --dry-run` exercises the whole pipeline without restarting
# anything.
#
# Usage:
#   ./cron-wrapper.sh [self-heal args...]
#
# Environment:
#   LUNARWING_BASE_DIR  Base directory for LunarWing data (default: $HOME/.lunarwing).
#                       Honored by the child scripts; the wrapper locates its own
#                       siblings via BASH_SOURCE, so the install path is auto-detected.

set -euo pipefail

# Set safe PATH. Administrative tools (rc-service, supervise-daemon, podman,
# systemctl, sudo) commonly live in the sbin directories, which cron's default
# environment does not include. Dropping them meant the scheduled pipeline
# could not discover or invoke rc-service on Gentoo-style installs even though
# an administrator's shell could (WI#180 F3). /usr/local/sbin and /usr/sbin
# are appended so the standard bin dirs keep precedence.
# LUNARWING_HEALTH_PATH appends an operator/test-supplied directory last.
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin${LUNARWING_HEALTH_PATH:+:$LUNARWING_HEALTH_PATH}

# ── Detect script location ─────────────────────────────────

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# ── Opt-in extension artifact refresh (WI#1085) ─────────────
# Rebuilds and reinstalls extensions whose installed-artifact record lags the
# tenant checkout, at most once per interval per tenant. Disabled unless
# HEALTH_EXTENSION_ARTIFACT_REFRESH=true; a WASM rebuild is memory-heavy, so it
# is an operator decision. Runs before the health check so the report reflects
# the post-refresh state. Never aborts the tick.

EXT_REFRESH="$SCRIPT_DIR/refresh-extension-artifacts.sh"

if [[ "${HEALTH_EXTENSION_ARTIFACT_REFRESH:-false}" == "true" ]]; then
    if [[ -x "$EXT_REFRESH" ]]; then
        echo "[$(date '+%Y-%m-%d %H:%M:%S')] Refreshing stale extension artifacts..." >&2
        "$EXT_REFRESH" || echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: extension refresh step failed (non-fatal)" >&2
    else
        echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: refresh-extension-artifacts.sh not found at $EXT_REFRESH; skipping" >&2
    fi
fi

# ── Run health check ───────────────────────────────────────

HEALTH_CHECK="$SCRIPT_DIR/infrastructure-health-check.sh"

if [[ ! -x "$HEALTH_CHECK" ]]; then
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: infrastructure-health-check.sh not found at $HEALTH_CHECK; skipping health check but proceeding to self-heal" >&2
else
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] Running infrastructure health check..." >&2
    "$HEALTH_CHECK" || true  # Always continue to self-heal, even if health check fails
fi

# ── Metrics export (textfile collector) ─────────────────────
# Converts the report just written into Prometheus exposition format. Runs
# before self-heal so the exporter sees the FRESH report, but is fully
# optional: HEALTH_METRICS_EXPORT_ENABLED=false (default true) skips it and
# export failures never block remediation.

METRICS_EXPORTER="$SCRIPT_DIR/health-metrics-exporter.sh"

if [[ "${HEALTH_METRICS_EXPORT_ENABLED:-true}" != "true" ]]; then
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] HEALTH_METRICS_EXPORT_ENABLED != true; skipping metrics export" >&2
elif [[ ! -x "$METRICS_EXPORTER" ]]; then
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: health-metrics-exporter.sh not found at $METRICS_EXPORTER; skipping metrics export" >&2
else
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] Exporting healthpoint metrics..." >&2
    "$METRICS_EXPORTER" || echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: metrics export failed (non-fatal)" >&2
fi

# ── Run self-healing ────────────────────────────────────

SELF_HEAL="$SCRIPT_DIR/lunarwing-self-heal.sh"

if [[ ! -x "$SELF_HEAL" ]]; then
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] WARNING: self-heal script not found; skipping remediation" >&2
    exit 0
fi

echo "[$(date '+%Y-%m-%d %H:%M:%S')] Running self-healing watchdog..." >&2
"$SELF_HEAL" "$@" || true  # Self-heal failures are logged internally; don't abort cron

echo "[$(date '+%Y-%m-%d %H:%M:%S')] Cron wrapper complete." >&2
exit 0
