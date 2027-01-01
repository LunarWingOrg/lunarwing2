#!/usr/bin/env bash
# shellcheck disable=SC1091  # the composition root is sourced at runtime
# shellcheck disable=SC2329  # the stubs below shadow sourced mt-admin helpers
# shellcheck disable=SC2034  # fixture globals are consumed by the sourced library
# shellcheck disable=SC2016  # the negative-grep helper quotes its program on purpose
# Regression tests for work item #1250: worker-range capacity and reservation
# uniqueness in the multi-tenant port registry.
#
# Before the fix, ports_allocate() searched only the primary range, so tenant
# 101 (base 11000) derived opencode2 52000/52001 — outside 51000-51999 and
# identical to tenant 1's LunarDepth pair — and lunardepth 53000/53001,
# outside 52000-52999. Both pairs are reserved even when the worker is
# disabled, so the post-allocation listener probe could not catch it.
#
# Covers:
#   - allocation: the last valid default slot, the next one, a freed slot,
#     workers disabled, idempotent resume, host-global reservations, and
#     configured range starts, complete blocks and existing duplicates.
#   - both v18 migration paths (in-library and standalone) on a sparse high
#     base, a collision, invalid pairs, and an ordinary registry. They must
#     agree, and a refusal must preserve the registry byte for byte.
#
# Sources lunarwing-mt-admin.sh (its BASH_SOURCE guard skips main() when
# sourced) and runs entirely against fixture registries in a mktemp dir.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ADMIN_SCRIPT="$SCRIPT_DIR/../lunarwing-mt-admin.sh"
STANDALONE="$SCRIPT_DIR/../migrate-ports-v18.sh"

# shellcheck source=../lunarwing-mt-admin.sh
source "$ADMIN_SCRIPT"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# No tenant, service or live registry is involved: stub the lock, the logging
# and the listener probe, and keep every operation inside $TMP.
say() { :; }
acquire_ports_lock() { PORTS_LOCK_HELD=true; }
release_ports_lock() { PORTS_LOCK_HELD=false; }
ports_warn_block_in_use() { :; }
PORTS_LOCK_HELD=true

# The production `die` exits the whole process, which would end the harness on
# the first expected refusal. Run each assertion in a subshell (so the exit is
# contained and the stubs stay in scope) and let the refusal's own status
# surface instead: a refused allocation is a non-zero status, a successful one
# prints its base port on stdout and says so on stderr.
attempt() {  # <command...>
  ( "$@" ) >"$TMP/attempt.out" 2>"$TMP/attempt.err"
}

failures=0
assert_eq() {  # <label> <actual> <expected>
  if [[ "$2" == "$3" ]]; then
    echo "  PASS: $1"
  else
    echo "  FAIL: $1"
    echo "        expected: [$3]"
    echo "        actual:   [$2]"
    failures=$((failures + 1))
  fi
}
assert_contains() {  # <label> <haystack> <needle>
  case "$2" in
    *"$3"*) echo "  PASS: $1" ;;
    *)
      echo "  FAIL: $1"
      echo "        missing: [$3]"
      echo "        in:      [$2]"
      failures=$((failures + 1))
      ;;
  esac
}
# Negative assertion: errexit ignores a command negated with "!", so a helper
# that fails by itself is required.
refute() {  # <label> <command...>
  local label="$1"
  shift
  if attempt "$@"; then
    echo "  FAIL: $label (unexpected success)"
    failures=$((failures + 1))
  else
    echo "  PASS: $label"
  fi
}

assert_refusal_unchanged() {  # <label> <command...>
  local label="$1" before
  shift
  before="$(sha256sum "$PORTS_REGISTRY")"
  refute "$label" "$@"
  assert_eq "$label: registry unchanged" "$(sha256sum "$PORTS_REGISTRY")" "$before"
  assert_eq "$label: no staged registry" \
    "$(find "$TMP" -maxdepth 1 -name "$(basename "$PORTS_REGISTRY").tmp.*" -print -quit)" ""
}

