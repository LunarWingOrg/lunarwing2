#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
# The operator override env file is part of a worker's launch contract.
#
# In #1321 F1, configure-pebble --model changed pebble.env but the reuse
# decision missed the edit. Both containers kept their old environment.
#
# These checks cover the shared launch contract:
#  1. an override-only edit changes the contract,
#  2. an unchanged override file leaves the contract stable,
#  3. an absent override file contributes nothing,
#  4. a non-worker image ref is never given an override digest,
#  5. a failed tenant read is reported and never collapses into the
#     no-override contract (WI#1361), and
#  6. a stored contract from either prior state requests a recreate after
#     an unreadable override, and an unreadable contract is never stored.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

failures=0
fixture="$(mktemp -d)"
trap 'command rm -rf "$fixture"' EXIT

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
assert_eq() {  # <actual> <expected> <label>
  if [[ "$1" == "$2" ]]; then pass "$3"; else fail "$3 (got '$1', want '$2')"; fi
}
assert_ne() {  # <a> <b> <label>
  if [[ "$1" != "$2" ]]; then pass "$3"; else fail "$3 (both '$1')"; fi
}

tenant_env_dir() { printf '%s/env\n' "$fixture"; }
worker_egress_network_name() { printf 'lw-egress-%s\n' "$1"; }
# The fixture tenant is not a real account, so the tenant-side read maps onto
# the invoking user; `command` bypasses this harness's own stubs.
sudo() {
  if [[ "${1:-}" == "-u" ]]; then shift 2; fi
  command "$@"
}
_ctr() {
  case "$*" in
    "alice image inspect -f {{.Id}} "*) printf 'sha256:aaaa\n' ;;
    *) return 0 ;;
  esac
}
command mkdir -p "$fixture/env"
command chmod 700 "$fixture/env"
pebble_env="$fixture/env/pebble.env"

# ── an absent override file contributes nothing ─────────────────────────────
no_override="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
case "$no_override" in
  *override-env=*) fail "absent override file must not contribute a digest (got '$no_override')" ;;
  *) pass "absent override file contributes no digest" ;;
esac
assert_eq "$no_override" "base;egress=lw-egress-alice;image=sha256:aaaa" \
  "absent override file leaves the historical contract shape"

# ── an override-only edit changes the contract ──────────────────────────────
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=openai/gpt-5.2\n' >"$pebble_env"
command chmod 600 "$pebble_env"
with_override="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
case "$with_override" in
  *override-env=*) pass "an override file contributes a digest to the contract" ;;
  *) fail "an override file must contribute a digest (got '$with_override')" ;;
esac
assert_ne "$with_override" "$no_override" \
  "adding an override file changes the contract (forces one recreate)"

# The documented recovery for configure-pebble --model: a model-only edit must
# move the contract even though lunarwing.env and the image are untouched.
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=deepseek/deepseek-v3.2\n' >"$pebble_env"
after_model_edit="$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")"
assert_ne "$after_model_edit" "$with_override" \
  "a PEBBLE_MODEL-only edit changes the contract (F1: the containers recreate)"

# ── an unchanged override file is stable ────────────────────────────────────
assert_eq "$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")" \
  "$after_model_edit" "an unchanged override file leaves the contract stable"

# ── the digest is tenant-side content, not a path or mtime ──────────────────
# Rewriting byte-identical content with a new mtime must not churn the
# contract; the digest is over the read content.
before_touch="$(date +%s)"
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=deepseek/deepseek-v3.2\n' >"$pebble_env"
command touch -d "@$((before_touch + 120))" "$pebble_env" 2>/dev/null || true
assert_eq "$(_worker_launch_contract alice lunarwing-worker-pebble:latest "base")" \
  "$after_model_edit" "identical override content with a new mtime is stable"

# ── non-worker image refs never gain an override digest ─────────────────────
for other_ref in lunarwing-vision:latest lunarwing-voice:latest some-other:latest; do
  contract="$(_worker_launch_contract alice "$other_ref" "base")"
  case "$contract" in
    *override-env=*) fail "non-worker ref '$other_ref' must not gain an override digest (got '$contract')" ;;
    *) pass "non-worker ref '$other_ref' gains no override digest" ;;
  esac
done

