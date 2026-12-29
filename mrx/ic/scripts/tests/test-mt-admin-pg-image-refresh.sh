#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"
FIXTURE_ROOT="$(mktemp -d)"
trap 'rm -rf "$FIXTURE_ROOT"' EXIT
export FIXTURE_ROOT
failures=0

pass() { printf 'PASS: %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*"; failures=$((failures + 1)); }

run_refresh() {
  local init="$1" daemon="$2" volume="$3" pull_ok="$4" health_ok="$5"
  rm -f "$FIXTURE_ROOT/events" "$FIXTURE_ROOT/output" "$FIXTURE_ROOT/arithmetic-executed"
  mkdir -p "$FIXTURE_ROOT/state"
  rm -f "$FIXTURE_ROOT/state/"*
  if FIXTURE_INIT="$init" FIXTURE_DAEMON="$daemon" FIXTURE_VOLUME="$volume" \
      FIXTURE_PULL_OK="$pull_ok" FIXTURE_HEALTH_OK="$health_ok" FIXTURE_CASE="${6:-normal}" bash -c '
    set -uo pipefail
    source "$1"
    INIT_SYSTEM="$FIXTURE_INIT"
    MT_ROOTLESS=true
    PG_IMAGE=docker.io/pgvector/pgvector:pg16@sha256:reviewed
    sleep() { :; }
    ensure_container_runtime() { :; }
    ensure_init_system() { :; }
    tenant_exists_in_registry() { return 0; }
    sanitize_name() { printf "%s\n" "$1"; }
    podman_supports_quadlet() { [[ "$INIT_SYSTEM" == systemd ]]; }
    render_pg_quadlet() { printf "render-quadlet:%s:%s\n" "$1" "${2:-preserve}" >>"$FIXTURE_ROOT/events"; }
    openrc_dispatch_preflight() { :; }
    require_root() {
      printf "root-check\n" >>"$FIXTURE_ROOT/events"
      [[ "$FIXTURE_CASE" != root-denied && "$FIXTURE_CASE" != status-root-denied ]] || die "root required"
    }
    ports_registry_init() { printf "registry-init\n" >>"$FIXTURE_ROOT/events"; }
    ports_registry_require_readonly() { printf "registry-readonly\n" >>"$FIXTURE_ROOT/events"; }
    with_tenant_lifecycle_lock() {
      printf "lock:%s\n" "$1" >>"$FIXTURE_ROOT/events"
      shift
      "$@"
    }
    start_tenant_postgres() {
      printf "pg-create\n" >>"$FIXTURE_ROOT/events"
      touch "$FIXTURE_ROOT/state/container" "$FIXTURE_ROOT/state/running"
      [[ "$FIXTURE_CASE" != not-running ]] || rm -f "$FIXTURE_ROOT/state/running"
    }
    stop_tenant_postgres() {
      printf "pg-stop\n" >>"$FIXTURE_ROOT/events"
      rm -f "$FIXTURE_ROOT/state/running"
    }
    _systemctl_user() {
      printf "systemctl:%s\n" "$*" >>"$FIXTURE_ROOT/events"
      local action="${2:-}" service="${3:-}"
      case "$action:$service" in
        is-active:lunarwing-alice.service)
          if [[ "$FIXTURE_DAEMON" == unknown ]]; then printf "activating\n"; return 1; fi
          if [[ -e "$FIXTURE_ROOT/state/daemon-active" ]]; then
            printf "active\n"; return 0
          fi
          printf "inactive\n"; return 3 ;;
        stop:lunarwing-alice.service) rm -f "$FIXTURE_ROOT/state/daemon-active" ;;
        start:lunarwing-alice.service)
          [[ "$FIXTURE_CASE" != daemon-failure ]] || return 1
          touch "$FIXTURE_ROOT/state/daemon-active" ;;
        start:lunarwing-pg-alice.service)
          touch "$FIXTURE_ROOT/state/container" "$FIXTURE_ROOT/state/running" ;;
      esac
      return 0
    }
    _openrc_service() {
      printf "openrc:%s\n" "$*" >>"$FIXTURE_ROOT/events"
      local service="$1" action="$2"
      case "$service:$action" in
        lunarwing-alice:status)
          if [[ "$FIXTURE_DAEMON" == unknown ]]; then return 1; fi
          [[ -e "$FIXTURE_ROOT/state/daemon-active" ]] && return 0
          return 3 ;;
        lunarwing-alice:stop) rm -f "$FIXTURE_ROOT/state/daemon-active" ;;
        lunarwing-alice:start)
          [[ "$FIXTURE_CASE" != daemon-failure ]] || return 1
          touch "$FIXTURE_ROOT/state/daemon-active" ;;
        lunarwing-pg-alice:stop) rm -f "$FIXTURE_ROOT/state/running" ;;
        lunarwing-pg-alice:start) [[ "$FIXTURE_CASE" != pg-service-failure ]] || return 1 ;;
        lunarwing-pg-alice-sup:start) [[ "$FIXTURE_CASE" != supervisor-failure ]] || return 1 ;;
      esac
      return 0
    }
    _openrc_stop_service_if_installed() { _openrc_service "$1" stop; }
    tenant_quadlet_dir() { printf "%s/quadlet\n" "$FIXTURE_ROOT"; }
    # WI#1124: the image the retained volume was created under differs from the
    # replacement only in the base-* cases, so the guard can see a real swap.
    _fixture_recorded_image() {
      case "$FIXTURE_CASE" in
        base-mismatch|base-mismatch-ack|base-mismatch-other-tenant|base-unknown-current)
          printf "docker.io/pgvector/pgvector:pg16@sha256:current\n" ;;
        *) printf "%s\n" "$PG_IMAGE" ;;
      esac
    }
    # Answer for `run --entrypoint /bin/sh <image> -c <os-release read>`.
    _fixture_base_probe() {
      local arg image_arg="" base="bookworm"
      for arg in "$@"; do
        case "$arg" in *docker.io/*) image_arg="$arg" ;; esac
      done
      [[ -n "$image_arg" ]] || return 1
      if [[ "$image_arg" == *"@sha256:current" ]]; then
        case "$FIXTURE_CASE" in
          base-unknown-current) return 1 ;;
          base-current-trixie) base="trixie" ;;
          *) base="bookworm" ;;
        esac
      else
        case "$FIXTURE_CASE" in
          base-mismatch|base-mismatch-ack|base-mismatch-other-tenant) base="trixie" ;;
          base-unknown-replacement) return 1 ;;
          base-junk-replacement) printf "Debian GNU/Linux 13 (trixie)\n"; return 0 ;;
          *) base="bookworm" ;;
        esac
      fi
      printf "%s\n" "$base"
    }
    _ctr_inspect() {
      local name="$1"; shift
      if [[ "${1:-}" == -f ]]; then
        local format="$2" target="$3"
        [[ "$target" == lunarwing-pg-alice ]] || return 1
        case "$format" in
          "{{.State.Running}}")
            [[ -e "$FIXTURE_ROOT/state/running" ]] && printf "true\n" || printf "false\n"
            return 0 ;;
          "{{.Config.Image}}") _fixture_recorded_image; return 0 ;;
          "{{.Image}}") printf "sha256:image-id\n"; return 0 ;;
          *".Mounts"*)
            if [[ "$FIXTURE_CASE" == wrong-mount ]]; then printf "volume:anonymous-data\n"
            else printf "volume:lunarwing-pg-alice\n"; fi
            return 0 ;;
        esac
      fi
      [[ -e "$FIXTURE_ROOT/state/container" ]]
    }
    _ctr() {
      local name="$1"; shift
      printf "ctr:%s\n" "$*" >>"$FIXTURE_ROOT/events"
      case "${1:-}" in
        volume)
          if [[ "$FIXTURE_VOLUME" == true ]]; then printf "lunarwing-pg-alice\n"; return 0; fi
          return 1 ;;
        pull) [[ "$FIXTURE_PULL_OK" == true ]] || return 1 ;;
        run)
          if [[ "$*" == *"--entrypoint /bin/sh"* ]]; then
            _fixture_base_probe "$@"
            return $?
          fi
          case "$FIXTURE_CASE" in
            image-probe-failure) printf "postgres (PostgreSQL) 16.16\n"; return 1 ;;
            image-bad-version) printf "postgres (PostgreSQL) 16rc1\n" ;;
            image-prerelease) printf "postgres (PostgreSQL) 16rc17\n" ;;
            image-empty-version) : ;;
            image-old-version|rollback|wrong-rollback) printf "postgres (PostgreSQL) 16.15\n" ;;
            image-rollback-other-major) printf "postgres (PostgreSQL) 15.15\n" ;;
            image-major-17) printf "postgres (PostgreSQL) 17.2\n" ;;
            image-major-18) printf "postgres (PostgreSQL) 18.1\n" ;;
            image-newer-minor) printf "postgres (PostgreSQL) 16.17\n" ;;
            *) printf "postgres (PostgreSQL) 16.16 (Debian 16.16-1.pgdg12+1)\n" ;;
          esac
          return 0 ;;
        rm)
          rm -f "$FIXTURE_ROOT/state/container" "$FIXTURE_ROOT/state/running"
          # Marks the post-swap side of the refresh for the collation probe.
          touch "$FIXTURE_ROOT/state/swapped" ;;
        exec)
          [[ "$FIXTURE_HEALTH_OK" == true ]] || return 1
          if [[ "$*" == *"SELECT extversion"* ]]; then
            [[ "$FIXTURE_CASE" == no-extension ]] || printf "0.8.7\n"
          elif [[ "$*" == *"::vector"* ]]; then
            [[ "$FIXTURE_CASE" != no-vector-library ]] || return 1
            printf "[1,2,3]\n"
          elif [[ "$*" == *"SHOW server_version_num"* ]]; then
            case "$FIXTURE_CASE" in
              old-version|rollback|wrong-rollback) printf "160015\n" ;;
              gate-rollback-other-major) printf "150015\n" ;;
              gate-major-17) printf "170002\n" ;;
              gate-major-18) printf "180001\n" ;;
              image-newer-minor) printf "160017\n" ;;
              bad-version) printf "unknown\n" ;;
              gate-arithmetic-injection)
                printf "160016+BASH_LINENO[\$(touch %s/arithmetic-executed)]\n" "$FIXTURE_ROOT" ;;
              version-probe-transient)
                if [[ ! -e "$FIXTURE_ROOT/state/version-probe-attempted" ]]; then
                  touch "$FIXTURE_ROOT/state/version-probe-attempted"
                  return 1
                fi
                printf "160016\n" ;;
              *) printf "160016\n" ;;
            esac
          elif [[ "$*" == *"datcollversion"* ]]; then
            case "$FIXTURE_CASE" in
              collation-probe-unavailable) return 1 ;;
              collation-drift)
                if [[ -e "$FIXTURE_ROOT/state/swapped" ]]; then printf "en_US.utf8|2.41\n"
                else printf "en_US.utf8|2.36\n"; fi ;;
              *) printf "en_US.utf8|2.36\n" ;;
            esac
          elif [[ "$*" == *"SELECT version()"* ]]; then
            printf "PostgreSQL fixture 16.16\n"
          fi
          return 0 ;;
      esac
      return 0
    }
    if [[ "$FIXTURE_DAEMON" == active ]]; then touch "$FIXTURE_ROOT/state/daemon-active"; fi
    touch "$FIXTURE_ROOT/state/container" "$FIXTURE_ROOT/state/running"
    case "$FIXTURE_CASE" in
      rollback|image-rollback-other-major|gate-rollback-other-major) export LUNARWING_MT_PG_ALLOW_UNPATCHED=alice ;;
      wrong-rollback) export LUNARWING_MT_PG_ALLOW_UNPATCHED=bob ;;
      base-mismatch-ack) export LUNARWING_MT_PG_ALLOW_BASE_CHANGE=alice ;;
      base-mismatch-other-tenant) export LUNARWING_MT_PG_ALLOW_BASE_CHANGE=bob ;;
    esac
    case "$FIXTURE_CASE" in
      status|status-root-denied) main pg-image-status alice ;;
      missing-arg) main refresh-pg-image ;;
      extra-arg) main refresh-pg-image alice extra ;;
      status-missing-arg) main pg-image-status ;;
      status-extra-arg) main pg-image-status alice extra ;;
      *) main refresh-pg-image alice ;;
    esac
  ' _ "$MT_ADMIN" >"$FIXTURE_ROOT/output" 2>&1; then
    REFRESH_RC=0
  else
    REFRESH_RC=$?
  fi
}

assert_log() {
  local label="$1" pattern="$2" expected="$3"
  if [[ "$expected" == present ]] && grep -Fq -- "$pattern" "$FIXTURE_ROOT/events"; then
    pass "$label"
  elif [[ "$expected" == absent ]] && ! grep -Fq -- "$pattern" "$FIXTURE_ROOT/events"; then
    pass "$label"
  else
    fail "$label (expected $expected: $pattern)"
  fi
}

assert_order() {
  local label="$1" first="$2" second="$3" first_line second_line
  first_line="$(grep -n -F -- "$first" "$FIXTURE_ROOT/events" | head -n1 | cut -d: -f1 || true)"
  second_line="$(grep -n -F -- "$second" "$FIXTURE_ROOT/events" | head -n1 | cut -d: -f1 || true)"
  if [[ -n "$first_line" && -n "$second_line" && "$first_line" -lt "$second_line" ]]; then
    pass "$label"
  else
    fail "$label ($first vs $second)"
  fi
}

assert_rc() {
  local label="$1" expected="$2"
  if [[ "$expected" == zero && "$REFRESH_RC" -eq 0 ]] \
      || [[ "$expected" == nonzero && "$REFRESH_RC" -ne 0 ]]; then
    pass "$label"
  else
    fail "$label (rc=$REFRESH_RC)"
  fi
}

assert_output() {
  local label="$1" pattern="$2"
  if grep -Fq -- "$pattern" "$FIXTURE_ROOT/output"; then
    pass "$label"
  else
    fail "$label (missing $pattern)"
  fi
}

run_refresh systemd active true true true
assert_rc "systemd refresh succeeds" zero
assert_order "systemd pulls before stopping daemon" "pull docker.io/pgvector" "stop lunarwing-alice.service"
assert_order "systemd checks pulled image version before stopping daemon" "--entrypoint postgres" "stop lunarwing-alice.service"
assert_order "image version probe runs after pull" "pull docker.io/pgvector" "--entrypoint postgres"
assert_log "preflight runs the pulled image without network or host data" "run --rm --pull=never --network none --read-only --cap-drop ALL --security-opt no-new-privileges --no-healthcheck --entrypoint postgres docker.io/pgvector/pgvector:pg16@sha256:reviewed --version" present
assert_order "systemd removes old container before starting replacement" "rm -f lunarwing-pg-alice" "start lunarwing-pg-alice.service"
assert_order "systemd restarts daemon after replacement" "start lunarwing-pg-alice.service" "start lunarwing-alice.service"
assert_order "systemd renders before reload" "render-quadlet:alice:docker.io/pgvector" "daemon-reload"
assert_order "systemd reloads before replacement start" "daemon-reload" "start lunarwing-pg-alice.service"
assert_order "refresh checks root before registry" "root-check" "registry-init"
assert_order "refresh takes lifecycle lock before pulling" "lock:alice" "pull docker.io/pgvector"
assert_order "systemd inventories before pull" "SELECT version()" "pull docker.io/pgvector"
assert_log "gate uses ON_ERROR_STOP for the real vector operation" "psql -v ON_ERROR_STOP=1 -U lunarwing -d lunarwing -Atc SELECT '[1,2,3]'::vector" present
if [[ "$(grep -c '^tenant=alice$' "$FIXTURE_ROOT/output")" -eq 2 ]]; then
  pass "systemd has two inventory records"
else
  fail "systemd inventory count is not two"
fi
assert_log "refresh never deletes data volume" "volume rm" absent

run_refresh openrc active true true true
assert_rc "OpenRC refresh succeeds" zero
assert_order "OpenRC checks pulled image version before stopping daemon" "--entrypoint postgres" "lunarwing-alice stop"
assert_order "OpenRC supervisor stops before container removal" "lunarwing-pg-alice-sup stop" "rm -f lunarwing-pg-alice"
assert_order "OpenRC recreates before restarting supervisor" "pg-create" "lunarwing-pg-alice-sup start"
assert_order "OpenRC database service restarts before supervisor" "lunarwing-pg-alice start" "lunarwing-pg-alice-sup start"
assert_order "OpenRC daemon restarts after database" "lunarwing-pg-alice-sup start" "lunarwing-alice start"

run_refresh systemd active true false true
assert_rc "pull failure is fatal" nonzero
assert_log "pull failure does not stop daemon" "stop lunarwing-alice.service" absent
assert_log "pull failure does not remove container" "rm -f lunarwing-pg-alice" absent
assert_log "failed pull never runs an image version probe" "--entrypoint postgres" absent
assert_output "pull failure explains fail-closed behavior" "no service was stopped"

run_refresh systemd active false true true
assert_rc "missing named volume is fatal" nonzero
assert_log "missing volume refuses before pull" "pull docker.io/pgvector" absent
assert_log "missing volume refuses before daemon stop" "stop lunarwing-alice.service" absent

run_refresh systemd active true true false
assert_rc "unhealthy replacement is fatal" nonzero
assert_log "unhealthy replacement leaves daemon stopped" "start lunarwing-alice.service" absent
assert_log "unhealthy replacement retains volume" "volume rm" absent
assert_output "health failure names readiness and pgvector" "failed readiness/pgvector checks"

run_refresh openrc stopped true true true
assert_rc "stopped-daemon refresh succeeds" zero
assert_log "initially stopped daemon is not stopped again" "lunarwing-alice stop" absent
assert_log "initially stopped daemon stays stopped" "lunarwing-alice start" absent

run_refresh systemd unknown true true true
assert_rc "unknown daemon state is fatal" nonzero
assert_log "unknown daemon state prevents container removal" "rm -f lunarwing-pg-alice" absent

for init in systemd openrc; do
  for fault in no-extension no-vector-library old-version bad-version gate-arithmetic-injection daemon-failure; do
    run_refresh "$init" active true true true "$fault"
    assert_rc "$init refuses $fault" nonzero
    if [[ "$fault" != daemon-failure ]]; then
      assert_log "$init $fault leaves daemon stopped" "start lunarwing-alice.service" absent
      assert_log "$init $fault leaves OpenRC daemon stopped" "lunarwing-alice start" absent
    fi
    if [[ "$fault" == old-version || "$fault" == bad-version || "$fault" == gate-arithmetic-injection ]]; then
      assert_log "$init $fault still checks the running server after swap" "SHOW server_version_num" present
    fi
    if [[ "$fault" == gate-arithmetic-injection ]]; then
      if [[ ! -e "$FIXTURE_ROOT/arithmetic-executed" ]]; then
        pass "$init numeric guard blocks arithmetic command substitution"
      else
        fail "$init numeric guard allowed arithmetic command substitution"
      fi
    fi
  done
done
run_refresh openrc active true true true not-running
assert_rc "not-running replacement fails" nonzero
assert_log "not-running replacement never starts daemon" "lunarwing-alice start" absent
run_refresh openrc active true true true pg-service-failure
assert_rc "OpenRC database service must start" nonzero
run_refresh openrc active true true true supervisor-failure
assert_rc "optional OpenRC supervisor failure is nonfatal" zero
assert_output "optional supervisor failure warns" "optional PostgreSQL supervisor"
assert_log "supervisor warning still reaches real vector query" "SELECT '[1,2,3]'::vector" present
run_refresh systemd active true true true wrong-mount
assert_rc "container on another volume is refused" nonzero
assert_log "wrong mount refuses before pull" "pull docker.io/pgvector" absent
assert_log "wrong mount refuses before removal" "rm -f lunarwing-pg-alice" absent
run_refresh systemd active true true true rollback
assert_rc "tenant-scoped unpatched rollback is explicit" zero
assert_output "unpatched rollback warns" "explicit unpatched PostgreSQL rollback"
run_refresh systemd active true true true wrong-rollback
assert_rc "another tenant cannot enable unpatched rollback" nonzero
assert_log "another tenant's acknowledgement refuses before stopping the daemon" "stop lunarwing-alice.service" absent
for init in systemd openrc; do
  for fault in image-old-version image-bad-version image-prerelease image-empty-version image-probe-failure image-rollback-other-major image-major-17 image-major-18; do
    run_refresh "$init" active true true true "$fault"
    assert_rc "$init refuses $fault before downtime" nonzero
    assert_output "$init $fault explains no downtime" "image version preflight failed"
    assert_log "$init $fault never stops the systemd daemon" "stop lunarwing-alice.service" absent
    assert_log "$init $fault never stops the OpenRC daemon" "lunarwing-alice stop" absent
    assert_log "$init $fault never stops PostgreSQL" "pg-stop" absent
    assert_log "$init $fault never stops the OpenRC database service" "lunarwing-pg-alice stop" absent
    assert_log "$init $fault never removes the old container" "rm -f lunarwing-pg-alice" absent
    assert_log "$init $fault never rewrites the Quadlet" "render-quadlet" absent
  done
  for fault in gate-rollback-other-major gate-major-17 gate-major-18; do
    run_refresh "$init" active true true true "$fault"
    assert_rc "$init post-swap gate refuses $fault" nonzero
    assert_log "$init $fault reaches the second version check" "SHOW server_version_num" present
    assert_log "$init $fault leaves the systemd daemon stopped" "start lunarwing-alice.service" absent
    assert_log "$init $fault leaves the OpenRC daemon stopped" "lunarwing-alice start" absent
  done
  run_refresh "$init" active true true true version-probe-transient
  assert_rc "$init retries a transient version probe failure" zero
  if [[ "$(grep -c 'SHOW server_version_num' "$FIXTURE_ROOT/events")" -eq 2 ]]; then
    pass "$init transient version probe runs twice"
  else
    fail "$init transient version probe did not run exactly twice"
  fi
done
run_refresh systemd active true true true image-newer-minor
assert_rc "newer PostgreSQL minor versions pass both version checks" zero
run_refresh systemd active true true true status
assert_rc "pg-image-status dispatcher succeeds" zero
assert_order "status checks root before readonly registry" "root-check" "registry-readonly"
assert_output "status prints image reference" "image_reference=docker.io/pgvector"
assert_output "status prints image ID" "image_id=sha256:image-id"
assert_output "status prints live version" "server_version=PostgreSQL fixture 16.16"
assert_log "status never pulls" "pull docker.io/pgvector" absent
for fault in root-denied status-root-denied missing-arg extra-arg status-missing-arg status-extra-arg; do
  run_refresh systemd active true true true "$fault"
  assert_rc "dispatcher refuses $fault" nonzero
  assert_log "$fault never pulls" "pull docker.io/pgvector" absent
done

# ── WI#1124: Debian base / collation gate ───────────────────────────────────
run_refresh systemd active true true true base-mismatch
assert_rc "base mismatch is fatal" nonzero
assert_output "base mismatch names the guard" "DEBIAN BASE / COLLATION GUARD"
assert_output "base mismatch names both bases" "'bookworm'"
assert_output "base mismatch names the replacement base" "'trixie'"
assert_output "base mismatch names the REINDEX consequence" "REINDEX"
assert_output "base mismatch explains no downtime" "no service was stopped"
assert_log "base mismatch refuses before stopping the daemon" "stop lunarwing-alice.service" absent
assert_log "base mismatch never stops PostgreSQL" "pg-stop" absent
assert_log "base mismatch never removes the old container" "rm -f lunarwing-pg-alice" absent
assert_log "base mismatch never rewrites the Quadlet" "render-quadlet" absent
assert_log "base mismatch never deletes the data volume" "volume rm" absent
assert_log "base probe runs networkless and read-only" "run --rm --pull=never --network none --read-only --cap-drop ALL --security-opt no-new-privileges --no-healthcheck --entrypoint /bin/sh" present

run_refresh openrc active true true true base-mismatch
assert_rc "OpenRC base mismatch is fatal" nonzero
assert_log "OpenRC base mismatch never stops the daemon" "lunarwing-alice stop" absent
assert_log "OpenRC base mismatch never stops the database service" "lunarwing-pg-alice stop" absent

run_refresh systemd active true true true base-mismatch-ack
assert_rc "tenant-scoped base change is explicit" zero
assert_output "base change acknowledgement warns" "proceeding with the Debian base change"
assert_output "base change acknowledgement names the bases" "'bookworm' -> 'trixie'"
assert_log "acknowledged base change completes the swap" "rm -f lunarwing-pg-alice" present

run_refresh systemd active true true true base-mismatch-other-tenant
assert_rc "another tenant cannot enable the base change" nonzero
assert_log "another tenant's acknowledgement refuses before stopping the daemon" "stop lunarwing-alice.service" absent

run_refresh systemd active true true true base-unknown-current
assert_rc "an undeterminable current base is not a refusal" zero
assert_output "undeterminable base warns" "could not be completed"
assert_output "undeterminable base still records the comparison" "datadir base=unknown"

run_refresh systemd active true true true base-unknown-replacement
assert_rc "an undeterminable replacement base is not a refusal" zero
assert_output "undeterminable replacement base warns" "could not be completed"
assert_output "undeterminable replacement base is reported" "replacement image base=unknown"

run_refresh systemd active true true true base-junk-replacement
assert_rc "a non-codename probe payload is not a refusal" zero
assert_output "a non-codename payload is reported as unknown" "replacement image base=unknown"

run_refresh systemd active true true true collation-drift
assert_rc "a collation version change does not fail a healthy replacement" zero
assert_output "collation change is reported" "COLLATION VERSION CHANGE"
assert_output "collation change names the versions" "'2.36' -> '2.41'"
assert_output "collation change names the REINDEX consequence" "REINDEX"
assert_log "collation probe runs before the swap" "datcollversion" present

run_refresh systemd active true true true collation-probe-unavailable
assert_rc "an unavailable collation probe does not fail a healthy replacement" zero
assert_output "an unavailable collation probe warns" "collation comparison was skipped"
assert_log "the collation probe is retried, not abandoned" "datcollversion" present

run_refresh systemd active true true true normal
assert_output "an unchanged collation version is reported" "collation version unchanged"
assert_output "an unchanged base comparison is recorded" "datadir base=bookworm"

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %s failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: PostgreSQL image refresh harness passed\n'