# A v19 registry with the default ranges and the given tenants (as JSON).
seed_registry() {  # <file> <tenants-json>
  jq -n --argjson tenants "${2:-{\}}" '
    { version: 19,
      range: {start: 10000, end: 19999}, block_size: 10,
      extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
      kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
      voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
      opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
      lunardepth_range: {start: 52000, end: 52999}, lunardepth_block_size: 2,
      health_metrics_port: 50000,
      tenants: $tenants }' >"$1"
}

# One tenant entry exactly as ports_allocate() writes it for primary base
# <base>: every slot at the documented offset. Used to populate the intervening
# slots of a 100-tenant host without running the allocator 99 times.
tenant_entry() {  # <name> <base>
  jq -nc --arg name "$1" --argjson base "$2" '
    ( $base + 10000 ) as $ebase | ( $base + 20000 ) as $kbase
    | ( $base + 30000 ) as $vbase | ( $base + 41000 ) as $obase
    | ( $base + 42000 ) as $lbase
    | { ($name): {
        base_port: $base,
        database_backend: "postgres",
        ports: {
          gateway: ($base + 0), http: ($base + 1), bridge: ($base + 2),
          postgres: ($base + 3), proxy: ($base + 4), weechat: ($base + 5),
          orchestrator: ($base + 6), nanocode_wss: ($base + 7),
          pebble_wss: ($base + 8), weechat_adapter: ($base + 9)
        },
        extended_base: $ebase,
        extended_ports: {
          darkirc_adapter: ($ebase + 0), darkirc_irc: ($ebase + 1),
          darkirc_rpc: ($ebase + 2), nanocode_health: ($ebase + 3),
          pebble_health: ($ebase + 4), vision_service: ($ebase + 5),
          vision_health: ($ebase + 6), opencode_wss: ($ebase + 7),
          opencode_health: ($ebase + 8), coord_admin: ($ebase + 9)
        },
        kimi_base: $kbase,
        kimi_ports: { kimi_wss: $kbase, kimi_health: ($kbase + 1) },
        voice_base: $vbase,
        voice_ports: { voice_service: $vbase, voice_health: ($vbase + 1) },
        opencode2_base: $obase,
        opencode2_ports: { opencode2_wss: $obase, opencode2_health: ($obase + 1) },
        lunardepth_base: $lbase,
        lunardepth_ports: { lunardepth_wss: $lbase, lunardepth_health: ($lbase + 1) },
        workers: { nanocode: false, pebble: false, opencode: false, kimi: false,
                   opencode2: false, lunardepth: false }
    } }'
}

# Tenants 1..<count> at the default offsets: tenant 1 through the real
# allocator, the intervening slots with the same derived offsets.
populate_slots() {  # <file> <count>
  local file="$1" count="$2" entries
  entries="$(tenant_entry t001 10000)"
  local i b
  for ((i = 2; i <= count; i++)); do
    b=$((10000 + (i - 1) * 10))
    entries="$(jq -c --argjson e "$(tenant_entry "t$(printf '%03d' "$i")" "$b")" '. + $e' <<<"$entries")"
  done
  seed_registry "$file" "$entries"
}

echo "=== allocation: last valid default slot and the next one ==="

PORTS_REGISTRY="$TMP/ports.json"
populate_slots "$PORTS_REGISTRY" 99
base="$(ports_allocate t100 false false '{}' '')"
assert_eq "slot 100 allocates base 10990" "$base" "10990"
assert_eq "slot 100 opencode2 pair is in range" \
  "$(jq -r '.tenants.t100.opencode2_ports.opencode2_wss' "$PORTS_REGISTRY")" "51990"
assert_eq "slot 100 lunardepth pair is in range" \
  "$(jq -r '.tenants.t100.lunardepth_ports.lunardepth_wss' "$PORTS_REGISTRY")" "52990"
assert_eq "all six maps keep their established slot names and offsets" \
  "$(jq -cS '.tenants.t100 | del(.user, .created_at, .enable_darkirc, .darkirc_scope_id,
      .enable_proxy, .enable_voice, .enable_weechat)' "$PORTS_REGISTRY")" \
  "$(tenant_entry t100 10990 | jq -cS .t100)"
assert_eq "no duplicate reservation after slot 100" \
  "$(ports_registry_collision_list "$PORTS_REGISTRY")" ""
assert_eq "no out-of-range assignment after slot 100" \
  "$(_ports_registry_range_violations "$PORTS_REGISTRY")" ""

