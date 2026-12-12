#!/usr/bin/env bash
# Regression tests for work item #1142: `_ctr` dies on a rootless tenant with
# no OS account (`id -u` fails), and `die` is a bare `exit 1` that terminates
# the caller instead of returning to it. The v19 migration's sidecar probe
# called `_ctr_inspect`/`_ctr` directly, so one registry tenant with no account
# made EVERY mt-admin subcommand exit 1 inside `ports_registry_init` and pinned
# the registry at v18 — including `remove-tenant`, the command that fixes it.
#
# Covers:
#   - containment: the probe helpers and `_tenant_has_vision_sidecar` return to
#     their caller instead of ending the process.
#   - the migration: a v18 registry holding an account-less tenant reaches v19
#     and records vision.mode=disabled (no unit, no container).
#   - the predicate's contract: a tenant that has a sidecar unit keeps `vision`
#     unset (local), and an uninspectable store still counts as "present".
#   - negative control: an inspect that merely fails still returns non-zero, so
#     the abort was `die`'s exit and not the inspect failure.
#   - status read-only predicates: a report prints what it can and returns.
#
# Sources the real mt-admin library modules (00-common, 01-detect,
# 02-containers, 03-ports-registry) and runs entirely against fixtures in a
# mktemp dir: no host registry, no host account, no container runtime is
# touched. A sourced composition root is avoided on purpose — it would run its
# own host-state guards and make the regression depend on the dev box.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LIB_DIR="$SCRIPT_DIR/../mt-admin-lib"

# The composition root defines a few constants the modules read while being
# sourced (02-containers.sh expands $REPO_ROOT in a top-level assignment), and
# the test runs under `set -u` so an unset one would abort the whole harness
# before any case ran. Only the values sourced code touches are needed here.
# shellcheck disable=SC2034  # Consumed by the sourced mt-admin library modules.
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

for lib in 00-common 01-detect 02-containers 03-ports-registry 05-tenant-build; do
  # shellcheck source=/dev/null
  source "$LIB_DIR/$lib.sh"
done

ROOT="$(mktemp -d)"
trap 'command rm -rf "$ROOT"' EXIT
failures=0

fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
pass() { printf 'PASS: %s\n' "$1"; }
assert_eq() {  # <label> <actual> <expected>
  if [[ "$2" == "$3" ]]; then pass "$1"; else fail "$1 (expected [$3], got [$2])"; fi
}

# ── Fixture: one account-less tenant, one tenant with a sidecar unit ─────────

# The host's own account database is replaced by a fixture whose single tenant
# is absent, so nothing here depends on which accounts the dev box has.
TENANT_PASSWD_FILE="$ROOT/passwd"
printf 'root:x:0:0:root:/root:/bin/bash\n' >"$TENANT_PASSWD_FILE"
# `id -u ghosttenant` fails exactly as it does after an out-of-band `userdel`.
# `liveacct` is switched per case: resolvable, or named in the files database
# while the lookup fails (a broken name service, which is not a deletion).
LIVEACCT_RESOLVES=true
id() {
  if [[ "${1:-}" == "-u" && "${2:-}" == liveacct ]]; then
    [[ "$LIVEACCT_RESOLVES" == true ]] || return 1
    printf '4242\n'; return 0
  fi
  if [[ "${1:-}" == "-u" ]]; then
    [[ "${2:-}" != ghosttenant ]] || return 1
  fi
  builtin command id "$@"
}
# glibc's getent exits 2 when getpwnam finds nothing; any other failure means
# the lookup itself could not be answered.
GETENT_RC=2
getent() { return "$GETENT_RC"; }

OPENRC_INITD_DIR="$ROOT/init.d"
command mkdir -p "$OPENRC_INITD_DIR"
tenant_home() { printf '%s/home/%s' "$ROOT" "$1"; }

