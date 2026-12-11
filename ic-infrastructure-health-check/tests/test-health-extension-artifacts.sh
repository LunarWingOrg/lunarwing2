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
printf '%s\n' '{"name":"shell","version":"2.2.4"}' >"$repo/registry/tools/shell.json"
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

# The record proves nothing, so a lagging artifact behind a corrupt record must
# still be named rather than left behind the corrupt-record diagnostic. WI#1100
# gave that baseline scan its containment boundary, which is what unblocked
# running it on this path (AWL-1 on !3120). The corrupt record stays the
# reported cause and the verdict stays degraded.
printf '%s\n' '{"version":"2.2.2","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
printf '{"version":1,"artifacts":{' >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a corrupt record behind a lagging baseline degrades the check"
assert_contains "$output" "corrupt or unreadable" \
  "the corrupt record is still the reported cause"
assert_contains "$output" "installed build 2.2.2 lags registry baseline 2.2.4" \
  "the lagging artifact behind a corrupt record is named"
assert_contains "$output" "refresh-extensions" \
  "the lagging artifact behind a corrupt record carries the actionable command"
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"

# A corrupt record must not turn a current install into a false lag either: the
# scan runs, finds nothing older than the baseline, and only the corrupt-record
# diagnostic remains.
printf '{"version":1,"artifacts":{' >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a corrupt record over a current install still degrades"
assert_absent "$output" "lags registry baseline" \
  "a current artifact behind a corrupt record is not reported as lagging"

# A valid but empty artifacts object with artifacts still installed is NOT an
# empty install: the record is tenant-writable, so a narrowed record must not
# hide the installed set (WI#1100).
printf '{"version":1,"release":"2.2.4","artifacts":{}}' \
  >"$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an empty record hiding installed artifacts degrades"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" \
  "the narrowed record is degraded"
assert_contains "$output" "shell-tool: installed artifact has no entry in the install record" \
  "the artifact missing from the record is named"

# A genuinely empty install (no wasm on disk) stays healthy.
empty_state="$FIXTURE/empty-state"
mkdir -p "$empty_state/tools" "$empty_state/channels"
printf '{"version":1,"release":"2.2.4","artifacts":{}}' \
  >"$empty_state/tools/extension-artifacts.json"
output="$(run_check "$empty_state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a valid empty record is healthy"
assert_eq "$(jq -r '.metrics.instances[0].checked' <<<"$output")" "0" \
  "an empty record checked nothing"

# ── WI#1100: the tenant-writable record is not ground truth ────────────────
# A record naming a path outside the artifact directory must never be resolved:
# root must not stat or hash it, and its real sha must never reach the report.
outside="$FIXTURE/outside-rootonly"
printf 'root-only secret material\n' >"$outside"
outside_sha="$(sha256sum "$outside" | awk '{print $1}')"
write_record 2.2.4 "$commit"
jq --arg sha "$outside_sha" --arg commit "$commit" \
  '.artifacts = {evil: {kind:"tool",file:"../../outside-rootonly",sha256:$sha,
    artifact_version:"unknown",registry_version:"unknown",release:"2.2.4",
    source_commit:$commit,registry_name:"unknown",registry_kind:"tools",
    rebuilt:true}}' \
  "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a record naming a path outside the artifact directory degrades"
assert_contains "$output" "is not a bare <name>.wasm artifact" \
  "the outside path is reported instead of resolved"
assert_absent "$output" "$outside_sha" \
  "the outside file is never hashed into the report"

# An absolute or nested path is rejected the same way.
for bad_file in "/etc/passwd" "sub/shell-tool.wasm"; do
  jq --arg f "$bad_file" --arg commit "$commit" \
    '.artifacts = {evil: {kind:"tool",file:$f,sha256:"",
      artifact_version:"unknown",registry_version:"unknown",release:"2.2.4",
      source_commit:$commit,registry_name:"unknown",registry_kind:"tools",
      rebuilt:true}}' \
    "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
  mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
  output="$(run_check "$state" "$repo")"; rc=$?
  assert_eq "$rc" "1" "a record naming '$bad_file' degrades"
  assert_contains "$output" "is not a bare <name>.wasm artifact" \
    "the path-carrying file name is reported, not resolved"
done

# An installed artifact the record omits degrades the component.
printf 'xmpp channel\n' >"$state/channels/xmpp.wasm"
printf '%s\n' '{"version":"0.1.28","wit_version":"0.3.0"}' \
  >"$state/channels/xmpp.capabilities.json"