# Slot 101 (base 11000) would derive 52000/52001 and 53000/53001: out of both
# worker ranges, with the OpenCode 2 pair overlapping tenant 1's LunarDepth
# pair. It must be refused before anything is published.
checksum="$(sha256sum "$PORTS_REGISTRY")"
refute "slot 101 is refused" ports_allocate t101 false false '{}' ''
refuse_out="$(cat "$TMP/attempt.err")"
assert_contains "slot 101 is refused" "$refuse_out" "no free port block for tenant 't101'"
assert_contains "refusal names the narrow ranges" "$refuse_out" "opencode2 51000-51999"
assert_contains "refusal names lunardepth" "$refuse_out" "lunardepth 52000-52999"
assert_contains "refusal says tenants are never renumbered" "$refuse_out" "never renumbered"
assert_eq "refused allocation leaves the registry byte-identical" \
  "$(sha256sum "$PORTS_REGISTRY")" "$checksum"
assert_eq "refused allocation leaves no candidate temp file" \
  "$(find "$TMP" -maxdepth 1 -name 'ports.json.tmp.*' -print -quit)" ""
assert_eq "refused tenant is not in the registry" \
  "$(jq -r '.tenants.t101 // "absent"' "$PORTS_REGISTRY")" "absent"

# Both two-port ranges need offsets 1000 and 1001 for slot 101. Moving just
# one to wider free space leaves the other as the limiting range.
PORTS_REGISTRY="$TMP/wider.json"
jq '.opencode2_range = {start:53000, end:54001}' "$TMP/ports.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "widening only OpenCode 2 still limits capacity to 100" ports_allocate t101
assert_contains "LunarDepth still limits capacity" "$(<"$TMP/attempt.err")" "lunardepth 52000-52999"
jq '.lunardepth_range = {start:55000, end:56001}' "$TMP/wider.json" >"$TMP/wider-both.json"
PORTS_REGISTRY="$TMP/wider-both.json"
assert_eq "two disjoint 1002-port ranges allow slot 101" "$(ports_allocate t101)" "11000"
assert_eq "new worker pairs fit exactly" \
  "$(jq -c '.tenants.t101 | [.opencode2_ports.opencode2_health, .lunardepth_ports.lunardepth_health]' "$PORTS_REGISTRY")" \
  "[54001,56001]"
assert_eq "widening preserves all old assignments" \
  "$(jq -cS '.tenants | del(.t101)' "$PORTS_REGISTRY")" "$(jq -cS '.tenants' "$TMP/ports.json")"

echo "=== workers disabled: the pair is still reserved ==="

PORTS_REGISTRY="$TMP/disabled.json"
populate_slots "$PORTS_REGISTRY" 99
# Every worker off, including opencode2 and lunardepth.
ports_allocate t100 false false '{"pebble":false,"opencode":false,"kimi":false,"opencode2":false,"lunardepth":false}' '' >/dev/null
assert_eq "disabled workers still reserve the pair" \
  "$(jq -r '.tenants.t100.lunardepth_ports.lunardepth_health' "$PORTS_REGISTRY")" "52991"
checksum="$(sha256sum "$PORTS_REGISTRY")"
refute "slot 101 is refused even with every worker disabled" \
  ports_allocate t101 false false '{"opencode2":false,"lunardepth":false}' ''
assert_eq "registry unchanged after the disabled-worker refusal" \
  "$(sha256sum "$PORTS_REGISTRY")" "$checksum"

echo "=== a freed valid slot is reused ==="

PORTS_REGISTRY="$TMP/freed.json"
populate_slots "$PORTS_REGISTRY" 99
# Free tenant 2 (base 10010), a slot whose derived pairs are still in range.
jq 'del(.tenants.t002)' "$PORTS_REGISTRY" >"$TMP/freed.tmp" && mv "$TMP/freed.tmp" "$PORTS_REGISTRY"
base="$(ports_allocate t100 false false '{}' '')"
assert_eq "a freed in-range slot is reused" "$base" "10010"
assert_eq "the reused slot has no duplicate reservation" \
  "$(ports_registry_collision_list "$PORTS_REGISTRY")" ""
assert_eq "the reused slot is in range" \
  "$(_ports_registry_range_violations "$PORTS_REGISTRY")" ""

