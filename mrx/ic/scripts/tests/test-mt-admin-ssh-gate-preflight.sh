#!/usr/bin/env bash
# WI#1138: mt-admin runs from the operator checkout but builds every worker
# image from the tenant checkout at the TARGET ref, so a build gate that landed
# after the tag is applied to an image built from the tag — and the tag cannot
# satisfy it. Measured: upgrading to v2.2.3.1 from v2.2.2.0 died at the pebble
# candidate after minutes of building, because the operator checkout carried the
# WI#1089 ssh gate while v2.2.3.1's pebble image ships no ssh client.
#
# This pins the operator-checkout-newer-than-target configuration end to end
# through the REAL build_candidate_workers: the refusal must land before the
# first lane build, name the gate and the commit that introduced it, leave no
# candidate lane recorded, and never weaken the gate for a target that does
# ship the client. No live container runtime is used.
# shellcheck disable=SC2034  # fixture state is consumed by sourced helpers.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"
export INIT_SYSTEM=systemd

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
export TMPDIR="$fixture"
failures=0
pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

# ── fixture repos ────────────────────────────────────────────────────────────
# operator: carries the gate commit and an ssh-client Dockerfile on top of it.
# tenant:   a clone parked at the parent of the gate commit — the exact
#           "operator checkout newer than target ref" shape that produced the
#           dead zone.
git_fixture() { git -C "$1" -c user.name=fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false "${@:2}"; }
make_repo() {  # <dir>
  mkdir -p "$1/pebble4lunarwing" "$1/opencode4lunarwing"
  printf 'FROM scratch\nRUN apt-get install -y git curl\n' >"$1/pebble4lunarwing/Dockerfile"
  printf 'FROM scratch\nRUN apt-get install -y openssh-client\n' >"$1/opencode4lunarwing/Dockerfile"
  git_fixture "$1" init -q
  git_fixture "$1" add -A
  git_fixture "$1" commit -qm 'pre-gate: no pebble ssh client'
}
operator_root="$fixture/operator"
tenant_root="$fixture/tenant"
make_repo "$operator_root"
pre_gate_rev="$(git -C "$operator_root" rev-parse HEAD)"

# The gate commit: it must both add the ssh client AND record itself in the
# operator's gate map, exactly as the shipped tree does for pebble.
printf 'FROM scratch\nRUN apt-get install -y git curl openssh-client\n' >"$operator_root/pebble4lunarwing/Dockerfile"
git_fixture "$operator_root" commit -qam 'item-1089: install ssh client in pebble worker'
gate_rev="$(git -C "$operator_root" rev-parse HEAD)"
git clone -q "$operator_root" "$tenant_root"
git -C "$tenant_root" checkout -q "$pre_gate_rev"
LUNARWING_ROOT="$operator_root"
# shellcheck disable=SC2154  # subscript is the lane name the gate map is keyed by
WORKER_SSH_CLIENT_GATE_COMMITS[pebble]="$gate_rev"

# ── stubs ────────────────────────────────────────────────────────────────────
events="$fixture/events"
say_log="$fixture/say.log"
: >"$events"
: >"$say_log"
say() { printf '%s\n' "$*" >>"$say_log"; }
# The marker dir is root-owned in production; a non-root harness cannot chown it.
install() { command mkdir -p "${!#}"; }
tenant_lw_root() { printf '%s\n' "$tenant_root"; }
tenant_state_dir() { printf '%s/state' "$fixture"; }
mkdir -p "$fixture/state"
TENANT_LIFECYCLE_LOCK_DIR="$fixture/locks"
export TENANT_LIFECYCLE_LOCK_DIR
export LUNARWING_MT_CANDIDATE_LANES_FILE="$fixture/candidate-lanes"
export LUNARWING_MT_CANDIDATE_SANDBOX_FILE="$fixture/candidate-sandbox"
export LUNARWING_MT_SANDBOX_IMAGE_STATUS_FILE="$fixture/sandbox-status"
ensure_container_runtime() { :; }
clear_sandbox_image_status() { :; }
clear_promote_rollback() { :; }
build_candidate_sandbox_image() { return 0; }
# A lane build would be the wasted work this preflight exists to prevent, so
# any call is a failure of the preflight, not a stubbed success.
build_candidate_worker() { printf 'build %s\n' "$2" >>"$events"; return 0; }

capture() {  # <cmd...> — run in a subshell so `die` cannot end the harness
  local output rc=0
  : >"$say_log"
  set +e
  output="$( ( "$@" ) 2>&1 )"
  rc=$?
  set -e
  output+=$'\n'"$(<"$say_log")"
  OUTPUT="$output"
  RC="$rc"
}

# ── 1. the dead zone: target predates the gate ───────────────────────────────
capture build_candidate_workers scootaloo false false false true false '' false never "$pre_gate_rev"
if [[ "$RC" -eq 0 ]]; then
  fail "a target that predates the ssh gate was accepted"
elif ! grep -Fq "WI#1089 ssh gate" <<<"$OUTPUT"; then
  fail "refusal did not name the WI#1089 ssh gate: $OUTPUT"
elif ! grep -Fq "$gate_rev" <<<"$OUTPUT"; then
  fail "refusal did not name the ref that introduced the gate: $OUTPUT"
