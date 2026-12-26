#!/usr/bin/env bash
# Stage C operator-path regressions: default refusal, gated dispatch, and the
# rule that only caller-measured evidence can reach the helper.
#
# The shipped helper and mt-admin now carry the four Stage C verbs. Every one of
# them must refuse unless the invocation enables it, so the default answer is a
# refusal that writes nothing, restarts nothing and takes no writer lock. The
# real lock wrappers are exercised, not stubbed: they disable `errexit` around
# their callbacks, so a swallowed failure would otherwise be replaced by the
# next command's status.
set -euo pipefail

TESTS_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$TESTS_DIR/../lunarwing-mt-admin.sh"
# The sourced entry point defines its own SCRIPT_DIR, so this harness keeps its
# own name for the directory it lives in.

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
calls="$fixture/calls"
locks="$fixture/locks"
lifecycle="$fixture/lifecycle"
restarts="$fixture/restarts"
order="$fixture/order"
stdin_capture="$fixture/stdin"

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

TENANT=alice
SCOPE=0123456789abcdef0123456789abcdef
CONTACT=bob
ATTESTATION="$fixture/attestation.json"

tenant_exists_in_registry() { [[ "$1" == "$TENANT" ]]; }
tenant_darkirc_enabled() { [[ "$1" == "$TENANT" ]]; }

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

# Stage C must never restart a service: verification changes no configuration,
# so a restart here would be a bug, not a safety net.
darkirc_restart_services() {
  printf '%s\n' "$1" >>"$restarts"
  printf 'restart\n' >>"$order"
  return 0
}
darkirc_health_strict() {
  printf 'health\n' >>"$order"
  return 0
}
darkirc_loaded_config_digest() {
  printf 'loaded-config\n' >>"$order"
  printf '%s\n' "sha256:$(printf 'b%.0s' {1..64})"
}

HELPER_STDOUT='{}'
# Per-operation exit status. 42 is the refusal probe: a helper refusal must fail
# the command instead of being replaced by the next status.
HELPER_STATUS_BEGIN=0
HELPER_STATUS_RESUME=0
HELPER_STATUS_CONFIRM=0
HELPER_STATUS_RETIRE=0
run_darkirc_key_helper() {
  local name="$1" operation="$2" argument status=0
  shift 2
  for argument in "$name" "$operation" "$@"; do
    printf '%s\n' "$argument" >>"$calls"
  done
  printf '%s\n' END >>"$calls"
  printf 'helper:%s\n' "$operation" >>"$order"
  # Only this command ever reads stdin, so the capture proves what reached the
  # helper and what did not.
  if [[ ! -t 0 ]]; then
    cat >"$stdin_capture" 2>/dev/null || true
  fi
  case "$operation" in
    begin-verification) status="$HELPER_STATUS_BEGIN" ;;
    resume-verification) status="$HELPER_STATUS_RESUME" ;;
    confirm-verification) status="$HELPER_STATUS_CONFIRM" ;;
    retire-verification) status="$HELPER_STATUS_RETIRE" ;;
  esac
  [[ "$status" == 0 ]] || return "$status"
  printf '%s\n' "$HELPER_STDOUT"
}

reset_records() {
  : >"$calls"
  : >"$locks"
  : >"$lifecycle"
  : >"$restarts"
  : >"$order"
  : >"$stdin_capture"
  HELPER_STATUS_BEGIN=0
  HELPER_STATUS_RESUME=0
  HELPER_STATUS_CONFIRM=0
  HELPER_STATUS_RETIRE=0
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

# ── Default refusal ─────────────────────────────────────────────────────────
# Without --enable-stage-c every Stage C command must refuse: no helper call, no
# writer lock and no restart. The gate is checked before the writer lock is
# taken, so a disabled command cannot block a tenant's writer lock even briefly.
# The lifecycle lock is already held at that point, exactly as it is for every
# other darkirc-contact operation, so this asserts its presence rather than its
# absence.

VERBS=(begin-verification resume-verification confirm-verification retire-verification)

for verb in "${VERBS[@]}"; do
  reset_records
  if ( darkirc_contact_command "$verb" "$TENANT" --contact "$CONTACT" --json ) >/dev/null 2>&1; then
    fail "$verb succeeded without --enable-stage-c"
  fi
  assert_call_count 0
  assert_lock_count "$locks" 0
  assert_lock_count "$lifecycle" 1
  assert_lock_count "$restarts" 0
done

# A confirmed verdict is not a gate either: it still needs the explicit flag.
reset_records
if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip verified --attestation-in - --json ) >/dev/null 2>&1; then
  fail "a verified verdict bypassed the gate"
fi
assert_call_count 0
assert_lock_count "$locks" 0

# An environment variable must not open the gate either.
reset_records
if ( DARKIRC_VERIFICATION_ENABLED=true darkirc_contact_command begin-verification \
  "$TENANT" --contact "$CONTACT" --json ) >/dev/null 2>&1; then
  fail "an exported variable opened the Stage C gate"
fi
assert_call_count 0

# ── Gated dispatch ──────────────────────────────────────────────────────────
# With the flag, each operation must reach the writer lock and the attested
# helper, ask the helper to enable verification by name, and restart nothing.

reset_records
darkirc_contact_command begin-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json
assert_call_contains begin-verification
assert_call_contains --contact
assert_call_contains "$CONTACT"
assert_call_contains --enable-verification
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$lifecycle" 1
assert_lock_count "$restarts" 0

reset_records
darkirc_contact_command resume-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json
assert_call_contains resume-verification
assert_call_contains --enable-verification
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$restarts" 0

