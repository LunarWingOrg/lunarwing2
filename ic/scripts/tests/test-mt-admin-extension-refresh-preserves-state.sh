#!/usr/bin/env bash
# WI#1085 criterion 2: repeating the extension refresh must not discard
# unrelated tenant configuration or credentials.
#
# The other harnesses stub `install_wasm_tenant`, so they prove what the
# refresh asks for but not what the install touches. This one drives the real
# `refresh_extensions_tenant` -> `install_wasm_tenant` chain against a fixture
# state directory, with only the build steps and the tenant path/registry
# lookups replaced. The capability patchers (`patch_weechat_caps`,
# `patch_ssh_tool_allowlist`, `configure_gotify_capabilities`) are the real
# ones, sourced from the mt-admin library.
#
# Scope (AWL-2 on !3120, and the note on !3165's review): two separate claims.
#
#  1. A refresh does not replace tenant files it does not install over: an
#     unrelated tool config, a credential file in the tools directory, the
#     workspace gotify config, the tenant config.toml and the capabilities
#     file of a channel with no rebuilt source all stay byte-identical.
#  2. Refreshing a *rebuilt credential-bearing lane* keeps the tenant-derived
#     sidecar state: the install replaces the capabilities file with the
#     source copy and the real patcher then re-applies the tenant's ports, ssh
#     allowlist and gotify host. A stubbed patcher would leave the shipped
#     placeholders behind and fail here.
#
# Manual edits *inside* a rebuilt extension's own capabilities file are not
# preserved by a refresh and are not claimed here: that file is replaced by the
# source copy and re-patched from the registry/config on every install.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
LIB_DIR="$SCRIPTS_DIR/mt-admin-lib"
# The whole library is sourced rather than extracted piecewise: this fixture
# has to run the real patchers, and they reach for helpers defined across
# 00-common.sh, 03-ports-registry.sh and 06-env-generation.sh. None of the
# modules executes host state at source time.
# shellcheck source=../mt-admin-lib/00-common.sh
source "$LIB_DIR/00-common.sh"
# shellcheck source=../mt-admin-lib/03-ports-registry.sh
source "$LIB_DIR/03-ports-registry.sh"
# shellcheck source=../mt-admin-lib/05-tenant-build.sh
source "$LIB_DIR/05-tenant-build.sh"
# shellcheck source=../mt-admin-lib/06-env-generation.sh
source "$LIB_DIR/06-env-generation.sh"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$LIB_DIR/18-extension-artifacts.sh"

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

FIXTURE_REPO="$ROOT/repo"
FIXTURE_STATE="$ROOT/state"
mkdir -p "$FIXTURE_REPO/registry/tools" "$FIXTURE_REPO/registry/channels" \
  "$FIXTURE_REPO/tools-src/shell/target/wasm32-wasip2/release" \
  "$FIXTURE_REPO/tools-src/ssh/target/wasm32-wasip2/release" \
  "$FIXTURE_REPO/tools-src/gotify/target/wasm32-wasip2/release" \
  "$FIXTURE_REPO/channels-src/weechat/target/wasm32-wasip2/release" \
  "$FIXTURE_STATE/tools" "$FIXTURE_STATE/channels" "$FIXTURE_STATE/workspace/config"

# Fixture seams for the composition root's helpers. Under root the fixture
# tenant is `nobody` (the CI image ships no sudo, so route the drop through
# runuser); otherwise the fixture runs as the invoking user and the library's
# tenant-side helpers take their no-drop branch on their own.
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

# The real `ports_get` reads this registry; the real patchers resolve the
# tenant's WeeChat ports through it.
PORTS_REGISTRY="$ROOT/ports.json"
jq -n --arg tenant "$fixture_tenant" '{
  version: 18,
  tenants: {($tenant): {ports: {weechat: 15100, weechat_adapter: 15101}}}
}' >"$PORTS_REGISTRY"

