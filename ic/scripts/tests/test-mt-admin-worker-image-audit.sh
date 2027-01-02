#!/usr/bin/env bash
# WI#1336: exercise the worker-image dispatcher, registry and typed container
# inspection with a private registry, simulated runtime and tenant-side read.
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
assert_contains() {  # <haystack> <needle> <label>
  case "$1" in
    *"$2"*) pass "$3" ;;
    *) fail "$3 (missing '$2' in '$1')" ;;
  esac
}
assert_not_contains() {  # <haystack> <needle> <label>
  case "$1" in
    *"$2"*) fail "$3 (unexpected '$2' in '$1')" ;;
    *) pass "$3" ;;
  esac
}

# Keep real lane validation, names, sanitization, selection and _ctr_inspect.
PORTS_REGISTRY="$fixture/ports.json"
set_selection() {
  printf '{"tenants":{"alice":{"workers":{"pebble":%s}}}}\n' "$1" >"$PORTS_REGISTRY"
}
set_selection true
printf -v STORE_ID 'sha256:%064d' 1
printf -v OLD_TASK_ID 'sha256:%064d' 2
printf -v OLD_BRIDGE_ID 'sha256:%064d' 3
TASK_ID="$STORE_ID"
BRIDGE_ID="$STORE_ID"
TASK_STATE="true running"
BRIDGE_STATE="true running"
STORE_PRESENT=true
TASK_PRESENT=true
BRIDGE_PRESENT=true
TAG_CHANGE=none
init=systemd
: >"$fixture/unexpected"
ensure_container_runtime() { :; }

# WI#1336: a local image ID and a registry manifest digest identify different
# objects, so the audit reports the RepoDigests each image records. Each source
# gets a distinct digest to keep a misattributed pairing observable.
DIGEST_MODE=present
digest_for() {  # <source>
  case "$1" in
    store) printf 'registry.example/worker-pebble@sha256:%064d' 11 ;;
    old-task) printf 'registry.example/worker-pebble@sha256:%064d' 12 ;;
    old-bridge) printf 'registry.example/worker-pebble@sha256:%064d' 13 ;;
    *) printf 'unexpected digest source: %s\n' "$1" >>"$fixture/unexpected"; return 1 ;;
  esac
}

# Allow only the expected reads. A generic inspect, a full environment read or
# a lifecycle command fails the suite even when its caller ignores the error.
_ctr() {
  [[ "$1" == alice ]] || { printf 'wrong tenant\n' >>"$fixture/unexpected"; return 1; }
  shift
  local source
  case "$*" in
    'image inspect -f {{.Id}} lunarwing-worker-'*':latest')
      [[ "$STORE_PRESENT" == true ]] || return 1
      if [[ -e "$fixture/tag-read" ]]; then
        case "$TAG_CHANGE" in
          moved) printf '%s\n' "$OLD_TASK_ID"; return 0 ;;
          lost) return 1 ;;
        esac
      fi
      : >"$fixture/tag-read"
      printf '%s\n' "$STORE_ID"
      ;;
    'image inspect --format {{index .Config.Labels "'*'"}} '*)
      case "$5" in
        "$STORE_ID"|"${STORE_ID#sha256:}") source=store ;;
        "$OLD_TASK_ID") source=old-task ;;
        "$OLD_BRIDGE_ID") source=old-bridge ;;
        *) printf 'unexpected label source: %s\n' "$5" >>"$fixture/unexpected"; return 1 ;;
      esac
      case "$4" in
        *'"org.opencontainers.image.revision"'*) printf '%s-rev\n' "$source" ;;
        *'"org.opencontainers.image.toolchain-profile"'*) printf 'lean\n' ;;
        *'"org.lunarwing.pebble.revision"'*) printf 'pebble-pin\n' ;;
        *'"org.lunarwing.lunardepth.revision"'*) printf 'lunardepth-pin\n' ;;
        *'"org.opencontainers.image.kimi-source-ref"'*) printf 'kimi-pin\n' ;;
        *) return 1 ;;
      esac
      ;;
    'image inspect --format {{range .RepoDigests}}{{println .}}{{end}} '*)
      case "$5" in
        "$STORE_ID"|"${STORE_ID#sha256:}") source=store ;;
        "$OLD_TASK_ID") source=old-task ;;
        "$OLD_BRIDGE_ID") source=old-bridge ;;
        *) printf 'unexpected digest source: %s\n' "$5" >>"$fixture/unexpected"; return 1 ;;
      esac
      [[ "$DIGEST_MODE" == none ]] && return 0
      printf '%s\n' "$(digest_for "$source")"
      ;;
    'container inspect -f {{.State.Running}} {{.State.Status}} {{.Image}} lunarwing-'*'-task-alice')
      [[ "$TASK_PRESENT" == true ]] || return 1
      printf '%s %s\n' "$TASK_STATE" "$TASK_ID"
      ;;
    'container inspect -f {{.State.Running}} {{.State.Status}} {{.Image}} lunarwing-'*'-alice')
      [[ "$BRIDGE_PRESENT" == true ]] || return 1
      printf '%s %s\n' "$BRIDGE_STATE" "$BRIDGE_ID"
      ;;
    *) printf '%s\n' "$*" >>"$fixture/unexpected"; return 1 ;;
  esac
}

