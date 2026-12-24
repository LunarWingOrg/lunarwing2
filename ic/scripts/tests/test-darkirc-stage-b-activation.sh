#!/usr/bin/env bash
# Stage B operator activation regressions: both dispatch steps, and the two
# separate confirmation gates (strict health and loaded configuration).
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
calls="$fixture/calls"
locks="$fixture/locks"
lifecycle="$fixture/lifecycle"
restarts="$fixture/restarts"
order="$fixture/order"

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

TENANT=alice
SCOPE=0123456789abcdef0123456789abcdef
EXCHANGE=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
DIGEST="sha256:$(printf 'b%.0s' {1..64})"

tenant_exists_in_registry() { [[ "$1" == "$TENANT" ]]; }
tenant_darkirc_enabled() { [[ "$1" == "$TENANT" ]]; }
darkirc_scope_id() { printf '%s' "$SCOPE"; }
with_darkirc_writer_lock() {
  local name="$1"
  shift
  printf '%s\n' "$name" >>"$locks"
  "$@"
}
with_tenant_lifecycle_lock() {
  local name="$1"
  shift
  printf '%s\n' "$name" >>"$lifecycle"
  "$@"
}
darkirc_restart_services() {
  printf '%s\n' "$1" >>"$restarts"
  printf 'restart\n' >>"$order"
}

# Recorded per call: every helper argument on its own line, then END.
HELPER_STDOUT='{}'
run_darkirc_key_helper() {
  local argument
  for argument in "$@"; do printf '%s\n' "$argument" >>"$calls"; done
  printf '%s\n' END >>"$calls"
  # The real wrapper takes the tenant name first, then the operation.
  printf 'helper:%s\n' "${2:-}" >>"$order"
  printf '%s\n' "$HELPER_STDOUT"
}

# Verification-leg state the confirm path reads.
HEALTH_OK=true
LOADED_DIGEST="$DIGEST"
darkirc_health_strict() { [[ "$HEALTH_OK" == true ]]; }
darkirc_loaded_config_digest() { printf '%s\n' "$LOADED_DIGEST"; }

reset_records() {
  : >"$calls"
  : >"$locks"
  : >"$lifecycle"
  : >"$restarts"
  : >"$order"
}

assert_call_contains() {
  local expected="$1"
  grep -Fqx -- "$expected" "$calls" || fail "missing helper argument: $expected"
}

assert_call_lacks() {
  local unexpected="$1"
  grep -Fqx -- "$unexpected" "$calls" \
    && fail "unexpected helper argument: $unexpected"
  return 0
}

assert_lock_count() {
  local path="$1" expected="$2"
  local actual=0
  [[ ! -f "$path" ]] || actual="$(wc -l <"$path")"
  [[ "$actual" == "$expected" ]] || fail "expected $expected entries in $path, got $actual"
}

assert_call_count() {
  local expected="$1" actual=0
  [[ ! -f "$calls" ]] || actual="$(grep -c '^END$' "$calls" || true)"
  [[ "$actual" == "$expected" ]] || fail "expected $expected helper calls, got $actual"
}

# ── Both dispatch steps ────────────────────────────────────────────────────
# An operation wired into argument handling alone returns success with one
# lifecycle lock, zero writer locks and zero helper calls. Each new operation
# must reach the writer dispatch and the helper too.

reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
darkirc_contact_command activate "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains activate
assert_call_contains --exchange-id
assert_call_contains "$EXCHANGE"
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
# The intent is recorded before the restart, never after it.
assert_lock_count "$restarts" 1
[[ "$(head -n 1 "$order")" == helper:activate ]] \
  || fail "the intent must be recorded before the services restart"

reset_records
darkirc_contact_command resolve-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution retried --json
assert_call_contains resolve-activation
assert_call_contains retried
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
assert_lock_count "$restarts" 1

reset_records
darkirc_contact_command resolve-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution cancelled --json
assert_call_contains cancelled
assert_lock_count "$locks" 1
# Cancelling retires the exchange; nothing is reinstalled, so nothing reloads.
assert_lock_count "$restarts" 0

# ── Argument refusals ──────────────────────────────────────────────────────

for operation in activate confirm-activation resolve-activation; do
  reset_records
  if ( darkirc_contact_command "$operation" "$TENANT" ) >/dev/null 2>&1; then
    fail "$operation accepted a missing exchange ID"
  fi
  assert_call_count 0
  assert_lock_count "$locks" 0
done

reset_records
if ( darkirc_contact_command resolve-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution maybe ) >/dev/null 2>&1; then
  fail "resolve-activation accepted an unknown resolution"
fi
assert_call_count 0

reset_records
if ( darkirc_contact_command activate "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution retried ) >/dev/null 2>&1; then
  fail "activate accepted a resolution"
fi
assert_call_count 0

reset_records
if ( darkirc_contact_command activate "$TENANT" \
  --exchange-id "$EXCHANGE" --rotate ) >/dev/null 2>&1; then
  fail "activate accepted an unknown argument"
fi
assert_call_count 0

# Later stages stay disabled.
for forbidden in rotate revoke pair-local apply verify-peer; do
  reset_records
  if ( darkirc_contact_command "$forbidden" "$TENANT" ) >/dev/null 2>&1; then
    fail "future-stage command '$forbidden' is enabled"
  fi
  assert_call_count 0
done

# ── The two confirmation gates are separate ────────────────────────────────
# A healthy service can still hold a configuration that predates the
# activation write, so health alone must never promote to LocallyActivated.

reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
LOADED_DIGEST="$DIGEST"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains confirm-activation
assert_call_contains --health
assert_call_contains healthy
assert_call_contains --expect-config-digest
assert_call_contains "$DIGEST"
assert_call_count 2
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1

# Healthy service, configuration the daemon did not load.
reset_records
HEALTH_OK=true
LOADED_DIGEST="sha256:$(printf 'c%.0s' {1..64})"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_call_lacks healthy
assert_call_count 2

# Healthy service, no configuration evidence at all.
reset_records
HEALTH_OK=true
LOADED_DIGEST=""
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_call_count 2

# Unhealthy service, matching configuration.
reset_records
HEALTH_OK=false
LOADED_DIGEST="$DIGEST"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_call_count 1

printf 'ALL TESTS PASSED\n'
