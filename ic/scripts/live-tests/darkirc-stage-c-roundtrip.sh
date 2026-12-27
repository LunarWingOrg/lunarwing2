#!/usr/bin/env bash
# Isolated Stage C round-trip operator harness. Never run from CI, never a
# production tenant. The driver sees an empty /home in a private mount
# namespace, independent of the host's tenant names and prior exchanges.
#
# This harness is test-only and stays test-only. The shipped helper and mt-admin
# do carry the Stage C verbs now, but every one of them refuses unless the
# invocation enables it: `--assert-stage-c-gated` proves that default refusal and
# the gated dispatch, and `--assert-no-stage-c-promotion` proves the library grew
# no entry point that bypasses the caller-measured verdict.

# The operator clears the environment. Its private bin directory contains
# the sudo shim but no Python, so only these two system directories count.
stage_c_loader_available() {
  /usr/bin/env -i PATH=/usr/bin:/bin python3 -I -c 'import tomllib'
}

# The offline loader regression sources only the probe, even on CI as root.
[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

set -uo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
IC_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
DRIVER_TEST="darkirc_stage_c_roundtrip"
GATE_TEST="test-darkirc-stage-c-gate.sh"
DEFAULT_TASKSET="0-11"
DEFAULT_JOBS=12
RUN_DIR=""
unset LUNARWING_DARKIRC_STAGE_C_SANDBOX

usage() {
  cat >&2 <<'USAGE'
Usage: darkirc-stage-c-roundtrip.sh [options]

  --assert-stage-c-gated        prove default refusal and correct gated dispatch
  --assert-no-stage-c-promotion check the library for a promotion shortcut
  --keep                        retain the disposable namespace artifacts
  --taskset CPUSET              taskset CPU list (default: 0-11)
  --jobs N                      cargo jobs (default: 12)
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

# Cargo calls this script as its native test runner, after building the driver
# and setting LD_LIBRARY_PATH. No checkout, Cargo or rustup is needed once the
# namespace hides /home.
run_driver() {
  local tmp home_root
  home_root="$(realpath -e /home)" || die "cannot resolve /home"
  tmp="$(realpath -- "${TMPDIR:-/tmp}")" || die "cannot resolve the temporary directory"
  case "$tmp" in "$home_root"|"$home_root"/*) tmp=/tmp ;; esac
  RUN_DIR="$(mktemp -d "$tmp/lunarwing-darkirc-stage-c.XXXXXX")" \
    || die "could not create a disposable work directory"
  local prior_state=stage-c-success-a/lunarwing/state/darkirc/key-exchange
  mkdir -p "$RUN_DIR/home" "$RUN_DIR/prior/$prior_state" \
    || die "could not prepare the synthetic homes"
  # Keep the operator scripts and both exact Cargo artifacts available even
  # when the checkout and target directory disappear behind the private home.
  mkdir -p "$RUN_DIR/scripts/ic-infrastructure-health-check" || die "could not prepare mt-admin"
  cp "$IC_DIR/../ic-infrastructure-health-check/openrc-proxy-unit-contract.sh" \
    "$RUN_DIR/scripts/ic-infrastructure-health-check/" || die "could not stage OpenRC contract"
  cp -R "$IC_DIR/scripts/mt-admin-lib" "$IC_DIR/scripts/lunarwing-mt-admin.sh" \
    "$IC_DIR/scripts/lunarwing-darkirc-exec.sh" "$IC_DIR/scripts/tests/fixtures"/darkirc-{init.sh,loader.py} \
    "$SCRIPT_DIR/darkirc-stage-c-operator.sh" "$RUN_DIR/scripts/" || die "could not stage mt-admin"
  cp -- "${STAGE_C_HELPER:?}" "$RUN_DIR/isolated-helper" || die "could not stage test helper"
  cp -- "${STAGE_C_RELEASE_HELPER:?}" "$RUN_DIR/release-helper" || die "could not stage shipped helper"
  printf 'synthetic prior state\n' > "$RUN_DIR/prior/$prior_state/ledger.json" \
    || die "could not seed the synthetic tenant"

  # shellcheck disable=SC2016  # expanded only inside the private namespace
  # Loader processes span separate operator commands. A private PID namespace
  # guarantees teardown with the driver, including on a failed assertion.
  unshare --user --map-root-user --mount --propagation private --pid --fork --mount-proc bash -euc '
    run=$1
    home_root=$2
    binary=$(realpath -e -- "$3")
    shift 3
    cd "$run"

    # Pin the exact executable Cargo selected, plus any runtime library paths
    # that would disappear with a home-based target directory or toolchain.
    : > driver
    mount --bind "$binary" driver
    IFS=: read -ra libs <<< "${LD_LIBRARY_PATH:-}"
    for i in "${!libs[@]}"; do
      [[ -d ${libs[i]} ]] || continue
      path=$(realpath -- "${libs[i]}")
      if [[ $path == "$home_root"/* ]]; then
        mkdir "lib-$i"
        mount --bind "$path" "lib-$i"
        libs[i]="$run/lib-$i"
      else
        libs[i]=$path
      fi
    done
    IFS=:
    export LD_LIBRARY_PATH="${libs[*]}"

    # Regression control: the success case already has a synthetic tenant in
    # the preceding home. A copy-on-write overlay over it would still see it.
    mount --bind prior /home
    [[ /home -ef prior && -d /home/stage-c-success-a ]]
    mount --bind home /home
    [[ /home -ef home && ! -e /home/stage-c-success-a ]]
    echo "PASS: the driver home hides the pre-existing synthetic tenant"
    export LUNARWING_DARKIRC_STAGE_C_SANDBOX=1
    mkdir /home/.stage-c
    mount -t tmpfs -o mode=0700 tmpfs /home/.stage-c
    bash scripts/darkirc-stage-c-operator.sh setup
    exec ./driver "$@"
  ' bash "$RUN_DIR" "$home_root" "$@" || die "could not isolate or run the Stage C driver"
}

[[ "$EUID" -ne 0 ]] || die "run as an unprivileged user, never root"
if [[ "${1:-}" == --cargo-runner ]]; then
  shift
  run_driver "$@"
  exit 0
fi

MODE="run"
TASKSET_CPUS="$DEFAULT_TASKSET"
JOBS="$DEFAULT_JOBS"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --assert-stage-c-gated) MODE="gated"; shift ;;
    --assert-no-stage-c-promotion) MODE="promotion"; shift ;;
    --keep) export LUNARWING_DARKIRC_STAGE_C_KEEP=1; shift ;;
    --taskset) [[ $# -ge 2 ]] || usage; TASKSET_CPUS="$2"; shift 2 ;;
    --jobs) [[ $# -ge 2 ]] || usage; JOBS="$2"; shift 2 ;;
    --list) MODE="list"; shift ;;
    -h|--help) usage ;;
    *) usage ;;
  esac
done

[[ "$JOBS" =~ ^([1-9]|1[0-2])$ ]] || die "--jobs must be between 1 and 12"
cpu='([0-9]|1[01])'
[[ "$TASKSET_CPUS" =~ ^$cpu(-$cpu)?(,$cpu(-$cpu)?)*$ ]] || die "--taskset must stay within 0-11"

# The library must not have grown a Stage C entry point that bypasses the
# caller-measured verdict.
assert_no_stage_c_promotion() {
  [[ -r "$IC_DIR/src/darkirc_key_manager.rs" ]] || die "key manager source not found"
  awk '/pub fn (apply|promote)_verification/ { exit 1 }' \
    "$IC_DIR/src/darkirc_key_manager.rs" || die "key manager promotion shortcut check failed"
  pass "the key manager exposes no entry point that bypasses a measured verdict"
}

# The shipped surface must refuse by default and dispatch correctly when asked.
assert_stage_c_gated() {
  local gate_test="$IC_DIR/scripts/tests/$GATE_TEST"
  [[ -r "$gate_test" ]] || die "gate harness not found at $gate_test"
  bash "$gate_test" || die "the Stage C gate harness reported a failure"
  pass "mt-admin refuses Stage C by default and dispatches gated commands to the helper"
}

case "$MODE" in
  gated)
    assert_stage_c_gated
    exit 0
    ;;
  promotion)
    assert_no_stage_c_promotion
    exit 0
    ;;
  list)
    awk '
      /^#\[test\]/ { test_case = 1 }
      /^fn / && test_case { sub(/\(.*/, "", $2); print $2; test_case = 0; count++ }
      END { if (!count) exit 1 }
    ' "$IC_DIR/tests/${DRIVER_TEST}.rs" "$IC_DIR/tests/darkirc_stage_c/operator.rs" \
      || die "could not list driver tests"
    exit 0
    ;;
esac

assert_no_stage_c_promotion
assert_stage_c_gated

stage_c_loader_available || die "the isolated loader requires Python 3.11+ with tomllib on PATH=/usr/bin:/bin"
for command in cargo rustc taskset unshare mount realpath jq flock sha256sum install; do
  command -v "$command" >/dev/null 2>&1 || die "missing required tool: $command"
done

cd "$IC_DIR" || die "cannot enter $IC_DIR"
host="$(rustc -vV | awk '/^host:/ {print $2}')" || die "cannot determine Rust host"
[[ -n "$host" ]] || die "missing Rust host"
printf 'Building the Stage C driver and running it with a disposable /home\n'
# Select the actual compiler artifacts rather than guessing hashed filenames
# or accepting a helper override from the environment.
artifacts="$(CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 taskset -c "$TASKSET_CPUS" \
  cargo test -j"$JOBS" --test darkirc_stage_c_helper --no-run --message-format=json-render-diagnostics \
  | jq -c 'select(.reason == "compiler-artifact" and .executable) | {name:.target.name,executable}')" \
  || die "could not compile the Stage C helpers"
STAGE_C_HELPER="$(jq -er 'select(.name == "darkirc_stage_c_helper").executable' <<<"$artifacts")" \
  || die "missing isolated helper"
STAGE_C_RELEASE_HELPER="$(jq -er 'select(.name == "lunarwing-darkirc-key-helper").executable' <<<"$artifacts")" \
  || die "missing shipped helper"
export STAGE_C_HELPER STAGE_C_RELEASE_HELPER
CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 taskset -c "$TASKSET_CPUS" \
  cargo test -j"$JOBS" --test "$DRIVER_TEST" \
  --config "target.$host.runner=['bash','scripts/live-tests/darkirc-stage-c-roundtrip.sh','--cargo-runner']" \
  -- --ignored --nocapture --test-threads=1 || die "the Stage C driver reported a failure"

pass "isolated Stage C round-trip driver: every case passed"
pass "the shipped Stage C surface stayed disabled and correctly gated"
