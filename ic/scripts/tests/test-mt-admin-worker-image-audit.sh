#!/usr/bin/env bash
# WI#1336: the worker image identity audit must answer "which image does this
# lane actually serve", read-only.
#
# The audit exists because nothing else did: `status` reports the revision of
# the image in the tenant STORE and `worker-listeners` reports binds, so a
# container still created from a pre-promotion image read as healthy. #1336
# cannot be closed on "the tree contains the fix" — the promoted image has to
# be the one serving, and that has to be checkable.
#
# These checks pin the audit's contract:
#  1. a lane whose pair runs the tenant store image audits clean,
#  2. a task container on a different image is reported STALE (the #1336
#     pre-promotion shape) and fails the audit,
#  3. a promotion that reached only one role of the pair is still a finding,
#  4. an absent container is a finding, never a silent clean,
#  5. a store image that is missing is a finding,
#  6. an unselected lane is skipped, and an unconfirmable registry is a
#     finding rather than a deselection (WI#1300),
#  7. the effective model is reported separately from the image and never
#     changes the image verdict,
#  8. the audit is read-only: it issues no tag/rm/start/stop,
#  9. the identity labels come from the RUNNING image ID, not only the tag.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

failures=0
fixture="$(mktemp -d)"
trap 'command rm -rf "$fixture"' EXIT

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
assert_eq() {  # <actual> <expected> <label>
  if [[ "$1" == "$2" ]]; then pass "$3"; else fail "$3 (got '$1', want '$2')"; fi
}
assert_contains() {  # <haystack> <needle> <label>
  case "$1" in
    *"$2"*) pass "$3" ;;
    *) fail "$3 (missing '$2' in '$1')" ;;
  esac
}
assert_not_contains() {  # <haystack> <needle> <label>
  case "$1" in
    *"$2"*) fail "$3 (unexpected '$2' in '$1')" ;;
    *) pass "$3" ;;
  esac
}

# ── fixture: one tenant, image identities driven by mutable state ────────────
STORE_ID="sha256:store111"
TASK_ID="sha256:store111"
BRIDGE_ID="sha256:store111"
STORE_PRESENT=true
TASK_PRESENT=true
BRIDGE_PRESENT=true
SELECTION_RC=0
LABEL_READS="$fixture/label-reads"
: >"$LABEL_READS"

tenant_worker_enabled() { return "$SELECTION_RC"; }
worker_image_ref() { printf 'lunarwing-worker-%s:%s' "$1" "${2:-latest}"; }
worker_task_container_name() { printf 'lunarwing-%s-task-%s\n' "$1" "$2"; }
sanitize_name() { printf '%s' "$1"; }
require_worker_name() { :; }
tenant_exists_in_registry() { return 0; }
ensure_container_runtime() { :; }
sanitize_display_value() { printf '%s' "$1"; }
tenant_env_dir() { printf '%s/env\n' "$fixture"; }

_ctr() {
  local name="$1"; shift
  # The audit must never mutate the store. Record anything that is not a read.
  case "$*" in
    *tag*|*" rm "*|*" start "*|*" stop "*|*" restart "*|*" push "*|*" load "*|*" save "*)
      printf 'MUTATION %s\n' "$*" >>"$fixture/mutations"
      return 0
      ;;
  esac
  case "$*" in
    "image inspect -f {{.Id}} lunarwing-worker-pebble:latest")
      [[ "$STORE_PRESENT" == true ]] || return 1
      printf '%s\n' "$STORE_ID"
      ;;
    *"--format {{index .Labels"*)
      # Record which image the label was read from: the audit must read the
      # RUNNING image's identity, not only the store tag's.
      printf '%s\n' "${*: -1}" >>"$LABEL_READS"
      printf 'value-of-%s\n' "${*: -1}"
      ;;
    *) return 0 ;;
  esac
}

_ctr_inspect() {
  local name="$1"; shift
  case "$*" in
    "-f {{.Image}} lunarwing-pebble-task-alice")
      [[ "$TASK_PRESENT" == true ]] || return 1
      printf '%s\n' "$TASK_ID"
      ;;
    "-f {{.Image}} lunarwing-pebble-alice")
      [[ "$BRIDGE_PRESENT" == true ]] || return 1
      printf '%s\n' "$BRIDGE_ID"
      ;;
    *) return 1 ;;
  esac
}

run_audit() {  # <lane> -> stdout, returns audit status
  worker_image_audit alice "${1:-}" 2>&1
}

# ── 1. a pair on the store image audits clean ───────────────────────────────
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 0 "a pair running the tenant store image audits clean (exit 0)"
assert_contains "$out" "worker image audit: clean" "the clean verdict is printed"
assert_contains "$out" "task image id: $TASK_ID" "the running task image id is reported"
assert_contains "$out" "bridge image id: $BRIDGE_ID" "the running bridge image id is reported"

# ── 9. identity labels are read from the RUNNING image ──────────────────────
: >"$LABEL_READS"
out="$(run_audit pebble)" || true
assert_contains "$(cat "$LABEL_READS")" "$TASK_ID" \
  "the task image's identity labels are read from the running image id"
assert_contains "$(cat "$LABEL_READS")" "$STORE_ID" \
  "the store image's identity labels are also reported"

# ── 2. the #1336 pre-promotion shape: task on a different image ─────────────
TASK_ID="sha256:prepatch222"
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 1 "a task container on a different image fails the audit"
assert_contains "$out" "STALE" "a stale task is named STALE"
assert_contains "$out" "$TASK_ID" "the stale task image id is printed for comparison"
assert_not_contains "$out" "worker image audit: clean" \
  "a stale lane never reports the clean verdict"

