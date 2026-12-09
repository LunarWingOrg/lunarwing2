#!/usr/bin/env bash
# WI#1085: extension-artifact health detection and the opt-in periodic refresh.
#
# The motivating case: a `shell` tool built by release 2.2.2 (e484a026) stays
# installed and byte-identical while the tenant checkout moves to 2.2.4. The
# health check must report that lag with an actionable refresh command, a
# current record must be healthy, and a pre-record install must stay healthy
# unless its capabilities version actually lags the checkout baseline.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CHECK="$ROOT/health-extension-artifacts.sh"
REFRESH="$ROOT/refresh-extension-artifacts.sh"
FIXTURE="$(mktemp -d "${TMPDIR:-/tmp}/ext-artifacts-health.XXXXXX")"
trap 'rm -rf "$FIXTURE"' EXIT

passes=0 failures=0
pass() { printf 'PASS: %s\n' "$1"; passes=$((passes + 1)); }
fail() { printf 'FAIL: %s\n' "$1" >&2; failures=$((failures + 1)); }
assert_eq() { if [[ "$1" == "$2" ]]; then pass "$3"; else fail "$3 (got '$1', want '$2')"; fi; }
assert_contains() { if [[ "$1" == *"$2"* ]]; then pass "$3"; else fail "$3 (missing: $2; output: ${1:-<empty>})"; fi; }
assert_absent() { if [[ "$1" != *"$2"* ]]; then pass "$3"; else fail "$3 (unexpected: $2)"; fi; }

registry="$FIXTURE/ports.json"
printf '%s\n' '{"version":1,"tenants":{"alpha":{"user":"alpha"}}}' >"$registry"

repo="$FIXTURE/repo"
state="$FIXTURE/state"
mkdir -p "$repo/registry/tools" "$repo/registry/channels" "$state/tools" "$state/channels"
cat >"$repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML
printf '%s\n' '{"name":"shell","version":"2.2.4","source":{"dir":"tools-src/shell","capabilities":"shell-tool.capabilities.json"}}' \
  >"$repo/registry/tools/shell.json"
git -C "$repo" init -q
git -C "$repo" add Cargo.toml
git -C "$repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q -m fixture
commit="$(git -C "$repo" rev-parse HEAD)"

printf 'shell component\n' >"$state/tools/shell-tool.wasm"
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"

run_check() {
  SELF_HEAL_TENANTS_FILE="$registry" \
  HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT="$1" \
  HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT="$2" \
  HEALTH_EXTENSION_ARTIFACTS_TENANTS_FILE="$registry" \
    bash "$CHECK"
}

write_record() {  # <release> <commit>
  local sha
  sha="$(sha256sum "$state/tools/shell-tool.wasm" | awk '{print $1}')"
  jq -n \
    --arg release "$1" \
    --arg commit "$2" \
    --arg sha "$sha" \
    '{version:1,release:$release,source_commit:$commit,artifacts:{
        "shell-tool":{kind:"tool",file:"shell-tool.wasm",sha256:$sha,bytes:16,
          artifact_version:"2.2.4",registry_version:"2.2.4",source:"tools-src/shell",
          release:$release,source_commit:$commit,registry_name:"shell",registry_kind:"tools"}}}' \
    >"$state/tools/extension-artifacts.json"
}

# ── Current record is healthy ───────────────────────────────────────────────
write_record 2.2.4 "$commit"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a current install record is healthy"
assert_eq "$(jq -r '.status' <<<"$output")" "healthy" "status is healthy"
assert_eq "$(jq -r '.metrics.instances[0].record' <<<"$output")" "true" "the record is reported present"
assert_eq "$(jq -r '.metrics.instances[0].checked' <<<"$output")" "1" "one artifact was checked"

# ── No-source-change release lag is detected ────────────────────────────────
write_record 2.2.2 e484a026b51125506aa85770f156debd865b2cdc
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an artifact left at the previous release degrades the check"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" "status is degraded"
assert_contains "$output" "artifact built by release 2.2.2; checkout is 2.2.4" \
  "the diagnostic names both releases"
assert_contains "$output" "refresh-extensions" \
  "the diagnostic carries the actionable refresh command"

# ── An artifact kept by a skipped install has no provenance to trust ────────
write_record 2.2.4 "$commit"
jq '.artifacts["shell-tool"].rebuilt = false |
    .artifacts["shell-tool"].release = "unknown" |
    .artifacts["shell-tool"].source_commit = "unknown"' \
  "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an artifact with no build provenance degrades the check"
