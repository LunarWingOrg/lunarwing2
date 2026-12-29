#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
operator_repo="$fixture/operator"
tenant_repo="$fixture/tenant"
not_a_repo="$fixture/not-a-repo"
stop_marker="$fixture/stopped"
git_args_log="$fixture/git-args.log"
failures=0
operator_failure=none

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

git init -q "$operator_repo"
printf 'fixture\n' >"$operator_repo/README.md"
git -C "$operator_repo" add README.md
git -C "$operator_repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -qm 'Initial fixture'
git -C "$operator_repo" tag v2.2.2.0
selected_commit="$(git -C "$operator_repo" rev-parse HEAD)"
git clone -q "$operator_repo" "$tenant_repo"
mkdir -p "$not_a_repo"
: >"$git_args_log"
LUNARWING_ROOT="$operator_repo"

git() {
  printf '%s\n' "$*" >>"$git_args_log"
  local fail_operator=false
  if [[ "$operator_failure" == always ]]; then
    fail_operator=true
  elif [[ "$operator_failure" == without-safe-directory \
    && "$*" != *"-c safe.directory=$LUNARWING_ROOT"* ]]; then
    fail_operator=true
  fi
  if [[ "$fail_operator" == true && "$*" == *"-C $LUNARWING_ROOT rev-parse"* ]]; then
    printf "fatal: detected dubious ownership in repository at '%s'\n" "$LUNARWING_ROOT" >&2
    return 128
  fi
  command git "$@"
}

operator_failure=without-safe-directory
if _resolve_operator_upgrade_target v2.2.2.0 \
  && [[ "$OPERATOR_UPGRADE_TARGET_COMMIT" == "$selected_commit" \
    && "$OPERATOR_UPGRADE_TARGET_REF" == refs/tags/v2.2.2.0 ]]; then
  pass 'operator target resolves with a command-scoped safe.directory exception'
else
  fail "operator target did not resolve with safe.directory: ${OPERATOR_UPGRADE_TARGET_ERROR:-}"
fi

operator_failure=always
if _resolve_operator_upgrade_target v2.2.2.0; then
  fail 'dubious ownership should fail target resolution'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -eq 128 \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == *"cannot inspect target ref 'v2.2.2.0'"* \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == *'fatal: detected dubious ownership'* \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" != *'not found'* ]]; then
    pass 'dubious ownership preserves git status and stderr without claiming a missing ref'
  else
    fail "wrong dubious-ownership diagnostic (rc=$resolve_rc): $OPERATOR_UPGRADE_TARGET_ERROR"
  fi
fi

operator_failure=none
if _resolve_operator_upgrade_target v2.2.3.0; then
  fail 'an absent tag should not resolve'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -eq 1 \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == "target ref 'v2.2.3.0' not found in operator checkout $operator_repo" ]]; then
    pass 'a genuinely absent tag keeps the precise not-found diagnostic'
  else
    fail "wrong absent-tag diagnostic (rc=$resolve_rc): $OPERATOR_UPGRADE_TARGET_ERROR"
  fi
fi

missing_commit=0000000000000000000000000000000000000000
if _resolve_operator_upgrade_target "$missing_commit"; then
  fail 'an absent raw commit should not resolve'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -eq 1 \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == "target ref '$missing_commit' not found in operator checkout $operator_repo" ]]; then
    pass 'an absent raw commit is also distinguished from repository access failures'
  else
    fail "wrong absent-commit diagnostic (rc=$resolve_rc): $OPERATOR_UPGRADE_TARGET_ERROR"
  fi
fi

LUNARWING_ROOT="$not_a_repo"
if _resolve_operator_upgrade_target v2.2.2.0; then
  fail 'a non-repository operator root should not resolve'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -ne 1 \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == *'cannot inspect target ref'* \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" == *'not a git repository'* \
    && "$OPERATOR_UPGRADE_TARGET_ERROR" != *"target ref 'v2.2.2.0' not found"* ]]; then
    pass 'an unreadable operator root reports the underlying git error'
  else
    fail "wrong unreadable-root diagnostic (rc=$resolve_rc): $OPERATOR_UPGRADE_TARGET_ERROR"
  fi
fi

require_root() { :; }
service_manager_override_preflight() { :; }
openrc_dispatch_preflight() { :; }
ensure_container_runtime() { :; }
if output="$(main resolve-upgrade-target v2.2.2.0 2>&1)"; then
  fail 'resolve-upgrade-target should reject a non-repository operator root'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -ne 0 && "$output" == *'not a git repository'* \
    && "$output" != *"target ref 'v2.2.2.0' not found"* ]]; then
    pass 'resolve-upgrade-target surfaces the repository error to operators'
  else
    fail "resolve-upgrade-target hid the repository error (rc=$resolve_rc): $output"
  fi
fi

tenant_lw_root() { printf '%s\n' "$tenant_repo"; }
tenant_repo() { printf '%s/ic\n' "$tenant_repo"; }
ensure_init_system() { export INIT_SYSTEM=systemd; }
stop_tenant() { : >"$stop_marker"; }
sudo() {
  [[ "${1:-}" == -u ]] || return 64
  shift 2
  "$@"
}
LUNARWING_ROOT="$operator_repo"
operator_failure=always
: >"$git_args_log"
if output="$(upgrade_tenant_locked fixture v2.2.2.0 '' false false auto 2>&1)"; then
  fail 'upgrade should reject an unreadable operator checkout'
else
  resolve_rc=$?
  if [[ "$resolve_rc" -ne 0 && "$output" == *'fatal: detected dubious ownership'* \
    && "$output" == *'(tenant was not stopped)'* && ! -e "$stop_marker" ]]; then
    pass 'upgrade reports dubious ownership and leaves the tenant running'
  else
    fail "upgrade returned the wrong ownership failure (rc=$resolve_rc): $output"
  fi
fi
if grep -F -- "-c safe.directory=$operator_repo -C $tenant_repo" "$git_args_log" >/dev/null \
  && grep -F -- 'fetch --tags --prune origin' "$git_args_log" >/dev/null; then
  pass 'local-path origin fetch carries the operator safe.directory exception'
else
  fail 'local-path origin fetch lacks the operator safe.directory exception'
fi

operator_failure=none
if _resolve_operator_upgrade_target v2.2.2.0 \
  && [[ -z "$OPERATOR_UPGRADE_TARGET_ERROR" \
    && "$OPERATOR_UPGRADE_TARGET_COMMIT" == "$selected_commit" ]]; then
  pass 'a successful retry clears the previous failure diagnostic'
else
  fail "successful retry retained stale state: $OPERATOR_UPGRADE_TARGET_ERROR"
fi

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all mt-admin upgrade target tests passed\n'
