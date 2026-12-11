#!/usr/bin/env bash
# Tests for the WI#1133 notification-configuration contract.
#
# Covers the three components that used to collapse "operator opted out",
# "operator forgot to export the token" and "export failed to interpolate"
# into one silently blank GOTIFY_TOKEN:
#
#   A: health-notifications.sh — the three states stay distinct
#   B: send-notification.sh    — a blank token with no opt-out is a FAILURE
#                                (exit 1), an explicit opt-out is a clean skip
#   C: self-heal               — a degraded notifications component never becomes
#                                an escalation target, and the daily ERROR fires
#                                once per interval
#   D: mt-admin writer         — blank token writes GOTIFY_ENABLED=false and
#                                warns; the preserve branch heals a blank in
#                                place and never overwrites an operator value
set -uo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=tests/lib.sh
source "$DIR/lib.sh"
HC="$DIR/../health-notifications.sh"
NOTIFY="$DIR/../send-notification.sh"
SH="$DIR/../lunarwing-self-heal.sh"
MT_ADMIN_LIB="$DIR/../../ic/scripts/mt-admin-lib/12-health-pipeline.sh"

[[ -r "$HC" ]]     || { echo "FATAL: health-notifications.sh not found at $HC"; exit 1; }
[[ -r "$NOTIFY" ]] || { echo "FATAL: send-notification.sh not found at $NOTIFY"; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "FATAL: jq required"; exit 1; }

# ── A: health-notifications.sh ──────────────────────────────────────────────

echo "=== Section A: notifications component states ==="

# A1 — the defect: token blank, no opt-out -> degraded, and it names the fix.
a1="$(env -u GOTIFY_ENABLED GOTIFY_TOKEN='' GOTIFY_URL='https://gotify.example' "$HC")"
assert_eq "$(jq -r '.status' <<<"$a1")" "degraded" "A1: blank token with no opt-out is degraded"
assert_eq "$(jq -r '.metrics.token_configured' <<<"$a1")" "false" "A1: token_configured is false"
assert_contains "$(jq -r '.issues | join(" ")' <<<"$a1")" "no self-heal escalation page can be delivered" \
    "A1: the issue names the consequence"
assert_contains "$(jq -r '.issues | join(" ")' <<<"$a1")" "LUNARWING_MT_GOTIFY_TOKEN" \
    "A1: the issue names the remedy"

# A2 — the deliberate choice: GOTIFY_ENABLED=false -> healthy, never degraded.
a2="$(env GOTIFY_ENABLED=false GOTIFY_TOKEN='' "$HC")"
assert_eq "$(jq -r '.status' <<<"$a2")" "healthy" "A2: explicit opt-out is healthy, not degraded"
assert_eq "$(jq -r '.metrics.enabled' <<<"$a2")" "false" "A2: enabled=false is surfaced"

# A3 — fully configured -> healthy.
a3="$(env GOTIFY_TOKEN='app-token' GOTIFY_URL='https://gotify.example' "$HC")"
assert_eq "$(jq -r '.status' <<<"$a3")" "healthy" "A3: configured host is healthy"
assert_eq "$(jq -r '.metrics.token_configured' <<<"$a3")" "true" "A3: token_configured is true"

# A4 — a token with no URL degrades: the notifier's localhost fallback is
# almost certainly the wrong server.
a4="$(env GOTIFY_TOKEN='app-token' GOTIFY_URL='' "$HC")"
assert_eq "$(jq -r '.status' <<<"$a4")" "degraded" "A4: token without a URL is degraded"

# A5 — the token must never leak into the report.
assert_absent "$a1$a3" "app-token" "A5: the token never appears in the component JSON"

# A6 — exit codes follow the status.
env -u GOTIFY_ENABLED GOTIFY_TOKEN='' GOTIFY_URL='https://g' "$HC" >/dev/null; a6bad=$?
env GOTIFY_TOKEN='t' GOTIFY_URL='https://g' "$HC" >/dev/null; a6ok=$?
assert_eq "$a6bad" "1" "A6: degraded exits 1"
assert_eq "$a6ok" "0" "A6: healthy exits 0"

# ── B: send-notification.sh ─────────────────────────────────────────────────

echo "=== Section B: notifier exit contract ==="

# B1 — a blank token with no opt-out must FAIL, so callers stop treating an
# undelivered page as a delivery.
b1out="$(env -u GOTIFY_ENABLED GOTIFY_TOKEN='' "$NOTIFY" critical /dev/null 2>&1)"; b1rc=$?
assert_eq "$b1rc" "1" "B1: blank token without opt-out exits non-zero"
assert_contains "$b1out" "NOT delivered" "B1: the notifier says the page was not delivered"

# B2 — the deliberate opt-out still exits 0 so a host that wants no paging is
# not treated as broken.
b2out="$(env GOTIFY_ENABLED=false GOTIFY_TOKEN='' "$NOTIFY" critical /dev/null 2>&1)"; b2rc=$?
assert_eq "$b2rc" "0" "B2: explicit opt-out exits 0"
assert_contains "$b2out" "disabled by configuration" "B2: the notifier says paging is off by configuration"