assert_contains "$output" "artifact was not rebuilt by the last install" \
  "the unproven-provenance diagnostic is explicit"
assert_contains "$output" "refresh-extensions" \
  "the unproven-provenance diagnostic carries the actionable command"

# ── A present record cannot silence the installed-version/baseline check ────
# The record's artifact_version is copied from the same caps file, so a record
# that agrees with the installed build still must not hide a baseline lag.
write_record 2.2.4 "$commit"
printf '%s\n' '{"version":"2.2.2","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
jq '.artifacts["shell-tool"].artifact_version = "2.2.2"' \
  "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a record that matches a lagging build still degrades the check"
assert_contains "$output" "installed build 2.2.2 lags registry baseline 2.2.4" \
  "the record-present diagnostic compares with the registry baseline"
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"

# ── Tampered bytes are drift ────────────────────────────────────────────────
write_record 2.2.4 "$commit"
printf 'tampered\n' >>"$state/tools/shell-tool.wasm"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an artifact whose bytes changed is drift"
assert_contains "$output" "does not match its install record" "drift names the record mismatch"

# ── A corrupt record is degraded, never an empty-install pass ───────────────
printf '{"version":1,"artifacts":{' >"$state/tools/extension-artifacts.json"
printf 'shell component\n' >"$state/tools/shell-tool.wasm"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a corrupt install record degrades the check"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" "corrupt record status is degraded"
assert_contains "$output" "corrupt or unreadable" "the corrupt-record diagnostic is explicit"
assert_contains "$output" "refresh-extensions" \
  "the corrupt-record diagnostic carries the actionable command"

# A valid but empty artifacts object is an empty install only when nothing is
# installed. An installed WASM the record omits must be reported, not hidden by
# the empty record (WI#1100).
printf '{"version":1,"release":"2.2.4","artifacts":{}}' \
  >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an empty record does not hide an installed artifact"
assert_contains "$output" "shell-tool: installed artifact has no entry in the install record" \
  "the unrecorded artifact is named"

# With the artifacts actually absent it is a real empty install.
mkdir -p "$FIXTURE/stashed"
mv "$state/tools/shell-tool.wasm" "$state/tools/shell-tool.capabilities.json" "$FIXTURE/stashed/"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a valid empty record is healthy"
assert_eq "$(jq -r '.metrics.instances[0].checked' <<<"$output")" "0" \
  "an empty record checked nothing"
mv "$FIXTURE/stashed/shell-tool.wasm" "$FIXTURE/stashed/shell-tool.capabilities.json" "$state/tools/"

# ── The record cannot point the privileged read outside the directory ───────
outside="$FIXTURE/outside/rootonly"
mkdir -p "$FIXTURE/outside"
printf 'outside secret\n' >"$outside"
outside_sha="$(sha256sum "$outside" | awk '{print $1}')"
jq -n --arg sha "$outside_sha" '{version:1,release:"2.2.4",source_commit:"unknown",artifacts:{
    "evil":{kind:"tool",file:"../outside/rootonly",sha256:$sha,bytes:15,
      artifact_version:"9.9.9",registry_version:"9.9.9",source:"tools-src/evil",
      release:"2.2.4",source_commit:"unknown",registry_name:"shell",
      registry_kind:"tools",rebuilt:true}}}' \
  >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a record naming a path outside the artifact dir degrades"
assert_contains "$output" "is not a bare <name>.wasm artifact" \
  "the outside path is rejected before it is resolved"
if [[ "$output" == *"$outside_sha"* || "$output" == *"OK"*"evil"* ]]; then
  fail "root hashed the record's outside path"
else
  pass "root never hashed the record's outside path"
fi

# Prove it directly: a logging sha256sum stub records every path the probe
# hands to the hash tool. The rejected outside path must not appear.
real_sha256sum="$(command -v sha256sum)"
mkdir -p "$FIXTURE/bin"
cat >"$FIXTURE/bin/sha256sum" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$SHA_ARGV_LOG"
exec "$REAL_SHA256SUM" "$@"
STUB
chmod +x "$FIXTURE/bin/sha256sum"
SHA_ARGV_LOG="$FIXTURE/sha-argv.log" REAL_SHA256SUM="$real_sha256sum" \
  PATH="$FIXTURE/bin:$PATH" \
  SELF_HEAL_TENANTS_FILE="$registry" \
  HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT="$state" \
  HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT="$repo" \
  HEALTH_EXTENSION_ARTIFACTS_TENANTS_FILE="$registry" \
  bash "$CHECK" >/dev/null 2>&1 || true
