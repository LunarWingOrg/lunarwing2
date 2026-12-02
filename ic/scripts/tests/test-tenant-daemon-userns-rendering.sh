#!/usr/bin/env bash
# WI#991: the tenant daemon unit must not request a mount namespace.
#
# systemd puts an unprivileged user-scope unit that requests ANY mount
# namespace (PrivateTmp=, PrivateDevices=, ProtectSystem=, ...) into an
# identity-mapped user namespace for the daemon and all its children
# (exec_context_need_unprivileged_private_users()); an explicit
# DelegateNamespaces= implies the same on newer systemd. In that namespace
# host-root-owned files stat as nobody:nobody and OpenSSH's config ownership
# check rejects /etc/ssh/ssh_config.d/*, which kills every ssh-based MCP
# server on initialize. PrivateUsers=no and DelegateNamespaces= do not prevent
# it, so the only lever is not requesting the mount namespace.
#
# This harness renders the daemon unit with stubbed tenant helpers and asserts
# the rendered [Service] block stays free of mount-namespace triggers.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ADMIN_SCRIPT="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

# shellcheck source=../lunarwing-mt-admin.sh
source "$ADMIN_SCRIPT"

failures=0
pass() { printf '  PASS: %s\n' "$1"; }
fail() { printf '  FAIL: %s\n' "$1"; failures=$((failures + 1)); }

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT

# ── Stubbed tenant world ────────────────────────────────────────────────────
tenant_home() { printf '%s/%s' "$fixture" "$1"; }
tenant_repo() { printf '%s/ic' "$(tenant_home "$1")"; }
tenant_env_dir() { printf '%s/lunarwing/env' "$(tenant_home "$1")"; }
tenant_state_dir() { printf '%s/lunarwing/state' "$(tenant_home "$1")"; }
tenant_lw_root() { printf '%s/lunarwing' "$(tenant_home "$1")"; }
tenant_mkdir_p() { mkdir -p "$2"; }
tenant_chmod() { chmod "$2" -- "$3"; }
tenant_weechat_enabled() { return 1; }
tenant_proxy_enabled() { return 1; }
tenant_darkirc_enabled() { return 1; }
ensure_container_runtime() { :; }
podman_supports_quadlet() { return 1; }
ports_get() { echo 0; }
render_vision_systemd_assets() { :; }
say() { :; }

# Capture every rendered unit body instead of writing tenant-side files.
_write_systemd_unit() {  # <tenant> <path> <mode> — unit body on stdin
  mkdir -p "$fixture/units"
  cat >"$fixture/units/$(basename "$2")"
}

# The OpenRC renderer writes init scripts directly; point it at the fixture and
# stub the host installation/asset steps it would otherwise run.
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin renderer.
OPENRC_INITD_DIR="$fixture/init.d"
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin renderer.
OPENRC_CONFD_DIR="$fixture/conf.d"
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin renderer.
OPENRC_RUNLEVELS_DIR="$fixture/runlevels"
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin renderer.
OPENRC_ENV_EXEC="$fixture/openrc-env-exec"
mkdir -p "$OPENRC_INITD_DIR" "$OPENRC_CONFD_DIR" "$OPENRC_RUNLEVELS_DIR"
install_openrc_env_exec() { :; }
prepare_relay_start_barrier() { :; }
render_container_babysitter_unit() { :; }
render_vision_openrc_assets() { :; }
_render_openrc_lunarwing_confd() { :; }
tenant_weechat_home() { printf '%s/.config/weechat' "$(tenant_home "$1")"; }

# shellcheck disable=SC2034  # Consumed by sourced mt-admin functions.
MT_ROOTLESS=false
render_tenant_systemd_units render-test

unit="$fixture/units/lunarwing-render-test.service"

if [[ -f "$unit" ]]; then
  pass "daemon unit rendered"
else
  fail "daemon unit rendered"
  exit 1
fi

if grep -qx 'PrivateTmp=false' "$unit"; then
  pass "daemon unit keeps PrivateTmp off"
else
  fail "daemon unit keeps PrivateTmp off (rendered: $(grep -n '^PrivateTmp=' "$unit" || echo 'missing'))"
fi

if grep -qx 'PrivateTmp=true' "$unit"; then
  fail "daemon unit does not enable PrivateTmp"
else
  pass "daemon unit does not enable PrivateTmp"
fi

# Any of these settings entropy/API-VFS-mounts a namespace (or asks for a
# private user namespace directly) and reintroduces the implied userns.
mount_ns_keys='PrivateDevices|PrivateMounts|PrivatePIDs|PrivateNetwork|PrivateUsers|ProtectSystem|ProtectHome|ProtectKernelTunables|ProtectKernelModules|ProtectKernelLogs|ProtectClock|ProtectHostname|ProtectControlGroups|TemporaryFileSystem|ReadOnlyPaths|ReadWritePaths|InaccessiblePaths|BindPaths|BindReadOnlyPaths'
if grep -Eq "^(${mount_ns_keys})=" "$unit"; then
  fail "daemon unit has no mount-namespace triggers"
  grep -En "^(${mount_ns_keys})=" "$unit" | sed 's/^/        /'