# B3 — a configured token still reaches the sender (stubbed curl).
b3bin="$ROOT/stub-curl"; mkdir -p "$b3bin"
cat > "$b3bin/curl" <<'STUB'
#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do
    case "$1" in
        -d) printf '%s' "$2" > "${CURL_STUB_OUT:?CURL_STUB_OUT unset}"; shift 2 ;;
        *) shift ;;
    esac
done
printf '200'
STUB
chmod +x "$b3bin/curl"
b3out="$(env PATH="$b3bin:$PATH" CURL_STUB_OUT="$ROOT/b3-page.json" \
    GOTIFY_URL='http://stub.invalid' GOTIFY_TOKEN='stub-token' \
    "$NOTIFY" critical /dev/null 2>&1)"; b3rc=$?
assert_eq "$b3rc" "0" "B3: configured token still delivers"
assert_contains "$b3out" "Notification sent" "B3: delivery is reported"

# ── C: self-heal integration ────────────────────────────────────────────────

echo "=== Section C: self-heal never escalates the notification path ==="

c1="$ROOT/c1"; mkdir -p "$c1/self-heal"
cat > "$c1/report.json" <<'EOF'
{"timestamp":"2026-12-11T20:00:00Z","overall_status":"degraded","components":[
 {"component":"notifications","status":"degraded","metrics":{"enabled":true,"token_configured":false},"issues":["escalation notifications are unconfigured"]}
],"alerts":[]}
EOF
oC1="$(env LUNARWING_BASE_DIR="$c1" SELF_HEAL_STATE_DIR="$c1/self-heal" GOTIFY_TOKEN='' \
    LUNARWING_SERVICE_MANAGER=systemd SELF_HEAL_GRACE_CHECKS=1 SELF_HEAL_VERIFY_HEALTH=false \
    "$SH" --report "$c1/report.json" --backoff 0 2>&1)"
assert_contains "$oC1" "escalation notifications are unconfigured" \
    "C1: the report gap is surfaced in the self-heal journal"
assert_absent "$oC1" "ESCALATING: notifications" \
    "C1: the notification path never becomes an escalation target"
assert_absent "$oC1" "identified 1 target" \
    "C1: a degraded notifications component alone creates no remediation target"

# C2 — a blank token with no opt-out raises the loud, once-per-interval ERROR,
# not a per-tick WARNING that vanishes in a green period.
c2="$ROOT/c2"; mkdir -p "$c2/self-heal"
cat > "$c2/report.json" <<'EOF'
{"components":[{"component":"runtime","status":"degraded","metrics":{"instances":[{"tenant":"hermes","status":"degraded"}]}}]}
EOF
oC2="$(env LUNARWING_BASE_DIR="$c2" SELF_HEAL_STATE_DIR="$c2/self-heal" GOTIFY_TOKEN='' \
    LUNARWING_SERVICE_MANAGER=systemd SELF_HEAL_GRACE_CHECKS=1 SELF_HEAL_VERIFY_HEALTH=false \
    "$SH" --report "$c2/report.json" --backoff 0 2>&1)"
assert_contains "$oC2" "escalation tier is DEAD" "C2: a blank token raises the loud ERROR"
assert_contains "$oC2" "ESCALATE_PAGE_UNDELIVERABLE" "C2: the undeliverable page is recorded as an action"
assert_contains "$oC2" "will retry next tick" "C2: the escalation stays pending for the next tick"

# C3 — the second tick inside the interval drops back to a short WARNING.
oC3="$(env LUNARWING_BASE_DIR="$c2" SELF_HEAL_STATE_DIR="$c2/self-heal" GOTIFY_TOKEN='' \
    LUNARWING_SERVICE_MANAGER=systemd SELF_HEAL_GRACE_CHECKS=1 SELF_HEAL_VERIFY_HEALTH=false \
    "$SH" --report "$c2/report.json" --backoff 0 2>&1)"
assert_absent "$oC3" "escalation tier is DEAD" "C3: the loud ERROR does not repeat inside the interval"
assert_contains "$oC3" "already warned" "C3: the quiet repeat says it already warned"

# C4 — an explicit opt-out is a NOTICE, not an ERROR.
oC4="$(env LUNARWING_BASE_DIR="$c2" SELF_HEAL_STATE_DIR="$c2/self-heal" GOTIFY_TOKEN='' GOTIFY_ENABLED=false \
    LUNARWING_SERVICE_MANAGER=systemd SELF_HEAL_GRACE_CHECKS=1 SELF_HEAL_VERIFY_HEALTH=false \
    "$SH" --report "$c2/report.json" --backoff 0 2>&1)"
assert_absent "$oC4" "escalation tier is DEAD" "C4: an opt-out does not raise the dead-tier ERROR"
assert_contains "$oC4" "suppressed by configuration" "C4: an opt-out says the page was suppressed on purpose"

# ── D: mt-admin health.env writer ───────────────────────────────────────────

echo "=== Section D: mt-admin health.env writer ==="

