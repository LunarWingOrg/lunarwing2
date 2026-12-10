#!/usr/bin/env bash
# WI#1085 criterion 2: repeating the extension refresh must not discard
# unrelated tenant configuration or credentials.
#
# The other harnesses stub `install_wasm_tenant`, so they prove what the
# refresh asks for but not what the install touches. This one drives the real
# `refresh_extensions_tenant` -> `install_wasm_tenant` chain against a fixture
# state directory with the build steps stubbed, and asserts every tenant-owned
# file outside the extension artifacts is byte-identical afterwards.
#
# Scope (AWL-2 on !3120): what is proven is that a refresh of a shell-only
# fixture does not replace tenant files it does not install over — an unrelated
# tool config, an ssh credential file, workspace config, and a channel
# capabilities file whose channel has no rebuilt source. The credential-bearing
# WeeChat lane the real install does rebuild is exercised with its patcher
# (`patch_weechat_caps`) stubbed, because that round-trip re-patches the caps
# file this fixture deliberately leaves uninstalled. A rebuilt extension's own
# capabilities file is replaced by the source copy and then re-patched by the
# real patchers; preserving manual edits inside that one file is not claimed
# here.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$SCRIPTS_DIR/mt-admin-lib/18-extension-artifacts.sh"
# shellcheck source=../mt-admin-lib/05-tenant-build.sh
source "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh"
# WI#1099: the record now publishes through the tenant-side atomic writer;
# extract it from 06-env-generation.sh without sourcing the whole module.
eval "$(sed -n '/^write_tenant_file_atomic()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
# WI#1113: the installer normalizes the artifact directory mode before
# publishing (an owned-parent writer refuses a group/other-writable parent,
# which a umask-002 tenant account produces). Extract the normalizer and the
# ancestor walk it shares with the writer.
eval "$(sed -n '/^tenant_dir_owned_parent_ok()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
eval "$(sed -n '/^darkirc_path_components_safe()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh")"

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-refresh-preserves.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_file_unchanged() {  # <path> <sha> <label>
  local now
  now="$(sha256sum "$1" | awk '{print $1}')"
  assert_eq "$now" "$2" "$3"
}

say() { printf '%s\n' "$*"; }
die() { printf 'die: %s\n' "$*" >&2; exit 1; }

FIXTURE_REPO="$ROOT/repo"
FIXTURE_STATE="$ROOT/state"
mkdir -p "$FIXTURE_REPO/registry/tools" "$FIXTURE_REPO/registry/channels" \
  "$FIXTURE_REPO/tools-src/shell/target/wasm32-wasip2/release" \
  "$FIXTURE_STATE/tools" "$FIXTURE_STATE/channels" "$FIXTURE_STATE/workspace/config"

cat >"$FIXTURE_REPO/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML
cat >"$FIXTURE_REPO/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4","source":{"dir":"tools-src/shell","crate_name":"shell-tool"}}
JSON
# install_wasm_tenant reads both registry directories in one jq call; keep a
# manifest here so an empty channels dir does not make that call fail.
cat >"$FIXTURE_REPO/registry/channels/xmpp.json" <<'JSON'
{"name":"xmpp","version":"0.1.28"}
JSON
printf 'fresh shell wasm\n' >"$FIXTURE_REPO/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
cat >"$FIXTURE_REPO/tools-src/shell/shell-tool.capabilities.json" <<'JSON'
{"version":"2.2.4","wit_version":"0.3.0"}
JSON

# Tenant-owned state a refresh must leave alone. The credentials and the
# channel capabilities live inside the very directories the install writes to,
# so a directory-level replace would be caught here.
printf '{"token":"fixture-channel-secret"}\n' >"$FIXTURE_STATE/channels/weechat.capabilities.json"
printf '{"url":"https://gotify.example.invalid"}\n' >"$FIXTURE_STATE/workspace/config/gotify.json"
printf 'tenant tool credential\n' >"$FIXTURE_STATE/tools/ssh-tool.secrets"
printf 'unrelated tenant config\n' >"$FIXTURE_STATE/tools/unrelated-tenant-config"

declare -A before
for sentinel in \
  "$FIXTURE_STATE/channels/weechat.capabilities.json" \
  "$FIXTURE_STATE/workspace/config/gotify.json" \
  "$FIXTURE_STATE/tools/ssh-tool.secrets" \
  "$FIXTURE_STATE/tools/unrelated-tenant-config"; do
  before["$sentinel"]="$(sha256sum "$sentinel" | awk '{print $1}')"
