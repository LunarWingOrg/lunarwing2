#!/usr/bin/env bash
# WI#1085: installed extension artifact provenance, refresh and drift
# detection. Exercises the mt-admin-lib/18-extension-artifacts.sh helpers on a
# fixture tenant state, with the `shell` tool as the motivating artifact: a
# shell component built by the 2.2.2 release (e484a026) inside a checkout that
# has moved to 2.2.4, with no change to the shell source itself.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$SCRIPTS_DIR/mt-admin-lib/18-extension-artifacts.sh"

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-extension-artifacts.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_contains() { [[ "$1" == *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }

say() { printf '%s\n' "$*"; }

state="$ROOT/state"
repo="$ROOT/ic"
mkdir -p "$state/tools" "$state/channels" "$repo/registry/tools" "$repo/registry/channels"

# Tenant checkout at release 2.2.4; the committed release is 2.2.2.
cat >"$repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML

# Registry baseline shipped with the checkout. The capabilities declaration is
# trusted checkout policy: verify requires the sidecar the registry names.
cat >"$repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4",
 "source":{"dir":"tools-src/shell","capabilities":"shell-tool.capabilities.json"}}
JSON
cat >"$repo/registry/channels/xmpp.json" <<'JSON'
{"name":"xmpp","version":"0.1.28",
 "source":{"dir":"channels-src/xmpp","capabilities":"xmpp.capabilities.json"}}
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

# An empty artifacts object is a real empty install only when nothing is
# installed. An installed artifact the record omits must be reported, not
# hidden by the empty record (WI#1100).
printf '{"version":1,"release":"2.2.4","artifacts":{}}' >"$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "an empty record hid installed artifacts" "$corrupt_output"
else
  ok "an empty record does not hide an installed artifact"
fi
assert_contains "$corrupt_output" "UNRECORDED: shell-tool: installed artifact has no entry" \
  "the unrecorded tool is named"
assert_contains "$corrupt_output" "UNRECORDED: xmpp: installed artifact has no entry" \
  "the unrecorded channel is named"

mkdir -p "$ROOT/stashed"
mv "$state/tools/shell-tool.wasm" "$state/tools/shell-tool.capabilities.json" "$ROOT/stashed/"
mv "$state/channels/xmpp.wasm" "$state/channels/xmpp.capabilities.json" "$ROOT/stashed/"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "a valid empty record verifies as no extensions installed"
else
  bad "an empty install record failed verification" "$corrupt_output"
fi
assert_contains "$corrupt_output" "OK: the install record lists no artifacts" \
  "empty-record diagnostic says no extensions are installed"
mv "$ROOT/stashed/shell-tool.wasm" "$ROOT/stashed/shell-tool.capabilities.json" "$state/tools/"
mv "$ROOT/stashed/xmpp.wasm" "$ROOT/stashed/xmpp.capabilities.json" "$state/channels/"
rm -f "$record"

# --- A record cannot point the privileged hash outside the artifact dir ------
# The record is tenant-writable; a `file` with a path component must be
# reported as drift, and root must never resolve or hash the named path.
outside="$ROOT/outside/rootonly"
mkdir -p "$ROOT/outside"
printf 'outside secret\n' >"$outside"
outside_sha="$(extension_artifact_sha256 "$outside")"
jq -n --arg sha "$outside_sha" '{version:1,release:"2.2.4",artifacts:{
    "evil":{kind:"tool",file:"../outside/rootonly",sha256:$sha,bytes:15,
      artifact_version:"9.9.9",registry_version:"9.9.9",source:"tools-src/evil",
      release:"2.2.4",source_commit:"unknown",registry_name:"shell",
      registry_kind:"tools",rebuilt:true}}}' >"$record"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record naming a path outside the artifact dir verified" "$verify_output"
else
  ok "a record naming a path outside the artifact dir is drift"
