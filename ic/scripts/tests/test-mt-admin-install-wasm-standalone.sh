#!/usr/bin/env bash
# WI#1103: standalone `install-wasm` provenance regression.
#
# !3113 (WI#1085) added installed-artifact provenance, but its test calls the
# writer directly with an explicit built set and stubs `install_wasm_tenant` in
# the refresh fixture. Neither case pins what the real standalone installer
# passes: `lunarwing-mt-admin.sh install-wasm <tenant>` calls
# `install_wasm_tenant` with no build evidence, so bytes the installer only
# copied from a cached source `.wasm` must be recorded `rebuilt: false` with
# unknown release and commit. If that path ever starts passing the checkout's
# build evidence, the direct-writer fixtures would still pass while stale bytes
# acquire the current release and commit.
#
# This fixture keeps the real installer (mt-admin-lib/05-tenant-build.sh) and
# the real writer and verifier (mt-admin-lib/18-extension-artifacts.sh) in the
# call path, and covers:
#   - a cached source `.wasm` with a current capabilities sidecar,
#   - an installed-only `.wasm` no source loop visits,
#   - prior provenance preserved only for matching sha256/kind/version,
#   - the managed `built` path stamping the checkout's release and commit,
#   - build evidence keyed by the registry crate name, not a naming convention,
#     with verify, rebuild-skipped and real health-check outcomes,
#   - a `-tool`-suffixed registry entry (cavepony-tool) whose installed build
#     lags the registry baseline,
#   - a negative control proving the fixture fails if the standalone path
#     supplies build evidence for cached bytes.
# shellcheck disable=SC1091,SC2034,SC2329 # dynamic source and fixture overrides
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
# shellcheck source=../mt-admin-lib/05-tenant-build.sh
source "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$SCRIPTS_DIR/mt-admin-lib/18-extension-artifacts.sh"
# WI#1099: the record now publishes through the tenant-side atomic writer;
# extract it from 06-env-generation.sh without sourcing the whole module.
eval "$(sed -n '/^write_tenant_file_atomic()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
# WI#1113: the installer normalizes the artifact directory mode before
# publishing (an owned-parent writer refuses a group/other-writable parent,
# which a umask-002 tenant account produces). Extract the normalizer and the
# ancestor walk it shares with the writer.
eval "$(sed -n '/^tenant_dir_owned_parent_ok()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
eval "$(sed -n '/^darkirc_path_components_safe()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh")"

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-install-wasm.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
fixture_repo="$ROOT/ic"
fixture_state="$ROOT/fixture_state"
fixture_home="$ROOT/fixture_home"
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2"; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_contains() { [[ "$1" == *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }

# ── Fixture overrides ────────────────────────────────────────────────────────
# The composition root normally supplies these; the installer under test calls
# them at run time, so plain functions that read the fixture globals suffice.
say() { printf '%s\n' "$*"; }
die() { printf 'die: %s\n' "$*" >&2; exit 1; }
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
tenant_repo() { printf '%s' "$fixture_repo"; }
tenant_state_dir() { printf '%s' "$fixture_state"; }
tenant_home() { printf '%s' "$fixture_home"; }
tenant_darkirc_enabled() { return 1; }
patch_weechat_caps() { :; }
patch_ssh_tool_allowlist() { :; }
configure_gotify_capabilities() { :; }
chown() {
  if [[ "$1" == -hR ]]; then
    [[ "$2" == -- && "$3" == "$fixture_tenant:$(id -g "$fixture_tenant")" ]] || return 1
    [[ "${fixture_fail_handoff:-0}" != 1 ]] || return 1
  fi
  if [[ "$(id -u)" -eq 0 ]]; then
    command chown "$@"
  fi
}

# ── Fixture tenant checkout ─────────────────────────────────────────────────
mkdir -p "$fixture_repo/registry/tools" "$fixture_repo/registry/channels" "$fixture_home" \
  "$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release" \
  "$fixture_repo/tools-src/shell/target/wasm32-wasip2/release" \
  "$fixture_repo/tools-src/custom/target/wasm32-wasip2/release" \
  "$fixture_repo/tools-src/cavepony" \
  "$fixture_state/tools" "$fixture_state/channels"

