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
TRANSACTION=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
INTENT="$TRANSACTION:1900000000"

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
tenant_state_dir() { printf '%s/state\n' "$fixture"; }
mkdir -p "$fixture/state/darkirc"
chmod 00700 "$fixture/state/darkirc"
config="$fixture/state/darkirc/darkirc_config.toml"
printf 'irc_listen = "tcp://127.0.0.1:21001"\n' >"$config"
DIGEST="sha256:$(sha256sum "$config" | cut -d' ' -f1)"
darkirc_daemon_pid() { printf '%s\n' "$$"; }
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

restart_body="$(declare -f darkirc_restart_services)"
verdict_body="$(declare -f darkirc_generation_verdict)"
clear_body="$(declare -f darkirc_generation_record_clear)"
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
  if [[ "$operation" == activate ]]; then
    if [[ "${LEGACY_HELPER:-false}" == true ]]; then
      printf '{"offer_id":"%s","transaction_id":"%s","activation_deadline":1900000000}\n' "$EXCHANGE" "$TRANSACTION"
      return 0
    fi
    printf '{"offer_id":"%s","config_sha256":"%s","transaction_id":"%s","activation_deadline":1900000000}\n' \
      "$EXCHANGE" "${ACTIVATE_DIGEST:-$DIGEST}" "$TRANSACTION"
    return 0
  fi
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
# Kumo 36984: the confirm path no longer hashes the configuration path. It reads
# the admin-owned generation record mt-admin wrote around its own restart, so
# the harness models that record instead of a live digest read.
#
# GENERATION_VERDICT is what `darkirc_generation_verdict` reports for the
# running daemon:
#
#   match <intent> <digest>  the daemon's own descriptor holds the intended
#                      generation and the file did not move across the restart
#                      window; only this may promote LocallyActivated
#   mismatch <digest>  a proven difference; reaches the contact-only rollback
#   (unset)            evidence unavailable, which is NOT a failed health check
#
# GENERATION_SEQUENCE, when set, is what successive reads report, which is how
# the harness models a daemon that only picks up the reverted configuration
# after the rollback restart.
HEALTH_OK=true
# A rollback removes the contact that made the daemon unhealthy, so health may
# only pass once the running service has been restarted against the reverted
# configuration.
HEALTH_AFTER_RESTART=false
GENERATION_VERDICT="match $DIGEST"
GENERATION_SEQUENCE=()
generation_reads="$fixture/generation-reads"
generation_calls="$fixture/generation-calls"
darkirc_health_strict() {
  [[ "$HEALTH_OK" == true ]] && return 0
  [[ "$HEALTH_AFTER_RESTART" == true && -s "$restarts" ]]
}
GENERATION_UNAVAILABLE=false
darkirc_generation_verdict() {
  local index result="$GENERATION_VERDICT"
  printf 'verdict\n' >>"$generation_calls"
  [[ "$GENERATION_UNAVAILABLE" == true ]] && return 1
  if [[ "${#GENERATION_SEQUENCE[@]}" -gt 0 ]]; then
    index=0
    [[ ! -f "$generation_reads" ]] || index="$(wc -l <"$generation_reads")"
    printf '%s\n' "$index" >>"$generation_reads"
    if [[ "$index" -lt "${#GENERATION_SEQUENCE[@]}" ]]; then
      [[ -n "${GENERATION_SEQUENCE[$index]}" ]] || return 1
      result="${GENERATION_SEQUENCE[$index]}"
    else
      result="${GENERATION_SEQUENCE[-1]}"
    fi
  fi
  [[ -n "$result" ]] || return 1
  if [[ "$result" == "match "* ]]; then
    printf 'match %s %s\n' "${3:-$INTENT}" "${result#match }"
  else
    printf '%s\n' "$result"
  fi
}

# The record is cleared on every settled path; the harness records the calls so
# a stale claim cannot survive an exchange unnoticed.
record_clears="$fixture/record-clears"
darkirc_generation_record_clear() {
  printf '%s\n' "$1" >>"$record_clears"
  return 0
}