fi
assert_contains "$verify_output" "is not a bare <name>.wasm artifact" \
  "the outside path is rejected before it is resolved"
assert_contains "$verify_output" "../outside/rootonly" \
  "the rejected file is named verbatim"
if [[ "$verify_output" == *"$outside_sha"* || "$verify_output" == *"OK: evil"* ]]; then
  bad "root hashed the record's outside path" "$verify_output"
else
  ok "root never hashed the record's outside path"
fi

# Prove it directly: a logging sha256sum stub records every path root's
# verifier hands to the hash tool. The rejected outside path must not appear.
real_sha256sum="$(command -v sha256sum)"
cat >"$ROOT/bin/sha256sum" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$SHA_ARGV_LOG"
exec "$REAL_SHA256SUM" "$@"
STUB
chmod +x "$ROOT/bin/sha256sum"
(
  export PATH="$ROOT/bin:$PATH" REAL_SHA256SUM="$real_sha256sum" \
    SHA_ARGV_LOG="$ROOT/sha-argv.log"
  extension_artifacts_verify "$state" "$repo" >/dev/null 2>&1 || true
)
if grep -q "outside/rootonly" "$ROOT/sha-argv.log" 2>/dev/null; then
  bad "the verifier invoked the hash tool on the outside path" "$(cat "$ROOT/sha-argv.log")"
else
  ok "the verifier never invokes the hash tool on the outside path"
fi
rm -f "$ROOT/bin/sha256sum"

# A record key carrying control bytes is reported, not echoed as a forged row.
jq -n '{version:1,release:"2.2.4",artifacts:{
    "evil\nOK: forged":{kind:"tool",file:"shell-tool.wasm",sha256:"deadbeef",
      artifact_version:"1.0.0",registry_kind:"tools",registry_name:"shell",
      rebuilt:true}}}' >"$record"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record with a control-byte key verified" "$verify_output"
else
  ok "a record with a control-byte key is drift"
fi
assert_contains "$verify_output" "is not a plain artifact key" \
  "the control-byte key is rejected"
if grep -qx 'OK: forged' <<<"$verify_output"; then
  bad "a record key forged a verification row" "$verify_output"
else
  ok "a record key cannot forge a verification row"
fi

# A symlinked artifact inside the directory is equally rejected: containment is
# checked on the opened descriptor, not on the pathname a tenant can retarget.
ln -s "$outside" "$state/tools/evil-link.wasm"
jq -n --arg sha "$outside_sha" '{version:1,release:"2.2.4",artifacts:{
    "evil-link":{kind:"tool",file:"evil-link.wasm",sha256:$sha,bytes:15,
      artifact_version:"9.9.9",registry_version:"9.9.9",source:"tools-src/evil",
      release:"2.2.4",source_commit:"unknown",registry_name:"shell",
      registry_kind:"tools",rebuilt:true}}}' >"$record"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a symlinked artifact escaping the state dir verified" "$verify_output"
else
  ok "a symlinked artifact escaping the state dir is drift"
fi
assert_contains "$verify_output" "is not a contained regular file" \
  "the symlink is rejected instead of followed"
if [[ "$verify_output" == *"$outside_sha"* || "$verify_output" == *"OK: evil-link"* ]]; then
  bad "root hashed the symlink target" "$verify_output"
else
  ok "root never hashed the symlink target"
fi
rm -f "$state/tools/evil-link.wasm"

# --- An installed artifact the record omits degrades the check ---------------
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
printf 'stray guest\n' >"$state/tools/stray-tool.wasm"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "an unrecorded installed artifact verified" "$verify_output"
else
  ok "an unrecorded installed artifact degrades verification"
fi
assert_contains "$verify_output" "UNRECORDED: stray-tool: installed artifact has no entry" \
  "the unrecorded artifact is named"
rm -f "$state/tools/stray-tool.wasm"