if [[ -r "$MT_ADMIN_LIB" ]]; then
    # Extract only the two helpers under test; sourcing the whole module needs
    # the composition root's constants.
    d1="$ROOT/d1"; mkdir -p "$d1"
    {
        printf '%s\n' '#!/usr/bin/env bash' 'set -euo pipefail'
        printf '%s\n' 'say() { printf "%s\n" "$*"; }'
        sed -n '/^health_env_reconcile_line()/,/^}/p' "$MT_ADMIN_LIB"
        sed -n '/^health_env_fill_blank_line()/,/^}/p' "$MT_ADMIN_LIB"
    } > "$d1/helpers.sh"

    envf="$d1/health.env"
    printf 'GOTIFY_TOKEN=\nGOTIFY_URL=\nLUNARWING_SERVICE_MANAGER=systemd\n' > "$envf"
    chmod 600 "$envf"

    # D1 — a blank line is filled in place (the host does not need the file
    # deleted by hand).
    HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line GOTIFY_TOKEN "filled-token"; health_env_fill_blank_line GOTIFY_URL "https://gotify.example"' _ "$d1/helpers.sh" >/dev/null 2>&1
    assert_contains "$(cat "$envf")" "GOTIFY_TOKEN=filled-token" "D1: a blank token is filled in place"
    assert_contains "$(cat "$envf")" "GOTIFY_URL=https://gotify.example" "D1: a blank URL is filled in place"
    assert_contains "$(cat "$envf")" "LUNARWING_SERVICE_MANAGER=systemd" "D1: unrelated lines are preserved"

    # D2 — an operator-supplied token survives every later upgrade.
    HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line GOTIFY_TOKEN "upgrade-token"' _ "$d1/helpers.sh" >/dev/null 2>&1
    assert_contains "$(cat "$envf")" "GOTIFY_TOKEN=filled-token" "D2: an operator token is never overwritten"
    assert_absent "$(cat "$envf")" "upgrade-token" "D2: the upgrade value did not land"

    # D3 — the value never reaches the log, and a token containing a backslash
    # is written verbatim.
    oD3="$(HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line NEWKEY "tok\\with-backslash"' _ "$d1/helpers.sh" 2>&1)"
    assert_absent "$oD3" "tok" "D3: the fill helper never prints the value"
    assert_contains "$(cat "$envf")" 'NEWKEY=tok\with-backslash' "D3: a backslash in the token survives awk"

    # D4 — the sentinel follows the FILE, and mt-admin never manufactures an
    # opt-out. A blank token with nothing to fill it must stay enabled=true so
    # the readers keep reporting the defect; writing false here would record a
    # preference nobody expressed and re-mask the dead escalation tier.
    printf 'GOTIFY_TOKEN=\n' > "$envf"; chmod 600 "$envf"
    HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line GOTIFY_TOKEN ""; health_env_reconcile_line GOTIFY_ENABLED true' _ "$d1/helpers.sh" >/dev/null 2>&1
    assert_contains "$(cat "$envf")" "GOTIFY_ENABLED=true" \
        "D4: a blank token with nothing to fill leaves the defect visible (enabled=true)"
    assert_absent "$(cat "$envf")" "GOTIFY_ENABLED=false" \
        "D4: mt-admin never writes an opt-out on the operator's behalf"

    # D5 — a token that arrives later turns the sentinel true.
    printf 'GOTIFY_TOKEN=\nGOTIFY_ENABLED=false\n' > "$envf"; chmod 600 "$envf"
    HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line GOTIFY_TOKEN "arrived-token"; health_env_reconcile_line GOTIFY_ENABLED true' _ "$d1/helpers.sh" >/dev/null 2>&1
    assert_contains "$(cat "$envf")" "GOTIFY_TOKEN=arrived-token" "D5: a late token fills the blank"
    assert_contains "$(cat "$envf")" "GOTIFY_ENABLED=true" "D5: a late token re-enables the sentinel"

    # D6 — an operator-declared opt-out with no token to supply is left alone.
    printf 'GOTIFY_TOKEN=\nGOTIFY_ENABLED=false\n' > "$envf"; chmod 600 "$envf"
    HEALTH_ENV_FILE="$envf" bash -c 'source "$1"; health_env_fill_blank_line GOTIFY_TOKEN ""' _ "$d1/helpers.sh" >/dev/null 2>&1
    assert_contains "$(cat "$envf")" "GOTIFY_ENABLED=false" \
        "D6: an operator-declared opt-out survives a run that supplies no token"

    # D7 — the writer documents the sentinel so an operator editing the file by
    # hand knows what the blank means.
    assert_contains "$(cat "$MT_ADMIN_LIB")" "GOTIFY_ENABLED=" \
        "D7: the writer records an explicit GOTIFY_ENABLED sentinel"
    assert_contains "$(cat "$MT_ADMIN_LIB")" "self-heal escalations will not be delivered" \
        "D7: the writer warns about the consequence of a blank token"
    assert_absent "$(cat "$MT_ADMIN_LIB")" "health_gotify_enabled=false" \
        "D7: the writer never derives the sentinel from an absent token"
else
    ok "D: skipped (mt-admin health module not found at $MT_ADMIN_LIB)"
fi

finish
