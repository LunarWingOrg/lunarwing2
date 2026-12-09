#!/usr/bin/env bash
# WI#1085/#1099: installed extension artifact provenance, refresh and drift
# shellcheck disable=SC2034 # fixture contract: read by extension_artifacts_write
# detection. Exercises the mt-admin-lib/18-extension-artifacts.sh helpers on a
# fixture tenant state, with the `shell` tool as the motivating artifact: a
# shell component built by the 2.2.2 release (e484a026) inside a checkout that
# has moved to 2.2.4, with no change to the shell source itself.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
LIB_DIR="$SCRIPTS_DIR/mt-admin-lib"
# shellcheck source=../mt-admin-lib/00-common.sh
source "$LIB_DIR/00-common.sh"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$LIB_DIR/18-extension-artifacts.sh"

darkirc_validate_root_owned_directory() { [[ -d "$1" && ! -L "$1" ]]; }
eval "$(sed -n '/^darkirc_path_components_safe()/,/^}/p' "$LIB_DIR/05-tenant-build.sh")"
eval "$(sed -n '/^write_tenant_file_atomic()/,/^}/p; /^tenant_jq()/,/^}/p; /^tenant_cat()/,/^}/p; /^tenant_chmod()/,/^}/p' "$LIB_DIR/06-env-generation.sh")"

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-extension-artifacts.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_contains() { [[ "$1" == *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }

say() { printf '%s\n' "$*"; }
die() { printf 'die: %s\n' "$*" >&2; exit 1; }
EXTENSION_ARTIFACTS_TENANT="$(id -un)"
if [[ "$EUID" == 0 ]]; then
  chmod 755 "$ROOT"
  sudo() {
    [[ "$1" == -u && "$2" == nobody ]] || return 1
    shift 2
    runuser -u nobody -- "$@"
  }
  darkirc_validate_root_owned_directory() { return 0; }
  saved_writer="$(declare -f extension_artifacts_write)"
  eval "${saved_writer/extension_artifacts_write/real_extension_artifacts_write}"
  extension_artifacts_write() {
    chown -hR nobody "$1"
    real_extension_artifacts_write "$@"
  }
fi

state="$ROOT/state"
repo="$ROOT/ic"
mkdir -p "$state/tools" "$state/channels" "$repo/registry/tools" "$repo/registry/channels"
chmod 755 "$state/tools" "$state/channels"

# Tenant checkout at release 2.2.4; the committed release is 2.2.2.
cat >"$repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML

# Registry baseline shipped with the checkout.
cat >"$repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4"}
JSON
cat >"$repo/registry/channels/xmpp.json" <<'JSON'
{"name":"xmpp","version":"0.1.28"}
JSON

# Installed artifacts. The shell artifact is the subject: it ships its own
# build-time version, which is the artifact's identity, not the daemon's.
printf 'shell component\n' >"$state/tools/shell-tool.wasm"
cat >"$state/tools/shell-tool.capabilities.json" <<'JSON'
{"version":"2.2.4","wit_version":"0.3.0"}
JSON
printf 'xmpp channel\n' >"$state/channels/xmpp.wasm"
cat >"$state/channels/xmpp.capabilities.json" <<'JSON'
{"version":"0.1.28","wit_version":"0.3.0"}
JSON
# Unrelated tenant state a refresh must never touch (channel credentials).
printf 'auth-token\n' >"$state/tools/unrelated-tenant-config"
before_config="$(cat "$state/tools/unrelated-tenant-config")"

# --- Root reads a tenant-owned checkout through a scoped safe.directory ---
# mt-admin runs as root; the tenant checkout is tenant-owned, so a bare
# `git rev-parse` is refused as dubious ownership and the commit would be
# recorded as "unknown", silently disabling commit-lag detection.
real_git="$(command -v git)"
mkdir -p "$ROOT/bin"
cat >"$ROOT/bin/git" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GIT_ARGV_LOG"
exec "$REAL_GIT" "$@"
STUB
chmod +x "$ROOT/bin/git"
mkdir -p "$repo/.git"
GIT_ARGV_LOG="$ROOT/git-argv.log" REAL_GIT="$real_git" PATH="$ROOT/bin:$PATH"   extension_source_commit "$repo" >/dev/null
assert_contains "$(cat "$ROOT/git-argv.log")" "safe.directory=$repo" \
  "the checkout commit is read with a scoped safe.directory"
rm -rf "$repo/.git"

# --- A fresh record captures artifact identity, not the daemon version ---
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
record="$(extension_artifacts_file "$state")"
assert_eq "$(jq -r '.release' "$record")" "2.2.4" "record carries checkout release"
assert_eq "$(jq -r '.artifacts["shell-tool"].artifact_version' "$record")" "2.2.4" \
  "record keeps the shell artifact's own build version"
assert_eq "$(jq -r '.artifacts["shell-tool"].registry_version' "$record")" "2.2.4" \
  "record carries the registry baseline separately"
assert_eq "$(jq -r '.artifacts["shell-tool"].source' "$record")" "tools-src/shell" \
  "record maps the installed tool to its source"
assert_eq "$(jq -r '.artifacts["xmpp"].artifact_version' "$record")" "0.1.28" \
  "channels record their capability version"
assert_eq "$(cat "$state/tools/unrelated-tenant-config")" "$before_config" \
  "recording does not touch unrelated tenant configuration"

# --- WI#1099: a planted temp-name link cannot redirect the record write ---
victim="$ROOT/outside-critical.conf"
printf 'outside must stay unchanged\n' >"$victim"
victim_sha="$(sha256sum "$victim" | awk '{print $1}')"
for pid in 1 2 3 4 5 6 7 8; do
  ln -s "$victim" "$record.tmp.$pid"
done
ln -s "$victim" "$record.tmp.$$"
( extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp ) \
  && ok "recording succeeds behind planted temp-name links" \
  || bad "recording was redirected by a planted temp-name link" "write failed"
assert_eq "$(sha256sum "$victim" | awk '{print $1}')" "$victim_sha" \
  "a planted <record>.tmp.<pid> link never redirects the record write"
assert_eq "$(jq -r '.release' "$record")" "2.2.4" \
  "the record still lands at its real path behind planted links"
rm -f "$record.tmp."{1..8} "$record.tmp.$$"

record_link_victim="$ROOT/record-link-victim"
printf 'record destination must stay unchanged\n' >"$record_link_victim"
mv "$record" "$ROOT/prior-record"
ln -s "$record_link_victim" "$record"
if extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp; then
  bad "recording accepted a symlink at the record destination" "write succeeded"
else
  ok "recording refuses a symlink at the record destination"
fi
assert_eq "$(cat "$record_link_victim")" "record destination must stay unchanged" \
  "a symlink at the record destination is never followed"
rm -f "$record"
mv "$ROOT/prior-record" "$record"

# --- Repeating the write is safe and keeps the same artifact bytes ---
shell_sha="$(extension_artifact_sha256 "$state/tools/shell-tool.wasm")"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
assert_eq "$(extension_artifact_sha256 "$state/tools/shell-tool.wasm")" "$shell_sha" \
  "repeated refresh keeps installed artifact bytes"
assert_eq "$(jq -r '.artifacts | length' "$record")" "2" \
  "repeated refresh rewrites the same artifact set"

# --- Verification passes while the record matches the checkout ---
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "verification accepts a current installed artifact set"
else
  bad "verification rejected a current installed artifact set" "$verify_output"
fi
assert_contains "$verify_output" "OK: shell-tool (2.2.4)" \
  "verification names the shell artifact and its own version"

# --- No-source-change release transition: the previous record lags ---
# The shell source and bytes are unchanged; only the daemon release moved.
jq '.release = "2.2.2" | .artifacts["shell-tool"].release = "2.2.2" |
    .artifacts["shell-tool"].source_commit = "e484a026b51125506aa85770f156debd865b2cdc"' \
  "$record" >"$record.tmp"
mv "$record.tmp" "$record"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "stale shell artifact passed verification" "$verify_output"
else
  ok "a shell artifact left at the previous release is detected"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: artifact built by release 2.2.2" \
  "diagnostic names the lagging shell artifact and its build release"
assert_contains "$verify_output" "refresh-extensions <tenant>" \
  "diagnostic carries the actionable refresh command"

# A refresh (install-wasm copies the unchanged bytes, then records them)
# clears the lag without discarding tenant configuration.
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "refresh after a no-source-change release transition verifies"
else
  bad "refresh after a no-source-change release transition still fails" "$verify_output"
fi
assert_eq "$(cat "$state/tools/unrelated-tenant-config")" "$before_config" \
  "refresh keeps unrelated tenant configuration"
assert_eq "$(jq -r '.release' "$record")" "2.2.4" \
  "refresh records the new release"
assert_eq "$(jq -r '.artifacts["shell-tool"].release' "$record")" "2.2.4" \
  "refresh records the new artifact provenance"

# --- A final jq failure discards staging and preserves the committed record ---
prior_record="$(mktemp)"
cp -- "$record" "$prior_record"
printf 'control record\n' >"$record"
staged="$(mktemp -d)"
(
  jq() {
    [[ " $* " == *' installed_at '* ]] || command jq "$@"
    return 1
  }
  TMPDIR="$staged"
  export TMPDIR
  if extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp; then
    exit 1
  fi
) && ok "a final producer failure propagates" || bad "a failed producer returned success" "rc=0"
assert_eq "$(cat "$record")" "control record" "a failed producer cannot replace the prior record"
assert_eq "$(find "$state/tools" -name '*.tmp.*' -print)" "" \
  "a failed producer creates no tenant-side temp file"
assert_eq "$(find "$staged" -mindepth 1 -print)" "" \
  "a failed producer cleans its root-private staging file"
mv -- "$prior_record" "$record"

# --- A skipped build must not launder a stale artifact into "current" ---
# install_wasm_tenant passes the artifacts whose source was not rebuilt; the
# record must keep their previous provenance instead of re-stamping them with
# the checkout's release and commit.
jq '.artifacts["shell-tool"].release = "2.2.2" |
    .artifacts["shell-tool"].source_commit = "e484a026b51125506aa85770f156debd865b2cdc"' \
  "$record" >"$record.tmp"
mv "$record.tmp" "$record"
extension_artifacts_write "$state" "$repo" channels/xmpp
assert_eq "$(jq -r '.artifacts["shell-tool"].release' "$record")" "2.2.2" \
  "a skipped artifact keeps its recorded build release"
assert_eq "$(jq -r '.artifacts["shell-tool"].rebuilt' "$record")" "true" \
  "a skipped artifact keeps its previous entry verbatim"
assert_eq "$(jq -r '.artifacts["xmpp"].release' "$record")" "2.2.4" \
  "an artifact rebuilt in the same install is stamped current"
assert_eq "$(jq -r '.skipped' "$record")" "1" \
  "the record counts the artifacts the install skipped"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a stale artifact re-recorded by a skipped install passed verification" "$verify_output"
else
  ok "a skipped install cannot re-stamp a stale artifact as current"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: artifact built by release 2.2.2" \
  "the preserved provenance still reports the real build release"

# --- A skipped artifact with no prior entry has no provenance to trust ---
rm -f "$record"
extension_artifacts_write "$state" "$repo" channels/xmpp
assert_eq "$(jq -r '.artifacts["shell-tool"].rebuilt' "$record")" "false" \
  "an unrecorded skipped artifact is marked as not rebuilt"
assert_eq "$(jq -r '.artifacts["shell-tool"].release' "$record")" "unknown" \
  "an unrecorded skipped artifact makes no release claim"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "an artifact with no build provenance passed verification" "$verify_output"
else
  ok "an artifact with no build provenance is not reported current"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: artifact was not rebuilt by the last install" \
  "unproven-provenance diagnostic is explicit"

# --- A record cannot switch off the installed-version/baseline comparison ---
# The record's artifact_version is copied from the same caps file, so comparing
# the two is circular. The installed version must be compared with the
# registry baseline the checkout actually ships.
jq '.version = "0.1.0"' "$state/channels/xmpp.capabilities.json" >"$ROOT/xmpp-caps.tmp"
mv "$ROOT/xmpp-caps.tmp" "$state/channels/xmpp.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
assert_eq "$(jq -r '.artifacts["xmpp"].artifact_version' "$record")" "0.1.0" \
  "the record carries the installed build's own version"
assert_eq "$(jq -r '.artifacts["xmpp"].registry_version' "$record")" "0.1.28" \
  "the record carries the registry baseline separately"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record silenced the installed-version/baseline check" "$verify_output"
else
  ok "a present record still compares the installed build with the baseline"
fi
assert_contains "$verify_output" "LAGGING: xmpp: installed build 0.1.0 lags registry baseline 0.1.28" \
  "the lag is reported against the registry baseline, not the record"
jq '.version = "0.1.28"' "$state/channels/xmpp.capabilities.json" >"$ROOT/xmpp-caps.tmp"
mv "$ROOT/xmpp-caps.tmp" "$state/channels/xmpp.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp

# --- A moved registry baseline flags the unchanged installed artifact ---
jq '.version = "2.2.5"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "artifact behind a moved registry baseline passed verification" "$verify_output"
else
  ok "an artifact behind the expected extension baseline is detected"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: installed build 2.2.4 lags registry baseline 2.2.5" \
  "baseline diagnostic compares the installed build with the expected baseline"
jq '.version = "2.2.4"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"

# --- Capabilities replaced without a reinstall is drift ---
jq '.version = "2.2.3"' "$state/tools/shell-tool.capabilities.json" >"$state/tools/shell-tool.capabilities.json.tmp"
mv "$state/tools/shell-tool.capabilities.json.tmp" "$state/tools/shell-tool.capabilities.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "replaced capabilities passed verification" "$verify_output"
else
  ok "replaced capabilities without a reinstall is detected"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: capabilities version 2.2.3 != recorded 2.2.4" \
  "capabilities-drift diagnostic names the recorded artifact version"
jq '.version = "2.2.4"' "$state/tools/shell-tool.capabilities.json" >"$state/tools/shell-tool.capabilities.json.tmp"
mv "$state/tools/shell-tool.capabilities.json.tmp" "$state/tools/shell-tool.capabilities.json"

# --- Tampered artifact is drift, not a silent pass ---
printf 'tampered\n' >>"$state/tools/shell-tool.wasm"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "tampered artifact passed verification" "$verify_output"
else
  ok "an artifact whose bytes changed is detected"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: shell-tool.wasm does not match its install record" \
  "drift diagnostic names the artifact"

# --- Missing install record is unverified, never a silent pass ---
rm -f "$record"
jq '.version = "2.2.5"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "missing record passed verification" "$verify_output"
else
  ok "a missing install record is unverified"
fi
assert_contains "$verify_output" "UNVERIFIED: no installed-artifact record" \
  "missing-record diagnostic is explicit"
assert_contains "$verify_output" "LAGGING: shell-tool: installed build 2.2.4 lags registry baseline 2.2.5" \
  "a pre-record install is compared with the checkout baseline"
jq '.version = "2.2.4"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"

# --- A corrupt install record is unverified, never an empty-install pass ---
# A truncated/unparseable record yields no rows; without an explicit integrity
# check the verifier would see checked=0 and report the empty-record success.
printf '{"version":1,"artifacts":{' >"$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "corrupt JSON record passed verification" "$corrupt_output"
else
  ok "a corrupt JSON install record is unverified"
fi
assert_contains "$corrupt_output" "UNVERIFIED: install record at $record is corrupt or unreadable" \
  "corrupt-record diagnostic is explicit"

printf '{"version":1,"artifacts":[]}' >"$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "record with non-object artifacts passed verification" "$corrupt_output"
else
  ok "a record whose artifacts field is not an object is unverified"
fi

# An actually empty artifacts object is a real empty install and stays healthy.
printf '{"version":1,"release":"2.2.4","artifacts":{}}' >"$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "a valid empty record verifies as no extensions installed"
else
  bad "an empty install record failed verification" "$corrupt_output"
fi
assert_contains "$corrupt_output" "OK: the install record lists no artifacts" \
  "empty-record diagnostic says no extensions are installed"
rm -f "$record"

# --- The refresh verb rebuilds, reinstalls and records inside the build lock ---
# Exercise refresh_extensions_tenant with the heavy steps stubbed: the point is
# that it takes the same host build lock as build-tenant, rebuilds even when no
# source changed, reinstalls, and then verifies the fresh record.
BUILD_LOCK="$ROOT/build.lock"
BUILD_JOBS=4
export BUILD_LOCK BUILD_JOBS  # read by the sourced library under test (18-extension-artifacts.sh)
TEST_REPO="$repo"
# die() exits, as in the composition root: the refresh build runs in a
# subshell, so a failed build exits that subshell and returns nonzero.
die() { printf 'die: %s\n' "$*" >&2; exit 1; }
_lw_lock_open_fd() {  # <path> <fd-var>
  local path="$1" var="$2" fd
  exec {fd}<>"$path"
  eval "$var=$fd"
}
ensure_tenant_wasm_toolchain() { printf 'toolchain\n' >>"$ROOT/refresh.steps"; }
_run_tenant_build() { printf 'build %s\n' "$2" >>"$ROOT/refresh.steps"; }
install_wasm_tenant() {
  [[ "${2:-}" == built ]] || return 1
  printf 'install\n' >>"$ROOT/refresh.steps"
  extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
}
tenant_exists_in_registry() { return 0; }
sanitize_name() { printf '%s' "$1"; }
tenant_repo() { printf '%s' "$TEST_REPO"; }
tenant_state_dir() { printf '%s' "$state"; }

: >"$ROOT/refresh.steps"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh rebuilds and reinstalls a tenant with no source change"
else
  bad "refresh failed on a healthy tenant" "$refresh_output"
fi
steps="$(cat "$ROOT/refresh.steps")"
assert_contains "$steps" "build" "refresh runs the extension build"
assert_contains "$steps" "install" "refresh reinstalls the built artifacts"
assert_contains "$verify_output" "UNVERIFIED" "the earlier record state is unchanged"
assert_contains "$refresh_output" "OK: shell-tool" "refresh verifies the refreshed artifacts"
assert_eq "$(jq -r '.release' "$record" 2>/dev/null || echo missing)" "2.2.4" \
  "refresh rewrites the provenance record at the checkout release"
assert_eq "$(cat "$state/tools/unrelated-tenant-config" 2>/dev/null || echo missing)" \
  "$before_config" "refresh keeps unrelated tenant configuration"

# A build failure must leave the install untouched and not verify a stale tree.
_run_tenant_build() { printf 'build-failed\n' >>"$ROOT/refresh.steps"; return 1; }
record_sha_before="$(sha256sum "$record" | awk '{print $1}')"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  bad "refresh reported success after a build failure" "$refresh_output"
else
  ok "a failed extension build fails the refresh"
fi
assert_eq "$(sha256sum "$record" | awk '{print $1}')" "$record_sha_before" \
  "a failed build leaves the provenance record unchanged"

# >>> NO-SOURCE-CHANGE COVERAGE END <<<
if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail"
  exit 1
fi
printf 'RESULT: all %d extension-artifact checks passed\n' "$pass"
