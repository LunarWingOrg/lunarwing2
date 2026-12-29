#!/usr/bin/env bash
# WI#1085: installed extension artifact provenance, refresh and drift
# detection. Exercises the mt-admin-lib/18-extension-artifacts.sh helpers on a
# fixture tenant state, with the `shell` tool as the motivating artifact: a
# shell component built by the 2.2.2 release (e484a026) inside a checkout that
# has moved to 2.2.4, with no change to the shell source itself.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
LIB_DIR="$SCRIPTS_DIR/mt-admin-lib"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$LIB_DIR/18-extension-artifacts.sh"

# WI#1099: the record now publishes through the fleet-standard tenant-side
# atomic writer, so the fixture sources it too (extracted here rather than
# sourcing whole modules, keeping this harness's helper seams intact).
eval "$(sed -n '/^write_tenant_file_atomic()/,/^}/p' "$LIB_DIR/06-env-generation.sh")"
eval "$(sed -n '/^darkirc_path_components_safe()/,/^}/p' "$LIB_DIR/05-tenant-build.sh")"
# WI#1113: the parent-mode normalizer the installers call before publishing.
eval "$(sed -n '/^tenant_dir_owned_parent_ok()/,/^}/p' "$LIB_DIR/06-env-generation.sh")"
die() { printf 'die: %s\n' "$*" >&2; exit 1; }

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-extension-artifacts.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
# Under root the atomic writer drops to the fixture tenant (nobody) for the
# tenant-side publish, matching the real root->tenant flow; the CI image ships
# no sudo, so route the drop through runuser. As the invoking user there is no
# drop at all (the writer detects id -un == tenant).
if [[ "$(id -un)" == root ]]; then
  FIXTURE_TENANT=nobody
  chmod 755 "$ROOT"
  sudo() {
    [[ "$1" == -u && "$2" == nobody ]] || return 1
    shift 2
    runuser -u nobody -- "$@"
  }
else
  FIXTURE_TENANT="$(id -un)"