reset_records() {
  : >"$calls"
  : >"$locks"
  : >"$lifecycle"
  : >"$restarts"
  : >"$order"
  : >"$generation_reads"
  : >"$generation_calls"
  : >"$record_clears"
  GENERATION_VERDICT="match $DIGEST"
  GENERATION_SEQUENCE=()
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

# BKL-1: the helper has already committed. Exercise the actual restart dispatch
# and both lock callbacks; only the init calls and the indicated fault are fake.
for init in systemd openrc; do
  for fault in intended missing symlink changed legacy restart after loaded closed; do
    (
      reset_records
      eval "$restart_body"
      export INIT_SYSTEM="$init"
      ensure_init_system() { :; }
      simulated_restart() {
        printf '%s\n' "$1" >>"$restarts"
        [[ "$fault" != restart ]]
      }
      _systemctl_user() { [[ "$init:$1:$2" == systemd:alice:restart ]] && simulated_restart "$3"; }
      _openrc_service() { [[ "$init:$2" == openrc:restart ]] && simulated_restart "$1"; }
      record="$(DARKIRC_WRITER_SCOPE="$SCOPE" darkirc_generation_record_path "$EXCHANGE")"
      rm -f "$record"
      case "$fault" in
        intended) darkirc_generation_record_intended() { return 1; } ;;
        missing) rm "$config" ;;
        symlink) ln -s /dev/null "$config" ;;
        changed) ACTIVATE_DIGEST="sha256:$(printf 'c%.0s' {1..64})" ;;
        legacy) LEGACY_HELPER=true ;;
        after) darkirc_generation_record_after() { return 1; } ;;
        loaded|closed)
          darkirc_daemon_pid() { printf '%s\n' "$$"; }
          darkirc_daemon_config_generation() {
            [[ "$fault" == loaded ]] || return 1
            darkirc_config_generation "$config"
          }
          append_body="$(declare -f darkirc_generation_record_append)"
          eval "${append_body/darkirc_generation_record_append/real_append}"
          darkirc_generation_record_append() {
            [[ "$2" != loaded ]] || return 1
            real_append "$@"
          }
          ;;
      esac
      if run_activate >"$fixture/output" 2>&1; then
        fail "$init: $fault failure returned success"
      fi
      assert_lock_count "$lifecycle" 1
      assert_lock_count "$locks" 1
      assert_call_count 1
      assert_call_contains activate
      assert_call_lacks --health
      grep -Fq "rollback-activation $TENANT --exchange-id $EXCHANGE" "$fixture/output" \
        || fail "$init: $fault failure left no recovery instructions"
      if grep -Fq "services restarted; now run" "$fixture/output"; then
        fail "$init: $fault failure printed success"
      fi
      case "$fault" in
        intended|missing|symlink|changed|legacy)
          assert_lock_count "$restarts" 0
          [[ ! -e "$record" ]] || fail "$init: partial restart record"
          grep -Fq 'no service was restarted' "$fixture/output" || fail "$init: no restart diagnostic"
          ;;
        restart) assert_lock_count "$restarts" 1 ;;
        *) assert_lock_count "$restarts" 2 ;;
      esac
    )
    if [[ "$fault" == symlink ]]; then
      rm "$config"
      printf 'irc_listen = "tcp://127.0.0.1:21001"\n' >"$config"
    fi
  done
done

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
GENERATION_VERDICT="match $DIGEST"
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
GENERATION_VERDICT="match $DIGEST"
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains config-digest
assert_call_contains --exchange-id
assert_call_contains --health
assert_call_contains healthy
assert_call_contains --expect-config-digest
assert_call_contains "$DIGEST"
assert_call_contains --expect-activation
assert_call_contains "$INTENT"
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
# The first verdict proves the daemon holds a different generation; after the
# rollback restart it holds the reverted one.
GENERATION_SEQUENCE=("mismatch sha256:$(printf 'c%.0s' {1..64})" "match $DIGEST")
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
GENERATION_VERDICT="match $DIGEST"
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
GENERATION_VERDICT=""
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "unavailable configuration evidence returned success"
fi
# Nothing was committed: only the digest read ran, and no rollback restart.
assert_call_count 1
assert_call_lacks --health
assert_lock_count "$restarts" 0