cat >"$FIXTURE_REPO/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML
# Each registry entry pins the crate the built-output key is derived from and
# the capabilities sidecar `verify` requires.
cat >"$FIXTURE_REPO/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4","source":{"dir":"tools-src/shell","crate_name":"shell-tool","capabilities":"shell-tool.capabilities.json"}}
JSON
cat >"$FIXTURE_REPO/registry/tools/ssh.json" <<'JSON'
{"name":"ssh","version":"0.1.14","source":{"dir":"tools-src/ssh","crate_name":"ssh-tool","capabilities":"ssh-tool.capabilities.json"}}
JSON
cat >"$FIXTURE_REPO/registry/tools/gotify.json" <<'JSON'
{"name":"gotify","version":"0.1.12","source":{"dir":"tools-src/gotify","crate_name":"gotify-tool","capabilities":"gotify-tool.capabilities.json"}}
JSON
cat >"$FIXTURE_REPO/registry/channels/weechat.json" <<'JSON'
{"name":"weechat","version":"0.2.22","source":{"dir":"channels-src/weechat","crate_name":"weechat-relay-channel","capabilities":"weechat.capabilities.json"}}
JSON

printf 'fresh shell wasm\n' >"$FIXTURE_REPO/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
printf 'fresh ssh wasm\n' >"$FIXTURE_REPO/tools-src/ssh/target/wasm32-wasip2/release/ssh_tool.wasm"
printf 'fresh gotify wasm\n' >"$FIXTURE_REPO/tools-src/gotify/target/wasm32-wasip2/release/gotify_tool.wasm"
printf 'fresh weechat wasm\n' >"$FIXTURE_REPO/channels-src/weechat/target/wasm32-wasip2/release/weechat_relay_channel.wasm"

cat >"$FIXTURE_REPO/tools-src/shell/shell-tool.capabilities.json" <<'JSON'
{"version":"2.2.4","wit_version":"0.3.0"}
JSON
# The shipped sidecars carry the placeholders a real install has to overwrite:
# the generic WeeChat ports, the ssh "myhost" allowlist and the shipped gotify
# host. A stubbed patcher leaves all three in place.
cat >"$FIXTURE_REPO/tools-src/ssh/ssh-tool.capabilities.json" <<'JSON'
{"version":"0.1.14","wit_version":"0.3.0","capabilities":{"ssh":{"allowed_hosts":["myhost"]}}}
JSON
cat >"$FIXTURE_REPO/tools-src/gotify/gotify-tool.capabilities.json" <<'JSON'
{"version":"0.1.12","wit_version":"0.3.0","capabilities":{"http":{
  "allowlist":[{"host":"gotify.shipped.invalid","path_prefix":"/"}],
  "credentials":{"gotify":{"secret_name":"gotify_app_token","host_patterns":["gotify.shipped.invalid"]}}}}}
JSON
cat >"$FIXTURE_REPO/channels-src/weechat/weechat.capabilities.json" <<'JSON'
{"version":"0.2.22","wit_version":"0.3.0","config":{
  "relay_url":"http://127.0.0.1:9001","ws_adapter_url":"http://127.0.0.1:6681"}}
JSON

# Tenant-owned state a refresh must leave alone. The credential and the
# uninstalled channel's capabilities live inside the very directories the
# install writes to, so a directory-level replace would be caught here.
printf 'tenant tool credential\n' >"$FIXTURE_STATE/tools/ssh-tool.secrets"
printf 'unrelated tenant config\n' >"$FIXTURE_STATE/tools/unrelated-tenant-config"
printf '{"token":"fixture-channel-secret"}\n' >"$FIXTURE_STATE/channels/xmpp.capabilities.json"
printf '{"url":"https://gotify.tenant.example.invalid"}\n' >"$FIXTURE_STATE/workspace/config/gotify.json"
cat >"$FIXTURE_STATE/config.toml" <<'TOML'
[[ssh.hosts]]
host = "tenant-a.example.invalid"

[[ssh.hosts]]
host = "127.0.0.1"
TOML

declare -A before
for sentinel in \
  "$FIXTURE_STATE/tools/ssh-tool.secrets" \
  "$FIXTURE_STATE/tools/unrelated-tenant-config" \
  "$FIXTURE_STATE/channels/xmpp.capabilities.json" \
  "$FIXTURE_STATE/workspace/config/gotify.json" \
  "$FIXTURE_STATE/config.toml"; do
  before["$sentinel"]="$(sha256sum "$sentinel" | awk '{print $1}')"
