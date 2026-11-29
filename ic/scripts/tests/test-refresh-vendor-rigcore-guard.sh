#!/usr/bin/env bash
# Verify that rig-core refreshes use pristine upstream sources after WI#937.
# The old WI#292 marker/restore contract is gone: same-version refreshes and
# version bumps both succeed without a git restore. Generic vendor-set,
# staging, failure, patch-exemption and prune checks stay hermetic through a
# stub cargo vendor and a stub advisory gate.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="${REFRESH_VENDOR_SCRIPT:-$TEST_DIR/../refresh-vendor.sh}"
RIGCORE_TREE="${RIGCORE_TREE:-$TEST_DIR/../../vendor/rig-core}"
MARKER=LUNARWING_WI292_FINISH_REASON_PATCH

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
failures=0

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
check() {
  local label="$1"
  shift
  if "$@"; then pass "$label"; else fail "$label"; fi
}
not() { ! "$@"; }

check 'refresh-vendor.sh has no rig patch marker or restore contract' \
  not grep -Eq 'RIGCORE_MARKER|rigcore_|restored rig-core WI#292' "$SCRIPT"
check 'the committed rig-core tree has no WI#292 marker' \
  not grep -rq "$MARKER" "$RIGCORE_TREE"
check 'the retired rig patch README is absent' \
  [ ! -e "$RIGCORE_TREE/LUNARWING-PATCH.md" ]

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME='SweetieBot (autonomous)' GIT_AUTHOR_EMAIL=sweetiebot@lunarwing.org
export GIT_COMMITTER_NAME='SweetieBot (autonomous)' GIT_COMMITTER_EMAIL=sweetiebot@lunarwing.org
export CARGO_CALLS="$fixture/cargo-calls"

repo="$fixture/repo"
rig="$repo/ic/vendor/rig-core"
mkdir -p "$repo/ic/scripts" "$repo/.gitlab/scripts" "$fixture/bin" "$rig/src"
cp "$SCRIPT" "$repo/ic/scripts/refresh-vendor.sh"
printf '#!/usr/bin/env bash\necho "stub cargo-deny gate ok"\n' >"$repo/.gitlab/scripts/cargo-deny-check.sh"
printf 'pub fn upstream() {}\n' >"$rig/src/lib.rs"
printf '[package]\nname = "rig-core"\nversion = "0.44.0"\n' >"$rig/Cargo.toml"
printf '{"files":{},"package":"00"}\n' >"$rig/.cargo-checksum.json"
printf 'version = 4\n\n[[package]]\nname = "rig-core"\nversion = "0.44.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n' \
  >"$repo/ic/Cargo.lock"
git -c init.defaultBranch=main init -q "$repo"
git -C "$repo" add -A
git -C "$repo" commit -qm fixture
base="$(git -C "$repo" rev-parse HEAD)"

cat >"$fixture/bin/cargo" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CARGO_CALLS"
[[ -z "${STUB_VENDOR_FAIL_EARLY:-}" ]] || exit 101
rig=vendor/rig-core
printf 'pub fn freshly_vendored() {}\n' >"$rig/src/lib.rs"
if [[ -n "${STUB_VENDOR_VERSION:-}" ]]; then
  printf '[package]\nname = "rig-core"\nversion = "%s"\n' "$STUB_VENDOR_VERSION" >"$rig/Cargo.toml"
  printf 'pub fn new_upstream_file() {}\n' >"$rig/src/new_upstream_file.rs"
fi
exit "${STUB_VENDOR_EXIT:-0}"
SH
chmod +x "$fixture/bin/cargo"

out=""
status=0
run_refresh() {
  : >"$CARGO_CALLS"
  if out="$(cd "$repo/ic" && PATH="$fixture/bin:$PATH" bash scripts/refresh-vendor.sh 2>&1)"; then
    status=0
  else
    status=$?
  fi
}
run_refresh_prune() {
  : >"$CARGO_CALLS"
  if out="$(cd "$repo/ic" && PATH="$fixture/bin:$PATH" bash scripts/refresh-vendor.sh --prune-removed 2>&1)"; then
    status=0
  else
    status=$?
  fi
}
reset_fixture() {
  git -C "$repo" reset -q --hard "$base"
  git -C "$repo" clean -qfdx
}
output_has() { [[ "$out" == *"$1"* ]]; }
output_lacks() { [[ "$out" != *"$1"* ]]; }
exited_ok() { [[ "$status" -eq 0 ]]; }
exited_with() { [[ "$status" -eq "$1" ]]; }
exited_nonzero() { [[ "$status" -ne 0 ]]; }
cargo_ran() { [[ -s "$CARGO_CALLS" ]]; }
cargo_skipped() { [[ ! -s "$CARGO_CALLS" ]]; }
staging_gone() { ! compgen -G "$repo/ic/vendor/.vendor-staging*" >/dev/null; }