write_record 2.2.4 "$commit"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an installed artifact missing from the record degrades"
assert_contains "$output" "xmpp: installed artifact has no entry in the install record" \
  "the unrecorded artifact is named"
rm -f "$state/channels/xmpp.wasm" "$state/channels/xmpp.capabilities.json"

# A capabilities sidecar the checkout requires cannot be silently removed.
printf '%s\n' '{"name":"shell","version":"2.2.4","source":{"capabilities":"shell-tool.capabilities.json"}}' \
  >"$repo/registry/tools/shell.json"
caps_backup="$FIXTURE/shell-caps.backup"
cp "$state/tools/shell-tool.capabilities.json" "$caps_backup"
rm -f "$state/tools/shell-tool.capabilities.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a deleted required capabilities sidecar degrades"
assert_contains "$output" "capabilities file shell-tool.capabilities.json is missing" \
  "the missing-sidecar diagnostic names the sidecar"

# The record cannot waive the sidecar requirement by claiming no version.
write_record 2.2.4 "$commit"
jq '.artifacts["shell-tool"].artifact_version = "unknown"' \
  "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "the record cannot waive a required capabilities sidecar"
assert_contains "$output" "capabilities file shell-tool.capabilities.json is missing" \
  "the waived sidecar is still reported"

# A tenant-planted symlink named like a sidecar is never followed by root.
rm -f "$state/tools/shell-tool.capabilities.json"
ln -s "$outside" "$state/tools/shell-tool.capabilities.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a symlinked capabilities sidecar degrades"
assert_contains "$output" "is not a contained JSON object" \
  "the symlinked sidecar is reported as uncontained"
assert_absent "$output" "$outside_sha" \
  "the symlink target is never hashed into the report"
rm -f "$state/tools/shell-tool.capabilities.json"
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"
printf '%s\n' '{"name":"shell","version":"2.2.4"}' >"$repo/registry/tools/shell.json"

# ── WI#1114: a sidecar that declares no version ─────────────────────────────
# `artifact_caps_version` prints the empty string for `{}` / `{"version":null}`,
# so this component tests the empty string while mt-admin's `verify-extensions`
# keyed its guard on the `unknown` sentinel: the two halves of the same control
# disagreed on identical on-disk state (mt-admin said OK, this said DRIFT).
# Both now share one predicate; the health half is pinned here so the agreement
# cannot regress, and the record is rewritten to carry `artifact_version:
# unknown` so nothing but the sidecar's own absence of a version is in play.
for versionless_caps in '{}' '{"version":null}'; do
  write_record 2.2.4 "$commit"
  jq '.artifacts["shell-tool"].artifact_version = "unknown"' \
    "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
  mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
  printf '%s\n' "$versionless_caps" >"$state/tools/shell-tool.capabilities.json"
  output="$(run_check "$state" "$repo")"; rc=$?
  assert_eq "$rc" "1" "a sidecar declaring no version degrades ($versionless_caps)"
  assert_eq "$(jq -r '.status' <<<"$output")" "degraded" \
    "status is degraded for a versionless sidecar ($versionless_caps)"
  assert_contains "$output" \
    "shell-tool: capabilities declare no version; cannot compare with registry baseline 2.2.4" \
    "the versionless-sidecar diagnostic names the registry baseline ($versionless_caps)"
done

# NEGATIVE CONTROL: a populated version equal to the baseline stays healthy.
cp "$caps_backup" "$state/tools/shell-tool.capabilities.json"
write_record 2.2.4 "$commit"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a populated version equal to the baseline stays healthy"
assert_eq "$(jq -r '.status' <<<"$output")" "healthy" \
  "status is healthy for a versioned sidecar"

# A record key carrying control bytes cannot forge a report line.
write_record 2.2.4 "$commit"
jq --arg commit "$commit" \
  '.artifacts = {("evil\nshell-tool: installed build 9.9.9 lags registry baseline 0.0.1"):
    {kind:"tool",file:"shell-tool.wasm",sha256:"",artifact_version:"unknown",
     registry_version:"unknown",release:"2.2.4",source_commit:$commit,
     registry_name:"unknown",registry_kind:"tools",rebuilt:true}}' \
  "$state/tools/extension-artifacts.json" >"$state/tools/record.tmp"