done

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
weechat_caps="$FIXTURE_STATE/channels/weechat.capabilities.json"
ssh_caps="$FIXTURE_STATE/tools/ssh-tool.capabilities.json"
gotify_caps="$FIXTURE_STATE/tools/gotify-tool.capabilities.json"

# Assert the tenant-derived sidecar state survived the replace + re-patch.
# Called after each refresh; the shipped placeholders must never reappear.
assert_tenant_sidecars_patched() {  # <label-prefix>
  local prefix="$1"
  assert_eq "$(jq -r '.config.relay_url' "$weechat_caps")" "http://127.0.0.1:15100" \
    "$prefix keeps the tenant WeeChat relay port"
  assert_eq "$(jq -r '.config.ws_adapter_url' "$weechat_caps")" "http://127.0.0.1:15101" \
    "$prefix keeps the tenant WeeChat adapter port"
  assert_eq "$(jq -c '.capabilities.ssh.allowed_hosts' "$ssh_caps")" \
    '["tenant-a.example.invalid","127.0.0.1"]' \
    "$prefix keeps the tenant ssh allowlist"
  assert_eq "$(jq -r '.capabilities.http.allowlist[0].host' "$gotify_caps")" \
    "gotify.tenant.example.invalid" "$prefix keeps the tenant gotify allowlist host"
  assert_eq "$(jq -c '.capabilities.http.credentials.gotify.host_patterns' "$gotify_caps")" \
    '["gotify.tenant.example.invalid"]' "$prefix keeps the tenant gotify credential host"
}

assert_sentinels_unchanged() {  # <label-prefix>
  local prefix="$1" sentinel
  for sentinel in "${!before[@]}"; do
    assert_file_unchanged "$sentinel" "${before[$sentinel]}" \
      "$prefix preserves ${sentinel#"$FIXTURE_STATE"/}"
  done
}

# --- First refresh installs the built artifacts and records provenance -------
: >"$ROOT/refresh.steps"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh succeeds with no source change"
else
  bad "refresh failed with no source change" "$refresh_output"
fi
assert_eq "$(cat "$FIXTURE_STATE/tools/shell-tool.wasm" 2>/dev/null || echo missing)" \
  "fresh shell wasm" "refresh installs the rebuilt shell artifact"
assert_eq "$(cat "$FIXTURE_STATE/channels/weechat.wasm" 2>/dev/null || echo missing)" \
  "fresh weechat wasm" "refresh installs the rebuilt weechat channel"
assert_eq "$(jq -r '.release' "$record" 2>/dev/null || echo missing)" "2.2.4" \
  "refresh records the checkout release"
assert_eq "$(jq -r '.artifacts["shell-tool"].rebuilt' "$record" 2>/dev/null || echo missing)" \
  "true" "the refreshed shell artifact is recorded as rebuilt"
assert_eq "$(jq -r '.artifacts["shell-tool"].artifact_version' "$record" 2>/dev/null || echo missing)" \
  "2.2.4" "the record carries the artifact's own version"
assert_eq "$(jq -r '.artifacts | length' "$record" 2>/dev/null || echo missing)" "4" \
  "the record covers every installed artifact"
assert_tenant_sidecars_patched "refresh"
assert_sentinels_unchanged "refresh"

# --- Repeating the refresh is safe -----------------------------------------
shell_sha="$(sha256sum "$FIXTURE_STATE/tools/shell-tool.wasm" | awk '{print $1}')"
if refresh_output="$(refresh_extensions_tenant demo 2>&1)"; then
  ok "a repeated refresh succeeds"
else
  bad "a repeated refresh failed" "$refresh_output"
fi
assert_eq "$(sha256sum "$FIXTURE_STATE/tools/shell-tool.wasm" | awk '{print $1}')" "$shell_sha" \
  "a repeated refresh keeps the installed artifact bytes"
assert_eq "$(jq -r '.artifacts | length' "$record")" "4" \
  "a repeated refresh keeps the same artifact set"
assert_tenant_sidecars_patched "a repeated refresh"
assert_sentinels_unchanged "a repeated refresh"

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