# Only the tenant-side reader sees the override. Match its successful-prefix
# semantics, including when the model assignment is beyond the requested bytes.tenant_env_dir() { printf '%s/tenant-view/env\n' "$fixture"; }
tenant_pebble_env="$fixture/tenant-override"
tenant_read_regular_file_bounded() {
  [[ "$1" == alice && "$2" == "$(tenant_env_dir alice)/pebble.env" ]] || return 1
  head -c "$3" -- "$tenant_pebble_env"
}

audit() {  # <expected rc> <description> [lane]
  local rc=0
  rm -f -- "$fixture/tag-read"
  out="$(INIT_SYSTEM="$init" OPENRC_INITD_DIR="$fixture/init.d" \
    LUNARWING_SERVICE_MANAGER='' LUNARWING_CONTAINER_RUNTIME='' main worker-image alice "${@:3}" 2>&1)" || rc=$?
  assert_eq "$rc" "$1" "$2"
}

audit 0 "a pair running the tenant store image audits clean" pebble
assert_contains "$out" "worker image audit: clean" "the clean verdict is printed"
assert_contains "$out" "task state: running" "the task's running state is reported"
assert_contains "$out" "bridge state: running" "the bridge's running state is reported"
assert_contains "$out" "task image id: $TASK_ID" "the running task image id is reported"
assert_contains "$out" "bridge image id: $BRIDGE_ID" "the running bridge image id is reported"
assert_contains "$out" "toolchain-profile: lean" "the toolchain profile is read from Config.Labels"
assert_contains "$out" "org.lunarwing.pebble.revision): pebble-pin" "the upstream pin is reported"
assert_contains "$out" "registry digest: $(digest_for store)" \
  "the registry manifest digest is paired with the running image"
TASK_ID="${STORE_ID#sha256:}"
audit 0 "the same full digest matches with or without the sha256: prefix" pebble
assert_contains "$out" "task image id: $TASK_ID"$'\n    revision: store-rev' "an unprefixed Podman ID resolves its labels"
TASK_ID="$STORE_ID"

# The image survives a stop. Docker can also report Running=true while paused
# or restarting. Both fields must confirm a running role in the same read.
for TASK_STATE in 'false exited' 'true paused' 'true restarting' 'false running'; do
  audit 1 "task state '$TASK_STATE' fails even with matching images" pebble
  assert_contains "$out" "task: NOT RUNNING" "the affected task is identified"
  assert_not_contains "$out" "worker image audit: clean" "the stopped task never passes"
done
TASK_STATE="false exited"
BRIDGE_STATE="false exited"
audit 1 "a stopped pair fails" pebble
assert_contains "$out" "2 finding(s)" "each stopped role contributes a finding"
TASK_STATE="true running"
audit 1 "a stopped bridge alone fails" pebble
assert_contains "$out" "bridge: NOT RUNNING" "the affected bridge is identified"
BRIDGE_STATE="true running"
for TASK_STATE in '' 'true' 'unknown running' $'true running\nfalse exited'; do
  audit 1 "missing or malformed task state fails" pebble
  assert_contains "$out" "task: UNCONFIRMED" "unreadable state is inconclusive"
