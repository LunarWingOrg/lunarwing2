#!/bin/bash
# Health Check: XMPP Bridge Health
# Checks: connection status, message latency, error rate, active sessions
# Output: JSON to stdout
# Exit codes: 0=healthy, 1=degraded, 2=critical

set -euo pipefail

# Configuration
# XMPP server reachability target. Configurable; empty DISABLES the probe (e.g.
# multi-tenant hosts using a local/per-tenant XMPP domain rather than one shared
# server) — reported healthy/disabled instead of a false critical.
XMPP_SERVER="${HEALTH_XMPP_SERVER-xmpp.sobe.world}"
XMPP_PORT="${HEALTH_XMPP_PORT:-5222}"
# Thresholds (env-configurable; operator typos reset to the defaults instead
# of breaking the integer comparisons below — health-netbird.sh discipline).
LATENCY_DEGRADED_MS="${HEALTH_XMPP_LATENCY_DEGRADED_MS:-500}"
[[ "$LATENCY_DEGRADED_MS" =~ ^[0-9]+$ ]] || LATENCY_DEGRADED_MS=500
LATENCY_CRITICAL_MS="${HEALTH_XMPP_LATENCY_CRITICAL_MS:-2000}"
[[ "$LATENCY_CRITICAL_MS" =~ ^[0-9]+$ ]] || LATENCY_CRITICAL_MS=2000
ERROR_DEGRADED="${HEALTH_XMPP_ERROR_DEGRADED:-1}"
[[ "$ERROR_DEGRADED" =~ ^[0-9]+$ ]] || ERROR_DEGRADED=1
ERROR_CRITICAL="${HEALTH_XMPP_ERROR_CRITICAL:-5}"
[[ "$ERROR_CRITICAL" =~ ^[0-9]+$ ]] || ERROR_CRITICAL=5
CONNECT_TIMEOUT="${HEALTH_XMPP_CONNECT_TIMEOUT:-10}"
[[ "$CONNECT_TIMEOUT" =~ ^[1-9][0-9]*$ ]] || CONNECT_TIMEOUT=10
LATENCY_PROBE_TIMEOUT=5

# Initialize
connected=false
latency_ms=0
error_count=0
active_sessions=0
issues=()

# Probe disabled (no server configured) — emit healthy/disabled and stop.
if [ -z "$XMPP_SERVER" ]; then
    printf '{"component":"xmpp","status":"healthy","timestamp":"%s","metrics":{"enabled":false},"issues":["xmpp check disabled (HEALTH_XMPP_SERVER empty)"]}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    exit 0
fi

# Open a TCP connection to the XMPP server using bash's /dev/tcp builtin.
#
# This deliberately does NOT use nc/ncat/netcat: on hosts without netcat the
# probe exited 127, which `2>/dev/null` made indistinguishable from an
# unreachable server, so a healthy bridge was reported critical. A builtin
# probe has no external dependency to be missing. Host and port are passed as
# positional parameters so the child shell never re-parses them as code.
tcp_probe() {
    local timeout_s="$1"
    shift
    if command -v timeout >/dev/null 2>&1; then
        timeout "$timeout_s" bash -c 'exec 3<>/dev/tcp/"$1"/"$2"' _ "$@"
    else
        bash -c 'exec 3<>/dev/tcp/"$1"/"$2"' _ "$@"
    fi
}

# Turn a failed probe into an operator-readable reason. Nothing is swallowed:
# an unexplained "critical" is the failure mode this replaces.
describe_probe_failure() {
    local rc="$1"
    local detail="$2"

    if [ "$rc" -eq 124 ]; then
        printf 'no response within %ss (timeout)\n' "$CONNECT_TIMEOUT"
        return 0
    fi

    case "$detail" in
        *"Connection refused"*)
            printf 'connection refused\n' ;;
        *"Name or service not known"* | *"Temporary failure in name resolution"* | *"No address associated"*)
            printf 'hostname could not be resolved\n' ;;
        *"Network is unreachable"*)
            printf 'network is unreachable\n' ;;
        *"Connection timed out"*)
            printf 'connection timed out\n' ;;
        *"Permission denied"*)
            printf 'connection denied by local policy\n' ;;
        "")
            printf 'no response from %s:%s\n' "$XMPP_SERVER" "$XMPP_PORT" ;;
        *)
            # Last non-empty line of the probe's own diagnostics.
            printf '%s\n' "$(printf '%s\n' "$detail" | grep -v '^[[:space:]]*$' | tail -1)" ;;
    esac
}