# --- Missing or invalid capabilities cannot pass as current ------------------
# The sidecar is the artifact's declared identity. Deleting it leaves the
# runtime on Capabilities::default() and the verifier with nothing to compare
# against the registry baseline (WI#1100 / AWJ-2).
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
mv "$state/tools/shell-tool.capabilities.json" "$ROOT/shell-caps.stash"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a missing capabilities sidecar verified" "$verify_output"
else
  ok "a missing capabilities sidecar is drift"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: capabilities file shell-tool.capabilities.json is missing" \
  "the missing sidecar is named"
mv "$ROOT/shell-caps.stash" "$state/tools/shell-tool.capabilities.json"

printf '{not json\n' >"$state/tools/shell-tool.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a malformed capabilities sidecar verified" "$verify_output"
else
  ok "a malformed capabilities sidecar is drift"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: capabilities file shell-tool.capabilities.json is not valid JSON" \
  "the malformed sidecar is named"

# A valid sidecar with no declared version cannot dodge the baseline check.
printf '%s\n' '{"wit_version":"0.3.0"}' >"$state/tools/shell-tool.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a capabilities file with no version verified" "$verify_output"
else
  ok "a capabilities file with no declared version is drift"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: capabilities declare no version; cannot compare with registry baseline 2.2.4" \
  "the stripped version is compared with the registry baseline"

# A capabilities symlink escaping the artifact directory is never read.
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
mv "$state/tools/shell-tool.capabilities.json" "$ROOT/shell-caps.stash"
ln -s "$outside" "$state/tools/shell-tool.capabilities.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a symlinked capabilities sidecar verified" "$verify_output"
else
  ok "a symlinked capabilities sidecar is drift"
fi
assert_contains "$verify_output" "capabilities file shell-tool.capabilities.json is not a contained regular file" \
  "the escaping sidecar is rejected"
if [[ "$verify_output" == *"$outside_sha"* ]]; then
  bad "root hashed the capabilities symlink target" "$verify_output"
else
  ok "root never hashed the capabilities symlink target"
fi
rm -f "$state/tools/shell-tool.capabilities.json"
mv "$ROOT/shell-caps.stash" "$state/tools/shell-tool.capabilities.json"

# The writer measures through contained descriptors too: a symlinked artifact
# is left out of the rewritten record instead of hashing its target.
ln -s "$outside" "$state/tools/link-plant.wasm"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
if jq -e '.artifacts["link-plant"]' "$record" >/dev/null 2>&1; then
  bad "the writer recorded a symlinked artifact" "$(jq -c '.artifacts["link-plant"]' "$record")"
else
  ok "the writer leaves a symlinked artifact out of the record"
fi
if grep -q "$outside_sha" "$record"; then
  bad "the writer hashed the symlink target" "$(cat "$record")"
else
  ok "the writer never hashed the symlink target"
fi
rm -f "$state/tools/link-plant.wasm"

# A pre-record install reads its sidecars through the same containment rule.
rm -f "$record"
mv "$state/tools/shell-tool.capabilities.json" "$ROOT/shell-caps.stash"
ln -s "$outside" "$state/tools/shell-tool.capabilities.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a symlinked pre-record capabilities file passed" "$verify_output"
else
  ok "a symlinked pre-record capabilities file is drift"
fi
assert_contains "$verify_output" "DRIFT: shell-tool: capabilities file shell-tool.capabilities.json is not a contained regular file" \
  "the pre-record escaping sidecar is rejected"
if [[ "$verify_output" == *"$outside_sha"* ]]; then
  bad "root hashed the pre-record sidecar target" "$verify_output"
else
  ok "root never hashed the pre-record sidecar target"
fi
rm -f "$state/tools/shell-tool.capabilities.json"
mv "$ROOT/shell-caps.stash" "$state/tools/shell-tool.capabilities.json"
extension_artifacts_write "$state" "$repo" tools/shell-tool channels/xmpp
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "the restored install verifies before the refresh"
else
  bad "the restored install failed verification" "$verify_output"
fi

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