done
TASK_STATE="true running"
TASK_ID="<no value>"
audit 1 "an unreadable image ID fails" pebble
assert_contains "$out" "task: UNCONFIRMED" "missing ID is not a stale image"

TASK_ID="$OLD_TASK_ID"
audit 1 "a task container on a different image fails the audit" pebble
assert_contains "$out" "STALE" "a stale task is named STALE"
assert_contains "$out" "$TASK_ID" "the stale task image id is printed for comparison"
assert_not_contains "$out" "worker image audit: clean" \
  "a stale lane never reports the clean verdict"

# Three distinct IDs make omissions and misattributed labels observable.
BRIDGE_ID="$OLD_BRIDGE_ID"
audit 1 "the pair can be on two different old builds" pebble
assert_contains "$out" "store image id: $STORE_ID"$'\n  revision: store-rev' "store revision belongs to the captured ID"
assert_contains "$out" "task image id: $TASK_ID"$'\n    revision: old-task-rev' "task revision belongs to the task ID"
assert_contains "$out" "bridge image id: $BRIDGE_ID"$'\n    revision: old-bridge-rev' "bridge revision belongs to the bridge ID"
# A digest must be attributed to the same image ID as its labels, or a
# before/after pairing would compare the wrong object.
assert_contains "$out" "store image id: $STORE_ID"$'\n  revision: store-rev' \
  "the store digest block stays with the store ID"
assert_contains "$out" "task image id: $TASK_ID"$'\n    revision: old-task-rev' \
  "the task digest block stays with the task ID"
assert_contains "$out" "registry digest: $(digest_for store)" "the store digest is reported"
assert_contains "$out" "registry digest: $(digest_for old-task)" "the task digest is its own"
assert_contains "$out" "registry digest: $(digest_for old-bridge)" "the bridge digest is its own"
assert_eq "$(grep -c 'registry digest: registry.example' <<<"$out")" 3 \
  "each of the three inspected images reports exactly one digest"
TASK_ID="$STORE_ID"
audit 1 "a bridge left on the old image fails the audit" pebble
assert_contains "$out" "STALE" "the stale bridge is named"
BRIDGE_ID="$STORE_ID"

TAG_CHANGE=moved
audit 1 "a tag that moves during the comparison invalidates the result" pebble
assert_contains "$out" "store: UNCONFIRMED" "tag drift is explicit"
assert_contains "$out" "store image id: $STORE_ID"$'\n  revision: store-rev' "tag drift cannot replace the captured revision"
assert_not_contains "$out" "worker image audit: clean" "a moving tag never passes"
TAG_CHANGE=lost
audit 1 "a failed tag recheck invalidates the result" pebble
TAG_CHANGE=none

TASK_PRESENT=false
audit 1 "an absent task container fails the audit" pebble
assert_contains "$out" "task: UNCONFIRMED" "an absent task cannot match"
TASK_PRESENT=true
BRIDGE_PRESENT=false
audit 1 "an absent bridge container fails the audit" pebble
BRIDGE_PRESENT=true

STORE_PRESENT=false
audit 1 "a missing tenant store image fails the audit" pebble
assert_contains "$out" "store: MISSING" "the missing store image is named"
STORE_PRESENT=true

# mt-admin distributes worker images by save|load into each tenant's rootless
# store, which records no RepoDigests. An unpairable image is reported as such
# and must never fail the audit or print an invented digest.
DIGEST_MODE=none
audit 0 "an image with no recorded registry digest still audits clean" pebble
assert_contains "$out" "registry digest: none recorded" \
  "an unpairable image says so instead of staying silent"
assert_not_contains "$out" "registry digest: registry.example" \
  "no digest is invented for a save|load image"
assert_not_contains "$out" "worker image audit: 1 finding" \
  "a missing digest is provenance, not a finding"
