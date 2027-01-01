#!/usr/bin/env bash
# WI#1318: mt-admin must be able to provision a libSQL-local tenant on purpose
# and must keep every PostgreSQL verb off it, while a backend that is not
# provisionable (or a backend switch on an existing tenant) is refused before
# any tenant state is written.
#
# Exercises the registry, env writer, init renderers and lifecycle helpers
# without touching real tenants, init systems or containers. No root needed.
#
# Exits: 0 PASS / 1 FAIL / 2 precondition error.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

[[ -f "$MT_ADMIN" ]] || { echo "error: $MT_ADMIN not found" >&2; exit 2; }
command -v jq >/dev/null 2>&1 || { echo "error: jq required" >&2; exit 2; }

# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

FIXTURE="$(mktemp -d)"
trap 'rm -rf -- "$FIXTURE"' EXIT
PORTS_REGISTRY="$FIXTURE/ports.json"
OPENRC_INITD_DIR="$FIXTURE/init.d"
# shellcheck disable=SC2034
OPENRC_CONFD_DIR="$FIXTURE/conf.d"
# shellcheck disable=SC2034
OPENRC_RUNLEVELS_DIR="$FIXTURE/runlevels"
tenant_home() { printf '%s/%s' "$FIXTURE" "$1"; }
ports_warn_block_in_use() { :; }
_ctr() { return 1; }

cat >"$PORTS_REGISTRY" <<'ENDJSON'
{
  "version": 7,
  "range": { "start": 10000, "end": 19999 },
  "block_size": 10,
  "extended_range": { "start": 20000 },
  "extended_block_size": 10,
  "tenants": {}
}
ENDJSON

PASS=0
FAIL=0

assert_eq() {  # <desc> <got> <want>
  if [[ "$2" == "$3" ]]; then
    echo "  ok   - $1"
    PASS=$((PASS + 1))
  else
    echo "  FAIL - $1 (got: '$2', want: '$3')"
    FAIL=$((FAIL + 1))
  fi
}

assert_not_contains() {  # <desc> <haystack> <needle>
  if [[ "$2" != *"$3"* ]]; then
    echo "  ok   - $1"
    PASS=$((PASS + 1))
  else
    echo "  FAIL - $1 (unexpectedly found '$3' in: $2)"
    FAIL=$((FAIL + 1))
  fi
}

assert_contains() {  # <desc> <haystack> <needle>
  if [[ "$2" == *"$3"* ]]; then
    echo "  ok   - $1"
    PASS=$((PASS + 1))
  else
    echo "  FAIL - $1 (missing '$3' in: $2)"
    FAIL=$((FAIL + 1))
  fi
}

# Runs the command in a SUBSHELL: mt-admin helpers refuse with `die`, which
# exits the shell it runs in, and the harness must survive to report on it.
assert_rc() {  # <desc> <expected rc> <command...>
  local desc="$1" want="$2" rc=0
  shift 2
  ( "$@" ) >/dev/null 2>&1 || rc=$?
  assert_eq "$desc" "$rc" "$want"
}

# A libSQL tenant must never reach a container runtime. Any of these would make
# the "skipped" assertions pass for the wrong reason.
detect_container_runtime() { die "UNEXPECTED container runtime probe"; }
_tenant_stop_skips_missing_account() { echo "UNEXPECTED account probe" >&2; return 97; }

echo "== deliberate provisioning =="

base_libsql="$(ports_allocate alpha false false '{}' '' libsql-local 2>/dev/null)"
assert_eq "fresh libsql-local tenant allocates a block" "$base_libsql" "10000"
assert_eq "registry records the chosen backend" \
  "$(jq -r '.tenants.alpha.database_backend' "$PORTS_REGISTRY")" "libsql-local"
assert_eq "tenant_database_backend reads it back" "$(tenant_database_backend alpha)" "libsql-local"
assert_eq "tenant_uses_libsql is true" "$(tenant_uses_libsql alpha && echo yes || echo no)" "yes"

base_pg="$(ports_allocate beta false false '{}' '' 2>/dev/null)"
assert_eq "default tenant allocates the next block" "$base_pg" "10010"
assert_eq "default backend is postgres" "$(tenant_database_backend beta)" "postgres"
assert_eq "tenant_uses_libsql is false" "$(tenant_uses_libsql beta && echo yes || echo no)" "no"