fi
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_contains() { [[ "$1" == *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }
assert_not_contains() { [[ "$1" != *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }

say() { printf '%s\n' "$*"; }

# The record publish drops to the fixture tenant, which refuses a destination
# the tenant does not own (WI#1099). Every fixture rewrite of the record below
# therefore restores tenant ownership the way install_wasm_tenant's handoff
# does; without it the next publish fails closed under root.
own_as_fixture_tenant() {  # <path>
  [[ "$(id -u)" -eq 0 ]] || return 0
  chown "$FIXTURE_TENANT" "$1"
}

state="$ROOT/state"
repo="$ROOT/ic"
mkdir -p "$state/tools" "$state/channels" "$repo/registry/tools" "$repo/registry/channels"
# The atomic writer's parent policy: tenant-owned directories, no root writes.
if [[ "$FIXTURE_TENANT" == nobody ]]; then
  chown -R "$FIXTURE_TENANT" "$ROOT"
fi
chmod 755 "$state" "$state/tools" "$state/channels"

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
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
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
# The old writer reopened ${record}.tmp.$$ — a predictable name in the
# tenant-owned directory — as root. Plant links at a range of temp names and
# at the record path itself; none may be followed or left behind.
victim="$ROOT/outside-critical.conf"
printf 'outside must stay unchanged\n' >"$victim"
victim_sha="$(sha256sum "$victim" | awk '{print $1}')"
for pid in 1 2 3 4 5 6 7 8; do
  ln -s "$victim" "$record.tmp.$pid"
done
ln -s "$victim" "$record.tmp.$$"
( extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp ) \
  && ok "recording succeeds behind planted temp-name links" \
  || bad "recording was redirected by a planted temp-name link" "write failed"
assert_eq "$(sha256sum "$victim" | awk '{print $1}')" "$victim_sha" \
  "a planted <record>.tmp.<pid> link never redirects the record write"
assert_eq "$(jq -r '.release' "$record")" "2.2.4" \
  "the record still lands at its real path behind planted links"
rm -f "$record.tmp."{1..8} "$record.tmp.$$"

# A symlink at the destination name is refused, not followed: the tenant-side
# writer rejects `! -L` on the final component (exit 73) and the outside file
# stays untouched.
record_link_victim="$ROOT/record-link-victim"
printf 'record destination must stay unchanged\n' >"$record_link_victim"
mv "$record" "$ROOT/prior-record"
ln -s "$record_link_victim" "$record"
if extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp; then
  bad "recording accepted a symlink at the record destination" "write succeeded"
else
  ok "recording refuses a symlink at the record destination"
fi
assert_eq "$(cat "$record_link_victim")" "record destination must stay unchanged" \
  "a symlink at the record destination is never followed"
rm -f "$record"
mv "$ROOT/prior-record" "$record"
own_as_fixture_tenant "$record"

# --- Negative control: a final producer failure leaves no temp behind ---
# Stage the record in a root-private mktemp and publish through the atomic
# writer, so a jq failure must discard staging without leaving a tenant-side
# temp file and without replacing the committed record.
prior_record="$(mktemp)"
cp -- "$record" "$prior_record"
printf 'control record\n' >"$record"
own_as_fixture_tenant "$record"
staged_dir="$(mktemp -d)"
(
  jq() {
    [[ " $* " == *' installed_at '* ]] || command jq "$@"
    return 1
  }
  TMPDIR="$staged_dir"
  export TMPDIR
  if extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp; then
    exit 1
  fi
) && ok "a final producer failure propagates" || bad "a failed producer returned success" "rc=0"
assert_eq "$(cat "$record")" "control record" "a failed producer cannot replace the prior record"
assert_eq "$(find "$state/tools" -name '*.tmp.*' -print)" "" \
  "a failed producer creates no tenant-side temp file"
assert_eq "$(find "$staged_dir" -mindepth 1 -print)" "" \
  "a failed producer cleans its root-private staging file"
mv -- "$prior_record" "$record"
own_as_fixture_tenant "$record"

# --- Repeating the write is safe and keeps the same artifact bytes ---
shell_sha="$(extension_artifact_sha256 "$state/tools/shell-tool.wasm")"
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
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
own_as_fixture_tenant "$record"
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
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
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
own_as_fixture_tenant "$record"
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" channels/xmpp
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
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" channels/xmpp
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
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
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
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp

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
own_as_fixture_tenant "$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "corrupt JSON record passed verification" "$corrupt_output"
else
  ok "a corrupt JSON install record is unverified"
fi
assert_contains "$corrupt_output" "UNVERIFIED: install record at $record is corrupt or unreadable" \
  "corrupt-record diagnostic is explicit"

printf '{"version":1,"artifacts":[]}' >"$record"
own_as_fixture_tenant "$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "record with non-object artifacts passed verification" "$corrupt_output"
else
  ok "a record whose artifacts field is not an object is unverified"
fi

# --- A corrupt record still names the lagging artifact behind it ------------
# The record proves nothing, so the verifier falls back to the record-independent
# baseline scan rather than leaving a lagging artifact unnamed. WI#1100 gave that
# scan its containment boundary (tenant-owned capabilities sidecars are read
# through a descriptor checked to resolve inside the artifact directory), which
# is what unblocked running it on this path. The corrupt record must still be
# the reported cause and the verdict must stay fail-closed.
jq '.version = "2.2.5"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"
printf '{"version":1,"artifacts":{' >"$record"
own_as_fixture_tenant "$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "corrupt record behind a lagging baseline passed verification" "$corrupt_output"
else
  ok "a corrupt record behind a lagging baseline is unverified"
fi
assert_contains "$corrupt_output" "UNVERIFIED: install record at $record is corrupt or unreadable" \
  "the corrupt record is the reported cause"
assert_contains "$corrupt_output" "LAGGING: shell-tool: installed build 2.2.4 lags registry baseline 2.2.5" \
  "a corrupt record still scans the baseline and names the lagging artifact"
assert_contains "$corrupt_output" "refresh-extensions" \
  "the lagging artifact behind a corrupt record carries the actionable command"
jq '.version = "2.2.4"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"

# An empty artifacts object with artifacts still installed is NOT an empty
# install: the record is tenant-writable, so a narrowed record must not hide
# the installed set (WI#1100).
printf '{"version":1,"release":"2.2.4","artifacts":{}}' >"$record"
own_as_fixture_tenant "$record"
if corrupt_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "an empty record hid installed artifacts" "$corrupt_output"
else
  ok "an empty record with installed artifacts is not an empty install"
fi
assert_contains "$corrupt_output" "UNRECORDED: shell-tool" \
  "the artifact missing from the record is named"
assert_contains "$corrupt_output" "UNRECORDED: xmpp" \
  "the channel missing from the record is named"

# A genuinely empty install (no wasm on disk) still verifies clean.
empty_state="$ROOT/empty-state"
mkdir -p "$empty_state/tools" "$empty_state/channels"
printf '{"version":1,"release":"2.2.4","artifacts":{}}' \
  >"$empty_state/tools/extension-artifacts.json"
if corrupt_output="$(extension_artifacts_verify "$empty_state" "$repo" 2>&1)"; then
  ok "a valid empty record verifies as no extensions installed"
else
  bad "an empty install record failed verification" "$corrupt_output"
fi
assert_contains "$corrupt_output" "OK: the install record lists no artifacts" \
  "empty-record diagnostic says no extensions are installed"
rm -f "$record"

# --- WI#1100: the tenant-writable record is not ground truth ---------------
# Every leg below re-writes the record by hand, the way a tenant can, and
# requires the verifier to report it rather than resolve or vouch for it.
record="$(extension_artifacts_file "$state")"

# A record naming a path outside the artifact directory must never be resolved:
# root must not stat or hash it, and the real sha of the outside file must
# never appear in the output.
outside="$ROOT/outside-rootonly"
printf 'root-only secret material\n' >"$outside"
outside_sha="$(sha256sum "$outside" | awk '{print $1}')"
sha256sum() { printf 'HASHED %s\n' "$*" >>"$ROOT/hashed-paths.log"; command sha256sum "$@"; }
jq -n --arg sha "$outside_sha" --arg file "../../outside-rootonly" \
  '{version:1,release:"2.2.4",artifacts:{evil:{kind:"tool",file:$file,sha256:$sha,
    artifact_version:"unknown",registry_version:"unknown",release:"2.2.4",
    source_commit:"unknown",registry_name:"unknown",registry_kind:"tools",
    rebuilt:true}}}' >"$record"
own_as_fixture_tenant "$record"
: >"$ROOT/hashed-paths.log"
if evil_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record naming a path outside the artifact directory verified" "$evil_output"
else
  ok "a record naming a path outside the artifact directory is drift"
fi
assert_contains "$evil_output" "is not a bare <name>.wasm artifact" \
  "the outside path is reported instead of resolved"
assert_not_contains "$evil_output" "$outside_sha" \
  "the outside file is never hashed into the report"
assert_not_contains "$(cat "$ROOT/hashed-paths.log")" "outside-rootonly" \
  "root never opens the path the record points at"
unset -f sha256sum

# An absolute path and a nested path are rejected the same way.
for bad_file in "/etc/passwd" "sub/shell-tool.wasm" "..//outside-rootonly"; do
  jq -n --arg file "$bad_file" \
    '{version:1,release:"2.2.4",artifacts:{evil:{kind:"tool",file:$file,sha256:"",
      artifact_version:"unknown",registry_version:"unknown",release:"2.2.4",
      source_commit:"unknown",registry_name:"unknown",registry_kind:"tools",
      rebuilt:true}}}' >"$record"
  own_as_fixture_tenant "$record"
  if path_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
    bad "a record naming '$bad_file' verified" "$path_output"
  else
    ok "a record naming '$bad_file' is drift"
  fi
  assert_contains "$path_output" "is not a bare <name>.wasm artifact" \
    "the path-carrying file name is reported, not resolved"
done

# An installed artifact the record omits degrades the check.
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
jq 'del(.artifacts["xmpp"])' "$record" >"$record.tmp"
mv "$record.tmp" "$record"
own_as_fixture_tenant "$record"
if narrow_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record narrowed to hide an installed artifact verified" "$narrow_output"
else
  ok "an installed artifact missing from the record degrades verification"
fi
assert_contains "$narrow_output" "UNRECORDED: xmpp" \
  "the unrecorded artifact is named"
assert_contains "$narrow_output" "has no entry in the install record" \
  "the unrecorded-artifact diagnostic is explicit"

# A record entry whose key carries control bytes cannot forge a report line.
jq -n '{version:1,release:"2.2.4",artifacts:{"evil\nOK: shell-tool (2.2.4)":
  {kind:"tool",file:"shell-tool.wasm",sha256:"",artifact_version:"unknown",
   registry_version:"unknown",release:"2.2.4",source_commit:"unknown",
   registry_name:"unknown",registry_kind:"tools",rebuilt:true}}}' >"$record"