mv "$state/tools/record.tmp" "$state/tools/extension-artifacts.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a record key carrying control bytes degrades"
assert_contains "$output" "is not a plain artifact key" "the forged key is reported"
assert_eq "$(jq -r '[.issues[] | select(startswith("shell-tool: installed build 9.9.9"))] | length' <<<"$output")" "0" \
  "a record key cannot forge an issue line"

# An absent recorded artifact stays absent: the read-only open must not create
# the file it was asked to verify.
absent_state="$FIXTURE/absent-state"
mkdir -p "$absent_state/tools"
printf '{"version":1,"release":"2.2.4","artifacts":{"ghost":{"kind":"tool",
  "file":"ghost.wasm","sha256":"","artifact_version":"unknown",
  "registry_version":"unknown","release":"2.2.4","source_commit":"unknown",
  "registry_name":"unknown","registry_kind":"tools","rebuilt":true}}}' \
  >"$absent_state/tools/extension-artifacts.json"
output="$(run_check "$absent_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an absent recorded artifact degrades"
assert_contains "$output" "recorded artifact ghost.wasm is missing from" \
  "an absent recorded artifact is reported as missing"
if [[ -e "$absent_state/tools/ghost.wasm" ]]; then
  fail "the probe created the artifact it was asked to verify"
else
  pass "the probe never creates the artifact it was asked to verify"
fi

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

# ── WI#1117: a deleted sidecar must not read as "healthy, checked 0" ────────
# The no-record branch is driven by the sidecars, so an installed artifact
# whose tenant-owned sidecar is gone contributes nothing at all: the tenant
# reports an empty, successful check while an artifact has no verifiable
# identity. The installed `*.wasm` files must be swept too.
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$state/tools/shell-tool.capabilities.json"
sidecar_backup="$FIXTURE/no-record-caps.backup"
cp "$state/tools/shell-tool.capabilities.json" "$sidecar_backup"
rm -f "$state/tools/shell-tool.capabilities.json"
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a pre-record artifact with a deleted sidecar degrades"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" \
  "the deleted-sidecar tenant is degraded, not healthy"
assert_eq "$(jq -r '.metrics.instances[0].drift' <<<"$output")" "1" \
  "the unidentifiable artifact counts as drift"
assert_contains "$output" \
  "shell-tool: installed artifact has no capabilities sidecar" \
  "the unidentifiable artifact is named"
assert_contains "$output" "refresh-extensions" \
  "the deleted-sidecar diagnostic carries the actionable command"
cp "$sidecar_backup" "$state/tools/shell-tool.capabilities.json"

# NEGATIVE CONTROL: a no-record tenant whose artifacts all carry sidecars at
# the baseline stays healthy, exit 0.
output="$(run_check "$state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a no-record tenant with matching sidecars stays healthy"
assert_eq "$(jq -r '.status' <<<"$output")" "healthy" \
  "the no-record negative control is healthy"
assert_eq "$(jq -r '.metrics.instances[0].drift' <<<"$output")" "0" \
  "the no-record negative control reports no drift"

# A no-record tenant with no installed artifacts at all still checks nothing
# and stays healthy.
bare_state="$FIXTURE/bare-state"
mkdir -p "$bare_state/tools" "$bare_state/channels"
output="$(run_check "$bare_state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a no-record tenant with no artifacts is healthy"
assert_eq "$(jq -r '.metrics.instances[0].checked' <<<"$output")" "0" \
  "a no-record tenant with no artifacts checked nothing"

# ── WI#1130: an unresolvable registry stem must not read as checked/healthy ──
# The manifest-absent sibling of the deleted-sidecar case above. A readable
# sidecar whose stem resolves no manifest under registry/<kind>/ has no
# baseline to compare with, so the old `-n "$baseline"` guard skipped the
# comparison, incremented scan_checked and left drift at 0. The record branch
# already reports this state as drift; the two must agree.
ghost_state="$FIXTURE/ghost-state"
mkdir -p "$ghost_state/tools" "$ghost_state/channels"
printf 'ghost component\n' >"$ghost_state/tools/ghost-tool.wasm"
printf '%s\n' '{"version":"2.2.0"}' \
  >"$ghost_state/tools/ghost-tool.capabilities.json"
output="$(run_check "$ghost_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a pre-record artifact with no registry manifest degrades"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" \
  "the unresolvable-stem tenant is degraded, not healthy"