cat >"$fixture_repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML

cat >"$fixture_repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"2.2.4","source":{"dir":"tools-src/shell","crate_name":"shell-tool"}}
JSON
cat >"$fixture_repo/registry/tools/custom.json" <<'JSON'
{"name":"custom","version":"1.2.3","source":{"dir":"tools-src/custom","crate_name":"custom-extension"}}
JSON
# Pinned under its suffixed name: stripping "-tool" unconditionally would read
# registry/tools/cavepony.json, miss, and silence the baseline comparison.
cat >"$fixture_repo/registry/tools/cavepony-tool.json" <<'JSON'
{"name":"cavepony-tool","version":"0.4.18","source":{"dir":"tools-src/cavepony","crate_name":"cavepony-tool"}}
JSON
cat >"$fixture_repo/registry/channels/xmpp.json" <<'JSON'
{"name":"xmpp","version":"0.1.28","source":{"dir":"channels-src/xmpp","crate_name":"xmpp-channel"}}
JSON

# Cached source artifacts: `build-wasm-extensions.sh` ran once and left these
# behind; the standalone installer has no proof they were built this run.
printf 'shell component\n' >"$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
printf '{"version":"2.2.4","wit_version":"0.3.0"}\n' >"$fixture_repo/tools-src/shell/shell-tool.capabilities.json"
printf 'custom extension component\n' >"$fixture_repo/tools-src/custom/target/wasm32-wasip2/release/custom_extension.wasm"
printf '{"version":"1.2.3","wit_version":"0.3.0"}\n' >"$fixture_repo/tools-src/custom/custom-tool.capabilities.json"
printf 'xmpp channel component\n' >"$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release/xmpp_channel.wasm"
printf '{"version":"0.1.28","wit_version":"0.3.0"}\n' >"$fixture_repo/channels-src/xmpp/xmpp.capabilities.json"

# Installed-only artifacts the source loops never visit: no tools-src/legacy
# directory at all, and a cavepony source directory with no built `.wasm`.
printf 'legacy installed bytes\n' >"$fixture_state/tools/legacy-tool.wasm"
printf '{"version":"0.1.0"}\n' >"$fixture_state/tools/legacy-tool.capabilities.json"
printf 'cavepony stale build\n' >"$fixture_state/tools/cavepony-tool.wasm"
printf '{"version":"0.4.0"}\n' >"$fixture_state/tools/cavepony-tool.capabilities.json"
legacy_sha_before="$(sha256sum "$fixture_state/tools/legacy-tool.wasm" | awk '{print $1}')"
cavepony_sha_before="$(sha256sum "$fixture_state/tools/cavepony-tool.wasm" | awk '{print $1}')"

git -C "$fixture_repo" init -q
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid add -A
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid commit -qm fixture
fixture_commit="$(git -C "$fixture_repo" rev-parse HEAD)"

# The record writer's publish step requires tenant-owned state directories and
# files (the real installer's final chown does the same in production).
if [[ "$(id -un)" == root ]]; then
  chown -R "$fixture_tenant" "$fixture_state"
  # The standalone installer can inherit a root-owned tools directory from an
  # older host-side writer. The first install must hand it to the tenant before
  # the tenant-side artifact-record publication runs.
  chown root "$fixture_state/tools"
fi

# A wasm-tools that always fails pins the install to the byte-for-byte copy
# fallback (component-new failure -> cp, strip failure -> ignored) even on a
# host that happens to have wasm-tools installed.
mkdir -p "$ROOT/bin"
cat >"$ROOT/bin/wasm-tools" <<'STUB'
#!/usr/bin/env bash
exit 1
STUB
chmod +x "$ROOT/bin/wasm-tools"
fixture_path="$ROOT/bin:$PATH"

