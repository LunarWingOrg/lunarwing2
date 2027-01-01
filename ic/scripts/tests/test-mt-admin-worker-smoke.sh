#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
set -euo pipefail

# Harness for WI#1339: `worker-smoke <tenant> opencode2` must report each role
# separately and preserve the combined exit status.
#
# The suite runs in the bridge and the task container, which have separate home
# filesystems, so one role's result is never evidence about the other:
#  - every role runs, even after an earlier one fails;
#  - each role gets its own PASS/FAIL line and the role label is passed through;
#  - a task pass must not override a bridge failure (and vice versa);
#  - a container that is not running fails the run rather than being skipped;
#  - the combined status is nonzero whenever any role failed.
#
# _ctr/_ctr_inspect are stubbed; no registry, runtime or container is touched.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
cleanup() { rm -rf "$fixture"; }
trap cleanup EXIT

failures=0
pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

# Stub AFTER sourcing: no real registry, runtime, or container is touched.
sanitize_name() { printf '%s' "$1"; }
tenant_exists_in_registry() { return 0; }
ensure_container_runtime() { return 0; }
require_worker_name() { return 0; }

# Role exit codes the fake suite returns; empty means "container not running".
declare -A ROLE_RC=([bridge]=0 [task]=0)
declare -A ROLE_PRESENT=([bridge]=true [task]=true)
# Whether the suite in the container advertises --role (an older image does
# not, and must still run rather than die on an unknown flag).
SUITE_HAS_ROLE=true
EXEC_LOG="$fixture/exec.log"

_ctr_inspect() {  # <tenant> <container>
  local role="bridge"
  [[ "$2" != *-task-* ]] || role="task"
  [[ "${ROLE_PRESENT[$role]}" == "true" ]]
}

_ctr() {  # <tenant> <subcommand> <container> <argv...>
  local subcommand="$2" container="$3"
  shift 3
  if [[ "$subcommand" != "exec" ]]; then
    return 0
  fi
  local role="bridge"
  [[ "$container" != *-task-* ]] || role="task"
  if [[ "$*" == *"--help"* ]]; then
    [[ "$SUITE_HAS_ROLE" != "true" ]] || printf 'usage: runtime_smoke.py [--role ROLE]\n'
    return 0
  fi
  printf '%s %s\n' "$container" "$*" >> "$EXEC_LOG"
  local rc="${ROLE_RC[$role]}"
  printf 'runtime-smoke[%s]: fake suite output\n' "$role"
  return "$rc"
}

run_smoke() {  # <tenant>
  worker_runtime_smoke "$1" opencode2 >"$fixture/out" 2>"$fixture/err"
  printf '%s' "$?"
}

reset_fixture() {
  : > "$EXEC_LOG"
  : > "$fixture/out"
  : > "$fixture/err"
}

# ── 1. Both roles clean: exit 0, both roles run and are labelled ────────────
reset_fixture
ROLE_RC=([bridge]=0 [task]=0)
ROLE_PRESENT=([bridge]=true [task]=true)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" == 0 ]]; then
  pass "both roles clean exits 0"
else
  fail "both roles clean exits 0 (got $rc)"
fi
if grep -q 'worker-smoke\[bridge\]: PASS' "$fixture/out" \
    && grep -q 'worker-smoke\[task\]: PASS' "$fixture/out"; then
  pass "each role gets its own PASS line"
else
  fail "each role gets its own PASS line"
fi
if [[ "$(grep -c 'runtime_smoke.py' "$EXEC_LOG")" == 2 ]] \
    && grep -q -- '--role bridge' "$EXEC_LOG" \
    && grep -q -- '--role task' "$EXEC_LOG"; then
  pass "both roles run and each passes its own --role label"
else
  fail "both roles run and each passes its own --role label"
fi

# ── 1b. An older image without --role still runs, still per-role ────────────
reset_fixture
SUITE_HAS_ROLE=false
ROLE_RC=([bridge]=1 [task]=0)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" != 0 ]] && ! grep -q -- '--role' "$EXEC_LOG" \
    && [[ "$(grep -c 'runtime_smoke.py' "$EXEC_LOG")" == 2 ]]; then
  pass "a suite without --role still runs both roles and keeps a nonzero status"
else
  fail "a suite without --role still runs both roles and keeps a nonzero status (got $rc)"
fi
SUITE_HAS_ROLE=true

# ── 2. Task pass must never override a bridge failure ───────────────────────
reset_fixture
ROLE_RC=([bridge]=1 [task]=0)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" != 0 ]]; then
  pass "task pass does not override a bridge failure (exit $rc)"
else
  fail "task pass does not override a bridge failure (got exit 0)"
fi
if grep -q 'worker-smoke\[bridge\]: FAIL' "$fixture/err" \
    && grep -q 'worker-smoke\[task\]: PASS' "$fixture/out"; then
  pass "bridge failure and task pass are reported separately"
else
  fail "bridge failure and task pass are reported separately"
fi
if grep -q 'FAILED roles: bridge:exit-1' "$fixture/err" \
    && ! grep -q 'task:exit-0' "$fixture/err"; then
  pass "only the failed role is named in the combined failure line"
else
  fail "only the failed role is named in the combined failure line"
fi
if [[ "$(grep -c 'runtime_smoke.py' "$EXEC_LOG")" == 2 ]]; then
  pass "the task role still runs after the bridge fails"
else
  fail "the task role still runs after the bridge fails"
fi

# ── 3. Bridge pass must not override a task failure either ──────────────────
reset_fixture
ROLE_RC=([bridge]=0 [task]=1)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" != 0 ]] && grep -q 'FAILED roles: task:exit-1' "$fixture/err"; then
  pass "bridge pass does not override a task failure"
else
  fail "bridge pass does not override a task failure (got $rc)"
fi

# ── 4. A role whose container is not running fails the run ──────────────────
reset_fixture
ROLE_RC=([bridge]=0 [task]=0)
ROLE_PRESENT=([bridge]=true [task]=false)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" != 0 ]] && grep -q 'task:not-running' "$fixture/err"; then
  pass "a stopped role container fails the run instead of being skipped"
else
  fail "a stopped role container fails the run instead of being skipped (got $rc)"
fi
if [[ "$(grep -c 'runtime_smoke.py' "$EXEC_LOG")" == 1 ]]; then
  pass "the running role is still exercised when the other is absent"
else
  fail "the running role is still exercised when the other is absent"
fi

# ── 5. An inconclusive (permission-denied) role keeps a nonzero status ──────
reset_fixture
ROLE_RC=([bridge]=1 [task]=0)
ROLE_PRESENT=([bridge]=true [task]=true)
rc="$(run_smoke fleetfoot)"
if [[ "$rc" != 0 ]]; then
  pass "an inconclusive bridge identity check keeps exit status nonzero"
else
  fail "an inconclusive bridge identity check keeps exit status nonzero (got 0)"
fi

# ── 6. The task container name is the task role's, not the bridge's ─────────
reset_fixture
ROLE_RC=([bridge]=0 [task]=0)
ROLE_PRESENT=([bridge]=true [task]=true)
run_smoke fleetfoot >/dev/null
if grep -q '^lunarwing-opencode2-fleetfoot ' "$EXEC_LOG" \
    && grep -q '^lunarwing-opencode2-task-fleetfoot ' "$EXEC_LOG"; then
  pass "each role runs in its own container"
else
  fail "each role runs in its own container"
fi

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