echo "=== idempotent resume and already-affected registries ==="

PORTS_REGISTRY="$TMP/resume.json"
seed_registry "$PORTS_REGISTRY" "$(tenant_entry t001 10000)"
first="$(ports_allocate t001 false false '{}' '')"
checksum="$(sha256sum "$PORTS_REGISTRY")"
second="$(ports_allocate t001 false false '{}' '')"
assert_eq "resume returns the existing base" "$second" "$first"
assert_eq "resume does not rewrite the registry" "$(sha256sum "$PORTS_REGISTRY")" "$checksum"

# An existing tenant whose derived pairs are already out of range (an affected
# registry) keeps its assignment, and doctor reports the duplicates.
PORTS_REGISTRY="$TMP/affected.json"
jq -n '
  { version: 19,
    range: {start: 10000, end: 19999}, block_size: 10,
    extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
    kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
    voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
    opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
    lunardepth_range: {start: 52000, end: 52999}, lunardepth_block_size: 2,
    health_metrics_port: 50000,
    tenants: {
      t001: { base_port: 10000, ports: {gateway: 10000},
              opencode2_base: 51000, opencode2_ports: {opencode2_wss: 51000, opencode2_health: 51001},
              lunardepth_base: 52000, lunardepth_ports: {lunardepth_wss: 52000, lunardepth_health: 52001} },
      t101: { base_port: 11000, ports: {gateway: 11000},
              opencode2_base: 52000, opencode2_ports: {opencode2_wss: 52000, opencode2_health: 52001},
              lunardepth_base: 53000, lunardepth_ports: {lunardepth_wss: 53000, lunardepth_health: 53001} }
    } }' >"$PORTS_REGISTRY"
assert_eq "an already-affected registry reports its duplicates" \
  "$(ports_registry_collision_list "$PORTS_REGISTRY")" "52000, 52001"
assert_contains "an already-affected registry reports out-of-range ports" \
  "$(_ports_registry_range_violations "$PORTS_REGISTRY")" "out-of-range:53000"
assert_contains "OpenCode 2 cannot borrow a port from the LunarDepth range" \
  "$(_ports_registry_range_violations "$PORTS_REGISTRY")" "out-of-range:52000"
base="$(ports_allocate t101 false false '{}' '')"
assert_eq "an affected tenant keeps its assignment on resume" "$base" "11000"

echo "=== collisions anywhere in the candidate, including on affected hosts ==="

# The next extended block ends at the host slot. An unrelated old duplicate
# must neither hide the new conflict nor prevent using the following slot.
jq '.health_metrics_port = 20019' "$TMP/affected.json" >"$TMP/old-duplicates.json"
PORTS_REGISTRY="$TMP/old-duplicates.json"
old="$(jq -cS '.tenants' "$PORTS_REGISTRY")"
assert_eq "skip a conflicting coord_admin despite existing duplicates" \
  "$(ports_allocate fresh)" "10020"
assert_eq "the existing assignments are intact" \
  "$(jq -cS '.tenants | del(.fresh)' "$PORTS_REGISTRY")" "$old"
assert_eq "no new duplicate numbers" "$(ports_registry_collision_list "$PORTS_REGISTRY")" "52000, 52001"

jq 'del(.tenants.t101, .tenants.fresh)' "$TMP/old-duplicates.json" >"$TMP/clean.json"
PORTS_REGISTRY="$TMP/clean.json"
assert_eq "skip the same conflicting coord_admin on a clean host" \
  "$(ports_allocate fresh)" "10020"
assert_eq "clean host stays collision free" "$(ports_registry_collision_list "$PORTS_REGISTRY")" ""

jq '.tenants[].ports.weechat_adapter = 10019' "$TMP/affected.json" >"$TMP/triple.json"
PORTS_REGISTRY="$TMP/triple.json"
assert_eq "never add a third reservation of a duplicated primary port" \
  "$(ports_allocate fresh)" "10020"
assert_eq "the old duplicate still has exactly two owners" \
  "$(jq '[.tenants[].ports[] | select(. == 10019)] | length' "$PORTS_REGISTRY")" "2"

