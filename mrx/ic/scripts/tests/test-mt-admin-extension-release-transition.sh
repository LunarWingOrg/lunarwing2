#!/usr/bin/env bash
# WI#1085 criteria 1 and 5: a daemon release transition with NO extension
# source change must still leave the installed artifacts refreshed, and that
# case must be regression-covered.
#
# The sibling harnesses cover the neighbours, not this:
#   - test-mt-admin-extension-artifacts.sh proves the record/verify machinery
#     but reaches the no-source-change state by hand-editing the record with jq.
#   - test-mt-admin-extension-refresh-preserves-state.sh drives the real
#     refresh -> install chain, but on one fixed release: it proves criterion 2
#     (repeating a refresh is safe), not a release transition.
#
# This one moves the tenant checkout across a daemon release with the extension
# source tree byte-identical, and proves the whole documented policy:
#   1. before the transition the installed set verifies;
#   2. the transition alone strands it — verify names the old release, the old
#      commit and the refresh command;
#   3. a standalone `install-wasm` (no build evidence) must NOT launder the
#      stranded artifact into "current";
#   4. `refresh-extensions` rebuilds even with unchanged source, reinstalls and
#      rewrites provenance, and the refreshed state verifies;
#   5. unrelated tenant state survives the refresh.
#
# Real in the call path: install_wasm_tenant (05-tenant-build.sh), the record
# writer, the verifier, refresh_extensions_tenant and the build lock.
# Stubbed: `_run_tenant_build` (running cargo here would be a full WASM build;
# the stub stands in for "recompiled unchanged source, identical bytes" and
# records the command the refresh actually issued), `ensure_tenant_wasm_toolchain`
# and the three capability patchers (covered by the refresh-preserves-state
# harness). The artifact under test is a generic registered WASM extension
# named `shell` — the motivating artifact for this work item.
# shellcheck disable=SC1091,SC2034,SC2329 # dynamic source and fixture overrides
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
# shellcheck source=../mt-admin-lib/05-tenant-build.sh
source "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh"
# shellcheck source=../mt-admin-lib/18-extension-artifacts.sh
source "$SCRIPTS_DIR/mt-admin-lib/18-extension-artifacts.sh"
# WI#1099/WI#1113: the record publishes through the tenant-side atomic writer
# and the installer normalizes the artifact directory mode first. Extract both
# plus the ancestor walk they share, as the standalone-install harness does.
eval "$(sed -n '/^write_tenant_file_atomic()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
eval "$(sed -n '/^tenant_dir_owned_parent_ok()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/06-env-generation.sh")"
eval "$(sed -n '/^darkirc_path_components_safe()/,/^}/p' "$SCRIPTS_DIR/mt-admin-lib/05-tenant-build.sh")"

ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mt-admin-release-transition.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
fixture_repo="$ROOT/ic"
fixture_state="$ROOT/fixture_state"
fixture_home="$ROOT/fixture_home"
pass=0
fail=0
ok() { printf 'PASS: %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL: %s (%s)\n' "$1" "$2" >&2; fail=$((fail + 1)); }
assert_eq() { [[ "$1" == "$2" ]] && ok "$3" || bad "$3" "got '$1', want '$2'"; }
assert_contains() { [[ "$1" == *"$2"* ]] && ok "$3" || bad "$3" "output: ${1:-<empty>}"; }