else
  pass "daemon unit has no mount-namespace triggers"
fi

if grep -qx 'NoNewPrivileges=true' "$unit"; then
  pass "daemon unit keeps NoNewPrivileges"
else
  fail "daemon unit keeps NoNewPrivileges"
fi

# WI#991 (ARH-2): without PrivateTmp the daemon must not fall back to the
# host-wide /tmp. The unit names the tenant's own 0700 scratch directory as the
# TMPDIR default (a TMPDIR line in lunarwing.env overrides it).
tenant_tmp="$(tenant_lw_root render-test)/tmp"
if grep -qx "Environment=TMPDIR=$tenant_tmp" "$unit"; then
  pass "daemon unit defaults TMPDIR to the tenant scratch dir"
else
  fail "daemon unit defaults TMPDIR to the tenant scratch dir (rendered: $(grep -n '^Environment=TMPDIR=' "$unit" || echo 'missing'))"
fi

if [[ -d "$tenant_tmp" && "$(stat -c %a "$tenant_tmp")" == 700 ]]; then
  pass "tenant scratch dir is private"
else
  fail "tenant scratch dir is private (missing or wrong mode: $tenant_tmp)"
fi

# OpenRC parity: there is no mount namespace to reason about, but the daemon
# still needs the same scratch-space default, and it must come from the
# renderer (not from the caller's environment).
render_tenant_openrc_units render-test >/dev/null
openrc_unit="$OPENRC_INITD_DIR/lunarwing-render-test"
expected_export='export TMPDIR="${lunarwing_tmpdir}"'
expected_default=": \"\${lunarwing_tmpdir:=$tenant_tmp}\""
if [[ -f "$openrc_unit" ]] && grep -qxF "$expected_export" "$openrc_unit"; then
  pass "OpenRC daemon init exports the scratch-space TMPDIR"
else
  fail "OpenRC daemon init exports the scratch-space TMPDIR (rendered: $(grep -n 'TMPDIR' "$openrc_unit" 2>/dev/null || echo 'missing'))"
fi
if grep -qxF "$expected_default" "$openrc_unit" 2>/dev/null; then
  pass "OpenRC TMPDIR default is the tenant scratch dir"
else
  fail "OpenRC TMPDIR default is the tenant scratch dir (rendered: $(grep -n 'lunarwing_tmpdir' "$openrc_unit" 2>/dev/null || echo 'missing'))"
fi

# ARR-2 (WI#991 rework): an OpenRC-only re-render is all that runs on an
# existing tenant before the next upgrade-tenant or patch-env, so the renderer
# itself must create the directory that its TMPDIR default names.
rm -rf -- "$tenant_tmp"
render_tenant_openrc_units render-test >/dev/null
if [[ -d "$tenant_tmp" && "$(stat -c %a "$tenant_tmp")" == 700 ]]; then
  pass "OpenRC render creates the tenant scratch dir"
else
  fail "OpenRC render creates the tenant scratch dir (missing or wrong mode: $tenant_tmp)"
fi

# ARH-1 (WI#991 rework): the unit body is written from an UNQUOTED heredoc, so
# a backtick or $(...) in a comment or literal line is executed at render time
# and its output lands in the unit as directives. Re-render with a stub
# `systemctl` that prints a hostile Environment= line: the unit must come out
# byte-identical to the first render, so no substitution can reach it.
stub_bin="$fixture/stub-bin"
mkdir -p "$stub_bin"
cat >"$stub_bin/systemctl" <<'STUB'
#!/bin/sh
printf 'Version=999\nEnvironment=PATH=/injected/bin\n'
STUB
chmod +x "$stub_bin/systemctl"

first_render="$fixture/unit-first-render"
cp "$unit" "$first_render"
PATH="$stub_bin:$PATH" render_tenant_systemd_units render-test
if cmp -s "$first_render" "$unit"; then
  pass "render does not execute substitutions from the unit body"
else
  fail "render does not execute substitutions from the unit body"
  diff -u "$first_render" "$unit" | sed 's/^/        /' | head -40
fi

if grep -q 'injected' "$unit"; then
  fail "no injected content reaches the daemon unit"
  grep -n 'injected' "$unit" | sed 's/^/        /'
else
  pass "no injected content reaches the daemon unit"
fi

if [[ "$failures" -eq 0 ]]; then
  echo "✓ tenant daemon userns rendering checks passed"
  exit 0
fi
echo "✗ ${failures} tenant daemon userns rendering check(s) failed"
exit 1