record="$(extension_artifacts_file "$fixture_state")"
artifact_json() { jq -c --arg k "$2" '.artifacts[$k] // empty' "$(extension_artifacts_file "$1")"; }
artifact_field() { jq -r --arg k "$2" --arg f "$3" 'if .artifacts[$k][$f] == null then "missing" else .artifacts[$k][$f] end' "$(extension_artifacts_file "$1")"; }

# Whether an install that had no build evidence left the entry unverified.
check_copied_bytes_are_unverified() {  # <fixture_state> <key>
  local entry
  entry="$(artifact_json "$1" "$2")"
  [[ -n "$entry" ]] || return 1
  [[ "$(jq -r '.rebuilt' <<<"$entry")" == "false" ]] || return 1
  [[ "$(jq -r '.release' <<<"$entry")" == "unknown" ]] || return 1
  [[ "$(jq -r '.source_commit' <<<"$entry")" == "unknown" ]] || return 1
}

# An ownership failure must stop even when the caller checks the status
# explicitly (which suppresses Bash errexit inside the function).
if handoff_output="$({
  fixture_fail_handoff=1
  PATH="$fixture_path" install_wasm_tenant demo
} 2>&1)"; then
  bad "standalone install accepted a failed ownership handoff" "$handoff_output"
else
  assert_contains "$handoff_output" "WASM ownership handoff failed" \
    "standalone install reports a failed ownership handoff"
fi
if [[ -e "$record" ]]; then
  bad "failed ownership handoff published a provenance record" "$record"
else
  ok "failed ownership handoff leaves no provenance record"
fi

# ── Standalone install: cached bytes are copied, never claimed as built ─────
PATH="$fixture_path" install_wasm_tenant demo
shell_dest_sha="$(sha256sum "$fixture_state/tools/shell-tool.wasm" | awk '{print $1}')"
shell_source_sha="$(sha256sum "$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm" | awk '{print $1}')"
xmpp_dest_sha="$(sha256sum "$fixture_state/channels/xmpp.wasm" | awk '{print $1}')"
xmpp_source_sha="$(sha256sum "$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release/xmpp_channel.wasm" | awk '{print $1}')"
assert_eq "$shell_dest_sha" "$shell_source_sha" \
  "standalone install copies the cached shell source WASM byte for byte"
assert_eq "$xmpp_dest_sha" "$xmpp_source_sha" \
  "standalone install copies the cached xmpp source WASM byte for byte"
assert_eq "$(jq -r '.artifacts | type' "$record")" "object" \
  "first standalone install publishes a valid record after the ownership handoff"
if [[ "$(id -u)" -eq 0 ]]; then
  # A prior root-owned record must also become publishable after the same
  # handoff; a refused first write must not leave this stale record in place.
  chown root "$record"
  PATH="$fixture_path" install_wasm_tenant demo
  assert_eq "$(jq -r '.artifacts | type' "$record")" "object" \
    "standalone install replaces a root-owned prior record after chown"
  assert_eq "$(stat -c %U "$record")" "$fixture_tenant" \
    "the rewritten record is tenant-owned"
fi
assert_eq "$(jq -r '.version' "$fixture_state/tools/shell-tool.capabilities.json")" "2.2.4" \
  "the current capabilities sidecar is installed alongside the cached WASM"
assert_eq "$(sha256sum "$fixture_state/tools/legacy-tool.wasm" | awk '{print $1}')" "$legacy_sha_before" \
  "an installed-only tool no source loop visits stays in place"
assert_eq "$(sha256sum "$fixture_state/tools/cavepony-tool.wasm" | awk '{print $1}')" "$cavepony_sha_before" \
  "an installed-only tool whose source was not built stays in place"

assert_eq "$(jq -r '.release' "$record")" "2.2.4" "the record carries the checkout release"
if check_copied_bytes_are_unverified "$fixture_state" shell-tool; then
  ok "cached shell bytes are recorded rebuilt:false with unknown release and commit"
else
  bad "cached shell bytes were claimed as built by a standalone install" "$(artifact_json "$fixture_state" shell-tool)"
fi
if check_copied_bytes_are_unverified "$fixture_state" xmpp; then
  ok "cached xmpp bytes are recorded rebuilt:false with unknown release and commit"