# ── Fixture overrides ────────────────────────────────────────────────────────
say() { printf '%s\n' "$*"; }
die() { printf 'die: %s\n' "$*" >&2; exit 1; }
# The record writer drops privileges to the tenant for the publish. Under root
# the fixture tenant is `nobody` (the CI image ships no sudo, so route the drop
# through runuser); as the invoking user there is no drop at all.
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
  if [[ "$(id -u)" -eq 0 ]]; then
    command chown "$@"
  fi
}
_lw_lock_open_fd() {  # <path> <fd-var>
  local path="$1" var="$2" fd
  exec {fd}<>"$path"
  eval "$var=$fd"
}
ensure_tenant_wasm_toolchain() { printf 'toolchain\n' >>"$ROOT/refresh.steps"; }
# Stands in for `build-wasm-extensions.sh` recompiling unchanged sources: the
# cached source `.wasm` is left exactly as it was, which is what an unchanged
# source tree produces. The command is recorded so the refresh's rebuild claim
# is evidenced by what it actually issued, not by this stub's exit status.
_run_tenant_build() { printf 'build %s\n' "$2" >>"$ROOT/refresh.steps"; return 0; }
BUILD_LOCK="$ROOT/build.lock"
BUILD_JOBS=1
export BUILD_LOCK BUILD_JOBS

# ── Fixture tenant checkout at release 2.2.2 ────────────────────────────────
mkdir -p "$fixture_repo/registry/tools" "$fixture_repo/registry/channels" \
  "$fixture_home" \
  "$fixture_repo/tools-src/shell/target/wasm32-wasip2/release" \
  "$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release" \
  "$fixture_state/tools" "$fixture_state/channels"

cat >"$fixture_repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.2"
TOML
# The extension's own version is deliberately NOT the daemon release: it is the
# artifact's identity, and it does not move when only the daemon release does.
cat >"$fixture_repo/registry/tools/shell.json" <<'JSON'
{"name":"shell","version":"0.4.2","source":{"dir":"tools-src/shell","crate_name":"shell-tool","capabilities":"shell-tool.capabilities.json"}}
JSON
cat >"$fixture_repo/registry/channels/xmpp.json" <<'JSON'
{"name":"xmpp","version":"0.1.28","source":{"dir":"channels-src/xmpp","crate_name":"xmpp-channel","capabilities":"xmpp.capabilities.json"}}
JSON

printf 'shell component\n' \
  >"$fixture_repo/tools-src/shell/target/wasm32-wasip2/release/shell_tool.wasm"
printf '{"version":"0.4.2","wit_version":"0.3.0"}\n' \
  >"$fixture_repo/tools-src/shell/shell-tool.capabilities.json"
printf 'xmpp channel component\n' \
  >"$fixture_repo/channels-src/xmpp/target/wasm32-wasip2/release/xmpp_channel.wasm"
printf '{"version":"0.1.28","wit_version":"0.3.0"}\n' \
  >"$fixture_repo/channels-src/xmpp/xmpp.capabilities.json"

# Tenant-owned state the refresh must never touch.
printf 'tenant tool credential\n' >"$fixture_state/tools/shell-tool.secrets"
credential_sha="$(sha256sum "$fixture_state/tools/shell-tool.secrets" | awk '{print $1}')"

# A wasm-tools that always fails pins every install to the byte-for-byte copy
# fallback, even on a host that has the real tool installed.
mkdir -p "$ROOT/bin"
cat >"$ROOT/bin/wasm-tools" <<'STUB'
#!/usr/bin/env bash
exit 1
STUB
chmod +x "$ROOT/bin/wasm-tools"
fixture_path="$ROOT/bin:$PATH"

git -C "$fixture_repo" init -q
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid add -A
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid commit -qm release-2.2.2
release_222_commit="$(git -C "$fixture_repo" rev-parse HEAD)"

# The record publish drops to the tenant, which refuses a parent it does not own.
if [[ "$(id -un)" == root ]]; then
  chown -R "$fixture_tenant" "$fixture_state"
fi
chmod 755 "$fixture_state" "$fixture_state/tools" "$fixture_state/channels"

record="$(extension_artifacts_file "$fixture_state")"
artifact_field() {  # <key> <field>
  jq -r --arg k "$1" --arg f "$2" \
    'if .artifacts[$k][$f] == null then "missing" else .artifacts[$k][$f] end' "$record"
}

