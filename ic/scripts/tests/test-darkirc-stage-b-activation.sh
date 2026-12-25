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

# BJR-2: the REAL lock wrappers are exercised, not stubbed. Both of them disable
# `errexit` around their callbacks, so a helper failure that is not tested
# explicitly is swallowed and the next command replaces its status.
#
# They are instrumented around the real functions rather than replaced: the
# recording happens in the callback, so lock ordering, the registry checks and
# the callback's own return status all travel through the shipped code.
PORTS_REGISTRY="$fixture/ports.json"
LUNARWING_MT_LOCK_ROOT="$fixture/lockroot"
TENANT_LIFECYCLE_LOCK_DIR="$LUNARWING_MT_LOCK_ROOT/locks"
DARKIRC_WRITER_LOCK_DIR="$LUNARWING_MT_LOCK_ROOT/darkirc"
mkdir -p "$TENANT_LIFECYCLE_LOCK_DIR" "$DARKIRC_WRITER_LOCK_DIR"
chmod 700 "$TENANT_LIFECYCLE_LOCK_DIR" "$DARKIRC_WRITER_LOCK_DIR"
jq -n --arg name "$TENANT" --arg scope "$SCOPE" \
  '{tenants: {($name): {enable_darkirc: true, darkirc_scope_id: $scope}}}' \
  >"$PORTS_REGISTRY"

_real_with_darkirc_writer_lock="$(declare -f with_darkirc_writer_lock)"
_real_with_tenant_lifecycle_lock="$(declare -f with_tenant_lifecycle_lock)"
eval "${_real_with_darkirc_writer_lock//with_darkirc_writer_lock/_real_with_darkirc_writer_lock}"
eval "${_real_with_tenant_lifecycle_lock//with_tenant_lifecycle_lock/_real_with_tenant_lifecycle_lock}"
unset _real_with_darkirc_writer_lock _real_with_tenant_lifecycle_lock

record_lock() {  # <record-file> <real-function> <name> <callback> [args...]
  local record="$1" real="$2" name="$3"
  shift 3
  "$real" "$name" record_lock_callback "$record" "$name" "$@"
}
record_lock_callback() {  # <record-file> <tenant> <callback> [args...]
  local record="$1" name="$2"
  shift 2
  printf '%s\n' "$name" >>"$record"
  printf 'lock:%s\n' "$name" >>"$order"
  "$@"
}
with_darkirc_writer_lock() { record_lock "$locks" _real_with_darkirc_writer_lock "$@"; }
with_tenant_lifecycle_lock() { record_lock "$lifecycle" _real_with_tenant_lifecycle_lock "$@"; }

darkirc_restart_services() {
  printf '%s\n' "$1" >>"$restarts"
  printf 'restart\n' >>"$order"
  [[ "${RESTART_FAILS:-false}" == true ]] && return 1
  return 0
}

# Recorded per call: every helper argument on its own line, then END.
HELPER_STDOUT='{}'
# Helper exit status, per operation. 42 is the BJR-2 probe: a refusal that must
# fail the command instead of being replaced by the next status.
HELPER_STATUS_ACTIVATE=0
HELPER_STATUS_CONFIRM=0
HELPER_STATUS_CONFIG_DIGEST=0
HELPER_STATUS_RESOLVE=0
run_darkirc_key_helper() {
  local name="$1" operation="$2" argument status=0
  shift 2
  for argument in "$name" "$operation" "$@"; do
    printf '%s\n' "$argument" >>"$calls"
  done
  printf '%s\n' END >>"$calls"
  printf 'helper:%s\n' "$operation" >>"$order"
  case "$operation" in
    activate) status="$HELPER_STATUS_ACTIVATE" ;;
    confirm-activation) status="$HELPER_STATUS_CONFIRM" ;;
    config-digest) status="$HELPER_STATUS_CONFIG_DIGEST" ;;
    resolve-activation) status="$HELPER_STATUS_RESOLVE" ;;
  esac
  [[ "$status" == 0 ]] || return "$status"
  # The digest the caller asked for, so a rollback's expected digest and the
  # configured one can differ.
  if [[ "$operation" == config-digest && -n "${DIGEST_STDOUT:-}" ]]; then
    printf '%s\n' "$DIGEST_STDOUT"
    return 0
  fi
  printf '%s\n' "$HELPER_STDOUT"
}