if grep -q "outside/rootonly" "$FIXTURE/sha-argv.log" 2>/dev/null; then
  fail "the probe invoked the hash tool on the outside path"
else
  pass "the probe never invokes the hash tool on the outside path"
fi
rm -f "$FIXTURE/bin/sha256sum"

# A symlinked artifact inside the directory is equally rejected: containment is
# checked on the opened descriptor, not the retargetable pathname.
ln -s "$outside" "$state/tools/evil-link.wasm"
jq -n --arg sha "$outside_sha" '{version:1,release:"2.2.4",source_commit:"unknown",artifacts:{
    "evil-link":{kind:"tool",file:"evil-link.wasm",sha256:$sha,bytes:15,
      artifact_version:"9.9.9",registry_version:"9.9.9",source:"tools-src/evil",
      release:"2.2.4",source_commit:"unknown",registry_name:"shell",
      registry_kind:"tools",rebuilt:true}}}' \
  >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a symlinked artifact escaping the state dir degrades"
assert_contains "$output" "is not a contained regular file" \
  "the symlink is rejected instead of followed"
if [[ "$output" == *"$outside_sha"* ]]; then
  fail "root hashed the symlink target"
else
  pass "root never hashed the symlink target"
fi
rm -f "$state/tools/evil-link.wasm"

# ── An installed artifact the record omits degrades the check ───────────────
write_record 2.2.4 "$commit"
printf 'stray guest\n' >"$state/tools/stray-tool.wasm"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an unrecorded installed artifact degrades the check"
assert_contains "$output" "stray-tool: installed artifact has no entry in the install record" \
  "the unrecorded artifact is named"
rm -f "$state/tools/stray-tool.wasm"

# ── Missing or invalid capabilities cannot count as healthy ─────────────────
write_record 2.2.4 "$commit"
mv "$state/tools/shell-tool.capabilities.json" "$FIXTURE/shell-caps.stash"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a missing capabilities sidecar degrades the check"
assert_contains "$output" "capabilities file shell-tool.capabilities.json is missing" \
  "the missing sidecar is named"
mv "$FIXTURE/shell-caps.stash" "$state/tools/shell-tool.capabilities.json"

printf '{not json\n' >"$state/tools/shell-tool.capabilities.json"
write_record 2.2.4 "$commit"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a malformed capabilities sidecar degrades the check"
assert_contains "$output" "capabilities file shell-tool.capabilities.json is not valid JSON" \
  "the malformed sidecar is named"

# A valid sidecar with no declared version cannot dodge the baseline check.
printf '%s\n' '{"wit_version":"0.3.0"}' >"$state/tools/shell-tool.capabilities.json"
write_record 2.2.4 "$commit"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a capabilities file with no version degrades the check"
assert_contains "$output" "capabilities declare no version; cannot compare with registry baseline 2.2.4" \
  "the stripped version is compared with the registry baseline"

# A capabilities symlink escaping the artifact directory is never read.
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
write_record 2.2.4 "$commit"
mv "$state/tools/shell-tool.capabilities.json" "$FIXTURE/shell-caps.stash"
ln -s "$outside" "$state/tools/shell-tool.capabilities.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a symlinked capabilities sidecar degrades the check"
assert_contains "$output" "capabilities file shell-tool.capabilities.json is not a contained regular file" \
  "the escaping sidecar is rejected"
if [[ "$output" == *"$outside_sha"* ]]; then
  fail "root hashed the capabilities symlink target"
else
  pass "root never hashed the capabilities symlink target"
fi
rm -f "$state/tools/shell-tool.capabilities.json"
mv "$FIXTURE/shell-caps.stash" "$state/tools/shell-tool.capabilities.json"
write_record 2.2.4 "$commit"

# ── No record: capability version vs registry baseline ──────────────────────
rm -f "$state/tools/extension-artifacts.json"
printf 'shell component\n' >"$state/tools/shell-tool.wasm"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a pre-record install at the current baseline is not a failure"
assert_eq "$(jq -r '.metrics.instances[0].record' <<<"$output")" "false" "the missing record is reported"

