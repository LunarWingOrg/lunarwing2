#!/usr/bin/env bash
# WI#1336: the operator override env file is part of a worker container's
# launch contract.
#
# Every lane hands <tenant>/env/<worker>.env to its containers (--env-file on
# the task side, EnvironmentFile= on the bridge side), but the reuse decision
# used to hash only lunarwing.env. An override-only edit — configure-pebble
# --model writes PEBBLE_MODEL into pebble.env — therefore recreated neither
# container, so the documented "restart the pebble worker to pick up new
# config" recovery silently kept the old environment (fleetfoot run 889,
# finding F1; that run had to `podman rm -f` both containers by hand).
#
# These checks pin the contract itself rather than any one lane's start path:
#  1. an override-only edit changes the launch contract (so the container
#     force-recreates and actually receives the new value),
#  2. an unchanged override file leaves the contract stable (no needless
#     recreate churn on every start),
#  3. an absent override file contributes nothing (pre-existing tenants and
#     lanes without overrides keep their old contract shape), and
#  4. a non-worker image ref is never given an override digest.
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
assert_ne() {  # <a> <b> <label>
  if [[ "$1" != "$2" ]]; then pass "$3"; else fail "$3 (both '$1')"; fi
}

tenant_env_dir() { printf '%s/env\n' "$fixture"; }
worker_egress_network_name() { printf 'lw-egress-%s\n' "$1"; }
# The fixture tenant is not a real account, so the tenant-side read maps onto
# the invoking user; `command` bypasses this harness's own stubs.
sudo() {
  if [[ "${1:-}" == "-u" ]]; then shift 2; fi
  command "$@"
}
_ctr() {
  case "$*" in
    "alice image inspect -f {{.Id}} "*) printf 'sha256:aaaa\n' ;;
    *) return 0 ;;
  esac
}
command mkdir -p "$fixture/env"
command chmod 700 "$fixture/env"
pebble_env="$fixture/env/pebble.env"

# ── an absent override file contributes nothing ─────────────────────────────
no_override="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
case "$no_override" in
  *override-env=*) fail "absent override file must not contribute a digest (got '$no_override')" ;;
  *) pass "absent override file contributes no digest" ;;
esac
assert_eq "$no_override" "base;egress=lw-egress-alice;image=sha256:aaaa" \
  "absent override file leaves the historical contract shape"

# ── an override-only edit changes the contract ──────────────────────────────
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=openai/gpt-5.2\n' >"$pebble_env"
command chmod 600 "$pebble_env"
with_override="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
case "$with_override" in
  *override-env=*) pass "an override file contributes a digest to the contract" ;;
  *) fail "an override file must contribute a digest (got '$with_override')" ;;
esac
assert_ne "$with_override" "$no_override" \
  "adding an override file changes the contract (forces one recreate)"

# The documented recovery for configure-pebble --model: a model-only edit must
# move the contract even though lunarwing.env and the image are untouched.
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=deepseek/deepseek-v3.2\n' >"$pebble_env"
after_model_edit="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
assert_ne "$after_model_edit" "$with_override" \
  "a PEBBLE_MODEL-only edit changes the contract (F1: the containers recreate)"

# ── an unchanged override file is stable ────────────────────────────────────
assert_eq "$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")" \
  "$after_model_edit" "an unchanged override file leaves the contract stable"

# ── the digest is tenant-side content, not a path or mtime ──────────────────
# Rewriting byte-identical content with a new mtime must not churn the
# contract; the digest is over the read content.
before_touch="$(date +%s)"
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=deepseek/deepseek-v3.2\n' >"$pebble_env"
command touch -d "@$((before_touch + 120))" "$pebble_env" 2>/dev/null || true
assert_eq "$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")" \
  "$after_model_edit" "identical override content with a new mtime is stable"

# ── non-worker image refs never gain an override digest ─────────────────────
for other_ref in lunarwing-vision:latest lunarwing-voice:latest some-other:latest; do
  contract="$(_worker_launch_contract alice "$other_ref" "base")"
  case "$contract" in
    *override-env=*) fail "non-worker ref '$other_ref' must not gain an override digest (got '$contract')" ;;
    *) pass "non-worker ref '$other_ref' gains no override digest" ;;
  esac
done

# ── an unreadable override file degrades to no digest, never a refusal ──────
# _snapshot_tenant_env dies on an unreadable file; the digest helper must
# contain that so a tenant start is not refused by the contract alone.
command chmod 000 "$pebble_env"
if unreadable="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base" 2>/dev/null)"; then
  case "$unreadable" in
    *override-env=*) fail "an unreadable override file must not yield a digest (got '$unreadable')" ;;
    *) pass "an unreadable override file degrades to no digest" ;;
  esac
else
  fail "an unreadable override file refused the contract (start must not be blocked)"
fi
command chmod 600 "$pebble_env"

# ── other lanes resolve their override digest through the same choke point ──
command rm -f -- "$pebble_env"
printf 'OPENCODE2_MODEL=fixture/model\n' >"$fixture/env/opencode2.env"
command chmod 600 "$fixture/env/opencode2.env"
oc2_contract="$(_worker_launch_contract alice lunarwing-worker-opencode2:latest "base")"
case "$oc2_contract" in
  *override-env=*) pass "opencode2 override file also folds into the contract" ;;
  *) fail "opencode2 override file must fold into the contract (got '$oc2_contract')" ;;
esac

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all worker override env contract tests passed\n'