DIGEST_MODE=present
audit 0 "a pairable image is unchanged by the digest report" pebble
assert_not_contains "$out" "registry digest: none recorded" \
  "a recorded digest is not reported as absent"

set_selection false
audit 0 "an unselected lane is skipped without a finding" pebble
assert_contains "$out" "not selected for tenant" "the skip says why"
set_selection null
audit 1 "an unconfirmable registry read is a finding" pebble
assert_contains "$out" "UNCONFIRMED" "the unconfirmable lane is named"
set_selection true
audit 1 "an unknown lane is refused" nosuchlane
assert_contains "$out" "unknown worker 'nosuchlane'" "real lane validation explains the refusal"
assert_not_contains "$out" "worker image audit:" "validation precedes the audit"

audit 0 "an unreadable override leaves the image verdict alone" pebble
assert_contains "$out" "configured override: not readable" "a missing override cannot confirm an unset model"
assert_contains "$out" "runtime model: unknown" "runtime model is independent of configuration"

# A configure-pebble edit can be pending a restart. The tenant sees the file
# even though the invoking account cannot stat the path (WI#390).
[[ ! -e "$(tenant_env_dir alice)/pebble.env" ]] || fail "fixture exposes the tenant file to the caller"
printf 'NANOGPT_API_KEY=fixture-key\nPEBBLE_MODEL=vendor/initial\nPEBBLE_MODEL="vendor/next"\n' >"$tenant_pebble_env"
audit 0 "an override edit leaves the image verdict alone" pebble
assert_contains "$out" "configured override: set: vendor/next" "only the latest configured value is reported"
assert_contains "$out" "runtime model: unknown" "the override cannot confirm the running model"
assert_not_contains "$out" "effective model" "a pending edit is never presented as effective"
assert_not_contains "$out" "fixture-key" "unrelated tenant values stay private"
printf 'PEBBLE_MODEL=vendor/next\033[31m\n' >"$tenant_pebble_env"
assert_contains "$(_worker_model_override alice pebble)" 'vendor/next%1B[31m' "the displayed model is sanitized"

printf 'NANOGPT_API_KEY=fixture-key\n' >"$tenant_pebble_env"
assert_contains "$(_worker_model_override alice pebble)" "unset" \
  "an override file without PEBBLE_MODEL reports unset"

assignment='PEBBLE_MODEL=vendor/initial'
printf '%*s\n%s\n' "$((65536 - ${#assignment} - 2))" ' ' "$assignment" >"$tenant_pebble_env"
assert_eq "$(_worker_model_override alice pebble)" "set: vendor/initial" "exactly 65536 bytes is readable"
printf '\n' >>"$tenant_pebble_env"
assert_contains "$(_worker_model_override alice pebble)" "unknown" "one extra newline invalidates a partial value"
printf '%65535s\nPEBBLE_MODEL=vendor/next\n' ' ' >"$tenant_pebble_env"
audit 0 "oversized configuration leaves the image verdict alone" pebble
assert_contains "$out" "configured override: unknown" "a model past the limit cannot be reported unset"
assert_not_contains "$out" "unset" "the prefix is never parsed as a complete file"

printf '%s\n' '{"tenants":{"alice":{"workers":{"pebble":true,"opencode":true,"opencode2":true,"kimi":true,"lunardepth":true}}}}' >"$PORTS_REGISTRY"
for init in systemd openrc; do
  audit 0 "all selected lanes pass under $init"
  assert_eq "$(grep -c 'task state: running' <<<"$out")" 5 "all five tasks inspected under $init"
  assert_eq "$(grep -c 'bridge state: running' <<<"$out")" 5 "all five bridges inspected under $init"
  assert_contains "$out" "configured override: not read (Pebble only)" "other lanes make no model claim under $init"
  assert_contains "$out" "org.opencontainers.image.kimi-source-ref): kimi-pin" "Kimi pin under $init"
  assert_contains "$out" "org.lunarwing.lunardepth.revision): lunardepth-pin" "LunarDepth pin under $init"
done

assert_eq "$(<"$fixture/unexpected")" "" "only typed, read-only requests with the expected fields and label sources"

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all worker image identity audit tests passed\n'