# A measured failure carries no attestation and nothing may reach the helper's
# stdin.
reset_records
darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip failed --enable-stage-c --json
assert_call_contains confirm-verification
assert_call_contains --round-trip
assert_call_contains failed
assert_call_lacks --attestation-in
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$restarts" 0
[[ ! -s "$stdin_capture" ]] || fail "a failed verdict sent bytes to the helper"

# A verified verdict carries the caller's evidence on stdin, and only there.
printf '{"schema":"lunarwing.darkirc.roundtrip.v1"}\n' >"$ATTESTATION"
reset_records
darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip verified --attestation-in - --enable-stage-c --json <"$ATTESTATION"
assert_call_contains --attestation-in
assert_call_contains -
assert_call_contains --enable-verification
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$restarts" 0
[[ -s "$stdin_capture" ]] || fail "the measured attestation never reached the helper"
grep -Fq 'lunarwing.darkirc.roundtrip.v1' "$stdin_capture" \
  || fail "the helper received something other than the measured attestation"

reset_records
darkirc_contact_command retire-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json
assert_call_contains retire-verification
assert_call_contains --enable-verification
assert_call_count 1
assert_lock_count "$locks" 1
assert_lock_count "$restarts" 0

# ── Argument refusals ───────────────────────────────────────────────────────
# Every refusal must happen before the helper is reached.

for verb in "${VERBS[@]}"; do
  reset_records
  if ( darkirc_contact_command "$verb" "$TENANT" --enable-stage-c --json ) >/dev/null 2>&1; then
    fail "$verb accepted a missing contact"
  fi
  assert_call_count 0
  assert_lock_count "$locks" 0
  assert_lock_count "$restarts" 0
done

# Only the two measured verdicts exist: there is no success flag.
for rejected in success ok Verified true healthy; do
  reset_records
  if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
    --round-trip "$rejected" --enable-stage-c --json ) >/dev/null 2>&1; then
    fail "confirm-verification accepted the verdict '$rejected'"
  fi
  assert_call_count 0
done

# A verified verdict without evidence is refused before the helper is reached.
# The writer lock is already held by then, which is harmless: nothing commits.
reset_records
if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip verified --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a verified verdict without evidence was accepted"
fi
assert_call_count 0
assert_lock_count "$locks" 1
assert_lock_count "$restarts" 0

# The evidence can only be stdin, never a path a caller chose.
reset_records
if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip verified --attestation-in "$ATTESTATION" --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "confirm-verification accepted an attestation path"
fi
assert_call_count 0
assert_lock_count "$locks" 0

# A measured failure carries no attestation at all.
reset_records
if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip failed --attestation-in - --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a failed verdict accepted an attestation"
fi
assert_call_count 0

# Only confirm-verification takes a verdict or evidence.
for verb in begin-verification resume-verification retire-verification; do
  reset_records
  if ( darkirc_contact_command "$verb" "$TENANT" --contact "$CONTACT" \
    --round-trip verified --enable-stage-c --json ) >/dev/null 2>&1; then
    fail "$verb accepted a verdict"
  fi
  assert_call_count 0
done

# Unknown arguments are refused.
reset_records
if ( darkirc_contact_command begin-verification "$TENANT" --contact "$CONTACT" \
  --rotate --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "begin-verification accepted an unknown argument"
fi
assert_call_count 0

# ── A refused helper fails the command ──────────────────────────────────────
# Through the real lock wrappers, which disable errexit around their callbacks.
# A refusal must return non-zero, restart nothing and print no success message.

reset_records
HELPER_STATUS_BEGIN=42
if ( darkirc_contact_command begin-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a refused begin-verification returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0

reset_records
HELPER_STATUS_BEGIN=42
output="$(darkirc_contact_command begin-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json 2>/dev/null || true)"
[[ "$output" != *"verification intent recorded"* ]] \
  || fail "a refused begin-verification printed a success message"

reset_records
HELPER_STATUS_RESUME=42
if ( darkirc_contact_command resume-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a refused resume-verification returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0

reset_records
HELPER_STATUS_CONFIRM=42
if ( darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip failed --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a refused confirm-verification returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0

reset_records
HELPER_STATUS_RETIRE=42
if ( darkirc_contact_command retire-verification "$TENANT" --contact "$CONTACT" \
  --enable-stage-c --json ) >/dev/null 2>&1; then
  fail "a refused retire-verification returned success"
fi
assert_call_count 1
assert_lock_count "$restarts" 0

# ── Local health is never Stage C evidence ──────────────────────────────────
# No Stage C operation may consult strict health or loaded-configuration
# evidence: a locally healthy daemon says nothing about the peer. Both stubs
# record into the order file, so a single entry proves a leak.

reset_records
darkirc_contact_command confirm-verification "$TENANT" --contact "$CONTACT" \
  --round-trip verified --attestation-in - --enable-stage-c --json <"$ATTESTATION"
[[ "$(grep -c '^health$' "$order" || true)" == 0 ]] \
  || fail "a Stage C confirmation consulted local health"
[[ "$(grep -c '^loaded-config$' "$order" || true)" == 0 ]] \
  || fail "a Stage C confirmation consulted loaded-configuration evidence"
assert_lock_count "$restarts" 0

# ── Both init models ────────────────────────────────────────────────────────
# Stage C contains no init-specific code: it reaches the tenant only through the
# attested helper, exactly as the Stage A and Stage B operations do, so systemd
# user units and OpenRC services are the same code path here.

dispatch="$TESTS_DIR/../mt-admin-lib/06-env-generation.sh"
[[ -r "$dispatch" ]] || fail "dispatch module not found at $dispatch"
if grep -nE 'systemctl|rc-service|rc-update' "$dispatch" | grep -F 'verification'; then
  fail "a Stage C operation grew an init-specific call"
fi

printf 'ALL TESTS PASSED\n'