else
  bad "cached xmpp bytes were claimed as built by a standalone install" "$(artifact_json "$fixture_state" xmpp)"
fi
if check_copied_bytes_are_unverified "$fixture_state" legacy-tool; then
  ok "an installed-only tool is recorded rebuilt:false with unknown release and commit"
else
  bad "an installed-only tool acquired provenance it cannot have" "$(artifact_json "$fixture_state" legacy-tool)"
fi
if check_copied_bytes_are_unverified "$fixture_state" cavepony-tool; then
  ok "an installed-only suffixed tool is recorded rebuilt:false with unknown provenance"
else
  bad "an installed-only suffixed tool acquired provenance" "$(artifact_json "$fixture_state" cavepony-tool)"
fi
assert_eq "$(artifact_field "$fixture_state" cavepony-tool registry_name)" "cavepony-tool" \
  "the writer resolves a registry entry pinned under its -tool suffixed name"
assert_eq "$(artifact_field "$fixture_state" cavepony-tool registry_version)" "0.4.18" \
  "the record carries the suffixed entry's registry baseline"

if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  bad "a standalone install of cached bytes passed verification" "$verify_output"
else
  ok "a standalone install of cached bytes is not reported current"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: artifact was not rebuilt by the last install" \
  "verification names the cached shell artifact as unproven"

# ── Prior provenance survives only when sha256, kind and version all match ──
jq --arg sha "$shell_dest_sha" \
  '.artifacts["shell-tool"] += {sha256:$sha, kind:"tool", artifact_version:"2.2.4",
    rebuilt:true, release:"2.2.2",
    source_commit:"e484a026b51125506aa85770f156debd865b2cdc"}' \
  "$record" >"$record.tmp"
mv "$record.tmp" "$record"
PATH="$fixture_path" install_wasm_tenant demo
assert_eq "$(artifact_field "$fixture_state" shell-tool release)" "2.2.2" \
  "matching prior provenance is preserved across an unchanged-byte install"
assert_eq "$(artifact_field "$fixture_state" shell-tool rebuilt)" "true" \
  "the preserved prior entry is kept verbatim, not rewritten"
assert_eq "$(artifact_field "$fixture_state" shell-tool source_commit)" \
  "e484a026b51125506aa85770f156debd865b2cdc" \
  "the preserved prior entry keeps its build commit"

# Same declared version, different bytes: the old entry may not be reused.
printf 'shell component v2\n' >"$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
PATH="$fixture_path" install_wasm_tenant demo
shell_v2_sha="$(sha256sum "$fixture_state/tools/shell-tool.wasm" | awk '{print $1}')"
assert_eq "$(jq -r '.artifacts["shell-tool"].artifact_version' "$record")" "2.2.4" \
  "the changed bytes keep the unchanged declared version"
if check_copied_bytes_are_unverified "$fixture_state" shell-tool; then
  ok "different bytes at the same declared version drop prior provenance"
else
  bad "a prior entry survived a sha256 change" "$(artifact_json "$fixture_state" shell-tool)"
fi
assert_eq "$(sha256sum "$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm" | awk '{print $1}')" \
  "$shell_v2_sha" "the changed cached WASM is copied on the next standalone install"

# ── Managed install: `built` evidence stamps only source-built artifacts ────
# Give cavepony a built source artifact; its committed capabilities still
# declare 0.4.0, which lags the 0.4.18 registry baseline.
mkdir -p "$fixture_repo/tools-src/cavepony/target/wasm32-wasip2/release"
printf 'cavepony built component\n' >"$fixture_repo/tools-src/cavepony/target/wasm32-wasip2/release/cavepony_tool.wasm"
printf '{"version":"0.4.0","wit_version":"0.3.0"}\n' >"$fixture_repo/tools-src/cavepony/cavepony-tool.capabilities.json"

PATH="$fixture_path" install_wasm_tenant demo built
assert_eq "$(artifact_field "$fixture_state" shell-tool rebuilt)" "true" \
  "the managed path marks a source-built tool as rebuilt"