# Check XMPP connectivity.
#
# Only echoes the verdict; the reason is appended to `issues` by the caller.
# Mutating `issues` here would run inside the caller's command substitution
# subshell and be discarded, which is how a critical verdict used to ship with
# an empty issues array.
check_connection() {
    local rc=0
    local detail=""
    detail=$(tcp_probe "$CONNECT_TIMEOUT" "$XMPP_SERVER" "$XMPP_PORT" 2>&1) || rc=$?

    if [ "$rc" -eq 0 ]; then
        echo "true"
    else
        echo "false"
        printf '%s\n' "$(describe_probe_failure "$rc" "$detail")" >&2
    fi
}

# Measure message latency (simplified - would use real XMPP client in production)
measure_latency() {
    local latency=0

    if [ "$connected" = "true" ]; then
        # Placeholder - would send test message and measure roundtrip
        # For now, simulate with a ping-like test
        local start
        start=$(date +%s%N)
        tcp_probe "$LATENCY_PROBE_TIMEOUT" "$XMPP_SERVER" "$XMPP_PORT" >/dev/null 2>&1 || true
        local end
        end=$(date +%s%N)
        latency=$(( (end - start) / 1000000 ))
    fi

    echo $latency
}

# Check error rate (would query from logs/database in production)
check_errors() {
    local errors=0

    # Placeholder - would query recent errors from logs
    # For now, check if there are any recent error files
    if [ -d "${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}/workspace/logs" ]; then
        errors=$(find "${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}/workspace/logs" -name "*xmpp*error*" -mmin -15 -type f 2>/dev/null | wc -l)
    fi

    echo $errors
}

# Count active XMPP sessions
count_sessions() {
    local sessions=0

    # Placeholder - would query active sessions from bridge
    # For now, count recent activity files
    if [ -d "${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}/agents" ]; then
        sessions=$(find "${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}/agents" -name "*.jsonl" -mmin -5 -type f 2>/dev/null | wc -l)
    fi

    echo $sessions
}

# Run checks
# check_connection echoes the verdict on stdout and the reason on stderr; both
# are captured here in the parent shell so the reason survives into `issues`
# (appending to `issues` inside the command substitution would discard it).
connect_out="$(check_connection 2>&1)"
connected="$(printf '%s\n' "$connect_out" | head -n 1)"
if [ "$connected" != "true" ]; then
    connect_reason="$(printf '%s\n' "$connect_out" | tail -n +2 \
        | tr '\n' ' ' | sed 's/[[:space:]]\+/ /g; s/^ //; s/ $//')"
    issues+=("XMPP server $XMPP_SERVER:$XMPP_PORT unreachable: ${connect_reason:-no response}")
fi
latency_ms=$(measure_latency)
error_count=$(check_errors)
active_sessions=$(count_sessions)

# Add latency issues
if [ $latency_ms -gt $LATENCY_CRITICAL_MS ]; then
    issues+=("XMPP latency critical: ${latency_ms}ms")
elif [ $latency_ms -gt $LATENCY_DEGRADED_MS ]; then
    issues+=("XMPP latency elevated: ${latency_ms}ms")
fi

# Add error issues
if [ $error_count -gt $ERROR_CRITICAL ]; then
    issues+=("XMPP error count critical: ${error_count}")
elif [ $error_count -gt $ERROR_DEGRADED ]; then
    issues+=("XMPP error count elevated: ${error_count}")
fi

# Determine status
status="healthy"
exit_code=0

if [ "$connected" = "false" ] || [ $latency_ms -gt $LATENCY_CRITICAL_MS ] || [ $error_count -gt $ERROR_CRITICAL ]; then
    status="critical"
    exit_code=2
elif [ $latency_ms -gt $LATENCY_DEGRADED_MS ] || [ $error_count -gt $ERROR_DEGRADED ]; then
    status="degraded"
    exit_code=1
fi

# Build issues JSON
issues_json="[]"
if [ ${#issues[@]} -gt 0 ]; then
    issues_json=$(printf '%s\n' "${issues[@]}" | jq -R . | jq -s .)
fi

# Output JSON
cat <<EOF
{
    "component": "xmpp",
    "status": "$status",
    "timestamp": "$(date -u +"%Y-%m-%dT%H:%M:%SZ")",
    "metrics": {
        "connected": $connected,
        "latency_ms": $latency_ms,
        "error_count": $error_count,
        "active_sessions": $active_sessions
    },
    "issues": $issues_json
}
EOF

exit $exit_code