assert_eq "$(jq -r '.metrics.instances[0].drift' <<<"$output")" "1" \
  "the unresolvable artifact counts as drift"
assert_eq "$(jq -r '.metrics.instances[0].checked' <<<"$output")" "0" \
  "the unresolvable artifact is not counted as checked"
assert_contains "$output" \
  "ghost-tool: no registry entry under tools resolves installed artifact ghost-tool.wasm" \
  "the unresolvable artifact is named"
assert_contains "$output" "refresh-extensions" \
  "the unresolvable-stem diagnostic carries the actionable command"

# NEGATIVE CONTROL: a resolvable lagging artifact still reports its baseline
# lag, so the new leg did not displace the existing comparison.
lag_state="$FIXTURE/lag-state"
mkdir -p "$lag_state/tools" "$lag_state/channels"
printf 'shell component\n' >"$lag_state/tools/shell-tool.wasm"
printf '%s\n' '{"version":"2.2.2"}' \
  >"$lag_state/tools/shell-tool.capabilities.json"
output="$(run_check "$lag_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a resolvable lagging artifact still degrades"
assert_contains "$output" "installed build 2.2.2 lags registry baseline 2.2.4" \
  "a resolvable lagging artifact still reports its baseline lag"
assert_absent "$output" "no registry entry under" \
  "a resolvable artifact is not reported as unresolvable"

# ── WI#1106: a registry entry pinned under the suffixed tool name ──────────
# The same asymmetry the daemon resolves exactly-first: tenant tooling installs
# cavepony-tool.wasm while the registry pins it as cavepony-tool.json, so
# stripping -tool before the lookup would leave the baseline empty.
printf '%s\n' '{"name":"cavepony-tool","version":"0.4.18"}' \
  >"$repo/registry/tools/cavepony-tool.json"
printf '%s\n' '{"name":"ssh","version":"0.1.14"}' \
  >"$repo/registry/tools/ssh.json"
cave_state="$FIXTURE/cave-state"
mkdir -p "$cave_state/tools"
printf 'cavepony component\n' >"$cave_state/tools/cavepony-tool.wasm"
printf '%s\n' '{"version":"0.4.0","wit_version":"0.3.0"}' \
  >"$cave_state/tools/cavepony-tool.capabilities.json"

# No record (a pre-WI#1085 tenant): the suffixed entry must still be found.
output="$(run_check "$cave_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a stale cavepony-tool install degrades the health check"
assert_contains "$output" "installed build 0.4.0 lags registry baseline 0.4.18" \
  "the health check resolves the suffixed registry entry"

# A record written before the exact-first resolution names it `cavepony`,
# which would make the baseline lookup empty; the record's name is not trusted.
cave_sha="$(sha256sum "$cave_state/tools/cavepony-tool.wasm" | awk '{print $1}')"
jq -n --arg release "2.2.4" --arg commit "$commit" --arg sha "$cave_sha" \
  '{version:1,release:$release,source_commit:$commit,artifacts:{
      "cavepony-tool":{kind:"tool",file:"cavepony-tool.wasm",sha256:$sha,bytes:18,
        artifact_version:"0.4.0",registry_version:"unknown",source:"tools-src/cavepony",
        release:$release,source_commit:$commit,registry_name:"cavepony",
        registry_kind:"tools",rebuilt:true}}}' \
  >"$cave_state/tools/extension-artifacts.json"
output="$(run_check "$cave_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a pre-fix record cannot silence a stale cavepony-tool"
assert_contains "$output" "installed build 0.4.0 lags registry baseline 0.4.18" \
  "the record branch re-resolves the suffixed registry name"

# NEGATIVE CONTROL: current suffixed and bare-name artifacts stay healthy.
printf '%s\n' '{"version":"0.4.18","wit_version":"0.3.0"}' \
  >"$cave_state/tools/cavepony-tool.capabilities.json"
printf 'ssh component\n' >"$cave_state/tools/ssh-tool.wasm"
printf '%s\n' '{"version":"0.1.14","wit_version":"0.3.0"}' \
  >"$cave_state/tools/ssh-tool.capabilities.json"
rm -f "$cave_state/tools/extension-artifacts.json"
output="$(run_check "$cave_state" "$repo")"; rc=$?
assert_eq "$rc" "0" "current suffixed and bare-name artifacts are healthy"
assert_eq "$(jq -r '.status' <<<"$output")" "healthy" "the negative control is healthy"

