#!/usr/bin/env bash
# Isolated Stage C round-trip operator harness. Never run from CI, never a
# production tenant. It builds a disposable /home overlay inside a private
# mount namespace and runs the ignored Stage C driver tests against it, so no
# real tenant state can be read or written.
#
# This harness is test-only. It adds no Stage C verb to the attested helper or
# to mt-admin: the production command surface is unchanged, and
# `--assert-no-stage-c-surface` proves that.
set -uo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
IC_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
DRIVER_TEST="darkirc_stage_c_roundtrip"
DEFAULT_TASKSET="0-17"
DEFAULT_JOBS=18
RUN_DIR=""

usage() {
  cat >&2 <<'USAGE'
Usage: darkirc-stage-c-roundtrip.sh [options]

  --assert-no-stage-c-surface   only check that the shipped helper exposes no
                                Stage C verb, then exit
  --keep                        retain the disposable namespace artifacts
  --taskset CPUSET              taskset CPU list (default: 0-17)
  --jobs N                      cargo jobs (default: 18)
  --list                        list the driver tests and exit
  -h, --help                    this message

Run as an unprivileged user. No root, no tenant account, no daemon and no
network listener is required: both synthetic peers are real x25519 keypairs
driven through the public key-manager API inside the namespace.
USAGE
  exit 2
}

die() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

pass() {
  printf 'PASS: %s\n' "$*"
}

cleanup() {
  if [[ -n "$RUN_DIR" && -d "$RUN_DIR" ]]; then
    if [[ "${LUNARWING_DARKIRC_STAGE_C_KEEP:-0}" == 1 ]]; then
      printf 'Retained disposable artifacts at %s\n' "$RUN_DIR" >&2
    else
      rm -rf -- "$RUN_DIR"
    fi
  fi
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

MODE="run"
TASKSET_CPUS="$DEFAULT_TASKSET"
JOBS="$DEFAULT_JOBS"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --assert-no-stage-c-surface) MODE="surface"; shift ;;
    --keep) export LUNARWING_DARKIRC_STAGE_C_KEEP=1; shift ;;
    --taskset) [[ $# -ge 2 ]] || usage; TASKSET_CPUS="$2"; shift 2 ;;
    --jobs) [[ $# -ge 2 ]] || usage; JOBS="$2"; shift 2 ;;
    --list) MODE="list"; shift ;;
    -h|--help) usage ;;
    *) usage ;;
  esac
done

[[ "${EUID:-$(id -u)}" -ne 0 ]] || die "run as an unprivileged user, never root"
[[ "$JOBS" =~ ^[0-9]+$ && "$JOBS" -ge 1 ]] || die "--jobs must be a positive integer"
for command in cargo taskset unshare python3 mount stat; do
  command -v "$command" >/dev/null 2>&1 || die "missing required tool: $command"
done

# The production command surface must stay free of Stage C verbs. The helper
# is the only binary that may touch tenant key state, so its dispatch table is
# the authoritative place to look.
assert_no_stage_c_surface() {
  local helper="$IC_DIR/src/bin/lunarwing-darkirc-key-helper/unix.rs"
  local mt_admin="$IC_DIR/scripts/lunarwing-mt-admin.sh"
  [[ -r "$helper" ]] || die "attested helper source not found at $helper"
  [[ -r "$mt_admin" ]] || die "mt-admin not found at $mt_admin"

  local verb
  for verb in begin-verification confirm-verification retire-verification \
    verification begin-verify confirm-verify retire-verify peer-verify; do
    if grep -qE "^\s+\"${verb}\" =>" "$helper"; then
      die "the attested helper exposes a Stage C verb: ${verb}"
    fi
    if grep -qE "^\s*(darkirc-contact|${verb})\b.*${verb}" "$mt_admin" 2>/dev/null; then
      die "mt-admin references a Stage C verb: ${verb}"
    fi
  done

  # mt-admin must not dispatch any Stage C subcommand either.
  if grep -qE "^\s*(begin|confirm|retire)-verification\)" "$mt_admin"; then
    die "mt-admin dispatches a Stage C subcommand"
  fi

  # And the library must not have grown a Stage C entry point that bypasses the
  # caller-measured verdict.
  if grep -qE "pub fn (apply|promote)_verification" \
    "$IC_DIR/src/darkirc_key_manager.rs"; then
    die "the key manager exposes a verification promotion shortcut"
  fi
  pass "the shipped helper and mt-admin expose no Stage C command"
}

case "$MODE" in
  surface)
    assert_no_stage_c_surface
    exit 0
    ;;
  list)
    grep -nE '^fn [a-z_]+\(\) -> DriverResult' \
      "$IC_DIR/tests/${DRIVER_TEST}.rs" | sed 's/^/driver: /'
    exit 0
    ;;
esac

assert_no_stage_c_surface

RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/lunarwing-darkirc-stage-c.XXXXXX")" \
  || die "could not create a disposable work directory"
mkdir -p "$RUN_DIR/upper" "$RUN_DIR/work" || die "could not prepare the overlay"
chmod 0700 "$RUN_DIR" "$RUN_DIR/upper" "$RUN_DIR/work"

printf 'Building the Stage C driver (test binary only, no release build)\n'
if ! (cd "$IC_DIR" && taskset -c "$TASKSET_CPUS" \
  cargo test -j"$JOBS" --test "$DRIVER_TEST" --no-run 2>&1 | tail -40); then
  die "the Stage C driver did not compile"
fi

printf 'Running the Stage C driver inside a disposable /home overlay\n'
# The namespace keeps the real /home untouched: the overlay copies the lower
# directory and every write lands in the throwaway upper layer.
# shellcheck disable=SC2016  # the inner script is expanded by the inner shell
if ! unshare --user --map-root-user --mount sh -c '
  set -eu
  mount -t overlay overlay \
    -o "lowerdir=/home,upperdir=$1/upper,workdir=$1/work" /home
  umask 077
  cd "$2"
  LUNARWING_DARKIRC_STAGE_C_SANDBOX=1 \
    taskset -c "$3" cargo test -j"$4" --test "$5" -- --ignored --nocapture \
    --test-threads=1
' sh "$RUN_DIR" "$IC_DIR" "$TASKSET_CPUS" "$JOBS" "$DRIVER_TEST"; then
  die "the Stage C driver reported a failure"
fi

pass "isolated Stage C round-trip driver: every case passed"
pass "no Stage C command was added to the shipped helper or mt-admin"