# Kumo 36984: the same outcome must hold when no record survives for the
# exchange at all — a daemon with no observable input descriptor, or a
# generation that moved across the restart window. Neither is a failed health
# check, so neither may commit a verdict or reach a rollback restart.
#
# GENERATION_UNAVAILABLE models a verdict function that reports nothing, which
# is what a missing or unusable record does; the sequence-aware stub honours it.
GENERATION_UNAVAILABLE=false
reset_records
HEALTH_OK=true
GENERATION_UNAVAILABLE=true
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "a missing generation record returned success"
fi
assert_call_lacks --health
assert_lock_count "$restarts" 0
GENERATION_UNAVAILABLE=false

# A proven mismatch, unlike unavailable evidence, DOES reach the rollback: the
# difference is established, so the contact must be reverted.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
GENERATION_SEQUENCE=("mismatch sha256:$(printf 'd%.0s' {1..64})" "match $DIGEST")
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_lock_count "$restarts" 1

# The explicit rollback still works, and verifies the reverted configuration in
# the running service.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
GENERATION_VERDICT="match $DIGEST"
darkirc_contact_command rollback-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains confirm-activation
assert_call_contains unhealthy
assert_call_lacks --expect-config-digest
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
assert_lock_count "$restarts" 1

# ── Kumo 36984 · no record may outlive its exchange ────────────────────────
# A record that survives a settled exchange could be read as evidence for a
# later activation, so every terminal path must clear it. The intent's original
# deadline, the tenant and scope checks and both locks are unaffected.

assert_clear_count() {
  local expected="$1" actual=0
  [[ ! -f "$record_clears" ]] || actual="$(wc -l <"$record_clears")"
  [[ "$actual" == "$expected" ]] \
    || fail "expected $expected record clears, got $actual"
}

# A healthy confirmation commits and then clears.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
GENERATION_VERDICT="match $DIGEST"
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains healthy
assert_clear_count 1

# A rolled-back activation commits the rollback, verifies it, then clears.
reset_records
HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
HEALTH_OK=true
GENERATION_SEQUENCE=("mismatch sha256:$(printf 'e%.0s' {1..64})" "match $DIGEST")
darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" --json
assert_call_contains unhealthy
assert_clear_count 1

# A cancelled resolution retires the exchange, so its record goes too.
reset_records
darkirc_contact_command resolve-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution cancelled --json
assert_call_contains cancelled
assert_clear_count 1

# A retry reinstalls the contact: the recorded generation no longer describes
# what is being loaded, so it is dropped before the restart.
reset_records
darkirc_contact_command resolve-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --resolution retried --json
assert_call_contains retried
assert_clear_count 1
assert_lock_count "$restarts" 1

# Unavailable evidence must NOT clear: the intent stays recoverable and the
# record is the only thing that could still prove the generation on a retry.
reset_records
HEALTH_OK=true
GENERATION_UNAVAILABLE=true
if ( darkirc_contact_command confirm-activation "$TENANT" \
  --exchange-id "$EXCHANGE" --json ) >/dev/null 2>&1; then
  fail "unavailable evidence returned success"
fi
assert_clear_count 0
GENERATION_UNAVAILABLE=false