# The bare-name pin reports lagging too, matching the CLI verdict.
printf '%s\n' '{"version":"0.1.13","wit_version":"0.3.0"}' \
  >"$cave_state/tools/ssh-tool.capabilities.json"
output="$(run_check "$cave_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a stale bare-name ssh-tool degrades the health check"
assert_contains "$output" "ssh-tool: installed build 0.1.13 lags registry baseline 0.1.14" \
  "the health check still resolves the bare-name registry entry"

# ── WI#1115: the record's registry identity is not a path ─────────────────
# WI#1100 contained the record's `file` field but left its sibling
# `registry_name` unvalidated, and that field still reached root's jq as the
# name component of <repo>/registry/<kind>/<name>.json. A traversal name that
# does not resolve left the baseline empty, which silently skipped the lag leg
# and reported a stale installed build healthy.
trav_state="$FIXTURE/traversal-state"
mkdir -p "$trav_state/tools"
printf 'stale component\n' >"$trav_state/tools/stale-tool.wasm"
printf '%s\n' '{"version":"0.1.0","wit_version":"0.3.0"}' \
  >"$trav_state/tools/stale-tool.capabilities.json"
printf 'foo component\n' >"$trav_state/tools/foo-tool.wasm"
printf '%s\n' '{"version":"0.1.0","wit_version":"0.3.0"}' \
  >"$trav_state/tools/foo-tool.capabilities.json"
# `stale-tool` resolves to a registry entry (stripped name); `foo-tool` has no
# manifest under either name, which is the state that let the record's own
# value survive into the path.
printf '%s\n' '{"name":"stale","version":"0.1.12"}' >"$repo/registry/tools/stale.json"
evil_json="$FIXTURE/evil.json"
printf '%s\n' '{"version":"0.0.1"}' >"$evil_json"
chmod 600 "$evil_json"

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
        rebuilt:true}}}' >"$trav_state/tools/extension-artifacts.json"
}

# Control: the record names the real manifest and the installed build is stale.
write_trav_record stale foo tools
jq 'del(.artifacts["foo-tool"])' "$trav_state/tools/extension-artifacts.json" \
  >"$trav_state/tools/record.tmp"
mv "$trav_state/tools/record.tmp" "$trav_state/tools/extension-artifacts.json"
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a stale build behind a correct record degrades"
assert_contains "$output" "installed build 0.1.0 lags registry baseline 0.1.12" \
  "the control row still reports the baseline lag"

# A traversal name on an entry whose stem does resolve must not win over the
# checkout: the re-resolved baseline still catches the stale build.
write_trav_record "../../../../etc/hostname" foo tools
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a traversal registry_name cannot silence the lag check"
assert_contains "$output" "installed build 0.1.0 lags registry baseline 0.1.12" \
  "the lag check does not depend on the tenant's registry field"

# A traversal name on a stem with no manifest of its own must degrade, not
# report the tenant healthy with an empty baseline.
write_trav_record stale "../../../../etc/hostname" tools
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a traversal registry_name with no manifest degrades"
assert_eq "$(jq -r '.status' <<<"$output")" "degraded" \
  "the traversal name is degraded, never healthy"
assert_contains "$output" "is not a bare registry entry name" \
  "the traversal registry_name is reported instead of resolved"

# Pointing the name at an out-of-tree JSON root can read must not reach jq.
write_trav_record stale "../../../evil" tools
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an out-of-tree registry_name degrades"
assert_contains "$output" "is not a bare registry entry name" \
  "an out-of-tree registry_name is reported instead of read"
assert_absent "$output" "checkout expects 0.0.1" \
  "the out-of-tree file's version never becomes a baseline"

# A plain name that resolves to nothing is degraded too.
write_trav_record stale nonexistent tools
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an unresolvable registry identity degrades"
assert_contains "$output" \
  "no registry entry under tools resolves installed artifact foo-tool.wasm" \
  "the unresolvable identity is named"

# The record's registry_kind reaches the artifact directory and the directory
# component of the lookup, so anything but the two real kinds is degraded.
write_trav_record stale foo "../../etc"
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a registry_kind that is not tools or channels degrades"
assert_contains "$output" "is not tools or channels" \
  "the unsafe registry_kind is reported instead of resolved"