assert_eq "$(artifact_field "$fixture_state" shell-tool release)" "2.2.4" \
  "a rebuilt tool carries the checkout release"
assert_eq "$(artifact_field "$fixture_state" shell-tool source_commit)" "$fixture_commit" \
  "a rebuilt tool carries the checkout commit"
assert_eq "$(artifact_field "$fixture_state" xmpp rebuilt)" "true" \
  "the managed path marks a source-built channel as rebuilt"
assert_eq "$(artifact_field "$fixture_state" xmpp release)" "2.2.4" \
  "a rebuilt channel carries the checkout release"
assert_eq "$(artifact_field "$fixture_state" cavepony-tool rebuilt)" "true" \
  "a rebuilt suffixed tool is marked rebuilt"
assert_eq "$(artifact_field "$fixture_state" cavepony-tool registry_name)" "cavepony-tool" \
  "a rebuilt suffixed tool keeps its exact registry name"
assert_eq "$(artifact_field "$fixture_state" cavepony-tool registry_version)" "0.4.18" \
  "a rebuilt suffixed tool records the registry baseline"
if check_copied_bytes_are_unverified "$fixture_state" legacy-tool; then
  ok "an installed-only tool stays unverified across a managed install"
else
  bad "a managed install launder an installed-only tool" "$(artifact_json "$fixture_state" legacy-tool)"
fi

if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  bad "a build lagging its registry baseline passed verification" "$verify_output"
else
  ok "an installed build lagging the registry baseline fails verification"
fi
assert_contains "$verify_output" "LAGGING: cavepony-tool: installed build 0.4.0 lags registry baseline 0.4.18" \
  "the suffixed entry's lag is reported against its real registry baseline"
assert_contains "$verify_output" "LAGGING: legacy-tool: artifact was not rebuilt by the last install" \
  "the installed-only artifact is still reported unproven"

# The fixture can reach a clean verify: bring cavepony current and drop the
# unbuilt installed-only artifact. This proves the assertions above are not
# satisfied by breaking verification outright.
printf '{"version":"0.4.18","wit_version":"0.3.0"}\n' >"$fixture_repo/tools-src/cavepony/cavepony-tool.capabilities.json"
rm -f "$fixture_state/tools/legacy-tool.wasm" "$fixture_state/tools/legacy-tool.capabilities.json"
PATH="$fixture_path" install_wasm_tenant demo built
if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  ok "a current installed set verifies after the managed install"
else
  bad "a current installed set failed verification" "$verify_output"
fi
assert_contains "$verify_output" "OK: cavepony-tool (0.4.18)" \
  "the current suffixed tool verifies against its baseline"

# ── Managed evidence comes from the registry, not a directory-name guess ────
# The build script compiles `custom-extension`, not the conventional
# `<directory>_tool`. Both the evidence lookup and the source artifact must
# therefore use the matching registry record's crate name.
PATH="$fixture_path" install_wasm_tenant demo built >/dev/null
assert_eq "$(jq -r '.skipped' "$record")" "0" \
  "a complete managed build records zero skipped artifacts"
custom_installed="$fixture_state/tools/custom-tool.wasm"
custom_caps="$fixture_state/tools/custom-tool.capabilities.json"
custom_source="$fixture_repo/tools-src/custom/target/wasm32-wasip2/release/custom_extension.wasm"
if [[ ! -f "$custom_installed" ]]; then
  bad "the managed installer copies a registry-declared crate name" \
    "custom-tool.wasm is missing; expected custom_extension.wasm as the source"
