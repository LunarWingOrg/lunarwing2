#!/usr/bin/env bash
# WI#970 (MR !2941 review ARZ-6): harnesses must never write mt-admin's
# root-owned persistent host state. Under CI the shell harnesses run as root,
# so a fixture `build_tenant` would otherwise leave real records under
# /var/lib/lunarwing and contaminate later harnesses in the same job.
#
# Source this from tests/ (the CI glob is tests/*.sh, so this file is not run
# as a harness itself) and call `harness_isolate_mt_state <fixture-dir>` once
# the fixture directory exists. It points every root-owned state directory
# mt-admin writes through an env override at the fixture.

harness_isolate_mt_state() {
  local fixture="${1:-}"
  if [[ -z "$fixture" ]]; then
    printf 'harness_isolate_mt_state: a fixture directory is required\n' >&2
    return 2
  fi
  case "$(realpath -m -- "$fixture")" in
    /var/lib/lunarwing|/var/lib/lunarwing/*)
      printf 'harness_isolate_mt_state: refusing a fixture under %s\n' \
        '/var/lib/lunarwing' >&2
      return 2
      ;;
  esac
  export LUNARWING_MT_XMPP_BRIDGE_BUILD_DIR="$fixture/xmpp-bridge-builds"
  export LUNARWING_MT_XMPP_BRIDGE_BUILD_FILE=""
}