# Simulate a bad write after selection. Only the pre-rename guard can catch
# these; attempt() contains the stub in a subshell.
allocate_bad_stage() {
  local change="$1"
  _ports_stage_allocation() { jq "$change" "$TMP/triple.json"; }
  ports_allocate fresh
}
PORTS_REGISTRY="$TMP/staged.json"
jq 'del(.tenants.fresh)' "$TMP/triple.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "staged third use of an existing duplicate" \
  allocate_bad_stage '.tenants.fresh.ports.weechat_adapter = 10019'
assert_refusal_unchanged "staged port inside a different worker range" \
  allocate_bad_stage '.tenants.fresh.opencode2_ports.opencode2_health = 52099'
assert_refusal_unchanged "staged internal duplicate" \
  allocate_bad_stage '.tenants.fresh.ports.http = .tenants.fresh.ports.gateway'

echo "=== each complete block must fit its own range ==="

seed_registry "$TMP/defaults.json" '{}'
PORTS_REGISTRY="$TMP/narrow.json"
jq '.opencode2_range.end = 51009 | .lunardepth_range = {start:51010, end:52009}' \
  "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_eq "first tenant fits the short OpenCode 2 range" "$(ports_allocate first)" "10000"
assert_refusal_unchanged "second OpenCode 2 pair cannot spill into LunarDepth" ports_allocate second
assert_contains "refusal names the limiting OpenCode 2 range" "$(<"$TMP/attempt.err")" "opencode2 51000-51009"

jq '.range.end = 10004' "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "primary offsets 5-9 exceed the primary range" ports_allocate fresh
assert_contains "refusal names the short primary range" "$(<"$TMP/attempt.err")" "primary 10000-10004"
jq '.extended_range.end = 20004' "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "extended offsets 5-9 exceed the extended range" ports_allocate fresh
assert_contains "refusal names the short extended range" "$(<"$TMP/attempt.err")" "extended 20000-20004"
jq '.extended_range.end = 20009 | .extended_block_size = 11' "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "extra reserved extended slots count too" ports_allocate fresh
jq '.extended_range.start = 10009' "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_refusal_unchanged "primary and extended maps cannot share a candidate port" ports_allocate fresh
assert_contains "overlap refusal identifies a conflict" "$(<"$TMP/attempt.err")" "overlap"

jq '.range = {start:12005, end:12014}' "$TMP/defaults.json" >"$PORTS_REGISTRY"
assert_eq "scan is aligned to the configured primary start" "$(ports_allocate shifted)" "12005"
assert_eq "shifted primary slot uses the first extended block" \
  "$(jq '.tenants.shifted.extended_ports.coord_admin' "$PORTS_REGISTRY")" "20009"

echo "=== host-global reservations and configured range starts ==="

PORTS_REGISTRY="$TMP/hostglobal.json"
# health_metrics moved inside the LunarDepth range: a tenant whose derived
# pair would land on it must not be allocated.
jq -n '
  { version: 19,
    range: {start: 10000, end: 19999}, block_size: 10,
    extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
    kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
    voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
    opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
    lunardepth_range: {start: 52000, end: 52999}, lunardepth_block_size: 2,
    health_metrics_port: 52001,
    tenants: {} }' >"$PORTS_REGISTRY"
base="$(ports_allocate t001 false false '{}' '')"
assert_eq "a base colliding with the host-global slot is skipped" "$base" "10010"
assert_eq "the host-global slot is not duplicated" \
  "$(ports_registry_collision_list "$PORTS_REGISTRY")" ""

PORTS_REGISTRY="$TMP/rangestart.json"
# Ranges moved up: the allocator must follow the configured starts, not the
# defaults, and stay inside them.
jq -n '
  { version: 19,
    range: {start: 10000, end: 19999}, block_size: 10,
    extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
    kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
    voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
    opencode2_range: {start: 54000, end: 54999}, opencode2_block_size: 2,
    lunardepth_range: {start: 55000, end: 55999}, lunardepth_block_size: 2,
    health_metrics_port: 50000,
    tenants: {} }' >"$PORTS_REGISTRY"
base="$(ports_allocate t001 false false '{}' '')"
assert_eq "configured range starts are honoured" \
  "$(jq -r '.tenants.t001.lunardepth_ports.lunardepth_wss' "$PORTS_REGISTRY")" "55000"
