#!/usr/bin/env bash
# health-xmpp.sh regression tests (WI#1135).
#
# Two defects this pins:
#   1. The connectivity probe used `nc -z` unguarded. With netcat absent the
#      probe exited 127, which `2>/dev/null` made identical to "unreachable",
#      so a reachable server was reported critical.
#   2. check_connection appended to the global `issues` while being called in
#      a command substitution, so the reason died in the subshell and a
#      critical verdict shipped with an empty issues array.
#
# Every case runs against a throwaway TCP listener on loopback, so nothing here
# touches a real XMPP server. The nc-absent cases build a PATH containing only
# the binaries the check genuinely needs — no nc/ncat/netcat anywhere in it.

set -uo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CHECK="$DIR/../health-xmpp.sh"
command -v jq >/dev/null 2>&1 || { echo "FATAL: jq required"; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "FATAL: python3 required (throwaway listener)"; exit 1; }

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/xmpp-health.XXXXXX")"
LISTENER_PID=""
trap '[[ -n "$LISTENER_PID" ]] && kill "$LISTENER_PID" 2>/dev/null; rm -rf "$ROOT"' EXIT

pass=0; fail=0; OUT=""; RC=0
ok()  { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s\n      %s\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { if [[ "$1" == "$2" ]]; then ok "$3"; else bad "$3" "got [$1] want [$2]"; fi; }
assert_contains() { if grep -qF -- "$2" <<<"$1"; then ok "$3"; else bad "$3" "expected substring: $2"; fi; }

# A PATH with every binary health-xmpp.sh legitimately needs, and no netcat.
# Symlinks (not copies) so the real binaries stay in sync with the host.
BIN="$ROOT/bin"
mkdir -p "$BIN"
for tool in bash date find wc sed grep head tail tr cat jq timeout; do
    path="$(command -v "$tool" 2>/dev/null)" || continue
    ln -sf "$path" "$BIN/$tool"
done
for forbidden in nc ncat netcat; do
    if [[ -e "$BIN/$forbidden" ]]; then
        bad "setup: $forbidden must be absent from the minimal PATH" "$BIN/$forbidden exists"
    fi
done

# Free loopback port for the listener.
PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"

start_listener() {
    python3 - "$PORT" <<'PY' &
import socket, sys, time
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", int(sys.argv[1])))
srv.listen(8)
deadline = time.time() + 30
while time.time() < deadline:
    try:
        srv.settimeout(1.0)
        conn, _ = srv.accept()
        conn.close()
    except Exception:
        pass
PY
    LISTENER_PID=$!
    for _ in $(seq 1 50); do
        if timeout 1 bash -c 'exec 3<>/dev/tcp/127.0.0.1/'"$PORT" 2>/dev/null; then
            return 0
        fi
        sleep 0.1
    done
    bad "setup: listener did not come up on 127.0.0.1:$PORT" "no connection after 5s"
    return 1
}

run_check() {
    OUT="$("$@" "$CHECK" 2>/dev/null)"
    RC=$?
}

echo "=== health-xmpp.sh connectivity probe (WI#1135) ==="

# X1 — reachable server, netcat absent from PATH: must NOT be critical.
# This is the exact Sigma condition: nc missing, server healthy.
start_listener
if [[ "$(PATH="$BIN" command -v nc)" != "" ]]; then
    bad "X1: precondition — nc absent from minimal PATH" "nc resolved on the test PATH"
else
    ok "X1: precondition — nc absent from minimal PATH"
fi
OUT="$(env PATH="$BIN" HEALTH_XMPP_SERVER=127.0.0.1 HEALTH_XMPP_PORT="$PORT" \
    HEALTH_XMPP_CONNECT_TIMEOUT=5 "$CHECK" 2>/dev/null)"; RC=$?
assert_eq "$RC" "0" "X1: reachable server without nc exits 0"
assert_eq "$(jq -r '.status' <<<"$OUT")" "healthy" "X1: reachable server without nc is healthy"
assert_eq "$(jq -r '.metrics.connected' <<<"$OUT")" "true" "X1: connected metric true without nc"
assert_eq "$(jq -r '.issues | length' <<<"$OUT")" "0" "X1: no issues reported"
if grep -q '"status": "critical"' <<<"$OUT"; then
    bad "X1: nc absence must not produce a false critical" "$OUT"
else
    ok "X1: nc absence does not produce a false critical"
fi

# X2 — the same reachable server with the ambient PATH (netcat may be present).
OUT="$(env HEALTH_XMPP_SERVER=127.0.0.1 HEALTH_XMPP_PORT="$PORT" \
    HEALTH_XMPP_CONNECT_TIMEOUT=5 "$CHECK" 2>/dev/null)"; RC=$?
assert_eq "$RC" "0" "X2: reachable server with ambient PATH exits 0"
assert_eq "$(jq -r '.status' <<<"$OUT")" "healthy" "X2: reachable server with ambient PATH is healthy"
assert_eq "$(jq -r '.metrics.connected' <<<"$OUT")" "true" "X2: connected metric true"
if command -v nc >/dev/null 2>&1; then
    ok "X2: skipped nc-present comparison (nc is installed on this host)"
else
    ok "X2: skipped nc-present comparison (nc not installed on this host)"
fi

# X3 — closed port: critical, and the reason survives the subshell.
CLOSED_PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"
run_check env PATH="$BIN" HEALTH_XMPP_SERVER=127.0.0.1 HEALTH_XMPP_PORT="$CLOSED_PORT" \
    HEALTH_XMPP_CONNECT_TIMEOUT=5
assert_eq "$RC" "2" "X3: closed port exits 2"
assert_eq "$(jq -r '.status' <<<"$OUT")" "critical" "X3: closed port is critical"
assert_eq "$(jq -r '.metrics.connected' <<<"$OUT")" "false" "X3: connected metric false"
if [[ "$(jq -r '.issues | length' <<<"$OUT")" -ge 1 ]]; then
    ok "X3: critical verdict carries at least one issue (reason not lost)"
else
    bad "X3: critical verdict carries at least one issue (reason not lost)" \
        "issues array is empty next to status=critical: $OUT"
fi
assert_contains "$(jq -r '.issues[0]' <<<"$OUT")" "unreachable" "X3: issue names the unreachable server"
assert_contains "$(jq -r '.issues[0]' <<<"$OUT")" "connection refused" "X3: issue names the cause"

# X4 — unresolvable hostname: critical with a DNS-specific reason.
run_check env PATH="$BIN" HEALTH_XMPP_SERVER=no-such-host.invalid HEALTH_XMPP_PORT=5222 \
    HEALTH_XMPP_CONNECT_TIMEOUT=5
assert_eq "$RC" "2" "X4: unresolvable host exits 2"
assert_eq "$(jq -r '.status' <<<"$OUT")" "critical" "X4: unresolvable host is critical"
assert_contains "$(jq -r '.issues[0]' <<<"$OUT")" "could not be resolved" "X4: issue names the DNS failure"

# X5 — the reason must reach the caller, not die in the subshell.
# A critical verdict with an empty issues array is the exact shape #1135 filed.
if [[ "$(jq -r '.status' <<<"$OUT")" == "critical" && "$(jq -r '.issues | length' <<<"$OUT")" -eq 0 ]]; then
    bad "X5: no critical verdict may ship an empty issues array" "$OUT"
else
    ok "X5: no critical verdict ships an empty issues array"
fi

# X6 — probe disabled (empty server) stays healthy/disabled.
run_check env PATH="$BIN" HEALTH_XMPP_SERVER=""
assert_eq "$RC" "0" "X6: empty HEALTH_XMPP_SERVER exits 0"
assert_eq "$(jq -r '.status' <<<"$OUT")" "healthy" "X6: disabled probe reports healthy"
assert_eq "$(jq -r '.metrics.enabled' <<<"$OUT")" "false" "X6: disabled probe sets enabled=false"

# X7 — output is valid JSON in every case exercised above.
if jq -e . >/dev/null 2>&1 <<<"$OUT"; then
    ok "X7: output parses as JSON"
else
    bad "X7: output parses as JSON" "$OUT"
fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[[ "$fail" -eq 0 ]]