# Root can read mode-000 files. Fail the tenant read only in this command
# substitution so the real snapshot handles the error and later reads work.
# WI#1361: a configured override that cannot be read must never collapse into
# "no override configured" — the contract has to change so the next start
# recreates the containers instead of reusing a stale environment.
unreadable_contract="$(
  # shellcheck disable=SC2329  # Called indirectly by _snapshot_tenant_env.
  tenant_cat() { return 1; }
  _worker_launch_contract alice lunarwing-worker-pebble:latest "base"
)"
case "$unreadable_contract" in
  *override-env=unreadable*)
    pass "an unreadable override contributes an explicit unreadable component" ;;
  *)
    fail "an unreadable override must contribute override-env=unreadable (got '$unreadable_contract')" ;;
esac
assert_ne "$unreadable_contract" "$no_override" \
  "an unreadable override never yields the no-override contract"
assert_ne "$unreadable_contract" "$after_model_edit" \
  "an unreadable override never yields the readable contract"
if ( _worker_launch_contract alice lunarwing-worker-pebble:latest "base" ) >/dev/null 2>&1; then
  pass "a failed tenant read does not prevent launch contract calculation"
else
  fail "a failed tenant read prevented launch contract calculation"
fi

# The warning has to reach the operator, not just the contract.
warning="$(
  # shellcheck disable=SC2329  # Called indirectly by _snapshot_tenant_env.
  tenant_cat() { return 1; }
  _worker_launch_contract alice lunarwing-worker-pebble:latest "base" 2>&1 >/dev/null
)"
case "$warning" in
  *"could not read the pebble override environment"*)
    pass "an unreadable override warns on stderr" ;;
  *)
    fail "an unreadable override must warn on stderr (got '$warning')" ;;
esac

# The stored contract of a start whose read failed must never be persisted:
# a second consecutive failed read would otherwise match the first and reuse a
# container still serving the pre-edit environment.
CONTAINER_HASH_DIR="$fixture/container-hashes"
hash_sidecar="$CONTAINER_HASH_DIR/alice/lunarwing-pebble-alice.hash"
command mkdir -p "$CONTAINER_HASH_DIR/alice"
# `_container_config_changed` has no opinion on a missing config file, so the
# comparison needs the hashed config the container actually stores.
config_file="$fixture/env/lunarwing.env"
printf 'FIXTURE_CONFIG=1\n' >"$config_file"
command rm -f -- "$hash_sidecar"
if ( _store_container_hash alice lunarwing-pebble-alice "$config_file" \
      "$unreadable_contract" ) 2>/dev/null \
    && [[ ! -e "$hash_sidecar" ]]; then
  pass "a contract built from an unreadable override is never stored"
else
  fail "a contract built from an unreadable override must not be stored"
fi

# Both prior states must request a recreate against the unreadable contract:
#   valid previous digest -> unreadable (the pre-WI#1361 stale-reuse shape)
#   previously omitted    -> unreadable
# A missing sidecar requests a recreate on its own, so seed each prior state.
for prior in "$no_override" "$after_model_edit"; do
  printf '%s\n' "$(_container_config_hash "$config_file" "$prior")" \
    >"$hash_sidecar"
  if _container_config_changed alice lunarwing-pebble-alice \
      "$config_file" "$unreadable_contract"; then
    pass "stored '$prior' contract + an unreadable override requests recreation"
  else
    fail "stored '$prior' contract + an unreadable override must request recreation"
  fi
done
# Control: the readable contract is unchanged against itself.
printf '%s\n' "$(_container_config_hash "$config_file" "$after_model_edit")" \
  >"$hash_sidecar"
if _container_config_changed alice lunarwing-pebble-alice \
    "$config_file" "$after_model_edit"; then
  fail "a readable override whose digest did not move must not request recreation"
else
  pass "a readable override whose digest did not move requests no recreation"
fi
command rm -f -- "$hash_sidecar" "$config_file"

# ── other lanes resolve their override digest through the same choke point ──
command rm -f -- "$pebble_env"
printf 'OPENCODE2_MODEL=fixture/model\n' >"$fixture/env/opencode2.env"
command chmod 600 "$fixture/env/opencode2.env"
oc2_contract="$(_worker_launch_contract alice lunarwing-worker-opencode2:latest "base")"
case "$oc2_contract" in
  *override-env=*) pass "opencode2 override file also folds into the contract" ;;
  *) fail "opencode2 override file must fold into the contract (got '$oc2_contract')" ;;
esac

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all worker override env contract tests passed\n'