assert_eq "configured opencode2 start is honoured" \
  "$(jq -r '.tenants.t001.opencode2_ports.opencode2_wss' "$PORTS_REGISTRY")" "54000"
assert_eq "honoured starts stay in range" \
  "$(_ports_registry_range_violations "$PORTS_REGISTRY")" ""

echo "=== v18 migration parity: sparse high base, collision, ordinary ==="

# The library reports through say(); the allocation sections above silenced it.
# Restore it so the in-library refusal and success messages can be asserted.
say() { printf '%s\n' "$*" >&2; }

# A v17 registry whose only tenant sits at base 11000 (slot 101): the derived
# LunarDepth pair 53000/53001 leaves the default 52000-52999 range.
sparse_v17() {  # <file>
  jq -n '
    { version: 17,
      range: {start: 10000, end: 19999}, block_size: 10,
      extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
      kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
      voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
      opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
      health_metrics_port: 50000,
      tenants: {
        t101: { base_port: 11000, ports: {gateway: 11000},
                opencode2_base: 52000, opencode2_ports: {opencode2_wss: 52000, opencode2_health: 52001},
                workers: {opencode2: true} }
      } }' >"$1"
}

# 1. sparse high base: both paths must refuse and preserve the file.
sparse_v17 "$TMP/sparse-lib.json"
checksum="$(sha256sum "$TMP/sparse-lib.json")"
PORTS_REGISTRY="$TMP/sparse-lib.json"
refute "library refuses the sparse high base" ports_migrate_v18
lib_out="$(cat "$TMP/attempt.err")"
assert_contains "library refusal explains the registry is unchanged" "$lib_out" "the registry is unchanged"
assert_eq "library refusal preserves the sparse registry" \
  "$(sha256sum "$TMP/sparse-lib.json")" "$checksum"
assert_eq "library refusal leaves no temp candidate" \
  "$(find "$TMP" -maxdepth 1 -name 'sparse-lib.json.tmp.*' -print -quit)" ""

sparse_v17 "$TMP/sparse-standalone.json"
checksum="$(sha256sum "$TMP/sparse-standalone.json")"
refute "standalone refuses the sparse high base" \
  env PORTS_REGISTRY="$TMP/sparse-standalone.json" bash "$STANDALONE"
standalone_out="$(cat "$TMP/attempt.err")"
assert_contains "standalone refusal names the out-of-range result" "$standalone_out" "would fall outside the configured range"
assert_contains "standalone refusal says the registry is unchanged" "$standalone_out" "registry unchanged"
assert_eq "standalone refusal preserves the sparse registry" \
  "$(sha256sum "$TMP/sparse-standalone.json")" "$checksum"
assert_eq "standalone refusal leaves no temp candidate" \
  "$(find "$TMP" -maxdepth 1 -name 'sparse-standalone.json.tmp.*' -print -quit)" ""
assert_eq "both paths refuse the same registry" \
  "$(jq -r '.version' "$TMP/sparse-standalone.json")" "17"

# 2. ordinary registry: both paths migrate and agree on the ports.
ordinary_v17() {  # <file>
  jq -n '
    { version: 17,
      range: {start: 10000, end: 19999}, block_size: 10,
      extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
      kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
      voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
      opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
      health_metrics_port: 50000,
      tenants: {
        t001: { base_port: 10000, ports: {gateway: 10000},
                opencode2_base: 51000, opencode2_ports: {opencode2_wss: 51000, opencode2_health: 51001},
                workers: {opencode2: false} }
      } }' >"$1"
}
ordinary_v17 "$TMP/ordinary-lib.json"
PORTS_REGISTRY="$TMP/ordinary-lib.json"
ports_migrate_v18 >/dev/null
ordinary_v17 "$TMP/ordinary-standalone.json"
PORTS_REGISTRY="$TMP/ordinary-standalone.json" bash "$STANDALONE" >"$TMP/ordinary.out"
assert_eq "library migrates the ordinary registry" \
  "$(jq -r '.version' "$TMP/ordinary-lib.json")" "18"
assert_eq "standalone migrates the ordinary registry" \
  "$(jq -r '.version' "$TMP/ordinary-standalone.json")" "18"