# A tenant allocated before WI#1318 has no field at all; it must read as
# PostgreSQL so no existing tenant changes behaviour.
jq '.tenants.gamma = {"base_port": 10020, "ports": {}, "user": "gamma"}' \
  "$PORTS_REGISTRY" >"$PORTS_REGISTRY.tmp" && mv "$PORTS_REGISTRY.tmp" "$PORTS_REGISTRY"
assert_eq "pre-WI#1318 tenant reads as postgres" "$(tenant_database_backend gamma)" "postgres"

# The lifecycle reader fails safe for a tenant with no field at all, which is
# what keeps every pre-WI#1318 tenant on PostgreSQL.
assert_eq "pre-WI#1318 tenant has no backend field" \
  "$(jq -r '.tenants.gamma | has("database_backend")' "$PORTS_REGISTRY")" "false"

echo "== refusals before any state is written =="

assert_rc "unprovisionable backend is refused" 1 \
  ports_allocate delta false false '{}' '' libsql-remote
assert_eq "refused backend left no tenant in the registry" \
  "$(jq -r '.tenants | has("delta")' "$PORTS_REGISTRY")" "false"
assert_rc "empty-string backend is not an error" 0 \
  ports_allocate epsilon false false '{}' '' ''
assert_eq "empty backend allocates as postgres" "$(tenant_database_backend epsilon)" "postgres"

cp "$PORTS_REGISTRY" "$FIXTURE/before-resume.json"
assert_rc "resume with a different backend is refused" 1 \
  ports_allocate alpha false true '{"pebble":true}' '' postgres
assert_rc "refused switch leaves proxy and worker selection untouched" 0 \
  cmp -s "$PORTS_REGISTRY" "$FIXTURE/before-resume.json"
assert_eq "refused switch left the backend unchanged" "$(tenant_database_backend alpha)" "libsql-local"
assert_eq "resume with the same backend is a no-op" \
  "$(ports_allocate alpha false false '{}' '' libsql-local 2>/dev/null)" "10000"

echo "== rejected resumes under the lifecycle lock =="

# Use the real dispatcher, lifecycle lock (which disables errexit), and
# allocator. Stop immediately if a failed allocation reaches provisioning.
locked_add() (
  unset LUNARWING_CONTAINER_RUNTIME LUNARWING_SERVICE_MANAGER
  # shellcheck disable=SC2034
  TENANT_LIFECYCLE_LOCK_DIR="$FIXTURE" INIT_SYSTEM=systemd
  require_root() { :; }
  lw_lock_tree_init() { :; }
  openrc_dispatch_preflight() { :; }
  ports_registry_init() { :; }
  read_tenant_env_value() { :; }
  create_tenant_user() { echo "account $1" >>"$FIXTURE/writes"; exit 97; }
  write_tenant_lunarwing_env() { echo "env $1" >>"$FIXTURE/writes"; exit 97; }
  main "$@" --tensorzero-url http://fixture.invalid --enable-proxy --with-pebble
)
for verb in add-tenant add-tenants; do
  for tenant in alpha beta; do
    backend=postgres
    [[ "$tenant" == alpha ]] || backend=libsql-local
    : >"$FIXTURE/writes"
    rc=0
    locked_add "$verb" "$tenant" --database-backend "$backend" >"$FIXTURE/add.log" 2>&1 || rc=$?
    assert_eq "$verb rejects switching $tenant to $backend" "$rc" 1
    assert_rc "$verb reports the backend conflict" 0 \
      grep -Fq "tenant '$tenant' is already provisioned with database_backend=" "$FIXTURE/add.log"
    assert_rc "$verb leaves the registry unchanged" 0 cmp -s "$PORTS_REGISTRY" "$FIXTURE/before-resume.json"
    assert_rc "$verb stops before account or env writes" 1 test -s "$FIXTURE/writes"
  done
done

echo "== PostgreSQL verbs stay off a libSQL tenant =="