own_as_fixture_tenant "$record"
if forge_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a record key carrying a newline verified" "$forge_output"
else
  ok "a record key carrying control bytes is rejected"
fi
assert_contains "$forge_output" "is not a plain artifact key" \
  "the forged key is reported"
forged_ok="$(grep -c '^OK: shell-tool' <<<"$forge_output" || true)"
assert_eq "$forged_ok" "0" \
  "a record key cannot forge a standalone OK line"

# A capabilities sidecar the checkout requires cannot be silently removed.
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
cat >"$repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4","source":{"capabilities":"shell-tool.capabilities.json"}}
JSON
caps_backup="$ROOT/shell-caps.backup"
cp "$state/tools/shell-tool.capabilities.json" "$caps_backup"
rm -f "$state/tools/shell-tool.capabilities.json"
if caps_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a deleted required capabilities sidecar verified" "$caps_output"
else
  ok "a deleted capabilities sidecar degrades verification"
fi
assert_contains "$caps_output" "DRIFT: shell-tool: capabilities file shell-tool.capabilities.json is missing" \
  "the missing-sidecar diagnostic names the sidecar"
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"

# The record cannot waive the sidecar requirement by claiming no version.
jq '.artifacts["shell-tool"].artifact_version = "unknown"' "$record" >"$record.tmp"
mv "$record.tmp" "$record"
own_as_fixture_tenant "$record"
rm -f "$state/tools/shell-tool.capabilities.json"
if waive_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "the record waived a required capabilities sidecar" "$waive_output"
else
  ok "the record cannot waive a required capabilities sidecar"
fi
assert_contains "$waive_output" "capabilities file shell-tool.capabilities.json is missing" \
  "the waived sidecar is still reported"
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"

# A tenant-planted symlink named like a sidecar is never followed by root.
rm -f "$state/tools/shell-tool.capabilities.json"
ln -s "$outside" "$state/tools/shell-tool.capabilities.json"
if link_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a symlinked capabilities sidecar verified" "$link_output"
else
  ok "a symlinked capabilities sidecar degrades verification"
fi
assert_contains "$link_output" "is not a contained JSON object" \
  "the symlinked sidecar is reported as uncontained"
assert_not_contains "$link_output" "$outside_sha" \
  "the symlink target is never hashed into the report"

# The corrupt-record path now runs that same privileged scan, so its containment
# boundary must hold there too: a tenant-planted symlink named like a sidecar is
# refused rather than followed, and the target's bytes never reach the report.
printf '{"version":1,"artifacts":{' >"$record"
own_as_fixture_tenant "$record"
if corrupt_link_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a symlinked sidecar verified behind a corrupt record" "$corrupt_link_output"
else
  ok "a symlinked sidecar behind a corrupt record degrades verification"
fi
assert_contains "$corrupt_link_output" "is not a contained JSON object" \
  "the corrupt-record scan reports the symlinked sidecar as uncontained"
assert_not_contains "$corrupt_link_output" "$outside_sha" \
  "the corrupt-record scan never hashes the symlink target"
rm -f "$state/tools/shell-tool.capabilities.json"
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"
cat >"$repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4"}
JSON

# --- WI#1114: a sidecar that declares no version must not verify ---
# `extension_artifact_caps_version` prints the empty string for a sidecar with
# no `version` (or `version: null`), so a guard keyed on the `unknown` sentinel
# never fired and the stripped sidecar verified OK with exit 0. The sidecars are
# tenant-owned, so a tenant can strip one and keep a green verify, which also
# keeps it out of the refresh loop (refresh only runs for a failing verify).
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
for versionless_caps in '{}' '{"version":null}'; do
  printf '%s\n' "$versionless_caps" >"$state/tools/shell-tool.capabilities.json"
  if versionless_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
    bad "a sidecar declaring no version verified ($versionless_caps)" "$versionless_output"
  else
    ok "a sidecar declaring no version degrades verification ($versionless_caps)"
  fi
  assert_contains "$versionless_output" \
    "DRIFT: shell-tool: capabilities declare no version; cannot compare with registry baseline 2.2.4" \
    "the versionless-sidecar diagnostic names the registry baseline ($versionless_caps)"
  assert_contains "$versionless_output" \
    "action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'" \
    "the versionless-sidecar diagnostic carries the actionable command ($versionless_caps)"
  assert_not_contains "$versionless_output" "OK: shell-tool" \
    "a versionless sidecar is never reported OK ($versionless_caps)"

  # The exact shape the dead guard missed: a record rewritten *from* the
  # stripped sidecar carries `artifact_version: unknown`, so no leg compared
  # anything and verification exited 0 with `OK: shell-tool ()`. This is the
  # state `refresh-extension-artifacts.sh` never refreshes (WI#1114).
  extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
  if rewritten_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
    bad "a record rewritten from the stripped sidecar verified ($versionless_caps)" "$rewritten_output"
  else
    ok "a record rewritten from the stripped sidecar degrades verification ($versionless_caps)"
  fi
  assert_contains "$rewritten_output" \
    "DRIFT: shell-tool: capabilities declare no version; cannot compare with registry baseline 2.2.4" \
    "the rewritten-record diagnostic names the registry baseline ($versionless_caps)"
done

# A tenant that strips the sidecar and forges a version into the record must get
# the same baseline-named drift, not a record-mismatch line with an empty
# version: `verify-extensions` and the health component report one state.
jq '.artifacts["shell-tool"].artifact_version = "2.2.4"' "$record" >"$record.tmp"
mv "$record.tmp" "$record"
own_as_fixture_tenant "$record"
if forged_versionless="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a forged record version rescued a versionless sidecar" "$forged_versionless"
else
  ok "a forged record version cannot rescue a versionless sidecar"
fi
assert_contains "$forged_versionless" \
  "DRIFT: shell-tool: capabilities declare no version; cannot compare with registry baseline 2.2.4" \
  "the forged-record case reports the same baseline-named drift"

# NEGATIVE CONTROL: a populated version equal to the baseline still verifies OK.
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
if control_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "a populated version equal to the baseline still verifies"
else
  bad "the no-version guard flagged a healthy artifact" "$control_output"
fi
assert_contains "$control_output" "OK: shell-tool (2.2.4)" \
  "the healthy artifact is still reported OK with its version"