# Exercise both parser close timings with the real writer, verdict, locks and
# dispatch. The helper is simulated here; the private Rust runner uses the
# shipped helper against its ledger and these same init fixtures.
(
  eval "$restart_body"
  eval "$verdict_body"
  eval "$clear_body"
  # shellcheck source=fixtures/darkirc-init.sh
  source "$SCRIPT_DIR/tests/fixtures/darkirc-init.sh"
  export TEST_TENANT="$TENANT"
  TEST_LOADER_DIR="$fixture/loader"
  mkdir "$TEST_LOADER_DIR"
  trap loader_stop EXIT
  export DARKIRC_CONFIG_EXEC="$SCRIPT_DIR/lunarwing-darkirc-exec.sh"
  DARKIRC_RELEASE_DAEMON="$fixture/darkirc"
  install -m 0755 "$SCRIPT_DIR/tests/fixtures/darkirc-loader.py" "$DARKIRC_RELEASE_DAEMON"
  if "$DARKIRC_CONFIG_EXEC" /bin/true --config "$config" --config "$config"; then
    fail "launcher accepted two configuration arguments"
  fi
  DIGEST="sha256:$(sha256sum "$config" | cut -d' ' -f1)"
  HELPER_STDOUT="{\"config_sha256\":\"$DIGEST\"}"
  record="$(DARKIRC_WRITER_SCOPE="$SCOPE" darkirc_generation_record_path "$EXCHANGE")"
  for INIT_SYSTEM in systemd openrc; do
    for TEST_LOADER_MODE in early late unavailable wrong; do
      reset_records
      : >"$TEST_LOADER_DIR/restarts"
      run_activate >/dev/null
      assert_lock_count "$TEST_LOADER_DIR/restarts" 2
      if [[ "$TEST_LOADER_MODE" == unavailable || "$TEST_LOADER_MODE" == wrong ]]; then
        grep -q '^loaded closed ' "$record" || fail "missing unavailable row"
        for _ in 1 2; do
          if darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" \
              >"$fixture/output" 2>&1; then
            fail "$INIT_SYSTEM: unavailable evidence committed"
          fi
          assert_call_lacks --health
          assert_lock_count "$TEST_LOADER_DIR/restarts" 2
        done
        rollback_mode=early
        if [[ "$TEST_LOADER_MODE" == wrong ]]; then rollback_mode=late; fi
        TEST_LOADER_MODE="$rollback_mode" darkirc_contact_command rollback-activation "$TENANT" \
          --exchange-id "$EXCHANGE" >/dev/null
        [[ -f "$TEST_LOADER_DIR/closed" ]] || fail "rollback left the parser open"
        assert_call_contains unhealthy
        assert_lock_count "$TEST_LOADER_DIR/restarts" 4
      else
        grep -q '^loaded fd ' "$record" || fail "$INIT_SYSTEM: missing startup observation"
        loader_close
        darkirc_contact_command confirm-activation "$TENANT" --exchange-id "$EXCHANGE" >/dev/null
        assert_call_contains healthy
        assert_call_lacks unhealthy
        assert_lock_count "$TEST_LOADER_DIR/restarts" 2
      fi
      [[ ! -e "$record" ]] || fail "$INIT_SYSTEM: terminal record retained"
    done
  done
)