# Rootless podman is the documented default and the only shape that resolves a
# tenant uid inside `_ctr`; the stub runtime never reaches a real store. The
# negative control below flips PROBE_ROOTLESS to exercise a rootful store.
# shellcheck disable=SC2034  # Read by the sourced `_ctr` under test.
ensure_container_runtime() { CONTAINER_RT="$PROBE_RT"; MT_ROOTLESS="$PROBE_ROOTLESS"; }
PROBE_RT=podman
PROBE_ROOTLESS=true
detect_container_runtime() { printf 'podman'; }
podman() { return 0; }
sudo() { shift; "$@"; }
PORTS_REGISTRY="$ROOT/ports.json"
# Lock state is a composition-root constant; without it `set -u` would abort
# the harness inside `acquire_ports_lock` before any case ran.
# shellcheck disable=SC2034  # Read by the sourced lock helpers.
PORTS_LOCK_HELD=false

# ── Containment: a read-only probe returns, it does not exit ─────────────────

if ( _ctr_probe ghosttenant ps -a --format '{{.Names}}' ) >/dev/null 2>&1; then
  fail "_ctr_probe returned success for an unreachable store"
else
  pass "_ctr_probe returns non-zero instead of exiting the process"
fi
if ( _ctr_inspect_probe ghosttenant lunarwing-vision-ghosttenant ) >/dev/null 2>&1; then
  fail "_ctr_inspect_probe returned success for an unreachable store"
else
  pass "_ctr_inspect_probe returns non-zero instead of exiting the process"
fi

# Negative control: an inspect that merely fails still returns non-zero, so the
# abort this work item fixes was `die`'s exit and not the inspect failure. A
# rootful runtime never resolves a uid, so the probe reaches the runtime itself.
printf '#!/bin/sh\nexit 1\n' >"$ROOT/failing-runtime"
chmod 0755 "$ROOT/failing-runtime"
PROBE_RT="$ROOT/failing-runtime"
PROBE_ROOTLESS=false
if _ctr_inspect_probe resolvable lunarwing-vision-resolvable; then
  fail "_ctr_inspect_probe hid a failing inspect"
else
  pass "a failing inspect still returns non-zero to the caller"
fi
# Restore the account-less rootless fixture.
PROBE_RT=podman
PROBE_ROOTLESS=true

# ── The predicate: sidecar-less only when nothing can be ruled out ───────────

# No unit, no container, and no account to own a rootless store: the sidecar is
# provably absent, so the predicate rules it out instead of guessing.
if _tenant_has_vision_sidecar ghosttenant >/dev/null 2>&1; then
  fail "an account-less tenant was treated as having a sidecar"
else
  pass "an account-less tenant is provably sidecar-less"
fi

# The same store, reachable but uninspectable, still counts as present: the
# migration must never silence a service it merely could not check. `liveacct`
# resolves, the runtime answers, and its inspect fails.
PROBE_RT="$ROOT/failing-runtime"
if _tenant_has_vision_sidecar liveacct >/dev/null 2>&1; then
  pass "an uninspectable store still counts as a present sidecar"
else
  fail "an uninspectable store was treated as sidecar-less"
fi
PROBE_RT=podman

# An account that only cannot be resolved (a failing name service, not a
# deletion) is not proof of absence, so the conservative answer stands. The
# fixture passwd file names it — `tenant_account_state` requires the local
# files database to agree before it will call an account gone.
printf 'liveacct:x:4242:4242::/home/liveacct:/bin/bash\n' >>"$TENANT_PASSWD_FILE"
LIVEACCT_RESOLVES=false
GETENT_RC=1
if _tenant_has_vision_sidecar liveacct >/dev/null 2>&1; then
  pass "an account that cannot be resolved is not treated as gone"
else
  fail "an account that merely failed to resolve was treated as gone"
fi
LIVEACCT_RESOLVES=true
GETENT_RC=2
command sed -i '/^liveacct:/d' "$TENANT_PASSWD_FILE"

# A host with no container runtime at all must not abort either: the
# account-gone proof resolves the runtime, and that resolution `die`s. The
# predicate answers "present" (the conservative default) instead of ending the
# process, so the migration still completes and never dies here.
PROBE_RT=""
detect_container_runtime() { return 1; }
ensure_container_runtime() { die "neither docker nor podman found; install one or set LUNARWING_CONTAINER_RUNTIME"; }
if _tenant_has_vision_sidecar ghosttenant >/dev/null 2>&1; then
  pass "a host with no container runtime answers present instead of aborting"
else
  fail "a host with no container runtime did not return to its caller"