else
  ok "the managed installer copies a registry-declared crate name"
  if cmp -s "$custom_source" "$custom_installed"; then
    ok "the managed installer copies the nonstandard crate byte for byte"
  else
    bad "the managed installer copies the nonstandard crate byte for byte" "installed bytes differ"
  fi
  assert_eq "$(artifact_field "$fixture_state" custom-tool rebuilt)" "true" \
    "a nonstandard registry crate name receives build evidence"
  assert_eq "$(artifact_field "$fixture_state" custom-tool release)" "2.2.4" \
    "the nonstandard registry crate carries the checkout release"
  assert_eq "$(artifact_field "$fixture_state" custom-tool source_commit)" "$fixture_commit" \
    "the nonstandard registry crate carries the checkout commit"

  if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
    ok "the nonstandard registry crate passes verification after its managed build"
  else
    bad "the nonstandard registry crate failed verification after its managed build" "$verify_output"
  fi

  printf '%s\n' '{"version":1,"tenants":{"fixture":{"user":"fixture"}}}' >"$ROOT/ports.json"
  health_status=0
  health_output="$(
    SELF_HEAL_TENANTS_FILE="$ROOT/ports.json" \
    HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT="$fixture_state" \
    HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT="$fixture_repo" \
    HEALTH_EXTENSION_ARTIFACTS_TENANTS_FILE="$ROOT/ports.json" \
      bash "$SCRIPTS_DIR/../../ic-infrastructure-health-check/health-extension-artifacts.sh"
  )" || health_status="$?"
  assert_eq "$health_status" "0" "the real health component accepts the current managed build"
  assert_eq "$(jq -r '.metrics.instances[0].status' <<<"$health_output")" "healthy" \
    "the real health component reports the current managed build healthy"

  mv "$custom_installed" "$ROOT/custom-tool.installed.wasm"
  mv "$custom_caps" "$ROOT/custom-tool.installed.capabilities.json"
  printf 'custom retained bytes\n' >"$custom_installed"
  printf '{"version":"0.4.0"}\n' >"$custom_caps"
  rm "$fixture_repo/tools-src/custom/target/wasm32-wasip2/release/custom_extension.wasm"
  PATH="$fixture_path" install_wasm_tenant demo built >/dev/null
  assert_eq "$(artifact_field "$fixture_state" custom-tool rebuilt)" "false" \
    "an artifact skipped by the next managed build loses fresh-build provenance"
  verify_status=0
  verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)" \
    || verify_status="$?"
  assert_eq "$verify_status" "1" "a rebuild that skipped an artifact fails verification"
  assert_contains "$verify_output" "LAGGING: custom-tool: artifact was not rebuilt by the last install" \
    "the verification reports the skipped artifact's missing build evidence"
  mv "$ROOT/custom-tool.installed.wasm" "$custom_installed"
  mv "$ROOT/custom-tool.installed.capabilities.json" "$custom_caps"
fi

# The operator refresh verb reaches this real installer with build evidence;
# only its toolchain check, tenant build command, and lock are stubbed.
BUILD_LOCK="$ROOT/refresh.lock"
BUILD_JOBS=1
_lw_lock_open_fd() {
  local lock_fd
  exec {lock_fd}<>"$ROOT/refresh.lock"
  eval "$2=$lock_fd"
}
ensure_tenant_wasm_toolchain() { return 0; }
_run_tenant_build() {
  : >"$custom_source"
  printf 'shell component\n' >"$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
  printf 'cavepony built component\n' >"$fixture_repo/tools-src/cavepony/target/wasm32-wasip2/release/cavepony_tool.wasm"
  printf 'xmpp channel component\n' >"$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release/xmpp_channel.wasm"
}
if refresh_output="$(PATH="$fixture_path" refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh-extensions passes real build evidence through to verification"
else
  bad "refresh-extensions failed with build evidence in the real installer" "$refresh_output"
fi
assert_eq "$(artifact_field "$fixture_state" custom-tool rebuilt)" "true" \
  "refresh-extensions records the registry-declared artifact as rebuilt"
assert_contains "$refresh_output" "OK: custom-tool (1.2.3)" \
  "refresh-extensions verifies the registry-declared artifact"