# A planted FIFO at a recorded artifact name must not block root, and must not
# be created by the verifier when it is absent.
fifo_state="$ROOT/fifo-state"
mkdir -p "$fifo_state/tools"
mkfifo "$fifo_state/tools/shell-tool.wasm"
jq -n --arg sha "$(sha256sum "$state/tools/shell-tool.wasm" | awk '{print $1}')" \
  '{version:1,release:"2.2.4",artifacts:{"shell-tool":{kind:"tool",
    file:"shell-tool.wasm",sha256:$sha,artifact_version:"unknown",
    registry_version:"unknown",release:"2.2.4",source_commit:"unknown",
    registry_name:"unknown",registry_kind:"tools",rebuilt:true}}}' \
  >"$fifo_state/tools/extension-artifacts.json"
if fifo_output="$(timeout 20 bash -c '
  set -uo pipefail
  say() { printf "%s\n" "$*"; }
  source "$1/mt-admin-lib/18-extension-artifacts.sh"
  extension_artifacts_verify "$2" "$3"
' _ "$SCRIPTS_DIR" "$fifo_state" "$repo" 2>&1)"; then
  bad "a planted FIFO verified" "$fifo_output"
else
  ok "a planted FIFO at a recorded artifact name is drift, not a hang"
fi
assert_contains "$fifo_output" "is not a contained regular file" \
  "the FIFO is reported as not a regular file"

# WI#1116: the type check and the open are two steps on a tenant-writable path,
# so a static FIFO is not the defect — the window between them is. A tenant
# alternating the path between a real file and a FIFO must never park root in
# the open; the helper is exercised directly (no `-f` pre-filter to win the
# race for it) under a bounded timeout.
race_state="$ROOT/race-state"
mkdir -p "$race_state/tools"
printf 'shell component\n' >"$race_state/tools/real.wasm"
mkfifo "$race_state/tools/pipe.wasm"
flipper() {
  while :; do
    ln -sfn real.wasm "$race_state/tools/shell-tool.wasm" 2>/dev/null || true
    ln -sfn pipe.wasm "$race_state/tools/shell-tool.wasm" 2>/dev/null || true
  done
}
flipper &
flipper_pid=$!
race_hangs=0
race_ok=0
race_refused=0
race_other=0
for _ in $(seq 1 100); do
  race_out="$(timeout 5 bash -c '
    set -uo pipefail
    say() { printf "%s\n" "$*"; }
    source "$1/mt-admin-lib/18-extension-artifacts.sh"
    extension_artifact_open_nonblocking "$2"
    rc=$?
    printf "rc=%s fd=%s\n" "$rc" "${EXTENSION_ARTIFACT_OPENED_FD:-}"
  ' _ "$SCRIPTS_DIR" "$race_state/tools/shell-tool.wasm" 2>&1)"
  case "$?" in
    124) race_hangs=$((race_hangs + 1)) ;;
  esac
  case "$race_out" in
    *"rc=0"*) race_ok=$((race_ok + 1)) ;;
    *"rc=2"*) race_refused=$((race_refused + 1)) ;;
    *) race_other=$((race_other + 1)) ;;
  esac
done
kill "$flipper_pid" 2>/dev/null || true
wait "$flipper_pid" 2>/dev/null || true
assert_eq "$race_hangs" "0" "a path flipped to a FIFO never blocks the open"
# A missing helper (or any other outcome) is not a pass: the pre-fix blocking
# open and an absent helper both have to fail this check, not slip through it.
assert_eq "$race_other" "0" \
  "every flipped open is a regular-file read or a refusal (ok=$race_ok refused=$race_refused)"

# An absent recorded artifact stays absent: the read-only open must not create
# the file it was asked to verify.
absent_state="$ROOT/absent-state"
mkdir -p "$absent_state/tools"
jq -n '{version:1,release:"2.2.4",artifacts:{"ghost":{kind:"tool",
  file:"ghost.wasm",sha256:"",artifact_version:"unknown",
  registry_version:"unknown",release:"2.2.4",source_commit:"unknown",
  registry_name:"unknown",registry_kind:"tools",rebuilt:true}}}' \
  >"$absent_state/tools/extension-artifacts.json"
absent_output="$(extension_artifacts_verify "$absent_state" "$repo" 2>&1)" || true
assert_contains "$absent_output" "recorded artifact ghost.wasm is missing from" \
  "an absent recorded artifact is reported as missing"
if [[ -e "$absent_state/tools/ghost.wasm" ]]; then
  bad "verification created the artifact it was asked to verify" "ghost.wasm exists"
else
  ok "verification never creates the artifact it was asked to verify"
fi

# A fresh record over the restored fixture verifies clean again.
extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
if clean_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  ok "the restored fixture verifies clean after the untrusted-record cases"
else
  bad "the restored fixture failed verification" "$clean_output"
fi
rm -f "$record"

# --- WI#1117: the no-record branch must sweep the installed artifacts too ---
# The no-record branch is driven entirely by the sidecars, so an installed
# artifact whose tenant-owned sidecar is gone contributes nothing at all to the
# check. The CLI is safe only by accident here (it never returns 0 without a
# record); the unidentifiable artifact must be named, not just the missing
# record.
sidecar_backup="$ROOT/no-record-caps.backup"
cp "$state/tools/shell-tool.capabilities.json" "$sidecar_backup"
rm -f "$state/tools/shell-tool.capabilities.json"
if unidentified_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "a no-record artifact with a deleted sidecar verified" "$unidentified_output"
else
  ok "a no-record artifact with a deleted sidecar is unverified"
fi
assert_contains "$unidentified_output" \
  "UNIDENTIFIED: shell-tool: installed artifact has no capabilities sidecar" \
  "the unidentifiable artifact is named, not just the missing record"
assert_contains "$unidentified_output" "install-wasm" \
  "the deleted-sidecar diagnostic carries the actionable command"
cp "$sidecar_backup" "$state/tools/shell-tool.capabilities.json"

# NEGATIVE CONTROL: a no-record tenant whose artifacts all carry sidecars at
# the baseline reports no drift from the sweep.
unrecorded_output="$(extension_artifacts_verify_unrecorded "$state" "$repo" 2>&1)" || true
assert_not_contains "$unrecorded_output" "UNIDENTIFIED" \
  "a no-record tenant with matching sidecars names no unidentifiable artifact"

