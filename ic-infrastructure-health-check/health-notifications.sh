#!/usr/bin/env bash
# Health Check: escalation notification configuration (WI#1133)
#
# The escalation page is the last line of the health pipeline's defense:
# monitor_only components (runtime, knowledge, disk, worker_egress) have no
# self-heal action by design, so escalating is the only thing they do. A blank
# GOTIFY_TOKEN silently disables that entire tier, and before this check the
# only evidence was a WARNING line in a journal nobody reads during a green
# period.
#
# This component makes the gap visible in the health report itself, so a
# `degraded` component always comes with the reason its page cannot be sent.
#
# States (three must never collapse into one):
#   - token present                     -> healthy
#   - GOTIFY_ENABLED=false, token blank -> healthy (operator opted out; reported
#                                          with enabled=false, never a defect)
#   - token blank, no opt-out           -> degraded (provisioning defect)
#
# Output: JSON to stdout; exit 0=healthy, 1=degraded.
#
# Env vars:
#   GOTIFY_TOKEN     Gotify app token (never logged, never echoed)
#   GOTIFY_ENABLED   explicit opt-out sentinel written by mt-admin (default true)
#   GOTIFY_URL       Gotify server URL (default falls back to the notifier's own)
set -uo pipefail

TOKEN="${GOTIFY_TOKEN:-}"
ENABLED="${GOTIFY_ENABLED:-true}"
URL="${GOTIFY_URL:-}"
issues=()

# Matches send-notification.sh: anything other than an explicit opt-out leaves a
# blank token reading as a defect, so a pre-sentinel health.env still reports it.
opted_out() {
    case "$ENABLED" in
        false|no|off|0) return 0 ;;
        *) return 1 ;;
    esac
}

report() {  # <status> <rc>
    local status="$1" rc="$2" issues_json='[]'
    if [[ ${#issues[@]} -gt 0 ]]; then
        if command -v jq >/dev/null 2>&1; then
            issues_json="$(printf '%s\n' "${issues[@]}" | jq -R . | jq -s .)"
        else
            issues_json='["issues unavailable: jq is not installed"]'
        fi
    fi
    printf '{"component":"notifications","status":"%s","timestamp":"%s","metrics":{"enabled":%s,"token_configured":%s,"url_configured":%s},"issues":%s}\n' \
        "$status" "$(date -u +"%Y-%m-%dT%H:%M:%SZ")" \
        "$( [[ "$ENABLED" == true ]] && echo true || echo false )" \
        "$( [[ -n "$TOKEN" ]] && echo true || echo false )" \
        "$( [[ -n "$URL" ]] && echo true || echo false )" \
        "$issues_json"
    exit "$rc"
}

if [[ -z "$TOKEN" ]]; then
    if opted_out; then
        # A deliberate choice, not a defect: never degrade the host for it.
        report healthy 0
    fi
    issues+=("escalation notifications are unconfigured: GOTIFY_TOKEN is blank, so no self-heal escalation page can be delivered")
    issues+=("monitor_only components (runtime, knowledge, disk, worker_egress) only escalate — their failures are currently invisible to you")
    issues+=("fix: set GOTIFY_TOKEN in /etc/lunarwing/health.env, or re-run add-tenant/upgrade-tenant with LUNARWING_MT_GOTIFY_TOKEN exported; set GOTIFY_ENABLED=false only if no paging is wanted")
    report degraded 1
fi

if [[ -z "$URL" ]]; then
    issues+=("GOTIFY_URL is blank: the notifier falls back to http://localhost:3000, which is unlikely to be your Gotify server")
    report degraded 1
fi

report healthy 0