# Verification-leg state the confirm path reads.
#
# LOADED_DIGEST is what the daemon holds before any decision. LOADED_SEQUENCE,
# when set, is what it holds on each successive read, which is how the harness
# models a daemon that only picks up the reverted configuration after the
# rollback restart.
HEALTH_OK=true
# A rollback removes the contact that made the daemon unhealthy, so health may
# only pass once the running service has been restarted against the reverted
# configuration.
HEALTH_AFTER_RESTART=false
LOADED_DIGEST="$DIGEST"
LOADED_SEQUENCE=()
loaded_reads="$fixture/loaded-reads"
darkirc_health_strict() {
  [[ "$HEALTH_OK" == true ]] && return 0
  [[ "$HEALTH_AFTER_RESTART" == true && -s "$restarts" ]]
}
darkirc_loaded_config_digest() {
  local index
  if [[ "${#LOADED_SEQUENCE[@]}" -gt 0 ]]; then
    index=0
    [[ ! -f "$loaded_reads" ]] || index="$(wc -l <"$loaded_reads")"
    printf '%s\n' "$index" >>"$loaded_reads"
    if [[ "$index" -lt "${#LOADED_SEQUENCE[@]}" ]]; then
      printf '%s\n' "${LOADED_SEQUENCE[$index]}"
      return 0
    fi
    printf '%s\n' "${LOADED_SEQUENCE[-1]}"
    return 0
  fi
  [[ -n "$LOADED_DIGEST" ]] || return 1
  printf '%s\n' "$LOADED_DIGEST"
}

reset_records() {
  : >"$calls"
  : >"$locks"
  : >"$lifecycle"
  : >"$restarts"
  : >"$order"
  : >"$loaded_reads"
  LOADED_SEQUENCE=()
  RESTART_FAILS=false
  HEALTH_AFTER_RESTART=false
}

assert_call_contains() {
  local expected="$1"
  grep -Fqx -- "$expected" "$calls" || fail "missing helper argument: $expected"
}