# NEGATIVE CONTROL: an unparseable record still fails closed with the corrupt
# message rather than reading as an empty install.
printf '{"version":1,"artifacts":{' >"$trav_state/tools/extension-artifacts.json"
output="$(run_check "$trav_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "an unparseable record is still degraded"
assert_contains "$output" "corrupt or unreadable" \
  "the corrupt-record diagnostic is unchanged"
rm -f "$trav_state/tools/extension-artifacts.json" "$evil_json" \
  "$repo/registry/tools/stale.json"

# ── WI#1125: the record path itself must go through the contained open ─────
# WI#1116 closed the .wasm/sidecar open; the record file was still opened by
# bare path behind a `-f` gate, so a tenant flipping the record regular<->FIFO
# parked root here with no timeout of its own (the orchestrator's outer timeout
# turned the whole component into `unknown` with no cause), and `-f` followed
# symlinks, so a record the tenant pointed out of tree was accepted.
record_race_state="$FIXTURE/record-race-state"
mkdir -p "$record_race_state/tools"
printf 'shell component\n' >"$record_race_state/tools/shell-tool.wasm"
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$record_race_state/tools/shell-tool.capabilities.json"
printf '%s\n' '{"version":1,"release":"2.2.4","artifacts":{}}' \
  >"$record_race_state/tools/real-record"
mkfifo "$record_race_state/tools/pipe-record"
record_flipper() {
  while :; do
    ln -sfn real-record "$record_race_state/tools/extension-artifacts.json" 2>/dev/null || true
    ln -sfn pipe-record "$record_race_state/tools/extension-artifacts.json" 2>/dev/null || true
  done
}
record_flipper &
record_flipper_pid=$!
record_hangs=0
for _ in $(seq 1 12); do
  timeout 20 bash -c '
    SELF_HEAL_TENANTS_FILE="$1" \
    HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT="$2" \
    HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT="$3" \
    HEALTH_EXTENSION_ARTIFACTS_TENANTS_FILE="$1" \
      bash "$4" >/dev/null
  ' _ "$registry" "$record_race_state" "$repo" "$CHECK"
  [[ "$?" -eq 124 ]] && record_hangs=$((record_hangs + 1))
done
kill "$record_flipper_pid" 2>/dev/null || true
wait "$record_flipper_pid" 2>/dev/null || true
assert_eq "$record_hangs" "0" \
  "a record path flipped to a FIFO never blocks the health tick"

# A record symlinked out of tree is refused, never read as provenance.
link_record_state="$FIXTURE/link-record-state"
mkdir -p "$link_record_state/tools"
printf 'shell component\n' >"$link_record_state/tools/shell-tool.wasm"
printf '%s\n' '{"version":"2.2.4","wit_version":"0.3.0"}' \
  >"$link_record_state/tools/shell-tool.capabilities.json"
outside_record="$FIXTURE/outside-record.json"
printf '%s\n' '{"version":1,"release":"2.2.4","artifacts":{}}' >"$outside_record"
ln -s "$outside_record" "$link_record_state/tools/extension-artifacts.json"
output="$(run_check "$link_record_state" "$repo")"; rc=$?
assert_eq "$rc" "1" "a record symlinked out of tree degrades the check"
assert_contains "$output" "is not a contained regular file inside" \
  "the symlinked record is reported instead of read"
assert_eq "$(jq -r '.metrics.instances[0].record' <<<"$output")" "false" \
  "an out-of-tree symlinked record is never reported as a present record"

# A real record at the same path still verifies through the contained open.
rm -f "$link_record_state/tools/extension-artifacts.json"
link_sha="$(sha256sum "$link_record_state/tools/shell-tool.wasm" | awk '{print $1}')"
jq -n --arg release "2.2.4" --arg commit "$commit" --arg sha "$link_sha" \
  '{version:1,release:$release,source_commit:$commit,artifacts:{
      "shell-tool":{kind:"tool",file:"shell-tool.wasm",sha256:$sha,bytes:16,
        artifact_version:"2.2.4",registry_version:"2.2.4",source:"tools-src/shell",
        release:$release,source_commit:$commit,registry_name:"shell",
        registry_kind:"tools",rebuilt:true}}}' \
  >"$link_record_state/tools/extension-artifacts.json"
output="$(run_check "$link_record_state" "$repo")"; rc=$?
assert_eq "$rc" "0" "a contained record still verifies"
assert_eq "$(jq -r '.metrics.instances[0].record' <<<"$output")" "true" \
  "a contained record is reported present"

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