done

# Fixture seams for the composition root's helpers.
# The atomic record writer drops privileges to the tenant for the publish.
# Under root the fixture tenant is `nobody` (the CI image ships no sudo, so
# route the drop through runuser); the installer's `demo` label maps onto it
# via sanitize_name so the drop target is a real user in every mode.
if [[ "$(id -un)" == root ]]; then
  fixture_tenant=nobody
  chmod 755 "$ROOT"
  sudo() {
    [[ "$1" == -u && "$2" == nobody ]] || return 1
    shift 2
    runuser -u nobody -- "$@"
  }
else
  fixture_tenant="$(id -un)"
fi
sanitize_name() { printf '%s' "$fixture_tenant"; }
tenant_exists_in_registry() { return 0; }
tenant_repo() { printf '%s' "$FIXTURE_REPO"; }
tenant_state_dir() { printf '%s' "$FIXTURE_STATE"; }
tenant_home() { printf '%s' "$ROOT/home"; }
tenant_darkirc_enabled() { return 1; }
chown() {
  if [[ "$(id -u)" -eq 0 ]]; then
    command chown "$@"
  fi
}
patch_weechat_caps() { :; }
patch_ssh_tool_allowlist() { :; }
configure_gotify_capabilities() { :; }
_lw_lock_open_fd() {  # <path> <fd-var>
  local path="$1" var="$2" fd
  exec {fd}<>"$path"
  eval "$var=$fd"
}
ensure_tenant_wasm_toolchain() { :; }
_run_tenant_build() { printf 'build\n' >>"$ROOT/refresh.steps"; return 0; }
BUILD_LOCK="$ROOT/build.lock"
BUILD_JOBS=1
export BUILD_LOCK BUILD_JOBS

record="$(extension_artifacts_file "$FIXTURE_STATE")"

# --- First refresh installs the built artifact and records provenance -------
: >"$ROOT/refresh.steps"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh succeeds with no source change"
else
  bad "refresh failed with no source change" "$refresh_output"
fi
assert_eq "$(cat "$FIXTURE_STATE/tools/shell-tool.wasm" 2>/dev/null || echo missing)" \
  "fresh shell wasm" "refresh installs the rebuilt shell artifact"
assert_eq "$(jq -r '.release' "$record" 2>/dev/null || echo missing)" "2.2.4" \
  "refresh records the checkout release"
assert_eq "$(jq -r '.artifacts["shell-tool"].rebuilt' "$record" 2>/dev/null || echo missing)" \
  "true" "the refreshed shell artifact is recorded as rebuilt"
assert_eq "$(jq -r '.artifacts["shell-tool"].artifact_version' "$record" 2>/dev/null || echo missing)" \
  "2.2.4" "the record carries the artifact's own version"
for sentinel in "${!before[@]}"; do
  assert_file_unchanged "$sentinel" "${before[$sentinel]}" \
    "refresh preserves ${sentinel#"$FIXTURE_STATE"/}"
done

# --- Repeating the refresh is safe -----------------------------------------
shell_sha="$(sha256sum "$FIXTURE_STATE/tools/shell-tool.wasm" | awk '{print $1}')"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  ok "a repeated refresh succeeds"
else
  bad "a repeated refresh failed" "$refresh_output"
fi
assert_eq "$(sha256sum "$FIXTURE_STATE/tools/shell-tool.wasm" | awk '{print $1}')" "$shell_sha" \
  "a repeated refresh keeps the installed artifact bytes"
assert_eq "$(jq -r '.artifacts | length' "$record")" "1" \
  "a repeated refresh keeps the same artifact set"
for sentinel in "${!before[@]}"; do
  assert_file_unchanged "$sentinel" "${before[$sentinel]}" \
    "a repeated refresh preserves ${sentinel#"$FIXTURE_STATE"/}"
done

# --- The refreshed state still verifies ------------------------------------
if verify_output="$(extension_artifacts_verify "$FIXTURE_STATE" "$FIXTURE_REPO" 2>&1)"; then
  ok "the refreshed artifacts verify"
else
  bad "the refreshed artifacts do not verify" "$verify_output"
fi
assert_eq "$(cat "$ROOT/refresh.steps")" $'build\nbuild' \
  "both refreshes rebuilt the extension source"

if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail"
  exit 1
fi
printf 'RESULT: all %d refresh-preserves-state checks passed\n' "$pass"
