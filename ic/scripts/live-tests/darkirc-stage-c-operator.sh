#!/usr/bin/env bash
# Private namespace fixture invoked from the Stage C driver. Never use host
# accounts, registry, release paths, privilege changes or service managers.
set -euo pipefail
umask 077
[[ ${LUNARWING_DARKIRC_STAGE_C_SANDBOX:-} == 1 && /home -ef "$PWD/home" && $EUID == 0 ]] \
  || { printf 'Stage C requires the private /home runner\n' >&2; exit 1; }

root=/home/.stage-c
[[ ${TEST_HELPER:-release} == release || ${TEST_HELPER:-} == isolated ]] || exit 1
export LUNARWING_MT_LOCK_ROOT="$root/locks"
export LUNARWING_MT_DARKIRC_RELEASE_ROOT="$root/${TEST_HELPER:-release}-helper"
export LUNARWING_MT_OPENRC_INITD_DIR="$root/init.d"
# shellcheck source=../lunarwing-mt-admin.sh
source "$PWD/scripts/lunarwing-mt-admin.sh"

install_fixture_release() {
  local binary="$1" daemon helper revision id dir
  daemon="$(sha256sum "$root/darkirc" | cut -d' ' -f1)"
  helper="$(sha256sum "$binary" | cut -d' ' -f1)"
  revision="$(printf 'a%.0s' {1..40})"
  id="$DARKIRC_APPROVED_REV-${revision:0:16}-${daemon:0:16}-${helper:0:16}"
  dir="$root/$binary/releases/$id"
  mkdir -p "$dir"
  install -m 0555 "$root/darkirc" "$dir/darkirc"
  install -m 0555 "$binary" "$dir/lunarwing-darkirc-key-helper"
  jq -n --arg release "$id" --arg daemon "sha256:$daemon" --arg helper "sha256:$helper" \
    --arg revision "$DARKIRC_APPROVED_REV" --arg helper_revision "$revision" \
    '{schema:"lunarwing.darkirc-compat/v2",release_id:$release,profile_id:"darkfi-a05956d41-chacha-v1",
      daemon_sha256:$daemon,helper_sha256:$helper,helper_source_revision:$helper_revision,
      key_format:"darkfi-chacha-base58-32",source_revision:$revision}' >"$dir/attestation.json"
  chmod 0444 "$dir/attestation.json"
  chmod 0555 "$dir"
  ln -s "releases/$id" "$root/$binary/current"
}

if [[ $1 == setup ]]; then
  : >/home/.stage-c-sandbox
  printf '#!/bin/sh\nexit 1\n' >"$root/darkirc"
  install_fixture_release isolated-helper
  install_fixture_release release-helper
  # All synthetic tenants map to the one unprivileged namespace user. Keep
  # run_darkirc_key_helper's clean environment and exact attestation arguments.
  cat >"$root/sudo" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $1 == -u && $2 == stage-c-op-* && $3 == env && $4 == -i ]]
shift 4
exec env -i LUNARWING_DARKIRC_STAGE_C_SANDBOX=1 TEST_DM_FAULT="${TEST_DM_FAULT:-}" \
  TEST_DM_TIMES="${TEST_DM_TIMES:-}" "$@"
SH
  chmod 0700 "$root/sudo"
  exit 0
fi

export PATH="$root:/usr/bin:/bin"
id() {
  if [[ ${2:-} == stage-c-op-* && ( $1 == -u || $1 == -g ) ]]; then
    printf '0\n'
  else
    command id "$@"
  fi
}
export INIT_SYSTEM="${TEST_INIT:-systemd}"
PORTS_REGISTRY="$root/ports.json"
ports_registry_init() { :; }
# The overlap cases exercise Stage B dispatch without a host daemon or init.
# Keep the actual intent digest and confirmation checks in the helper.
darkirc_restart_services() { [[ $operation == activate ]]; }
darkirc_health_strict() { [[ $operation == confirm-activation ]]; }
darkirc_loaded_config_digest() {
  [[ $operation == confirm-activation ]] || return 1
  printf 'sha256:%s\n' "$(sha256sum "$(tenant_state_dir "$1")/darkirc/darkirc_config.toml" | cut -d' ' -f1)"
}
[[ $1 == stage-c-op-* ]] || die "expected a synthetic tenant"
jq -n --arg name "$1" --arg scope "$2" \
  '{tenants:{($name):{enable_darkirc:true,darkirc_scope_id:$scope}}}' >"$PORTS_REGISTRY"
name="$1"
operation="$3"
shift 3
if [[ "$operation" == validate-migration ]]; then
  main darkirc-contact "$operation" "$@"
else
  main darkirc-contact "$operation" "$name" "$@"
fi