start_rc=0
skipped="$(start_tenant_postgres alpha 2>&1)" || start_rc=$?
assert_eq "start_tenant_postgres skips without a container runtime" "$start_rc" "0"
assert_contains "start_tenant_postgres says why" "$skipped" "libsql-local"
assert_rc "stop_tenant_postgres skips" 0 stop_tenant_postgres alpha
assert_rc "reset_tenant_postgres skips" 0 reset_tenant_postgres alpha

# The destructive and misleading verbs must refuse loudly instead of reporting
# success for a backend they cannot touch.
rc=0; ( rotate_tenant_pg_password alpha ) >/dev/null 2>&1 || rc=$?
assert_eq "rotate-pg-password refuses a libSQL tenant" "$rc" "1"
rc=0; ( backup_tenant_postgres alpha ) >/dev/null 2>&1 || rc=$?
assert_eq "backup refuses a libSQL tenant" "$rc" "1"
rc=0; ( restore_tenant_postgres alpha /nonexistent.dump false ) >/dev/null 2>&1 || rc=$?
assert_eq "restore refuses a libSQL tenant" "$rc" "1"
rc=0; ( tenant_psql alpha -c 'SELECT 1' ) >/dev/null 2>&1 || rc=$?
assert_eq "tenant psql refuses a libSQL tenant" "$rc" "1"
rc=0; ( refresh_tenant_postgres_image alpha ) >/dev/null 2>&1 || rc=$?
assert_eq "pg image refresh refuses a libSQL tenant" "$rc" "1"

status_rc=0
status_line="$(tenant_postgres_image_status alpha 2>&1)" || status_rc=$?
assert_eq "pg image status succeeds for a libSQL tenant" "$status_rc" "0"
assert_contains "pg image status names the backend" "$status_line" "libsql-local"

# Model a running PostgreSQL container for the positive control.
# shellcheck disable=SC2034
INIT_SYSTEM=systemd CONTAINER_RT=docker MT_ROOTLESS=false
_tenant_stop_skips_missing_account() { return 1; }
_ctr_inspect() { [[ "${!#}" == lunarwing-pg-beta ]] && echo true; }
pg_start_out="$(start_tenant_postgres beta 2>&1)"
assert_contains "postgres tenant reaches the PostgreSQL container path" \
  "$pg_start_out" "lunarwing-pg-beta"
assert_not_contains "postgres tenant is not skipped as libSQL on start" \
  "$pg_start_out" "libsql-local"
pg_stop_out="$(stop_tenant_postgres beta 2>&1)"
assert_contains "postgres tenant reaches the PostgreSQL stop path" "$pg_stop_out" "lunarwing-pg-beta"
assert_not_contains "postgres tenant is not skipped as libSQL on stop" \
  "$pg_stop_out" "libsql-local"

echo "== canonical names =="
assert_eq "canonical postgres" "$(mt_database_backend_canonical postgres)" "postgres"
assert_eq "canonical empty is postgres" "$(mt_database_backend_canonical '')" "postgres"
assert_eq "canonical libsql-local" "$(mt_database_backend_canonical libsql-local)" "libsql-local"
assert_rc "canonical rejects libsql" 1 mt_database_backend_canonical libsql
assert_rc "canonical rejects libsql-remote" 1 mt_database_backend_canonical libsql-remote
assert_rc "canonical rejects turso" 1 mt_database_backend_canonical turso
assert_eq "provisionable list" "${MT_DATABASE_BACKENDS[*]}" "postgres libsql-local"

echo "== managed env =="

# Run the tenant-side file writers as the owner of the fixture.
sudo() {
  [[ "$1" == -u && ( "$2" == alpha || "$2" == beta ) ]] || return 1
  shift 2
  "$@"
}
generate_token() { printf 'fixture-only'; }
tenant_pg_password() { [[ "$1" == beta ]] && printf 'fixture-only'; }
tenant_weechat_enabled() { return 1; }
for tenant in alpha beta; do
  (umask 077; mkdir -p "$(tenant_env_dir "$tenant")")
  write_tenant_lunarwing_env "$tenant" '' '' 'http://fixture.invalid' >/dev/null