# A stable digest of one source tree, so "no source change" is measured rather
# than asserted. Covers the crate sources, its capabilities sidecar and the
# cached build output a rebuild would reproduce.
source_digest() {  # <dir>
  find "$1" -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum | awk '{print $1}'
}

# ── 1. The installed set verifies at the release that built it ──────────────
if PATH="$fixture_path" install_wasm_tenant demo built >"$ROOT/install-222.log" 2>&1; then
  ok "install at release 2.2.2 succeeds"
else
  bad "install at release 2.2.2 failed" "$(cat "$ROOT/install-222.log")"
fi
assert_eq "$(jq -r '.release' "$record" 2>/dev/null || echo missing)" "2.2.2" \
  "the record carries the release that built the artifacts"
assert_eq "$(artifact_field shell-tool release)" "2.2.2" \
  "the shell artifact records the release that built it"
assert_eq "$(artifact_field shell-tool source_commit)" "$release_222_commit" \
  "the shell artifact records the checkout commit that built it"
if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  ok "the freshly installed set verifies at release 2.2.2"
else
  bad "the freshly installed set does not verify at release 2.2.2" "$verify_output"
fi

# ── 2. The daemon release moves; the extension source does not ──────────────
shell_source_before="$(source_digest "$fixture_repo/tools-src/shell")"
xmpp_source_before="$(source_digest "$fixture_repo/channels-src/xmpp")"
shell_wasm_sha="$(sha256sum "$fixture_state/tools/shell-tool.wasm" | awk '{print $1}')"

cat >"$fixture_repo/Cargo.toml" <<'TOML'
[package]
name = "lunarwing"
version = "2.2.4"
TOML
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -qam release-2.2.4
release_224_commit="$(git -C "$fixture_repo" rev-parse HEAD)"

assert_eq "$(source_digest "$fixture_repo/tools-src/shell")" "$shell_source_before" \
  "the release transition changes no shell extension source"
assert_eq "$(source_digest "$fixture_repo/channels-src/xmpp")" "$xmpp_source_before" \
  "the release transition changes no channel extension source"
assert_eq "$(extension_release_version "$fixture_repo")" "2.2.4" \
  "the checkout now reports the new daemon release"

if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  bad "a release transition with no source change left the artifacts current" "$verify_output"
else
  ok "a release transition with no source change strands the installed artifacts"
fi
# The release leg is the first cause reported for an artifact and the row ends
# there, so the commit leg is asserted in step 6, where it is the only cause.
assert_contains "$verify_output" "LAGGING: shell-tool: artifact built by release 2.2.2" \
  "the diagnostic names the release the artifact was built by"
assert_contains "$verify_output" "checkout is 2.2.4" \
  "the diagnostic names the release the checkout moved to"
assert_contains "$verify_output" "refresh-extensions <tenant>" \
  "the diagnostic carries the actionable refresh command"

# ── 3. A standalone install must not launder the stranded artifact ──────────
# `install-wasm` with no build evidence only copies the cached source bytes.
# It has no proof this run built them, so the previous provenance must survive
# and the artifact must stay LAGGING. Without this leg, a regression that
# re-stamped skipped artifacts would still pass step 4.
PATH="$fixture_path" install_wasm_tenant demo >"$ROOT/install-standalone.log" 2>&1 || true
assert_eq "$(artifact_field shell-tool release)" "2.2.2" \
  "a standalone install keeps the artifact's recorded build release"
assert_eq "$(artifact_field shell-tool source_commit)" "$release_222_commit" \
  "a standalone install keeps the artifact's recorded build commit"
if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  bad "a standalone install laundered a stranded artifact into current" "$verify_output"
else
  ok "a standalone install cannot launder a stranded artifact into current"
fi

# ── 4. The documented refresh path clears it ────────────────────────────────
: >"$ROOT/refresh.steps"
if refresh_output="$(PATH="$fixture_path" refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh-extensions succeeds across the no-source-change release transition"
else
  bad "refresh-extensions failed across the release transition" "$refresh_output"