assert_call_lacks() {
  local unexpected="$1"
  if [[ -f "$calls" ]] && grep -Fqx -- "$unexpected" "$calls"; then
    fail "unexpected helper argument: $unexpected"
  fi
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

run_activate() {
  darkirc_contact_command activate "$TENANT" --exchange-id "$EXCHANGE" --json
}

reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
run_activate
assert_call_contains activate
assert_call_contains --exchange-id
assert_call_contains "$EXCHANGE"
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
# The intent is recorded before the restart, never after it.
assert_lock_count "$restarts" 1
[[ "$(grep -n 'helper:activate' "$order" | cut -d: -f1)" \
   -lt "$(grep -n '^restart$' "$order" | cut -d: -f1)" ]] \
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

for operation in activate confirm-activation resolve-activation rollback-activation; do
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

# ── BJR-2 · a refused helper fails the command ─────────────────────────────
# Every refusal must return non-zero, restart nothing and print no success
# message — through the REAL lock wrappers, which disable errexit.

# A duplicate activation: the library refuses a second transition on the same
# contact.
reset_records
HELPER_STATUS_ACTIVATE=42
if run_activate >/dev/null 2>&1; then
  fail "a refused activate returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0
HELPER_STATUS_ACTIVATE=0

# A premature retry, and a premature cancellation.
for resolution in retried cancelled; do
  reset_records
  HELPER_STATUS_RESOLVE=42
  if ( darkirc_contact_command resolve-activation "$TENANT" \
    --exchange-id "$EXCHANGE" --resolution "$resolution" --json ) >/dev/null 2>&1; then
    fail "a refused $resolution returned success"
  fi
  assert_call_count 1
  assert_lock_count "$restarts" 0
  HELPER_STATUS_RESOLVE=0
done

# A refused confirmation must not reach any rollback restart either.
reset_records
HEALTH_OK=false
HELPER_STATUS_CONFIRM=42
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "a refused confirmation returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0
HELPER_STATUS_CONFIRM=0

# An unreadable digest is a refusal, not a rollback.
reset_records
HEALTH_OK=true
LOADED_DIGEST="$DIGEST"
HELPER_STATUS_CONFIG_DIGEST=42
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "an unreadable configuration digest returned success"
fi
assert_call_lacks --health
assert_lock_count "$restarts" 0
HELPER_STATUS_CONFIG_DIGEST=0

# No success message may survive a refusal.
reset_records
HELPER_STATUS_ACTIVATE=42
output="$(run_activate 2>/dev/null || true)"
[[ "$output" != *"activation intent recorded"* ]] \
  || fail "a refused activate printed a success message"
HELPER_STATUS_ACTIVATE=0

# ── BJR-1 · the intent-scoped digest read ──────────────────────────────────
# An intent holds its own rollback snapshot, so the read the healthy path uses
# must be scoped to that intent and name the exchange.

reset_records
HEALTH_OK=true
LOADED_DIGEST="$DIGEST"
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains config-digest
assert_call_contains --exchange-id
assert_call_contains --health
assert_call_contains healthy
assert_call_contains --expect-config-digest
assert_call_contains "$DIGEST"
assert_call_count 2
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1

# ── The two confirmation gates are separate ────────────────────────────────
# A healthy service can still hold a configuration that predates the
# activation write, so health alone must never promote to LocallyActivated.

# Healthy service, configuration the daemon does not hold: an explicit
# unhealthy verdict, then the rollback applied and verified in the running
# service.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
LOADED_DIGEST="sha256:$(printf 'c%.0s' {1..64})"
# The first read sees the stale configuration; after the rollback restart the
# daemon holds the reverted one.
LOADED_SEQUENCE=("sha256:$(printf 'c%.0s' {1..64})" "$DIGEST")
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_call_lacks healthy
# The rollback is applied to the running service exactly once and verified.
assert_lock_count "$restarts" 1
[[ "$(grep -c 'helper:confirm-activation' "$order")" == 1 ]] \
  || fail "the rollback must commit exactly one confirmation"

# Unhealthy service, matching configuration: the same rollback path, and the
# running service must be verified after the reverted configuration is applied.
reset_records
HEALTH_OK=false
HEALTH_AFTER_RESTART=true
LOADED_DIGEST="$DIGEST"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_lock_count "$restarts" 1

# ── BJR-3 · a failed rollback is surfaced without looping ──────────────────

reset_records
HEALTH_OK=false
RESTART_FAILS=true
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "a failed rollback restart returned success"
fi
# One attempt, never a loop.
assert_lock_count "$restarts" 1
RESTART_FAILS=false

# ── BJR-4 · unavailable evidence is not failed health ──────────────────────
# Missing loaded-config evidence must commit nothing at all and keep the intent
# recoverable; only an explicit rollback-activation may roll back.

reset_records
HEALTH_OK=true
LOADED_DIGEST=""
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "unavailable configuration evidence returned success"
fi
# Nothing was committed: only the digest read ran, and no rollback restart.
assert_call_count 1
assert_call_lacks --health
assert_lock_count "$restarts" 0

# The explicit rollback still works, and verifies the reverted configuration in
# the running service.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
LOADED_DIGEST="$DIGEST"
darkirc_contact_command rollback-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains confirm-activation
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
assert_lock_count "$restarts" 1

printf 'ALL TESTS PASSED\n'