done
local_env="$(tenant_env_dir alpha)/lunarwing.env"
pg_env="$(tenant_env_dir beta)/lunarwing.env"
assert_rc "libSQL runtime backend" 0 grep -Fxq 'DATABASE_BACKEND=libsql' "$local_env"
assert_rc "libSQL provisioning marker" 0 grep -Fxq 'LUNARWING_MT_DATABASE_BACKEND=libsql-local' "$local_env"
assert_rc "libSQL file in tenant state" 0 grep -Fxq "LIBSQL_PATH=$(tenant_state_dir alpha)/lunarwing.db" "$local_env"
assert_rc "no PostgreSQL URL or replica configuration" 1 grep -Eq '^(DATABASE_URL|LIBSQL_URL|LIBSQL_AUTH_TOKEN)=' "$local_env"
assert_rc "PostgreSQL keeps its connection URL" 0 grep -Eq '^DATABASE_URL=postgres://.+@127\.0\.0\.1:10013/lunarwing$' "$pg_env"
assert_rc "PostgreSQL has no libSQL configuration" 1 grep -Eq '^(LIBSQL_|LUNARWING_MT_DATABASE_BACKEND=)' "$pg_env"

echo "== OpenRC rendering, startup and boot persistence =="

# Render the real init scripts, supervisor and systemd user units. Stub only
# host operations and unrelated workers. Log calls even inside subshells.
# shellcheck disable=SC2034
CONTAINER_RT=podman MT_ROOTLESS=true QUADLET_OK=yes
install_openrc_env_exec() { :; }
ensure_babysitter_helper() { :; }
require_safe_openrc_proxy_units() { :; }
openrc_worker_stop_disable() { :; }
status_worker_line() { :; }
worker_config_consistency() { :; }
_worker_image_refs() { :; }
_vision_container_healthy() { return 1; }
_voice_container_healthy() { return 1; }
tenant_rootless_account_gone() { return 1; }
calls="$FIXTURE/calls"
_openrc_service() { echo "service $*" >>"$calls"; }
_openrc_update() { echo "update $*" >>"$calls"; }
INIT_SYSTEM=openrc
for tenant in alpha beta; do
  render_tenant_openrc_units "$tenant" >/dev/null
  sh -n "$OPENRC_INITD_DIR/lunarwing-$tenant"
  start_tenant_openrc "$tenant" >/dev/null
  status_tenant "$tenant" >"$FIXTURE/$tenant.status"
  stop_tenant_openrc "$tenant" >/dev/null
done
rc_main="$OPENRC_INITD_DIR/lunarwing-alpha"
rc_pg="$OPENRC_INITD_DIR/lunarwing-beta"
assert_rc "libSQL has no OpenRC PostgreSQL service" 1 test -e "$OPENRC_INITD_DIR/lunarwing-pg-alpha"
assert_rc "libSQL has no OpenRC PostgreSQL supervisor" 1 test -e "$OPENRC_INITD_DIR/lunarwing-pg-alpha-sup"
assert_rc "libSQL keeps network and mount dependencies" 0 grep -Fxq '    need net localmount' "$rc_main"
assert_rc "libSQL keeps bridge ordering" 0 grep -Fq 'after firewall xmpp-bridge-alpha' "$rc_main"
assert_rc "libSQL has no OpenRC PostgreSQL dependencies" 1 grep -Fq 'lunarwing-pg-' "$rc_main"
assert_rc "OpenRC starts the libSQL daemon" 0 grep -Fxq 'service lunarwing-alpha start' "$calls"
assert_rc "OpenRC stops the libSQL daemon" 0 grep -Fxq 'service lunarwing-alpha stop' "$calls"
assert_rc "OpenRC skips absent PostgreSQL during the libSQL lifecycle" 1 grep -Fq 'lunarwing-pg-alpha' "$calls"
assert_rc "OpenRC reports the libSQL backend to onboarding" 0 grep -Fq 'PostgreSQL: n/a (database_backend=libsql-local;' "$FIXTURE/alpha.status"
assert_rc "OpenRC PostgreSQL service rendered" 0 test -x "$OPENRC_INITD_DIR/lunarwing-pg-beta"
assert_rc "OpenRC PostgreSQL supervisor rendered" 0 test -x "$OPENRC_INITD_DIR/lunarwing-pg-beta-sup"
assert_rc "PostgreSQL keeps OpenRC need" 0 grep -Fq 'need net localmount lunarwing-pg-beta' "$rc_pg"
assert_rc "PostgreSQL keeps OpenRC ordering" 0 grep -Fq 'after firewall lunarwing-pg-beta xmpp-bridge-beta' "$rc_pg"
for unit in lunarwing-pg-beta lunarwing-pg-beta-sup; do
  assert_rc "OpenRC starts $unit" 0 grep -Fxq "service $unit start" "$calls"
  assert_rc "OpenRC boot-enables $unit" 0 grep -Fxq "update add $unit default" "$calls"
  assert_rc "OpenRC stops $unit" 0 grep -Fxq "service $unit stop" "$calls"