# ── Negative control: the fixture rejects build evidence for cached bytes ───
# Simulate the regression this item exists to catch: the standalone path
# supplies the checkout's build evidence for bytes it only copied. Exercise
# the real managed entry point as the negative control, not a fake writer.
mkdir -p "$ROOT/fixture_state-mutant/tools" "$ROOT/fixture_state-mutant/channels"
# A regular standalone install still has no evidence when the source artifacts
# are byte-identical to those used by the managed path above. Use a fresh state
# so this does not exercise intentional prior-provenance preservation.
if (
  fixture_state="$ROOT/fixture_state-mutant"
  PATH="$fixture_path" install_wasm_tenant demo >/dev/null 2>&1 || exit 2
  check_copied_bytes_are_unverified "$fixture_state" shell-tool
); then
  ok "standalone install-wasm records rebuilt:false without build evidence"
elif [[ "$?" -eq 1 ]]; then
  bad "the fixture accepts build evidence for cached standalone bytes" \
    "$(artifact_json "$ROOT/fixture_state-mutant" shell-tool)"
else
  bad "the standalone negative control failed to install" "expected a successful install"
fi
if (
  fixture_state="$ROOT/fixture_state-mutant"
  PATH="$fixture_path" install_wasm_tenant demo built >/dev/null 2>&1 || exit 2
  [[ "$(artifact_field "$fixture_state" custom-tool rebuilt)" == true ]]
); then
  ok "the managed-install control distinguishes explicit build evidence"
else
  bad "the managed-install control failed with explicit build evidence" "expected a rebuilt artifact"
fi

# ── WI#1113: a group-writable state dir (umask-002 tenant account) ──────────
# mt-admin creates <state>/tools with a tenant-side mkdir, so the directory
# takes the *tenant account's* umask: 0775 on a host with user-private groups.
# The owned-parent writer refuses a parent carrying group/other write bits, so
# every record publish returned 73 with nothing written while the install still
# printed success and exited 0 — and verify reported UNVERIFIED forever, with
# refresh-extensions re-entering the same path. The installer must normalize
# the mode and must not report success when the record cannot be published.
umask_state="$ROOT/fixture_state-umask"
mkdir -p "$umask_state/tools" "$umask_state/channels"
if [[ "$(id -un)" == root ]]; then
  chown -R "$fixture_tenant" "$umask_state"
fi
chmod 775 "$umask_state/tools" "$umask_state/channels"
if (
  fixture_state="$umask_state"
  PATH="$fixture_path" install_wasm_tenant demo >/dev/null 2>&1 || exit 2
); then
  ok "an install into a group-writable state dir succeeds"
else
  bad "the install into a group-writable state dir failed" "$umask_state"
fi
assert_eq "$(stat -c %a "$umask_state/tools")" "755" \
  "the installer clears the group write bit on the tools directory"
assert_eq "$(stat -c %a "$umask_state/channels")" "755" \
  "the installer clears the group write bit on the channels directory"
assert_eq "$(jq -r '.artifacts | type' "$(extension_artifacts_file "$umask_state")" 2>/dev/null || echo missing)" \
  "object" "the install publishes provenance on a group-writable state dir"
assert_eq "$(artifact_field "$umask_state" shell-tool rebuilt)" "false" \
  "the published record carries the standalone install's real provenance"
# A standalone install records copied bytes as unverified, so verification
# still exits nonzero — what must not happen is the record-independent
# baseline scan, which is what a missing record degrades to.
umask_verify_output="$(extension_artifacts_verify "$umask_state" "$fixture_repo" 2>&1)" || true
if [[ "$umask_verify_output" == *"no installed-artifact record"* ]]; then
  bad "verification reads the published record instead of falling back to the baseline scan" \
    "$umask_verify_output"
else
  ok "verification reads the published record instead of falling back to the baseline scan"
fi
assert_contains "$umask_verify_output" "shell-tool" \
  "verification reports the installed artifact from the record"

# An install that cannot publish its record must not report success.
(
  fixture_state="$umask_state"
  extension_artifacts_write() { return 1; }
  PATH="$fixture_path" install_wasm_tenant demo >/dev/null 2>&1
) && bad "an install with an unpublishable record reported success" \
  || ok "an install with an unpublishable record fails instead of exiting 0"

if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail"
  exit 1
fi
printf 'RESULT: all %d install-wasm checks passed\n' "$pass"