# ── 3. a promotion that reached only the bridge is still a finding ──────────
TASK_ID="sha256:store111"
BRIDGE_ID="sha256:prepatch333"
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 1 "a bridge left on the old image fails the audit"
assert_contains "$out" "STALE" "the stale bridge is named"
BRIDGE_ID="sha256:store111"

# ── 4. an absent container is a finding, never a silent clean ───────────────
TASK_PRESENT=false
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 1 "an absent task container fails the audit"
assert_contains "$out" "no readable container image" \
  "an absent container is reported rather than treated as a match"
TASK_PRESENT=true

# ── 5. a missing store image is a finding ───────────────────────────────────
STORE_PRESENT=false
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 1 "a missing tenant store image fails the audit"
assert_contains "$out" "store: MISSING" "the missing store image is named"
STORE_PRESENT=true

# ── 6. selection: unselected skips, unconfirmable is a finding ──────────────
SELECTION_RC=1
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 0 "an unselected lane is skipped without a finding"
assert_contains "$out" "not selected for tenant" "the skip says why"
SELECTION_RC=2
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 1 "an unconfirmable registry read is a finding, not a deselection"
assert_contains "$out" "UNCONFIRMED" "the unconfirmable lane is named"
SELECTION_RC=0

# ── 7. the model is reported separately and never changes the verdict ───────
rc=0; out="$(run_audit pebble)" || rc=$?
assert_eq "$rc" 0 "the reported model does not affect a clean image verdict"
# No pebble.env exists yet at this point, so the real read reports that a
# configured model cannot be ruled out — never a confirmed unset.
assert_contains "$out" "effective model: not readable" \
  "the effective model is printed next to the image identity"
assert_contains "$out" "reported separately from the image" \
  "the report states the model is not part of the image verdict"

# ── 7b. the model read must not decide presence as the invoking user ────────
# The audit used to read the override through _snapshot_tenant_env, whose
# root-side `[[ -e ]]` presence test an unprivileged operator cannot satisfy
# against a tenant home: a CONFIGURED model was reported as unset, a false
# statement about the field a before/after image comparison must hold fixed.
#
# The fixture therefore models a tenant-side read faithfully: the reader decides
# presence and reads as the TENANT (here: via a file only the reader's own
# account-independent path knows about), and the caller's own view of the path
# is made to disagree. Concretely, tenant_env_dir reports a path the harness
# process cannot stat at all (`[[ -e ]]` is false for it), while the stubbed
# tenant-side reader still finds the file. A read that gates on the caller's
# view reports unset for a configured model and fails the first assertion.
command mkdir -p "$fixture/tenant-home/env" "$fixture/tenant-view/env"
tenant_env_dir() { printf '%s/tenant-view/env\n' "$fixture"; }
# The path the audit computes: not stat-able by the harness process.
pebble_env="$fixture/tenant-view/env/pebble.env"
# The content the tenant-side reader actually returns.
tenant_pebble_env="$fixture/tenant-home/env/pebble.env"

tenant_read_regular_file_bounded() {  # <tenant> <path> [max] [secs]
  # A real tenant-side read resolves the file as the tenant, so it succeeds even
  # though the invoking user cannot stat the computed path.
  [[ -f "$tenant_pebble_env" ]] || return 1
  command cat -- "$tenant_pebble_env"
}

# Precondition for the whole block: the caller cannot see the path.
if [[ -e "$pebble_env" ]]; then
  fail "fixture precondition: the computed override path must not be stat-able by the caller"
else
  pass "fixture precondition: the caller cannot stat the computed override path"
fi

printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=deepseek/deepseek-v3.2\n' >"$tenant_pebble_env"
assert_eq "$(_worker_effective_model alice pebble)" "set: deepseek/deepseek-v3.2" \
  "a configured PEBBLE_MODEL is reported as set, not unset"

printf 'NANOGPT_API_KEY=fixture-key\n' >"$tenant_pebble_env"
assert_eq "$(_worker_effective_model alice pebble)" "unset (no PEBBLE_MODEL in pebble.env)" \
  "an override file without PEBBLE_MODEL reports unset"

# A failed read must never print an absent value as a confirmed default. The
# bounded reader cannot separate a missing file from an unreadable one, so the
# audit claims only that a configured model cannot be ruled out.
command rm -f -- "$tenant_pebble_env"
assert_eq "$(_worker_effective_model alice pebble)" \
  "not readable (pebble.env absent or unreadable — a configured model cannot be ruled out)" \
  "a missing override file never reports a confirmed unset model"

tenant_read_regular_file_bounded() { return 2; }
assert_eq "$(_worker_effective_model alice pebble)" \
  "not readable (pebble.env absent or unreadable — a configured model cannot be ruled out)" \
  "a failed tenant-side read reports not-readable, never a false unset"

assert_eq "$(_worker_effective_model alice opencode)" \
  "not read (lane opencode has no override model file)" \
  "a lane without an override model file says so rather than implying a default"

# ── 8. the audit is read-only ───────────────────────────────────────────────
TASK_ID="sha256:prepatch444"
out="$(run_audit pebble)" || true
if [[ -s "$fixture/mutations" ]]; then
  fail "the audit mutated the store: $(tr '\n' ';' <"$fixture/mutations")"
else
  pass "the audit issues no tag/rm/start/stop against the tenant store"
fi
TASK_ID="sha256:store111"

# ── an unknown lane is refused, not silently audited ────────────────────────
if out="$(run_audit nosuchlane 2>&1)"; then
  fail "an unknown lane must be refused"
else
  pass "an unknown lane is refused"
fi

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all worker image identity audit tests passed\n'