fi
detect_container_runtime() { printf 'podman'; }
# shellcheck disable=SC2034  # Read by the sourced `_ctr` under test.
ensure_container_runtime() { CONTAINER_RT="$PROBE_RT"; MT_ROOTLESS="$PROBE_ROOTLESS"; }
PROBE_RT=podman

# A tenant whose sidecar unit survives keeps the same answer without ever
# reaching the container leg.
printf '#!/sbin/openrc-run\n' >"$OPENRC_INITD_DIR/lunarwing-vision-unitter"
if _tenant_has_vision_sidecar unitter >/dev/null 2>&1; then
  pass "a surviving sidecar unit counts as a present sidecar"
else
  fail "a surviving sidecar unit was treated as sidecar-less"
fi

# ── The migration: v18 -> v19 with an account-less tenant ────────────────────
# `ports_registry_init` is the entry point every subcommand runs, so the case is
# driven through it. The final `jq` proves control came back: if the probe had
# exited the process, this line would never run and the script would stop here.

cat >"$PORTS_REGISTRY" <<'JSON'
{
  "version": 18,
  "range": {"start": 10000, "end": 19999},
  "extended_range": {"start": 20000, "end": 29999},
  "block_size": 10,
  "tenants": {
    "ghosttenant": {
      "ports": {"orchestrator": 10000},
      "extended_ports": {"darkirc_adapter": 20000, "vision_service": 20005, "vision_health": 20006}
    },
    "unitter": {
      "ports": {"orchestrator": 10100},
      "extended_ports": {"darkirc_adapter": 20100, "vision_service": 20105, "vision_health": 20106}
    }
  }
}
JSON

init_rc=0
ports_registry_init >/dev/null 2>&1 || init_rc=$?
assert_eq "ports_registry_init returns 0 with an account-less registry tenant" "$init_rc" "0"
assert_eq "the registry reaches v19" "$(jq -r '.version' "$PORTS_REGISTRY")" "19"
assert_eq "the account-less tenant records vision.mode=disabled" \
  "$(jq -r '.tenants.ghosttenant.vision.mode' "$PORTS_REGISTRY")" "disabled"
assert_eq "a tenant with a sidecar unit keeps vision unset (local)" \
  "$(jq -r '.tenants.unitter.vision.mode // "ABSENT"' "$PORTS_REGISTRY")" "ABSENT"
assert_eq "the migration moves no ports" \
  "$(jq -r '.tenants.ghosttenant.extended_ports.vision_health' "$PORTS_REGISTRY")" "20006"

# Re-running the migration is a no-op for the tenant that still has a sidecar.
rerun_rc=0
ports_migrate >/dev/null 2>&1 || rerun_rc=$?
assert_eq "a re-run is safe" "$rerun_rc" "0"
assert_eq "a re-run does not flip a tenant that has a sidecar" \
  "$(jq -r '.tenants.unitter.vision.mode // "ABSENT"' "$PORTS_REGISTRY")" "ABSENT"

# ── Status: a read-only report prints what it can and returns ────────────────

status_tenant() {
  local name="$1"
  say "=== tenant: $name ==="
  if _ctr_inspect "$name" -f '{{.State.Running}}' "lunarwing-nanocode-$name" 2>/dev/null | grep -q true; then
    say "Nanocode: running"
  elif _ctr_inspect_probe "$name" "lunarwing-nanocode-$name"; then
    say "Nanocode: stopped"
  else
    say "Nanocode: not created"
  fi
  if _ctr_probe "$name" image inspect lunarwing/worker:latest; then
    say "Worker image: present"
  else
    say "Worker image: missing"
  fi
}

status_rc=0
status_out="$(status_tenant ghosttenant 2>&1)" || status_rc=$?
assert_eq "a status report returns 0 for an account-less tenant" "$status_rc" "0"
case "$status_out" in
  *"Nanocode: not created"*) pass "status reports an unreachable store as not created" ;;
  *) fail "status did not report the unreachable store ($status_out)" ;;
esac
case "$status_out" in
  *"Worker image: missing"*) pass "status reports an unreachable image store as missing" ;;
  *) fail "status did not report the unreachable image store ($status_out)" ;;
esac

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all WI#1142 account-less tenant tests passed\n'
