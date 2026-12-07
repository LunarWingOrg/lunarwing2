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

# --- A fresh record captures artifact identity, not the daemon version ---
extension_artifacts_write "$state" "$repo"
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
extension_artifacts_write "$state" "$repo"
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
assert_contains "$verify_output" "install-wasm <tenant>" \
  "diagnostic carries the actionable refresh command"

# A refresh (install-wasm copies the unchanged bytes, then records them)
# clears the lag without discarding tenant configuration.
extension_artifacts_write "$state" "$repo"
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

# --- A moved registry baseline flags the unchanged installed artifact ---
jq '.version = "2.2.5"' "$repo/registry/tools/shell.json" >"$repo/registry/tools/shell.json.tmp"
mv "$repo/registry/tools/shell.json.tmp" "$repo/registry/tools/shell.json"
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "artifact behind a moved registry baseline passed verification" "$verify_output"
else
  ok "an artifact behind the expected extension baseline is detected"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: installed against registry baseline 2.2.4; checkout expects 2.2.5" \
  "baseline diagnostic names the recorded and expected baseline"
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
if verify_output="$(extension_artifacts_verify "$state" "$repo" 2>&1)"; then
  bad "missing record passed verification" "$verify_output"
else
  ok "a missing install record is unverified"
fi
assert_contains "$verify_output" "UNVERIFIED: no installed-artifact record" \
  "missing-record diagnostic is explicit"

if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail"
  exit 1
fi
printf 'RESULT: all %d extension-artifact checks passed\n' "$pass"