assert_eq "both paths write the same LunarDepth pair" \
  "$(jq -c '.tenants.t001.lunardepth_ports' "$TMP/ordinary-lib.json")" \
  "$(jq -c '.tenants.t001.lunardepth_ports' "$TMP/ordinary-standalone.json")"
assert_eq "the ordinary result has no duplicates" \
  "$(ports_registry_collision_list "$TMP/ordinary-lib.json")" ""

# 3. collision: the derived pair equals another tenant's existing port.
collision_v17() {  # <file>
  jq -n '
    { version: 17,
      range: {start: 10000, end: 19999}, block_size: 10,
      extended_range: {start: 20000, end: 29999}, extended_block_size: 10,
      kimi_range: {start: 30000, end: 39999}, kimi_block_size: 2,
      voice_range: {start: 40000, end: 49999}, voice_block_size: 2,
      opencode2_range: {start: 51000, end: 51999}, opencode2_block_size: 2,
      health_metrics_port: 50000,
      tenants: {
        t001: { base_port: 10000, ports: {gateway: 10000},
                opencode2_base: 51000, opencode2_ports: {opencode2_wss: 51000, opencode2_health: 51001},
                workers: {opencode2: false} },
        t002: { base_port: 10010, ports: {gateway: 10010},
                kimi_base: 52000, kimi_ports: {kimi_wss: 52000, kimi_health: 52001},
                workers: {kimi: true} }
      } }' >"$1"
}
collision_v17 "$TMP/collision-lib.json"
checksum="$(sha256sum "$TMP/collision-lib.json")"
PORTS_REGISTRY="$TMP/collision-lib.json"
refute "library refuses the colliding migration" ports_migrate_v18
assert_eq "library collision refusal preserves the registry" \
  "$(sha256sum "$TMP/collision-lib.json")" "$checksum"
collision_v17 "$TMP/collision-standalone.json"
checksum="$(sha256sum "$TMP/collision-standalone.json")"
refute "standalone refuses the colliding migration" \
  env PORTS_REGISTRY="$TMP/collision-standalone.json" bash "$STANDALONE"
standalone_out="$(cat "$TMP/attempt.err")"
assert_contains "standalone refusal names the collision" "$standalone_out" "colliding port(s)"
assert_eq "standalone collision refusal preserves the registry" \
  "$(sha256sum "$TMP/collision-standalone.json")" "$checksum"

# 4. A preconfigured lunardepth_range wins over the environment seed. A host
#    slot inside only the seed range must not block either path.
ordinary_v17 "$TMP/preconfigured.json"
jq '.lunardepth_range = {start: 54000, end: 54999} | .health_metrics_port = 52000' "$TMP/preconfigured.json" >"$TMP/pre.tmp" \
  && mv "$TMP/pre.tmp" "$TMP/preconfigured.json"
cp "$TMP/preconfigured.json" "$TMP/lib-preconfigured.json"
out="$(PORTS_REGISTRY="$TMP/preconfigured.json" bash "$STANDALONE" 2>&1)"
assert_eq "a preconfigured range wins over the environment seed" \
  "$(jq -r '.tenants.t001.lunardepth_ports.lunardepth_wss' "$TMP/preconfigured.json")" "54000"
assert_contains "the success message reports the selected range" "$out" "54000-54999"
refute "the success message no longer prints the default range" \
  bash -c 'printf "%s" "$1" | grep -q "52000-52999"' _ "$out"

# 5. the in-library success message reports the effective range too.
PORTS_REGISTRY="$TMP/lib-preconfigured.json"
lib_msg="$(ports_migrate_v18 2>&1)"
[[ "$lib_msg" == *"54000-54999"* ]] || echo "        library message: $lib_msg"
assert_contains "the library success message reports the selected range" "$lib_msg" "54000-54999"

echo "=== v18 migration parity: usable integer pairs and effective bounds ==="