done
assert_rc "OpenRC reports the PostgreSQL service" 0 grep -Fq 'lunarwing-pg-beta: started' "$FIXTURE/beta.status"

echo "== systemd user units with Quadlet =="

# shellcheck disable=SC2034
INIT_SYSTEM=systemd
detect_container_runtime() { printf 'podman'; }
_tenant_user_manager_gate() { :; }
_systemctl_user() {
  echo "$*" >>"$calls"
  if [[ "$2" == is-active ]]; then
    [[ "$3" != lunarwing-pg-alpha.service ]] || return 4
    echo active
  fi
}
for tenant in alpha beta; do
  render_tenant_systemd_units "$tenant" >/dev/null
  # A separate invocation of mt-admin status has no cached runtime.
  CONTAINER_RT='' MT_ROOTLESS='' LUNARWING_MT_ROOTLESS='' status_tenant "$tenant" >"$FIXTURE/$tenant.status"
done
sd_main="$(tenant_home alpha)/.config/systemd/user/lunarwing-alpha.service"
sd_pg="$(tenant_home beta)/.config/systemd/user/lunarwing-beta.service"
assert_rc "libSQL keeps bridge ordering on systemd" 0 grep -Fq 'After=network.target xmpp-bridge-alpha.service' "$sd_main"
assert_rc "libSQL never requires or orders after PostgreSQL" 1 grep -Fq 'lunarwing-pg-' "$sd_main"
assert_rc "PostgreSQL keeps Quadlet requirement" 0 grep -Fxq 'Requires=lunarwing-pg-beta.service' "$sd_pg"
assert_rc "PostgreSQL keeps Quadlet ordering" 0 grep -Fq 'After=network.target lunarwing-pg-beta.service' "$sd_pg"
assert_rc "systemd status omits the absent PostgreSQL unit" 1 grep -Fq 'lunarwing-pg-alpha' "$FIXTURE/alpha.status"
assert_rc "systemd status still lists worker units" 0 grep -Fq 'lunarwing-pebble-alpha.service: active' "$FIXTURE/alpha.status"
assert_rc "systemd status reports the PostgreSQL unit" 0 grep -Fq 'lunarwing-pg-beta.service: active' "$FIXTURE/beta.status"
(
  detect_container_runtime() { die "no runtime installed"; }
  CONTAINER_RT='' MT_ROOTLESS='' status_tenant alpha
) >"$FIXTURE/no-runtime.status"
assert_rc "systemd still reports the daemon without a runtime" 0 grep -Fq 'lunarwing-alpha.service: active' "$FIXTURE/no-runtime.status"

# The stop sweep must tolerate absent optional units (systemd exit 4).
id() { command id -u; }
assert_rc "systemd stop tolerates absent PostgreSQL" 0 stop_tenant_systemd alpha
assert_rc "systemd stops the libSQL daemon" 0 grep -Fxq 'alpha stop lunarwing-alpha.service' "$calls"
assert_rc "systemd leaves absent PostgreSQL alone" 1 grep -Fxq 'alpha stop lunarwing-pg-alpha.service' "$calls"

echo ""
if [[ "$FAIL" -eq 0 ]]; then
  echo "RESULT: PASS ($PASS assertions)"
  exit 0
fi
echo "RESULT: FAIL ($PASS passed, $FAIL failed)"
exit 1