# ── The loader must start from a PATH interpreter, not an absolute one ──────
# The CI image has no /usr/bin/python3, so an absolute interpreter made every
# simulated restart exit before the loader started and the only report was
# "loader did not signal ready" on two different runners. The fixture must
# resolve its interpreter through PATH, and the readiness wait must separate a
# child exit from a timeout rather than collapsing both into one message.
(
  eval "$restart_body"
  # shellcheck source=fixtures/darkirc-init.sh
  source "$SCRIPT_DIR/tests/fixtures/darkirc-init.sh"
  export TEST_TENANT="$TENANT"
  TEST_LOADER_DIR="$fixture/loader-interpreter"
  mkdir "$TEST_LOADER_DIR"
  trap loader_stop EXIT
  shebang="$(head -n 1 "$SCRIPT_DIR/tests/fixtures/darkirc-loader.py")"
  [[ "$shebang" == "#!/"*env*python3* ]] \
    || fail "loader interpreter is not resolved through PATH: $shebang"
  # A PATH-only interpreter: the absolute /usr/bin/python3 path must never be
  # what makes this fixture runnable.
  python_bin="$(command -v python3)" || fail "no python3 on PATH"
  isolated_dir="$fixture/interpreter-bin"
  mkdir "$isolated_dir"
  ln -s "$python_bin" "$isolated_dir/python3"
  DARKIRC_CONFIG_EXEC="$SCRIPT_DIR/lunarwing-darkirc-exec.sh"
  DARKIRC_RELEASE_DAEMON="$fixture/darkirc-interpreter"
  install -m 0755 "$SCRIPT_DIR/tests/fixtures/darkirc-loader.py" "$DARKIRC_RELEASE_DAEMON"
  # Dispatch through both simulated init wrappers, including the adapter.
  expected_restarts="lunarwing-darkirc-$TEST_TENANT"$'\n'"lunarwing-darkirc-adapter-$TEST_TENANT"
  for INIT_SYSTEM in systemd openrc; do
    loader_stop
    : >"$TEST_LOADER_DIR/restarts"
    output="$(
      PATH="$isolated_dir:/usr/bin:/bin" TEST_LOADER_MODE=early \
        darkirc_restart_services "$TEST_TENANT" 2>&1
    )" || fail "$INIT_SYSTEM: loader did not start from a PATH interpreter: $output"
    [[ "$(<"$TEST_LOADER_DIR/restarts")" == "$expected_restarts" ]] \
      || fail "$INIT_SYSTEM: expected daemon and adapter restarts in order"
    [[ -s "$TEST_LOADER_DIR/ready" ]] || fail "$INIT_SYSTEM: loader never signalled ready"
  done

  # Keep the last loader alive while waiting for a marker it never writes.
  pid="$(<"$TEST_LOADER_DIR/ready")"
  if output="$(loader_wait missing "$pid" 2>&1)"; then
    fail "a missing marker signalled readiness"
  fi
  [[ "$output" == "loader did not signal missing in 200 attempts (child $pid still running)" ]] \
    || fail "a live loader did not report a timeout: $output"
  loader_stop

  # Stage C restricts PATH before starting this same loader. A working Python
  # on the caller's path alone (as in the CI image) must not pass its probe.
  # shellcheck source=../live-tests/darkirc-stage-c-roundtrip.sh
  source "$SCRIPT_DIR/live-tests/darkirc-stage-c-roundtrip.sh"
  PATH="$isolated_dir:$PATH" python3 -I -c 'import tomllib' || fail "caller Python is unusable"
  if /usr/bin/env -i PATH=/usr/bin:/bin python3 -I -c 'import tomllib' 2>/dev/null; then
    # On hosts with a system Python, prove a broken caller override is ignored.
    ln -sf /bin/false "$isolated_dir/python3"
    PATH="$isolated_dir:$PATH" stage_c_loader_available || fail "Stage C used the caller's Python"
  elif PATH="$isolated_dir:$PATH" stage_c_loader_available 2>/dev/null; then
    fail "Stage C accepted a Python available only to the caller"
  fi
)

# An early child exit must be reported as an exit, with a sanitized reason,
# never as a readiness timeout: the two are different failures and the CI
# report could not tell them apart. Driven through the real restart dispatch,
# which is what captures the child's stderr.
(
  # shellcheck source=fixtures/darkirc-init.sh
  source "$SCRIPT_DIR/tests/fixtures/darkirc-init.sh"
  export TEST_TENANT="$TENANT"
  TEST_LOADER_DIR="$fixture/loader-exit"
  mkdir "$TEST_LOADER_DIR"
  trap loader_stop EXIT
  # The launcher forwards the child, so a daemon that exits at once is exactly
  # the shape the CI failure had.
  printf '#!/bin/sh\nprintf "%%s\\n" "deliberate child failure" >&2\nexit 7\n' \
    >"$fixture/exiting-daemon"
  chmod 0755 "$fixture/exiting-daemon"
  DARKIRC_CONFIG_EXEC="$SCRIPT_DIR/lunarwing-darkirc-exec.sh"
  DARKIRC_RELEASE_DAEMON="$fixture/exiting-daemon"
  if output="$(
    TEST_LOADER_MODE=early loader_restart "lunarwing-darkirc-$TEST_TENANT" 2>&1
  )"; then
    fail "an exiting loader returned success"
  fi
  [[ "$output" == *"exited with status 7"* ]] \
    || fail "an early child exit was not reported as an exit: $output"
  [[ "$output" == *"deliberate child failure"* ]] \
    || fail "the child's own reason was discarded: $output"
  [[ "$output" != *"did not signal"* ]] \
    || fail "a child exit was reported as a readiness timeout: $output"
  [[ ! -e "$TEST_LOADER_DIR/ready" ]] \
    || fail "an exiting daemon still signalled ready"
)

printf 'ALL TESTS PASSED\n'