run_refresh
check 'same-version refresh exits 0' exited_ok
check 'cargo vendor ran once with --locked --no-delete' \
  grep -qx 'vendor --locked --no-delete vendor' "$CARGO_CALLS"
check 'vendor set check ran' output_has 'vendor set matches synced Cargo.lock files'
check 'advisory gate ran' output_has 'stub cargo-deny gate ok'
check 'fresh upstream source is retained' grep -q 'freshly_vendored' "$rig/src/lib.rs"
check 'same-version refresh has no patch restore' output_lacks 'restored rig-core'

reset_fixture
STUB_VENDOR_VERSION=0.45.0 run_refresh
check 'version bump exits 0' exited_ok
check 'version bump retains the new manifest version' grep -q '0.45.0' "$rig/Cargo.toml"
check 'version bump retains new upstream files' [ -f "$rig/src/new_upstream_file.rs" ]
check 'version bump has no patch refusal' output_lacks 'NEW version'

reset_fixture
STUB_VENDOR_EXIT=101 run_refresh
check 'failed cargo vendor keeps its status' exited_with 101
check 'failed refresh leaves freshly vendored sources for inspection' \
  grep -q 'freshly_vendored' "$rig/src/lib.rs"
check 'failed refresh does not claim a patch restore' output_lacks 'restored rig-core'

reset_fixture
STUB_VENDOR_FAIL_EARLY=1 run_refresh
check 'early cargo failure keeps its status' exited_with 101
check 'early failure leaves the original source intact' grep -q 'pub fn upstream' "$rig/src/lib.rs"
check 'early failure has no restore message' output_lacks 'restored rig-core'

reset_fixture
mkdir -p "$repo/ic/vendor/.vendor-stagingAbC123/serde-1.0.0"
: >"$repo/ic/vendor/.vendor-stagingAbC123/serde-1.0.0/Cargo.toml"
run_refresh
check 'stale staging dirs do not fail the refresh' exited_ok
check 'stale staging dirs are reported' output_has 'left behind by an interrupted cargo vendor run'
check 'stale staging dirs are removed' staging_gone

reset_fixture
mkdir -p "$repo/ic/vendor/patched-crate"
printf '[package]\nname = "patched-crate"\nversion = "1.0.0"\n' >"$repo/ic/vendor/patched-crate/Cargo.toml"
printf '[workspace]\n\n[patch.crates-io]\npatched-crate = { path = "patches/patched-crate" }\n' >"$repo/ic/Cargo.toml"
run_refresh
check 'a [patch.crates-io] crate is not a stray' exited_ok
printf '[workspace]\n' >"$repo/ic/Cargo.toml"
run_refresh
check 'the same crate without a patch entry is a stray' exited_nonzero
check 'the stray is reported as lockfile drift' output_has 'lockfiles drifted'

reset_fixture
mkdir -p "$repo/ic/vendor/patched-crate" "$repo/ic/vendor/libsignal-protocol"
printf '[package]\nname = "patched-crate"\nversion = "1.0.0"\n' >"$repo/ic/vendor/patched-crate/Cargo.toml"
printf '[package]\nname = "libsignal-protocol"\nversion = "0.1.0"\n' >"$repo/ic/vendor/libsignal-protocol/Cargo.toml"
printf '[workspace]\n' >"$repo/ic/Cargo.toml"
run_refresh
check 'without --prune-removed the stray fails the refresh' exited_nonzero
check 'without --prune-removed the stray remains' [ -d "$repo/ic/vendor/patched-crate" ]
run_refresh_prune
check '--prune-removed completes' exited_ok
check '--prune-removed removes the stray' [ ! -e "$repo/ic/vendor/patched-crate" ]
check '--prune-removed keeps the libsignal path dependency' [ -d "$repo/ic/vendor/libsignal-protocol" ]
check '--prune-removed is not forwarded to cargo vendor' \
  grep -qx 'vendor --locked --no-delete vendor' "$CARGO_CALLS"
check 'the set check passes after the prune' output_has 'vendor set matches synced Cargo.lock files'

if ((failures > 0)); then
  printf '%d refresh-vendor rig-core guard check(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'All refresh-vendor rig-core guard checks passed\n'