# A no-record tenant with no installed artifacts at all sweeps nothing.
bare_state="$ROOT/bare-state"
mkdir -p "$bare_state/tools" "$bare_state/channels"
bare_output="$(extension_artifacts_verify_unrecorded "$bare_state" "$repo" 2>&1)" || true
assert_not_contains "$bare_output" "UNIDENTIFIED" \
  "a no-record tenant with no artifacts names nothing"

# --- WI#1130: an unresolvable registry stem must not read as checked/healthy ---
# The manifest-absent sibling of the sidecar-absent case above. A sidecar that
# is present and readable but whose stem resolves no manifest under
# registry/<kind>/ has no baseline to compare with, so the old `baseline !=
# "unknown"` guard skipped the comparison entirely and the sweep returned 0.
# The record branch already reports this state as drift; the two must agree.
ghost_state="$ROOT/ghost-state"
mkdir -p "$ghost_state/tools" "$ghost_state/channels"
chmod 755 "$ghost_state" "$ghost_state/tools" "$ghost_state/channels"
if [[ "$FIXTURE_TENANT" == nobody ]]; then chown -R "$FIXTURE_TENANT" "$ghost_state"; fi
printf 'ghost component\n' >"$ghost_state/tools/ghost-tool.wasm"
printf '%s\n' '{"version":"2.2.0"}' \
  >"$ghost_state/tools/ghost-tool.capabilities.json"

assert_eq "$(extension_artifact_registry_name "$repo" tools ghost-tool)" "ghost" \
  "an unresolvable stem keeps the stripped registry name"
assert_eq "$(extension_registry_version "$repo" tools ghost)" "unknown" \
  "a stem with no manifest has no registry baseline"

if ghost_output="$(extension_artifacts_verify_unrecorded "$ghost_state" "$repo" 2>&1)"; then
  bad "a no-record artifact with no registry manifest verified" "$ghost_output"
else
  ok "a no-record artifact with no registry manifest is unverified"
fi
assert_contains "$ghost_output" \
  "DRIFT: ghost-tool: no registry entry under tools resolves installed artifact ghost-tool.wasm" \
  "the unresolvable artifact is named, not counted as checked"
assert_contains "$ghost_output" "install-wasm" \
  "the unresolvable-stem diagnostic carries the actionable command"

# NEGATIVE CONTROL: the same sweep still reports the ordinary lag, so the new
# leg did not displace the existing comparison.
lag_state="$ROOT/ghost-lag-state"
mkdir -p "$lag_state/tools" "$lag_state/channels"
chmod 755 "$lag_state" "$lag_state/tools" "$lag_state/channels"
if [[ "$FIXTURE_TENANT" == nobody ]]; then chown -R "$FIXTURE_TENANT" "$lag_state"; fi
printf 'shell component\n' >"$lag_state/tools/shell-tool.wasm"
printf '%s\n' '{"version":"2.2.2"}' \
  >"$lag_state/tools/shell-tool.capabilities.json"
lag_output="$(extension_artifacts_verify_unrecorded "$lag_state" "$repo" 2>&1)" || true
assert_contains "$lag_output" "LAGGING: shell-tool: installed build 2.2.2" \
  "a resolvable lagging artifact still reports its baseline lag"
assert_not_contains "$lag_output" "no registry entry under" \
  "a resolvable artifact is not reported as unresolvable"

# --- WI#1106: registry entries pinned under the suffixed tool name ---
# Tenant tooling installs every tool as `<name>-tool`, but the registry pins
# some extensions under the suffixed name itself. Resolving the registry name
# by stripping `-tool` before the lookup makes the baseline unknown and
# disables the lag check for exactly those extensions.
cave_state="$ROOT/cave-state"
mkdir -p "$cave_state/tools"
chmod 755 "$cave_state" "$cave_state/tools"
if [[ "$FIXTURE_TENANT" == nobody ]]; then chown -R "$FIXTURE_TENANT" "$cave_state"; fi
cat >"$repo/registry/tools/cavepony-tool.json" <<'JSON'
{"name":"cavepony-tool","version":"0.4.18"}
JSON
cat >"$repo/registry/tools/ssh.json" <<'JSON'
{"name":"ssh","version":"0.1.14"}
JSON
printf 'cavepony component\n' >"$cave_state/tools/cavepony-tool.wasm"
printf '{"version":"0.4.0"}\n' >"$cave_state/tools/cavepony-tool.capabilities.json"
extension_artifacts_write "$cave_state" "$repo" "$FIXTURE_TENANT" tools/cavepony-tool
cave_record="$(extension_artifacts_file "$cave_state")"
assert_eq "$(jq -r '.artifacts["cavepony-tool"].registry_name' "$cave_record")" "cavepony-tool" \
  "the exact suffixed registry entry wins over the stripped name"
assert_eq "$(jq -r '.artifacts["cavepony-tool"].registry_version' "$cave_record")" "0.4.18" \
  "the record carries the suffixed entry's baseline"
if cave_output="$(extension_artifacts_verify "$cave_state" "$repo" 2>&1)"; then
  bad "a stale cavepony-tool install passed verification" "$cave_output"
else
  ok "a stale cavepony-tool install is reported"
fi
assert_contains "$cave_output" \
  "LAGGING: cavepony-tool: installed build 0.4.0 lags registry baseline 0.4.18" \
  "the suffixed-name baseline lag is explicit"

# A record written before the exact-first resolution carries the stripped name
# and an unknown baseline. A standalone install passes no build evidence, so
# every artifact takes the preserved-prior branch and would keep that name
# forever unless the identity is refreshed from the current resolution.
jq '.artifacts["cavepony-tool"].registry_name = "cavepony" |
    .artifacts["cavepony-tool"].registry_version = "unknown"' \
  "$cave_record" >"$cave_record.tmp"
mv "$cave_record.tmp" "$cave_record"
own_as_fixture_tenant "$cave_record"
extension_artifacts_write "$cave_state" "$repo" "$FIXTURE_TENANT"
assert_eq "$(jq -r '.artifacts["cavepony-tool"].registry_name' "$cave_record")" "cavepony-tool" \
  "a preserved entry refreshes its stale registry name"
assert_eq "$(jq -r '.artifacts["cavepony-tool"].registry_version' "$cave_record")" "0.4.18" \
  "a preserved entry refreshes its stale registry baseline"
if cave_output="$(extension_artifacts_verify "$cave_state" "$repo" 2>&1)"; then
  bad "a stale cavepony-tool record survived a standalone install" "$cave_output"