printf '%s\n' '{"version":"2.2.2","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a pre-record install older than the baseline is detected"
assert_contains "$output" "installed build 2.2.2 lags registry baseline 2.2.4" \
  "the pre-record diagnostic names both versions"

# ── No state directory is not a failure ─────────────────────────────────────
output="$(run_check "$FIXTURE/missing-state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a tenant without a state directory stays healthy"
assert_eq "$(jq -r '.metrics.instances[0].present' <<<"$output")" "false" "the missing state is reported"

# ── Disabled check ──────────────────────────────────────────────────────────
output="$(HEALTH_EXTENSION_ARTIFACTS_ENABLED=false bash "$CHECK")"; rc=$?
assert_eq "$rc" "0" "a disabled check is healthy"
assert_eq "$(jq -r '.metrics.enabled' <<<"$output")" "false" "the disabled check says so"

# ── Opt-in periodic refresh ─────────────────────────────────────────────────
BIN="$FIXTURE/bin"
mkdir -p "$BIN"
cat >"$BIN/mt-admin" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$INVOCATIONS"
case "${1:-}" in
  verify-extensions) exit "${VERIFY_RC:-0}" ;;
  refresh-extensions) exit "${REFRESH_RC:-0}" ;;
esac
exit 0
STUB
chmod +x "$BIN/mt-admin"
refresh_state="$FIXTURE/refresh-state"

run_refresh() {
  INVOCATIONS="$FIXTURE/invocations" \
  SELF_HEAL_TENANTS_FILE="$registry" \
  HEALTH_EXTENSION_ARTIFACT_MT_ADMIN="$BIN/mt-admin" \
  HEALTH_EXTENSION_ARTIFACT_REFRESH_STATE_DIR="$refresh_state" \
  HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS="${HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS:-604800}" \
    bash "$REFRESH"
}

: >"$FIXTURE/invocations"
HEALTH_EXTENSION_ARTIFACT_REFRESH=false run_refresh
assert_absent "$(cat "$FIXTURE/invocations")" "verify-extensions" \
  "a disabled refresh invokes nothing"

: >"$FIXTURE/invocations"
HEALTH_EXTENSION_ARTIFACT_REFRESH=true run_refresh
assert_contains "$(cat "$FIXTURE/invocations")" "verify-extensions alpha" \
  "an enabled refresh checks the tenant"
assert_absent "$(cat "$FIXTURE/invocations")" "refresh-extensions" \
  "a tenant whose record verifies is not rebuilt"

: >"$FIXTURE/invocations"
rm -f "$refresh_state/alpha.last"
HEALTH_EXTENSION_ARTIFACT_REFRESH=true VERIFY_RC=1 run_refresh
assert_contains "$(cat "$FIXTURE/invocations")" "refresh-extensions alpha" \
  "a lagging tenant is rebuilt and reinstalled"
stamp="$refresh_state/alpha.last"
if [[ -s "$stamp" ]]; then pass "a successful refresh records a timestamp"; else fail "no refresh timestamp"; fi

: >"$FIXTURE/invocations"
HEALTH_EXTENSION_ARTIFACT_REFRESH=true VERIFY_RC=1 run_refresh
assert_eq "$(wc -l <"$FIXTURE/invocations" | tr -d ' ')" "0" \
  "a tenant refreshed within the interval is skipped"

: >"$FIXTURE/invocations"
rm -f "$refresh_state/alpha.last"
HEALTH_EXTENSION_ARTIFACT_REFRESH=true VERIFY_RC=1 REFRESH_RC=1 \
  HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS=0 run_refresh
assert_contains "$(cat "$FIXTURE/invocations")" "refresh-extensions alpha" \
  "a failed refresh is retried once the interval allows"
if [[ -s "$stamp" ]]; then pass "a failed refresh also stamps its attempt"; else fail "no stamp after failure"; fi

: >"$FIXTURE/invocations"
HEALTH_EXTENSION_ARTIFACT_REFRESH=true VERIFY_RC=1 REFRESH_RC=1 run_refresh
assert_absent "$(cat "$FIXTURE/invocations")" "refresh-extensions" \
  "a broken build is not rebuilt on every tick"

printf '%d passed, %d failed\n' "$passes" "$failures"
((failures == 0))