ordinary_v17 "$TMP/v17.json"
refuse_both_v18() {  # <label> <fixture filter>
  local PORTS_REGISTRY="$TMP/invalid-lib.json"
  jq "$2" "$TMP/v17.json" >"$PORTS_REGISTRY"
  cp "$PORTS_REGISTRY" "$TMP/invalid-standalone.json"
  assert_refusal_unchanged "library refuses $1" ports_migrate_v18
  PORTS_REGISTRY="$TMP/invalid-standalone.json"
  assert_refusal_unchanged "standalone refuses $1" env PORTS_REGISTRY="$PORTS_REGISTRY" bash "$STANDALONE"
}
refuse_both_v18 "host slot in the stored range" \
  '.lunardepth_range = {start:54000, end:54999} | .health_metrics_port = 54000'
refuse_both_v18 "quoted host slot at the new WSS port" '.health_metrics_port = "52000"'
refuse_both_v18 "quoted host slot elsewhere in the stored range" \
  '.lunardepth_range = {start:54000, end:54999} | .health_metrics_port = "54999"'
refuse_both_v18 "quoted OpenCode 2 reservation at the new WSS port" \
  '.tenants.t001.opencode2_ports.opencode2_wss = "52000"'
refuse_both_v18 "port 65536" '.lunardepth_range = {start:65535, end:66534}'
refuse_both_v18 "port 1023" '.lunardepth_range = {start:1023, end:2022}'
refuse_both_v18 "string port" \
  '.tenants.t001.lunardepth_ports = {lunardepth_wss:"53000", lunardepth_health:52001}'
refuse_both_v18 "quoted LunarDepth port even within bounds" \
  '.tenants.t001.lunardepth_ports = {lunardepth_wss:"52000", lunardepth_health:52001}'
refuse_both_v18 "fractional port" \
  '.tenants.t001.lunardepth_ports = {lunardepth_wss:52000, lunardepth_health:52001.5}'
refuse_both_v18 "incomplete pair" '.tenants.t001.lunardepth_ports = {lunardepth_wss:52000}'
refuse_both_v18 "invalid prefilled pair on a legacy entry" \
  '.tenants.legacy = {lunardepth_ports:{lunardepth_wss:52010, lunardepth_health:null}}'

PORTS_REGISTRY="$TMP/quoted-lib.json"
jq '.health_metrics_port = "50000" | .tenants.t001.opencode2_ports.opencode2_wss = "51000"' \
  "$TMP/v17.json" >"$PORTS_REGISTRY"
cp "$PORTS_REGISTRY" "$TMP/quoted-standalone.json"
ports_migrate_v18 >/dev/null
PORTS_REGISTRY="$TMP/quoted-standalone.json" bash "$STANDALONE" >/dev/null
for registry in "$PORTS_REGISTRY" "$TMP/quoted-standalone.json"; do
  assert_eq "migration preserves nonconflicting legacy strings in ${registry##*/}" \
    "$(jq -c '[.version, .health_metrics_port, .tenants.t001.opencode2_ports.opencode2_wss]' "$registry")" \
    '[18,"50000","51000"]'
done

PORTS_REGISTRY="$TMP/env-start.json"
cp "$TMP/v17.json" "$PORTS_REGISTRY"
assert_refusal_unchanged "standalone refuses unusable environment seed" \
  env PORTS_REGISTRY="$PORTS_REGISTRY" LUNARDEPTH_RANGE_START=65535 bash "$STANDALONE"

jq '.lunardepth_range = {start:65534, end:65535}
    | .tenants.legacy = {extended_ports:{darkirc_adapter:20010}}' "$TMP/v17.json" >"$PORTS_REGISTRY"
cp "$PORTS_REGISTRY" "$TMP/boundary.json"
ports_migrate_v18 >/dev/null
PORTS_REGISTRY="$TMP/boundary.json" bash "$STANDALONE" >/dev/null
assert_eq "last usable port is accepted" \
  "$(jq '.tenants.t001.lunardepth_ports.lunardepth_health' "$PORTS_REGISTRY")" "65535"
assert_eq "legacy entry without a primary base receives no new reservation" \
  "$(jq '.tenants.legacy | has("lunardepth_ports")' "$PORTS_REGISTRY")" "false"
assert_eq "both paths agree at the upper bound" \
  "$(jq -cS . "$PORTS_REGISTRY")" "$(jq -cS . "$TMP/boundary.json")"

echo ""
if [[ "$failures" -eq 0 ]]; then
  echo "ALL TESTS PASSED"
  exit 0
else
  echo "$failures TEST(S) FAILED"
  exit 1
fi