else
  ok "a refreshed record still reports the lag"
fi

# Even an untouched legacy record cannot hide the lag: verification resolves
# the registry name from the installed file stem instead of trusting it.
jq '.artifacts["cavepony-tool"].registry_name = "cavepony" |
    .artifacts["cavepony-tool"].registry_version = "unknown"' \
  "$cave_record" >"$cave_record.tmp"
mv "$cave_record.tmp" "$cave_record"
own_as_fixture_tenant "$cave_record"
if cave_output="$(extension_artifacts_verify "$cave_state" "$repo" 2>&1)"; then
  bad "a pre-fix record silenced the cavepony-tool baseline check" "$cave_output"
else
  ok "verification re-resolves a stale recorded registry name"
fi
assert_contains "$cave_output" \
  "LAGGING: cavepony-tool: installed build 0.4.0 lags registry baseline 0.4.18" \
  "the re-resolved baseline still names the suffixed entry"

# NEGATIVE CONTROL: the bare-name registry pin still resolves, and genuinely
# current artifacts verify clean.
printf '{"version":"0.4.18"}\n' >"$cave_state/tools/cavepony-tool.capabilities.json"
printf 'ssh component\n' >"$cave_state/tools/ssh-tool.wasm"
printf '{"version":"0.1.14"}\n' >"$cave_state/tools/ssh-tool.capabilities.json"
extension_artifacts_write "$cave_state" "$repo" "$FIXTURE_TENANT" tools/cavepony-tool tools/ssh-tool
assert_eq "$(jq -r '.artifacts["ssh-tool"].registry_name' "$cave_record")" "ssh" \
  "a bare-name registry entry still resolves after stripping -tool"
assert_eq "$(jq -r '.artifacts["ssh-tool"].registry_version' "$cave_record")" "0.1.14" \
  "the bare-name baseline is recorded"
if cave_output="$(extension_artifacts_verify "$cave_state" "$repo" 2>&1)"; then
  ok "genuinely current suffixed and bare-name artifacts verify clean"
else
  bad "current artifacts failed verification" "$cave_output"
fi

# --- WI#1115: the record's registry identity is not a path -----------------
# WI#1100 contained the record's `file` field but left its sibling
# `registry_name` unvalidated, and that field still reached root's jq as the
# name component of <repo>/registry/<kind>/<name>.json. A traversal name that
# does not resolve left the baseline unknown, which silently skipped the
# registry-baseline lag leg and reported a stale installed build OK.
trav_state="$ROOT/traversal-state"
mkdir -p "$trav_state/tools"
printf 'stale component\n' >"$trav_state/tools/stale-tool.wasm"
printf '{"version":"0.1.0"}\n' >"$trav_state/tools/stale-tool.capabilities.json"
printf 'foo component\n' >"$trav_state/tools/foo-tool.wasm"
printf '{"version":"0.1.0"}\n' >"$trav_state/tools/foo-tool.capabilities.json"
# `stale-tool` resolves to a registry entry (stripped name); `foo-tool` has no
# manifest under either name, which is the state that let the record's own
# value survive into the path.
printf '{"name":"stale","version":"0.1.12"}\n' >"$repo/registry/tools/stale.json"
# An out-of-tree JSON root must never open for a baseline lookup.
evil_json="$ROOT/evil.json"
printf '{"version":"0.0.1"}\n' >"$evil_json"
chmod 600 "$evil_json"

trav_record="$(extension_artifacts_file "$trav_state")"
write_trav_record() {  # <stale_name> <foo_name> <foo_kind>
  jq -n --arg stale_name "$1" --arg foo_name "$2" --arg foo_kind "$3" \
    '{version:1,release:"2.2.4",source_commit:"unknown",artifacts:{
      "stale-tool":{kind:"tool",file:"stale-tool.wasm",sha256:"",
        artifact_version:"0.1.0",registry_version:"unknown",release:"2.2.4",
        source_commit:"unknown",registry_name:$stale_name,registry_kind:"tools",
        rebuilt:true},
      "foo-tool":{kind:"tool",file:"foo-tool.wasm",sha256:"",
        artifact_version:"0.1.0",registry_version:"unknown",release:"2.2.4",
        source_commit:"unknown",registry_name:$foo_name,registry_kind:$foo_kind,
        rebuilt:true}}}' >"$trav_record"
}
jq() { printf '%s\n' "$*" >>"$ROOT/jq-argv.log"; command jq "$@"; }

# Control: the record names the real manifest and the installed build is stale.
write_trav_record stale foo tools
jq 'del(.artifacts["foo-tool"])' "$trav_record" >"$trav_record.tmp"
mv "$trav_record.tmp" "$trav_record"
: >"$ROOT/jq-argv.log"
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "a stale build behind a correct record verified" "$trav_output"
else
  ok "a stale build behind a correct record is reported"
fi
assert_contains "$trav_output" \
  "LAGGING: stale-tool: installed build 0.1.0 lags registry baseline 0.1.12" \
  "the control row still reports the baseline lag"

# A traversal name on an entry whose stem does resolve must not win over the
# checkout: the re-resolved baseline still catches the stale build.
write_trav_record "../../../../etc/hostname" foo tools
: >"$ROOT/jq-argv.log"
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "a traversal registry_name silenced the lag check" "$trav_output"
else
  ok "a traversal registry_name cannot silence the lag check"
fi
assert_contains "$trav_output" \
  "LAGGING: stale-tool: installed build 0.1.0 lags registry baseline 0.1.12" \
  "the lag check does not depend on the tenant's registry field"
assert_not_contains "$(cat "$ROOT/jq-argv.log")" "etc/hostname" \
  "root never opens the path the record's registry_name points at"

# A traversal name on a stem with no manifest of its own: the baseline must not
# go unknown, and the entry must not be reported OK.
write_trav_record stale "../../../../etc/hostname" tools
: >"$ROOT/jq-argv.log"
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "a traversal registry_name with no manifest verified" "$trav_output"
else
  ok "a traversal registry_name with no manifest is drift"
fi
assert_contains "$trav_output" "is not a bare registry entry name" \
  "the traversal registry_name is reported instead of resolved"
assert_not_contains "$trav_output" "OK: foo-tool" \
  "the entry is never reported OK behind an unresolvable name"
assert_not_contains "$(cat "$ROOT/jq-argv.log")" "etc/hostname" \
  "root never opens a path outside <repo>/registry/<kind>"