fi
steps="$(cat "$ROOT/refresh.steps")"
assert_contains "$steps" "build-wasm-extensions.sh" \
  "the refresh rebuilds the extensions even though no source changed"
assert_contains "$refresh_output" "OK: shell-tool" \
  "the refreshed shell artifact verifies"
assert_contains "$refresh_output" "OK: xmpp" \
  "the refreshed channel artifact verifies"
assert_eq "$(jq -r '.release' "$record")" "2.2.4" \
  "the refresh rewrites the record at the new checkout release"
assert_eq "$(artifact_field shell-tool release)" "2.2.4" \
  "the refreshed shell artifact records the new release"
assert_eq "$(artifact_field shell-tool source_commit)" "$release_224_commit" \
  "the refreshed shell artifact records the new checkout commit"
assert_eq "$(artifact_field shell-tool rebuilt)" "true" \
  "the refreshed shell artifact is recorded as rebuilt by this install"
assert_eq "$(artifact_field shell-tool artifact_version)" "0.4.2" \
  "the artifact's own version is still reported separately from the daemon release"

# Unchanged sources rebuild to the same bytes, so the installed artifact is
# identical: what the refresh moved is the artifact's proven build identity.
assert_eq "$(sha256sum "$fixture_state/tools/shell-tool.wasm" | awk '{print $1}')" "$shell_wasm_sha" \
  "the rebuilt shell artifact is byte-identical, as unchanged source implies"

# ── 5. Unrelated tenant state survives the refresh ──────────────────────────
assert_eq "$(sha256sum "$fixture_state/tools/shell-tool.secrets" | awk '{print $1}')" \
  "$credential_sha" "the refresh preserves an unrelated tenant credential file"

# ── 6. A checkout move with no release move is still detected ───────────────
# The other half of the "refresh even when nothing changed" policy: the daemon
# release stays at 2.2.4, no extension source changes, but the checkout commit
# moves. The installed artifacts were built from an older commit, so they are
# stranded on an older build identity — and the commit leg is the only leg that
# can see it, because the release and the registry baseline both still agree.
git -C "$fixture_repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q --allow-empty -m "checkout moved; no release or extension change"
release_224_moved_commit="$(git -C "$fixture_repo" rev-parse HEAD)"
assert_eq "$(extension_release_version "$fixture_repo")" "2.2.4" \
  "the checkout release is unchanged by the commit-only move"
assert_eq "$(source_digest "$fixture_repo/tools-src/shell")" "$shell_source_before" \
  "the commit-only move changes no shell extension source"
if verify_output="$(extension_artifacts_verify "$fixture_state" "$fixture_repo" 2>&1)"; then
  bad "a commit-only checkout move left the installed artifacts current" "$verify_output"
else
  ok "a commit-only checkout move strands the installed artifacts"
fi
assert_contains "$verify_output" "LAGGING: shell-tool: artifact built from ${release_224_commit:0:12}" \
  "the diagnostic names the commit the artifact was built from"
assert_contains "$verify_output" "checkout is ${release_224_moved_commit:0:12}" \
  "the diagnostic names the commit the checkout moved to"

: >"$ROOT/refresh.steps"
if refresh_output="$(PATH="$fixture_path" refresh_extensions_tenant demo 2>&1)"; then
  ok "refresh-extensions succeeds across the commit-only checkout move"
else
  bad "refresh-extensions failed across the commit-only move" "$refresh_output"
fi
assert_contains "$refresh_output" "OK: shell-tool" \
  "the shell artifact verifies again after the commit-only refresh"
assert_eq "$(artifact_field shell-tool source_commit)" "$release_224_moved_commit" \
  "the commit-only refresh records the checkout commit that rebuilt the artifact"

if [[ "$fail" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$fail" >&2
  exit 1
fi
printf 'RESULT: all %d release-transition checks passed\n' "$pass"