elif ! grep -Fq "pebble" <<<"$OUTPUT"; then
  fail "refusal did not name the offending lane: $OUTPUT"
elif ! grep -Fq "was not stopped" <<<"$OUTPUT"; then
  fail "refusal did not report the tenant-safe state: $OUTPUT"
elif [[ -s "$events" ]]; then
  fail "a lane build ran before the refusal: $(<"$events")"
elif [[ -s "$LUNARWING_MT_CANDIDATE_LANES_FILE" ]]; then
  fail "refusal left candidate state behind: $(<"$LUNARWING_MT_CANDIDATE_LANES_FILE")"
else
  pass "an upgrade target that predates the ssh gate is refused before any lane build"
fi

# ── 2. a target that ships the client is untouched ───────────────────────────
: >"$events"
capture build_candidate_workers scootaloo false false false true false '' false never "$gate_rev"
if [[ "$RC" -ne 0 ]]; then
  fail "a target that ships the ssh client was refused (rc=$RC): $OUTPUT"
elif [[ "$(<"$events")" != "build pebble" ]]; then
  fail "a buildable target did not reach its lane build: $(<"$events")"
else
  pass "a target that ships the ssh client still builds"
fi

# ── 3. the gate still fires for a buildable target ───────────────────────────
# The preflight must not swallow the build-time smoke: the lane builder is the
# one that fails, and its failure must still be fatal.
: >"$events"
build_candidate_worker() { printf 'build %s\n' "$2" >>"$events"; return 1; }
capture build_candidate_workers scootaloo false false false true false '' false never "$gate_rev"
if [[ "$RC" -eq 0 ]]; then
  fail "a failing lane build was swallowed for a buildable target"
elif ! grep -Fq "pebble worker image candidate build failed" <<<"$OUTPUT"; then
  fail "a failing lane build lost its own diagnostic: $OUTPUT"
else
  pass "the build-time gate still fails a buildable target whose lane build fails"
fi
build_candidate_worker() { printf 'build %s\n' "$2" >>"$events"; return 0; }

# ── 4. lanes outside the ssh-agent matrix are never preflighted ─────────────
: >"$events"
capture build_candidate_workers scootaloo false true false false false '' false never "$pre_gate_rev"
if [[ "$RC" -ne 0 ]]; then
  fail "a lane outside the ssh-agent matrix was refused (rc=$RC): $OUTPUT"
elif [[ "$(<"$events")" != "build kimi" ]]; then
  fail "a lane outside the matrix did not build: $(<"$events")"
else
  pass "lanes outside the ssh-agent matrix are not gated"
fi

# ── 5. an unreadable target cannot prove anything, so the build gate rules ───
# Fail-safe: warn and continue, never treat an unknown revision as a pass that
# skips the build-time smoke, and never refuse a build the operator asked for.
: >"$events"
capture build_candidate_workers scootaloo false false false true false '' false never "$fixture/nope"
if [[ "$RC" -ne 0 ]]; then
  fail "an unresolvable target revision refused a build (rc=$RC): $OUTPUT"
elif ! grep -Fq "cannot preflight" <<<"$OUTPUT"; then
  fail "an unresolvable target revision did not warn: $OUTPUT"
elif [[ "$(<"$events")" != "build pebble" ]]; then
  fail "an unresolvable target revision skipped the lane build: $(<"$events")"
else
  pass "an unreadable target revision warns and leaves the build gate in charge"
fi

# ── 6. an operator checkout without the gate commit cannot preflight ────────
# The gate commit is unreadable in the operator checkout; ancestry is unprovable
# either way, so the same fail-safe applies.
: >"$events"
WORKER_SSH_CLIENT_GATE_COMMITS[pebble]="0000000000000000000000000000000000000000"
capture build_candidate_workers scootaloo false false false true false '' false never "$pre_gate_rev"
if [[ "$RC" -ne 0 ]]; then
  fail "an unknown gate commit refused a build (rc=$RC): $OUTPUT"
elif [[ "$(<"$events")" != "build pebble" ]]; then
  fail "an unknown gate commit skipped the lane build: $(<"$events")"
else
  pass "an operator checkout without the gate commit leaves the build gate in charge"
fi

# ── 7. no target and no selected commit: the tenant checkout HEAD decides ───
# The direct lane verbs pass neither, so the preflight must read the tenant
# checkout the lane builders archive from.
: >"$events"
WORKER_SSH_CLIENT_GATE_COMMITS[pebble]="$gate_rev"
capture build_candidate_workers scootaloo false false false true false
if [[ "$RC" -eq 0 ]]; then
  fail "a tenant checkout parked before the gate commit was accepted"
elif ! grep -Fq "$pre_gate_rev" <<<"$OUTPUT"; then
  fail "refusal did not name the tenant checkout revision: $OUTPUT"
elif [[ -s "$events" ]]; then
  fail "a lane build ran before the refusal: $(<"$events")"
else
  pass "the tenant checkout HEAD is used when no target commit is selected"
fi

if [[ "$failures" -ne 0 ]]; then
  printf '%s failure(s)\n' "$failures" >&2
  exit 1
fi
printf 'all WI#1138 ssh gate preflight checks passed\n'