# Pointing the name at an out-of-tree JSON root can read must not reach jq.
write_trav_record stale "../../../evil" tools
: >"$ROOT/jq-argv.log"
trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)" || true
assert_contains "$trav_output" "is not a bare registry entry name" \
  "an out-of-tree registry_name is reported instead of read"
assert_not_contains "$trav_output" "checkout expects 0.0.1" \
  "the out-of-tree file's version never becomes a baseline"
assert_not_contains "$(cat "$ROOT/jq-argv.log")" "evil" \
  "root never reads the out-of-tree JSON the record named"

# A plain name that resolves to nothing is drift too: an installed artifact the
# checkout cannot resolve has no baseline to compare against.
write_trav_record stale nonexistent tools
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "an unresolvable registry identity verified" "$trav_output"
else
  ok "an unresolvable registry identity is drift, not a skipped check"
fi
assert_contains "$trav_output" \
  "no registry entry under tools resolves installed artifact foo-tool.wasm" \
  "the unresolvable identity is named"

# The record's registry_kind reaches the artifact directory and the directory
# component of the lookup, so anything but the two real kinds is drift.
write_trav_record stale foo "../../etc"
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "a traversal registry_kind verified" "$trav_output"
else
  ok "a registry_kind that is not tools or channels is drift"
fi
assert_contains "$trav_output" "is not tools or channels" \
  "the unsafe registry_kind is reported instead of resolved"
unset -f jq

# NEGATIVE CONTROL: an unparseable record still fails closed with the corrupt
# message rather than reading as an empty install.
printf '{"version":1,"artifacts":{' >"$trav_record"
if trav_output="$(extension_artifacts_verify "$trav_state" "$repo" 2>&1)"; then
  bad "an unparseable record verified" "$trav_output"
else
  ok "an unparseable record is still unverified"
fi
assert_contains "$trav_output" "is corrupt or unreadable" \
  "the corrupt-record diagnostic is unchanged"
rm -f "$trav_record" "$evil_json" "$repo/registry/tools/stale.json"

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
  # refresh_extensions_tenant has `local name="$1"` which shadows the fixture
  # `$name`, so the stubbed installer receives `demo` as its argument. The
  # atomic writer drops to `sudo -u <name>` under root; the fixture tenant is
  # `nobody` (root) or the current user. Use FIXTURE_TENANT set at the top.
  extension_artifacts_write "$state" "$repo" "$FIXTURE_TENANT" tools/shell-tool channels/xmpp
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

# --- WI#1113: a group-writable state dir must not silently drop provenance ----
# A tenant account on a umask-002 host (user-private groups) creates
# <state>/tools 0775, and the owned-parent writer refuses a parent carrying
# group/other write bits — so every record publish returned 73 with nothing
# written while the install still reported success, and verify reported
# UNVERIFIED forever. The normalizer the installers call must clear those bits
# so the same publish lands.
umask_state="$ROOT/umask-state"
mkdir -p "$umask_state/tools" "$umask_state/channels"
chmod 755 "$umask_state"
chmod 775 "$umask_state/tools" "$umask_state/channels"
if [[ "$FIXTURE_TENANT" == nobody ]]; then chown -R "$FIXTURE_TENANT" "$umask_state"; fi
printf 'shell component\n' >"$umask_state/tools/shell-tool.wasm"
printf '{"version":"2.2.4"}\n' >"$umask_state/tools/shell-tool.capabilities.json"
umask_record="$(extension_artifacts_file "$umask_state")"

# The bug, pinned at the gate it came from: the raw owned-parent writer
# refuses a group-writable parent and commits nothing.
printf 'staged record\n' >"$ROOT/umask-staged"
if write_tenant_file_atomic "$FIXTURE_TENANT" "$umask_record" 644 owned-parent \
    <"$ROOT/umask-staged"; then
  bad "a group-writable parent accepted a record publish" "expected the owned-parent refusal"
else
  ok "the owned-parent writer refuses a group-writable parent"
fi
if [[ -e "$umask_record" ]]; then
  bad "a refused publish left a record behind" "$umask_record"
else
  ok "a refused publish leaves no provenance record"
fi

# The writer itself normalizes its parent first, so the same publish lands.
if extension_artifacts_write "$umask_state" "$repo" "$FIXTURE_TENANT" tools/shell-tool; then
  ok "the record publishes on a group-writable state dir"
else
  bad "the record does not publish on a group-writable state dir" "$umask_state/tools"
fi
assert_eq "$(stat -c %a "$umask_state/tools")" "755" \
  "the publish normalizes the group write bit on the tools directory"

if tenant_dir_owned_parent_ok "$FIXTURE_TENANT" "$umask_state/channels"; then
  ok "the normalizer accepts a tenant-owned group-writable directory"
else
  bad "the normalizer refused a tenant-owned group-writable directory" "$umask_state/channels"
fi
assert_eq "$(stat -c %a "$umask_state/channels")" "755" \
  "the normalizer clears the group write bit on the channel directory too"
if umask_verify="$(extension_artifacts_verify "$umask_state" "$repo" 2>&1)"; then
  ok "the normalized state verifies"
else
  bad "the normalized state does not verify" "$umask_verify"
fi
assert_contains "$umask_verify" "OK: shell-tool" \
  "verification proves the installed artifact against the record"

# The normalizer may only ever tighten: a directory that already satisfies the
# policy keeps its mode, and a symlinked or non-directory path is refused
# rather than chmod'd through.
chmod 700 "$umask_state/tools"
if tenant_dir_owned_parent_ok "$FIXTURE_TENANT" "$umask_state/tools"; then
  ok "the normalizer accepts a directory that already satisfies the policy"
else
  bad "the normalizer refused a 0700 tenant-owned directory" "$umask_state/tools"
fi
assert_eq "$(stat -c %a "$umask_state/tools")" "700" \
  "the normalizer never loosens an already-accepted mode"
ln -s "$umask_state/tools" "$ROOT/umask-state-link"
if tenant_dir_owned_parent_ok "$FIXTURE_TENANT" "$ROOT/umask-state-link"; then
  bad "the normalizer followed a symlinked directory" "$ROOT/umask-state-link"
else
  ok "the normalizer refuses a symlinked directory"
fi
if tenant_dir_owned_parent_ok "$FIXTURE_TENANT" "$umask_state/tools/shell-tool.wasm"; then
  bad "the normalizer accepted a regular file" "$umask_state/tools/shell-tool.wasm"
else
  ok "the normalizer refuses a non-directory"
fi

# --- WI#1125: the record path itself must go through the contained open ---
# WI#1116 closed the .wasm/sidecar open; the record file was still opened by
# bare path behind a `-f` gate. A tenant flipping the record regular<->FIFO
# must never park root, and a record symlinked out of tree must never be read
# as provenance.
record_race_state="$ROOT/record-race-state"
mkdir -p "$record_race_state/tools"
printf '{"version":1,"artifacts":{}}\n' >"$record_race_state/tools/real-record"
mkfifo "$record_race_state/tools/pipe-record"
record_flipper() {
  while :; do
    ln -sfn real-record "$record_race_state/tools/extension-artifacts.json" 2>/dev/null || true
    ln -sfn pipe-record "$record_race_state/tools/extension-artifacts.json" 2>/dev/null || true
  done
}
record_flipper &
record_flipper_pid=$!
record_race_hangs=0
record_race_other=0
for _ in $(seq 1 40); do
  record_race_out="$(timeout 5 bash -c '
    set -uo pipefail
    say() { printf "%s\n" "$*"; }
    source "$1/mt-admin-lib/18-extension-artifacts.sh"
    extension_artifact_record_open "$2"
    rc=$?
    extension_artifact_record_close "${EXTENSION_ARTIFACT_RECORD_FD:-}"
    printf "rc=%s\n" "$rc"
  ' _ "$SCRIPTS_DIR" "$record_race_state" 2>&1)"
  [[ "$?" -eq 124 ]] && record_race_hangs=$((record_race_hangs + 1))
  case "$record_race_out" in
    *"rc=0"* | *"rc=2"*) ;;
    *) record_race_other=$((record_race_other + 1)) ;;
  esac
done
kill "$record_flipper_pid" 2>/dev/null || true
wait "$record_flipper_pid" 2>/dev/null || true
assert_eq "$record_race_hangs" "0" \
  "a record path flipped to a FIFO never blocks the record open"
assert_eq "$record_race_other" "0" \
  "every flipped record open is a contained read or a refusal"

# The same flip must not wedge the readers that reach the record by name.
record_read_hangs=0
record_read_other=0
record_flipper &
record_flipper_pid=$!
for _ in $(seq 1 20); do
  record_read_out="$(timeout 5 bash -c '
    set -uo pipefail
    say() { printf "%s\n" "$*"; }
    source "$1/mt-admin-lib/18-extension-artifacts.sh"
    printf "rel=%s\n" "$(extension_artifact_recorded_release "$2" shell-tool)"
    printf "prior=%s\n" "$(extension_artifact_prior_entry "$2" shell-tool)"
  ' _ "$SCRIPTS_DIR" "$record_race_state" 2>&1)"
  [[ "$?" -eq 124 ]] && record_read_hangs=$((record_read_hangs + 1))
  case "$record_read_out" in
    *"rel="* | *"prior="*) ;;
    *) record_read_other=$((record_read_other + 1)) ;;
  esac
done
kill "$record_flipper_pid" 2>/dev/null || true
wait "$record_flipper_pid" 2>/dev/null || true
assert_eq "$record_read_hangs" "0" \
  "recorded_release and prior_entry never block on a flipping record"
assert_eq "$record_read_other" "0" \
  "recorded_release and prior_entry always answer a flipping record"

# A static FIFO at the record path is refused by the contained open. It is
# reached by the pre-open `-f` gate first (rc 1, the same "no record" the old
# gate reported), so verify reports the record as absent and runs the
# record-independent scan instead of parking root on a writer that never comes.
fifo_record_state="$ROOT/fifo-record-state"
mkdir -p "$fifo_record_state/tools"
mkfifo "$fifo_record_state/tools/extension-artifacts.json"
fifo_record_out="$(timeout 10 bash -c '
  set -uo pipefail
  say() { printf "%s\n" "$*"; }
  source "$1/mt-admin-lib/18-extension-artifacts.sh"
  extension_artifact_record_open "$2"
  printf "rc=%s\n" "$?"
  extension_artifacts_verify "$2" "$3"
' _ "$SCRIPTS_DIR" "$fifo_record_state" "$repo" 2>&1 || true)"
assert_contains "$fifo_record_out" "rc=2" "a FIFO at the record path is refused"
assert_contains "$fifo_record_out" "no installed-artifact record at" \
  "verify reports the unopenable record as absent, never as a hang"
assert_contains "$fifo_record_out" "UNVERIFIED" \
  "a flipping-free FIFO record still fails verification closed"

# A record symlinked out of tree is never accepted as provenance: `-f`
# follows symlinks, so the tenant could otherwise point root at a JSON it
# chose.
link_record_state="$ROOT/link-record-state"
mkdir -p "$link_record_state/tools"
outside_record="$ROOT/outside-record.json"
printf '{"version":1,"artifacts":{}}\n' >"$outside_record"
ln -s "$outside_record" "$link_record_state/tools/extension-artifacts.json"
link_record_out="$(timeout 10 bash -c '
  set -uo pipefail
  say() { printf "%s\n" "$*"; }
  source "$1/mt-admin-lib/18-extension-artifacts.sh"
  extension_artifact_record_open "$2"
  printf "rc=%s\n" "$?"
  extension_artifacts_verify "$2" "$3"
' _ "$SCRIPTS_DIR" "$link_record_state" "$repo" 2>&1 || true)"
assert_contains "$link_record_out" "rc=2" \
  "a record symlinked out of tree is refused, not followed"
assert_contains "$link_record_out" "is not a contained regular file" \
  "verify reports the symlinked record instead of reading it"

# A real record still reads through the contained descriptor.
rm -f "$link_record_state/tools/extension-artifacts.json"
printf '{"version":1,"release":"2.2.4","artifacts":{"shell-tool":{"release":"2.2.2"}}}\n' \
  >"$link_record_state/tools/extension-artifacts.json"
assert_eq "$(extension_artifact_recorded_release "$link_record_state" shell-tool)" "2.2.2" \
  "a contained record still reports its recorded release"
assert_eq "$(extension_artifact_prior_entry "$link_record_state" shell-tool)" \
  '{"release":"2.2.2"}' "a contained record still yields its prior entry"

if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail"
  exit 1
fi
printf 'RESULT: all %d extension-artifact checks passed\n' "$pass"
