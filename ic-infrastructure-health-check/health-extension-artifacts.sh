#!/usr/bin/env bash
# Health Check: installed WASM extension artifacts (WI#1085)
#
# An installed WASM tool/channel carries its own build identity. An artifact
# left behind by an older daemon release keeps reporting that old version
# forever, which reads like a second daemon version (the motivating case: a
# `shell` artifact built by 2.2.2 inside a 2.2.3+ daemon). This check compares
# each tenant's installed-artifact provenance record against its checkout
# (release and source commit), each artifact's bytes (sha256), its capabilities
# version and the registry baseline shipped by that checkout. The capabilities
# version is compared with the registry baseline even when a record exists: the
# record's own version field was copied from that same capabilities file at
# install time, so trusting it instead would make the comparison circular. An
# artifact recorded as `rebuilt: false` (kept by an install that skipped its
# build) is reported as unproven rather than current.
#
# Read-only and init-agnostic: no service is started, stopped or probed. The
# remedy is `lunarwing-mt-admin.sh refresh-extensions <tenant>`, which rebuilds
# the extensions from the tenant checkout and reinstalls them even when their
# source has not changed. To run that periodically between daemon releases,
# enable refresh-extension-artifacts.sh from the maintenance tick (see
# docs/guides/EXTENSION-ARTIFACT-REFRESH.md).
#
# Status semantics:
#   - lagging or drifted artifact -> degraded (every issue carries the action)
#   - no provenance record        -> healthy, reported as record=false: a
#                                    tenant installed before WI#1085 is not a
#                                    failure, but an installed capability
#                                    version older than the checkout baseline
#                                    still degrades (the pre-record check), and
#                                    so does an installed artifact whose
#                                    capabilities sidecar is gone, since nothing
#                                    would be left to identify it (WI#1117)
#   - tenant state dir missing    -> healthy, reported as present=false
#
# Output: JSON to stdout; exit 0=healthy, 1=degraded, 2=critical.
#
# Env vars:
#   HEALTH_EXTENSION_ARTIFACTS_ENABLED   (default: auto) — false disables
#   HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT — test seam: one state dir for every
#                                           registry tenant
#   HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT  — test seam: one checkout for every
#                                           registry tenant
#   SELF_HEAL_TENANTS_FILE / LUNARWING_TENANTS_FILE — ports registry path
#   LUNARWING_BASE_DIR / IRONCLAW_BASE_DIR — single-node base dir
set -uo pipefail

TIMESTAMP="$(date -u +"%Y-%m-%dT%H:%M:%SZ")"
ENABLED="${HEALTH_EXTENSION_ARTIFACTS_ENABLED:-auto}"
STATE_ROOT="${HEALTH_EXTENSION_ARTIFACTS_STATE_ROOT:-}"
REPO_ROOT="${HEALTH_EXTENSION_ARTIFACTS_REPO_ROOT:-}"
ACTION="lunarwing-mt-admin.sh refresh-extensions"

if [[ "$ENABLED" != true && "$ENABLED" != auto ]]; then
  printf '{"component":"extension_artifacts","status":"healthy","timestamp":"%s","metrics":{"enabled":false,"reason":"disabled_by_config"},"issues":[]}\n' "$TIMESTAMP"
  exit 0
fi

resolve_registry() {
  local candidate base
  for candidate in \
    "${SELF_HEAL_TENANTS_FILE:-}" \
    "${LUNARWING_TENANTS_FILE:-}" \
    "${HEALTH_EXTENSION_ARTIFACTS_TENANTS_FILE:-/etc/lunarwing/ports.json}"; do
    [[ -n "$candidate" && -f "$candidate" ]] || continue
    printf '%s\n' "$candidate"
    return 0
  done
  base="${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-}}"
  if [[ -n "$base" && -f "$base/tenants/ports.json" ]]; then
    printf '%s\n' "$base/tenants/ports.json"
    return 0
  fi
  return 1
}

# Published version ordering only: an unparseable version cannot be proven
# older (same rule as the daemon's WI#1077 stale-build check).
version_is_older() {  # <installed> <baseline>
  local installed="$1" baseline="$2"
  [[ -n "$installed" && -n "$baseline" && "$installed" != "$baseline" ]] || return 1
  [[ "$installed" =~ ^[0-9]+(\.[0-9]+)*$ && "$baseline" =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 1
  [[ "$(printf '%s\n%s\n' "$installed" "$baseline" | sort -V | head -n1)" == "$installed" ]]
}

# Whether a version value names no version at all: the empty string
# `artifact_caps_version` prints for a sidecar that declares none (`{}`,
# `{"version":null}`) or the `unknown` sentinel the record fields carry. This is
# the same predicate as `extension_version_is_absent` in
# scripts/mt-admin-lib/18-extension-artifacts.sh: `verify-extensions` and this
# component must agree on identical on-disk state (WI#1114).
version_is_absent() {  # <version>
  [[ -z "$1" || "$1" == "unknown" ]]
}

artifact_sha256() { sha256sum -- "$1" 2>/dev/null | awk '{print $1}'; }

# Whether a record's `file` field names one artifact inside its own artifact
# directory. The record is tenant-writable and this probe runs as root, so a
# value carrying a path component must be rejected before anything resolves it
# (WI#1100).
artifact_file_is_safe() {  # <file>
  [[ -n "$1" && "$1" != */* && "$1" =~ ^[A-Za-z0-9._-]+\.wasm$ ]]
}

artifact_dir_for() {  # <state_dir> <kind>
  if [[ "$2" == channels ]]; then
    printf '%s/channels' "$1"
  else
    printf '%s/tools' "$1"
  fi
}

# Whether a record's `registry_kind` names one of the checkout's two registry
# directories. The record is tenant-writable and this probe runs as root, so a
# value that is not a real kind must be rejected before it reaches a path: it
# selects the artifact directory and the directory component of every registry
# lookup below (WI#1115).
artifact_kind_is_safe() {  # <registry_kind>
  [[ "$1" == tools || "$1" == channels ]]
}

# Whether a record's `registry_name` names one manifest inside a registry
# directory. `artifact_file_is_safe` contains the record's `file` field
# (WI#1100); this contains its sibling `registry_name`, which reaches root's jq
# as a path component and would otherwise let the tenant point the baseline
# lookup outside the checkout (WI#1115).
artifact_registry_name_is_safe() {  # <registry_name>
  [[ -n "$1" && "$1" != */* && "$1" != *..* && "$1" =~ ^[A-Za-z0-9._+-]+$ ]]
}

# Capabilities sidecar the checkout's registry manifest declares for one
# extension. Trusted checkout policy, unlike the tenant-writable record.
registry_capabilities() {  # <repo> <kind> <registry_name>
  local manifest="$1/registry/$2/$3.json"
  [[ -f "$manifest" ]] || return 0
  jq -r '.source.capabilities // empty' "$manifest" 2>/dev/null || true
}

# Whether the checkout's registry says this installed artifact ships a
# capabilities sidecar. Resolved from the artifact actually on disk and the
# trusted checkout, never from the record's own registry identity, which the
# tenant can set to "unknown" to waive the requirement (WI#1100).
artifact_caps_required() {  # <repo> <kind> <file>
  local repo="$1" kind="$2" file="$3"
  [[ "$kind" == channels ]] || kind=tools
  local registry_name
  registry_name="$(registry_name_for_stem "$repo" "$kind" "${file%.wasm}")"
  [[ -f "$repo/registry/$kind/$registry_name.json" ]] || return 1
  [[ -n "$(registry_capabilities "$repo" "$kind" "$registry_name")" ]]
}

# Open one tenant-owned file and bind the containment check and the read to the
# same object (WI#1100): the directory must resolve directly under the tenant
# state directory and the descriptor must resolve inside it. Callers read
# through /proc/self/fd/<fd>, so a swap after the check cannot redirect the
# read. The open is read-only and never creates a file, so absence stays
# absence. Returns 0 and sets <fdvar>; 1 when absent/unopenable; 2 when present
# but not a contained regular file (never read).
artifact_open_contained() {  # <state_dir> <kind> <name> <fdvar>
  local state_dir="$1" kind="$2" name="$3" fdvar="$4"
  local dir state_canon dir_canon new_fd resolved open_rc
  dir="$(artifact_dir_for "$state_dir" "$kind")"
  state_canon="$(realpath -e -- "$state_dir" 2>/dev/null)" || return 2
  dir_canon="$(realpath -e -- "$dir" 2>/dev/null)" || return 1
  [[ "$dir_canon" == "$state_canon/$kind" ]] || return 2
  [[ "$name" != */* ]] || return 2
  [[ -e "$dir/$name" || -L "$dir/$name" ]] || return 1
  # `-f` is only a cheap pre-filter here: the path is tenant-writable, so the
  # type it reports is not the type the open would see. The open itself is
  # non-blocking and re-validates the descriptor (WI#1116); a tenant flipping
  # the path to a FIFO between this test and the open is refused as drift
  # instead of parking root on a writer that never comes.
  [[ -f "$dir/$name" ]] || return 2
  new_fd=""
  open_rc=0
  artifact_open_nonblocking "$dir/$name" || open_rc=$?
  new_fd="$ARTIFACT_OPENED_FD"
  if [[ "$open_rc" -ne 0 ]]; then
    # The path vanished or was swapped while the open ran: it is present but
    # not a contained regular file, never "missing" by way of a lost race.
    if [[ "$open_rc" -eq 1 && ( -e "$dir/$name" || -L "$dir/$name" ) ]]; then
      return 2
    fi
    return "$open_rc"
  fi
  resolved="$(readlink -- "/proc/self/fd/$new_fd" 2>/dev/null || true)"
  if [[ -z "$resolved" || "$resolved" != "$dir_canon/"* || ! -f "/proc/self/fd/$new_fd" ]]; then
    eval "exec ${new_fd}<&-"
    return 2
  fi
  eval "$fdvar=$new_fd"
}

artifact_release_fd() {  # <fd>
  [[ -n "${1:-}" ]] || return 0
  eval "exec ${1}<&-" 2>/dev/null || true
}

# Open one path read-only without ever blocking on a FIFO (WI#1116).
#
# `exec {fd}<"$path"` is a blocking open: a FIFO planted at a tenant-writable
# path parks root on a writer that never comes, and this component has no
# timeout of its own — the orchestrator's outer timeout turns the whole
# component into `unknown` instead of a degraded-with-a-cause report. The
# previous guard tested `-f` and *then* opened, so a tenant flipping the path
# between the two steps won the window. Bash has no O_NONBLOCK flag for a
# redirection, so a tiny helper performs the open itself with
# O_NONBLOCK|O_NOFOLLOW, fstat()s the descriptor and only reports success for a
# regular file. It then parks with the descriptor held so the caller can
# re-open it through /proc/<pid>/fd, which is the same object the open
# returned: a swap after the open cannot redirect the read.
#
# Returns 0 and sets ARTIFACT_OPENED_FD to the descriptor number; 1 when the
# path is absent or unopenable; 2 when it is present but is not a regular file
# (or python3 is unavailable). The descriptor number travels in a fixed global
# rather than a caller-named variable: an eval into a caller-supplied name
# silently writes this function's own local when the two names collide, leaving
# the caller with an empty descriptor.
artifact_open_nonblocking() {  # <path>
  local path="$1"
  local ready_fd="" status="" holder_pid="" holder_fd="" new_fd=""
  ARTIFACT_OPENED_FD=""
  if ! command -v python3 >/dev/null 2>&1; then
    printf 'extension artifacts: python3 is required to open %s safely (WI#1116)\n' "$path" >&2
    return 2
  fi
  if ! exec {ready_fd}< <(python3 -I -c '
import os, stat, sys, time
try:
    fd = os.open(sys.argv[1], os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
except OSError:
    sys.stdout.write("fail\n")
    sys.stdout.flush()
    sys.exit(0)
try:
    mode = os.fstat(fd).st_mode
except OSError:
    os.close(fd)
    sys.stdout.write("fail\n")
    sys.stdout.flush()
    sys.exit(0)
if not stat.S_ISREG(mode):
    os.close(fd)
    sys.stdout.write("notreg\n")
    sys.stdout.flush()
    sys.exit(0)
sys.stdout.write("ok %d %d\n" % (os.getpid(), fd))
sys.stdout.flush()
time.sleep(30)
' "$path" </dev/null); then
    return 1
  fi
  # The helper answers before it parks; a bounded read keeps a wedged helper
  # from becoming the hang this change exists to remove.
  if ! IFS=' ' read -r -t 5 -u "$ready_fd" status holder_pid holder_fd; then
    [[ -z "$holder_pid" ]] || kill "$holder_pid" 2>/dev/null || true
    exec {ready_fd}<&- 2>/dev/null || true
    return 2
  fi
  exec {ready_fd}<&- 2>/dev/null || true
  case "$status" in
    ok) ;;
    notreg) return 2 ;;
    *)
      [[ -e "$path" || -L "$path" ]] && return 2
      return 1
      ;;
  esac
  if ! exec {new_fd}<"/proc/$holder_pid/fd/$holder_fd" 2>/dev/null; then
    kill "$holder_pid" 2>/dev/null || true
    return 1
  fi
  kill "$holder_pid" 2>/dev/null || true
  ARTIFACT_OPENED_FD="$new_fd"
}

# Open the install record itself for a privileged read (WI#1125).
#
# The record path is tenant-writable, so the type `-f` reports is not the type
# the open sees — the same window WI#1116 closed for the `.wasm` and sidecar
# paths, which the record never went through. A tenant flipping the record
# regular<->FIFO parked root here, and this component has no timeout of its own:
# the orchestrator's outer timeout turned the whole component into `unknown`
# with no cause. `-f` also followed symlinks, so a record symlinked out of tree
# was accepted as provenance.
#
# Returns 0 and sets RECORD_OPENED_FD; 1 when the record is absent or
# unopenable; 2 when it is present but not a contained regular file. Callers
# read through /proc/self/fd/<fd>, so a swap after the open cannot redirect the
# read.
record_open() {  # <state_dir>
  # The caller's descriptor variable must not be named `new_fd`:
  # artifact_open_contained declares that name itself, so an eval into it would
  # silently write that function's own local and leave this one empty.
  local state_dir="$1" opened_fd="" open_rc=0
  RECORD_OPENED_FD=""
  artifact_open_contained "$state_dir" tools "extension-artifacts.json" opened_fd \
    || open_rc=$?
  [[ "$open_rc" -eq 0 ]] || return "$open_rc"
  RECORD_OPENED_FD="$opened_fd"
}

record_close() {  # [fd]
  artifact_release_fd "${1:-$RECORD_OPENED_FD}"
  RECORD_OPENED_FD=""
}

# Version declared by one artifact's capabilities sidecar, read through a
# contained descriptor. Prints the version (empty when the sidecar declares
# none); returns 0 when read, 1 when the sidecar is absent, 2 when it is
# present but unusable (outside the artifact directory, or not a JSON object).
artifact_caps_version() {  # <state_dir> <kind> <caps_name>
  local state_dir="$1" kind="$2" caps_name="$3"
  local caps_fd="" open_rc=0 version=""
  artifact_open_contained "$state_dir" "$kind" "$caps_name" caps_fd
  open_rc=$?
  if [[ "$open_rc" -ne 0 ]]; then
    return "$open_rc"
  fi
  if ! jq -e 'type == "object"' "/proc/self/fd/$caps_fd" >/dev/null 2>&1; then
    artifact_release_fd "$caps_fd"
    return 2
  fi
  version="$(jq -r '.version // empty' "/proc/self/fd/$caps_fd" 2>/dev/null || true)"
  artifact_release_fd "$caps_fd"
  printf '%s' "$version"
}

# Decode one base64 field from the record query: fields are carried one per
# line so no tenant-controlled byte can forge a column or row boundary.
record_field() {  # <base64>
  [[ -n "${1:-}" ]] || return 0
  printf '%s' "$1" | base64 -d 2>/dev/null || true
}

checkout_release() {  # <repo>
  sed -n 's/^version = "\(.*\)"$/\1/p' "$1/Cargo.toml" 2>/dev/null | head -n1
}

checkout_commit() {  # <repo>
  # The health tick runs as root over tenant-owned checkouts, so a scoped
  # safe.directory entry is needed for the read (read-only, one path).
  git -c safe.directory="$1" -C "$1" rev-parse HEAD 2>/dev/null || true
}

registry_baseline() {  # <repo> <tools|channels> <registry_name>
  local manifest="$1/registry/$2/$3.json"
  [[ -f "$manifest" ]] || return 0
  jq -r '.version // empty' "$manifest" 2>/dev/null || true
}

# Registry name for one installed artifact stem. Tenant tooling installs every
# tool as `<name>-tool`, but some registry entries are pinned under the
# suffixed name itself (`cavepony-tool.json`). Try the exact stem first and
# strip `-tool` only on a miss, mirroring the daemon's
# `registry_entry_for_installed_stem` (src/extensions/manager.rs) and
# scripts/mt-admin-lib/18-extension-artifacts.sh (WI#1106).
registry_name_for_stem() {  # <repo> <tools|channels> <stem>
  local repo="$1" kind="$2" stem="$3"
  if [[ -f "$repo/registry/$kind/$stem.json" ]]; then
    printf '%s' "$stem"
    return 0
  fi
  if [[ "$kind" == tools && "$stem" == *-tool && "$stem" != "-tool" ]]; then
    printf '%s' "${stem%-tool}"
    return 0
  fi
  printf '%s' "$stem"
}

instances='[]'
issues='[]'
overall="healthy"
exit_code=0

# Record-independent baseline scan: compare every installed capabilities
# version with the registry baseline shipped by the checkout. Used when the
# record proves nothing (absent or corrupt), so a lagging artifact is still
# named rather than left behind the record diagnostic. The sidecars are
# tenant-owned, so each is read through the contained descriptor rule
# (WI#1100). Appends issues to <issues_var> and leaves its counts in
# scan_lag / scan_drift / scan_checked for the caller to fold in. Must be
# called in the current shell (not a subshell) or the appends are lost.
#
# The sidecar loop alone cannot see an artifact whose sidecar is gone: the
# sidecars are tenant-owned, so deleting one makes the artifact contribute
# nothing at all to this scan, and a tenant with no record then reads healthy
# with checked 0 while an installed artifact has no verifiable identity. The
# installed `*.wasm` files are therefore swept too, and an artifact with no
# sidecar is reported as unidentifiable rather than silently omitted
# (WI#1117).
#
# A sidecar that resolves no registry manifest is the same shape one branch
# over: there is no baseline to compare with, so the artifact is reported as
# drift rather than counted as checked (WI#1130).
scan_baseline_lag() {  # <state_dir> <repo> <tenant> <issues_var>
  local state_dir="$1" repo="$2" tenant="$3" issues_var="$4"
  local kind caps wasm name registry_name installed_version baseline caps_rc
  local -a found=()
  scan_lag=0 scan_drift=0 scan_checked=0
  for kind in tools channels; do
    for caps in "$state_dir/$kind"/*.capabilities.json; do
      [[ -e "$caps" || -L "$caps" ]] || continue
      name="$(basename -- "$caps" .capabilities.json)"
      installed_version="$(artifact_caps_version "$state_dir" "$kind" \
        "${name}.capabilities.json")"
      caps_rc=$?
      if [[ "$caps_rc" -eq 2 ]]; then
        found+=("$name: capabilities file ${name}.capabilities.json is not a contained JSON object (action: $ACTION $tenant)")
        scan_drift=$((scan_drift + 1))
        continue
      elif [[ "$caps_rc" -ne 0 ]]; then
        continue
      fi
      registry_name="$(registry_name_for_stem "$repo" "$kind" "$name")"
      # An installed artifact the checkout cannot resolve has no baseline to
      # compare against, so the lag leg cannot run and the artifact must not
      # read as current: the record branch already treats this identical state
      # as drift, and the two must not disagree (WI#1130). Nothing is compared
      # here, so this artifact is not counted as checked either.
      if [[ ! -f "$repo/registry/$kind/$registry_name.json" ]]; then
        found+=("$name: no registry entry under $kind resolves installed artifact ${name}.wasm; its baseline cannot be compared (action: $ACTION $tenant)")
        scan_drift=$((scan_drift + 1))
        continue
      fi
      scan_checked=$((scan_checked + 1))
      baseline="$(registry_baseline "$repo" "$kind" "$registry_name")"
      if [[ -n "$installed_version" && -n "$baseline" ]] \
        && version_is_older "$installed_version" "$baseline"; then
        found+=("$name: installed build $installed_version lags registry baseline $baseline (action: $ACTION $tenant)")
        scan_lag=$((scan_lag + 1))
      fi
    done
    # An installed artifact whose sidecar is gone declares no identity, so
    # nothing above mentions it and the tenant would read healthy with
    # checked 0. Sweep the installed artifacts and report every one that
    # cannot be identified (WI#1117). A sidecar that is present but
    # uncontained was already reported by the loop above.
    for wasm in "$state_dir/$kind"/*.wasm; do
      [[ -e "$wasm" || -L "$wasm" ]] || continue
      name="$(basename -- "$wasm" .wasm)"
      artifact_caps_version "$state_dir" "$kind" \
        "${name}.capabilities.json" >/dev/null
      caps_rc=$?
      if [[ "$caps_rc" -eq 1 ]]; then
        found+=("$name: installed artifact has no capabilities sidecar; its build identity cannot be verified (action: $ACTION $tenant)")
        scan_checked=$((scan_checked + 1))
        scan_drift=$((scan_drift + 1))
      fi
    done
  done
  if ((${#found[@]} > 0)); then
    local -n issues_ref="$issues_var"
    issues_ref+=("${found[@]}")
  fi
  return 0
}

# Emit the instance, fold its issues into the top level, and raise the overall
# status when anything is stale.
emit_instance() {  # <tenant> <status> <exit> <inst-json>
  local tenant="$1" status="$2" inst_exit="$3" inst="$4"
  instances="$(jq -c --argjson item "$inst" '. + [$item]' <<<"$instances")"
  local inst_issues
  inst_issues="$(jq -c '.issues // []' <<<"$inst")"
  issues="$(jq -c --arg tenant "$tenant" --argjson more "$inst_issues" \
    '. + ($more | map("\($tenant): \(.)"))' <<<"$issues")"
  if [[ "$inst_exit" -gt "$exit_code" ]]; then
    exit_code="$inst_exit"
    overall="$([[ "$inst_exit" -eq 2 ]] && echo critical || echo degraded)"
  fi
}

probe_one() {  # <tenant> <state_dir> <repo>
  local tenant="$1" state_dir="$2" repo="$3"
  local present=true record_present=false
  local checked=0 lagging=0 drift=0
  local scan_lag=0 scan_drift=0 scan_checked=0
  local -a inst_issues=()

  if [[ ! -d "$state_dir" ]]; then
    present=false
  fi

  local release="" commit=""
  if [[ -d "$repo" ]]; then
    release="$(checkout_release "$repo")"
    commit="$(checkout_commit "$repo")"
  fi

  local record="$state_dir/tools/extension-artifacts.json"
  local record_fd="" record_rc=0
  # `-f` is only a cheap pre-filter: the record path is tenant-writable, so the
  # type it reports is not the type the open sees (WI#1125). The record itself
  # is opened through the same contained-descriptor rule the artifacts use, and
  # every read below goes through that one descriptor — a tenant flipping the
  # path regular<->FIFO cannot park root here, and a record symlinked out of
  # tree is refused instead of read as provenance.
  if [[ "$present" == true && -f "$record" ]]; then
    record_open "$state_dir" || record_rc=$?
  fi
  if [[ "$present" == true && "$record_rc" -ne 0 ]]; then
    # The record proves nothing here, so still scan the installed set against
    # the checkout baseline rather than leaving a lagging artifact unnamed
    # behind the record diagnostic. The unopenable record stays the reported
    # cause and the verdict stays degraded.
    if [[ "$record_rc" -eq 1 ]]; then
      inst_issues+=("$tenant: install record $record vanished or could not be opened (action: $ACTION <tenant>)")
    else
      inst_issues+=("$tenant: install record $record is not a contained regular file inside $state_dir/tools (action: $ACTION <tenant>)")
    fi
    drift=$((drift + 1))
    scan_baseline_lag "$state_dir" "$repo" "$tenant" inst_issues
    lagging=$((lagging + scan_lag))
    drift=$((drift + scan_drift))
    checked=$((checked + scan_checked))
  elif [[ "$present" == true && -f "$record" ]]; then
    record_fd="$RECORD_OPENED_FD"
    record_present=true
    # A record that does not parse as {.artifacts: object} is corrupt, not an
    # empty install. Without this check the row loop below sees nothing and the
    # tenant reports healthy with checked=0, hiding every unverifiable artifact.
    local artifact_count=""
    if ! artifact_count="$(jq -er '
      if type == "object" and (.artifacts | type) == "object"
         and ([.artifacts[] | type] | all(. == "object")) then (.artifacts | length)
      else error("invalid install record") end
    ' "/proc/self/fd/$record_fd" 2>/dev/null)"; then
      record_close "$record_fd"
      inst_issues+=("$tenant: install record $record is corrupt or unreadable (action: $ACTION <tenant>)")
      drift=$((drift + 1))
      artifact_count=0
      # The record proves nothing here, so still scan the installed set against
      # the checkout baseline rather than leaving a lagging artifact unnamed
      # behind the corrupt-record diagnostic. WI#1100 gave this scan its
      # containment boundary (AWL-1 on !3120); the corrupt record stays the
      # reported cause and the verdict stays degraded.
      scan_baseline_lag "$state_dir" "$repo" "$tenant" inst_issues
      lagging=$((lagging + scan_lag))
      drift=$((drift + scan_drift))
      checked=$((checked + scan_checked))
    fi
    local row_key row_file row_sha row_release row_commit row_registry
    local row_artifact row_name row_kind row_rebuilt
    local key file expected_sha expected_release expected_commit
    local expected_registry expected_artifact expected_name expected_kind expected_rebuilt
    local dir artifact_dir actual_sha actual_version current_registry baseline
    local caps_name caps_required fd open_rc
    local resolve_kind resolve_name
    local -A accounted_paths=()
    # Rows are base64 fields, one per line: the record is tenant-writable and
    # no field byte may forge a column or row boundary.
    while IFS= read -r row_key \
      && IFS= read -r row_file \
      && IFS= read -r row_sha \
      && IFS= read -r row_release \
      && IFS= read -r row_commit \
      && IFS= read -r row_registry \
      && IFS= read -r row_artifact \
      && IFS= read -r row_name \
      && IFS= read -r row_kind \
      && IFS= read -r row_rebuilt; do
      key="$(record_field "$row_key")"
      file="$(record_field "$row_file")"
      expected_sha="$(record_field "$row_sha")"
      expected_release="$(record_field "$row_release")"
      expected_commit="$(record_field "$row_commit")"
      expected_registry="$(record_field "$row_registry")"
      expected_artifact="$(record_field "$row_artifact")"
      expected_name="$(record_field "$row_name")"
      expected_kind="$(record_field "$row_kind")"
      expected_rebuilt="$(record_field "$row_rebuilt")"
      checked=$((checked + 1))
      if ! artifact_kind_is_safe "$expected_kind"; then
        # The kind selects the artifact directory and the directory component
        # of every registry lookup below, so a value that is not one of the two
        # real kinds is reported instead of resolved (WI#1115).
        inst_issues+=("install record entry key '$(printf '%q' "$key")': recorded registry_kind '$(printf '%q' "$expected_kind")' is not tools or channels (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      artifact_dir="$(artifact_dir_for "$state_dir" "$expected_kind")"
      if [[ ! "$key" =~ ^[A-Za-z0-9._+-]+$ ]]; then
        # The key is display text in every issue below; a value carrying
        # control bytes could forge report lines.
        inst_issues+=("install record entry key '$(printf '%q' "$key")' is not a plain artifact key (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if [[ -z "$file" ]]; then
        inst_issues+=("${key:-<empty key>}: install record entry names no artifact file (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if ! artifact_file_is_safe "$file"; then
        # Report instead of resolving: root must never stat or hash a path the
        # tenant-authored record points at outside the artifact directory.
        inst_issues+=("$key: recorded file '$(printf '%q' "$file")' is not a bare <name>.wasm artifact (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      accounted_paths["$artifact_dir/$file"]=1
      fd=""
      artifact_open_contained "$state_dir" "$expected_kind" "$file" fd
      open_rc=$?
      if [[ "$open_rc" -ne 0 ]]; then
        if [[ "$open_rc" -eq 1 ]]; then
          inst_issues+=("$key: recorded artifact $file is missing from $artifact_dir (action: $ACTION <tenant>)")
        else
          inst_issues+=("$key: recorded artifact $file is not a contained regular file inside $artifact_dir (action: $ACTION <tenant>)")
        fi
        drift=$((drift + 1))
        continue
      fi
      actual_sha="$(artifact_sha256 "/proc/self/fd/$fd")"
      artifact_release_fd "$fd"
      if [[ -n "$expected_sha" && "$actual_sha" != "$expected_sha" ]]; then
        inst_issues+=("$key: $file does not match its install record (sha256 $actual_sha != $expected_sha; action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      # The capabilities sidecar is the artifact's declared identity. Require
      # it whenever the checkout's registry says this extension ships one; the
      # tenant-writable record cannot waive that (WI#1100).
      caps_name="${file%.wasm}.capabilities.json"
      caps_required=false
      if artifact_caps_required "$repo" "$expected_kind" "$file"; then
        caps_required=true
      elif [[ "$expected_artifact" != "unknown" ]]; then
        caps_required=true
      fi
      actual_version="$(artifact_caps_version "$state_dir" "$expected_kind" "$caps_name")"
      open_rc=$?
      if [[ "$open_rc" -eq 2 ]]; then
        inst_issues+=("$key: capabilities file $caps_name is not a contained JSON object inside $artifact_dir (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      elif [[ "$open_rc" -ne 0 ]]; then
        if [[ "$caps_required" == "true" ]]; then
          inst_issues+=("$key: capabilities file $caps_name is missing (action: $ACTION <tenant>)")
          drift=$((drift + 1))
          continue
        fi
        actual_version=""
      fi
      if [[ "$expected_rebuilt" == "false" ]]; then
        # Kept across an install that did not rebuild it: no build provenance
        # exists to prove it belongs to this checkout.
        inst_issues+=("$key: artifact was not rebuilt by the last install; its build provenance is unknown (action: $ACTION <tenant>)")
        lagging=$((lagging + 1))
        continue
      fi
      if [[ -n "$actual_version" && "$expected_artifact" != "unknown" \
        && "$actual_version" != "$expected_artifact" ]]; then
        inst_issues+=("$key: capabilities version $actual_version != recorded $expected_artifact (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if [[ -n "$release" && "$expected_release" != "unknown" && "$expected_release" != "$release" ]]; then
        inst_issues+=("$key: artifact built by release $expected_release; checkout is $release (action: $ACTION <tenant>)")
        lagging=$((lagging + 1))
        continue
      fi
      if [[ -n "$commit" && "$expected_commit" != "unknown" && "$expected_commit" != "$commit" ]]; then
        inst_issues+=("$key: artifact built from ${expected_commit:0:12}; checkout is ${commit:0:12} (action: $ACTION <tenant>)")
        lagging=$((lagging + 1))
        continue
      fi
      # The recorded registry identity is never resolved into a path. A tenant
      # that names `../../../../etc/hostname` would otherwise make root's jq
      # read a file outside the checkout, and — when that file does not parse
      # as a manifest — leave the baseline empty, which silently skips the lag
      # leg below and reports a stale build healthy (WI#1115). A recorded name
      # that is not a bare registry token is drift, and the baseline comparison
      # below still runs: it must not depend on the tenant's field.
      if [[ "$expected_name" != "unknown" ]] \
        && ! artifact_registry_name_is_safe "$expected_name"; then
        inst_issues+=("$key: recorded registry_name '$(printf '%q' "$expected_name")' is not a bare registry entry name (action: $ACTION <tenant>)")
        drift=$((drift + 1))
      fi
      # WI#1106: the record's registry name can also be merely stale (a
      # `cavepony-tool` artifact recorded as `cavepony`), which makes the
      # baseline lookup empty and disables the lag check. The baseline identity
      # is re-resolved from the installed file stem against the trusted
      # checkout, and the record never contributes to it.
      resolve_kind="$expected_kind"
      [[ "$resolve_kind" == channels ]] || resolve_kind=tools
      resolve_name="$(registry_name_for_stem "$repo" "$resolve_kind" "${file%.wasm}")"
      expected_kind="$resolve_kind"
      expected_name=""
      if [[ -f "$repo/registry/$resolve_kind/$resolve_name.json" ]]; then
        expected_name="$resolve_name"
      fi
      if [[ -z "$expected_name" ]]; then
        # The lag leg depends on this identity, so an installed artifact the
        # checkout cannot resolve is not current: reporting it as unresolvable
        # keeps a stale build from hiding behind a record that names nothing.
        inst_issues+=("$key: no registry entry under $resolve_kind resolves installed artifact $file; its baseline cannot be compared (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      baseline="$(registry_baseline "$repo" "$expected_kind" "$expected_name")"
      if version_is_absent "$actual_version"; then
        # No declared version while the checkout ships a baseline: the
        # artifact's identity cannot be compared with anything trusted, so it
        # is not current (WI#1100). The predicate covers both shapes a missing
        # version takes, so the CLI and this component cannot disagree (WI#1114).
        if ! version_is_absent "$baseline"; then
          inst_issues+=("$key: capabilities declare no version; cannot compare with registry baseline $baseline (action: $ACTION <tenant>)")
          drift=$((drift + 1))
          continue
        fi
      elif ! version_is_absent "$baseline" && version_is_older "$actual_version" "$baseline"; then
        # The installed build's own version against the baseline the checkout
        # ships. Comparing it with the record instead is circular: that field
        # was copied from this same caps file when the record was written.
        inst_issues+=("$key: installed build $actual_version lags registry baseline $baseline (action: $ACTION <tenant>)")
        lagging=$((lagging + 1))
        continue
      fi
      if [[ "$expected_registry" != "unknown" ]]; then
        current_registry="$(registry_baseline "$repo" "$expected_kind" "$expected_name")"
        if [[ -n "$current_registry" && "$expected_registry" != "unknown" \
          && "$expected_registry" != "$current_registry" ]]; then
          inst_issues+=("$key: installed against registry baseline $expected_registry; checkout expects $current_registry (action: $ACTION <tenant>)")
          lagging=$((lagging + 1))
        fi
      fi
    done < <(jq -r '
      .artifacts // {} | to_entries[] |
      [.key, (.value.file // ""), (.value.sha256 // ""), (.value.release // "unknown"),
       (.value.source_commit // "unknown"), (.value.registry_version // "unknown"),
       (.value.artifact_version // "unknown"), (.value.registry_name // "unknown"),
       (.value.registry_kind // "unknown"),
       (if .value.rebuilt == false then "false" else "true" end)] |
      .[] | @base64
    ' "/proc/self/fd/$record_fd" 2>/dev/null)
    record_close "$record_fd"
    # An installed artifact the record omits must not become invisible: the
    # record is tenant-writable, and this component exists to prove the
    # installed set is current, not to vouch for the record with itself
    # (WI#1100). Enumerate the directories and report every unrecorded file.
    local wasm wasm_name
    for dir in tools channels; do
      artifact_dir="$(artifact_dir_for "$state_dir" "$dir")"
      for wasm in "$artifact_dir"/*.wasm; do
        [[ -e "$wasm" || -L "$wasm" ]] || continue
        wasm_name="$(basename -- "$wasm")"
        [[ -z "${accounted_paths["$artifact_dir/$wasm_name"]+set}" ]] || continue
        inst_issues+=("${wasm_name%.wasm}: installed artifact has no entry in the install record (action: $ACTION <tenant>)")
        checked=$((checked + 1))
        drift=$((drift + 1))
      done
    done
    if ((checked < artifact_count)); then
      inst_issues+=("$tenant: install record lists $artifact_count artifacts but only $checked have a recorded file (action: $ACTION <tenant>)")
      drift=$((drift + 1))
    fi
  elif [[ "$present" == true ]]; then
    # No record (a pre-WI#1085 install). The capabilities version is still
    # comparable with the registry baseline shipped by the checkout, which
    # catches an artifact stranded across a release that re-pinned it. The
    # sidecars are tenant-owned, so they are read through the same contained
    # descriptor rule as a recorded artifact.
    scan_baseline_lag "$state_dir" "$repo" "$tenant" inst_issues
    lagging=$((lagging + scan_lag))
    drift=$((drift + scan_drift))
    checked=$((checked + scan_checked))
  fi

  local status="healthy" inst_exit=0
  if ((lagging + drift > 0)); then
    status="degraded"
    inst_exit=1
  fi

  local inst_issues_json='[]'
  ((${#inst_issues[@]} == 0)) \
    || inst_issues_json="$(printf '%s\n' "${inst_issues[@]}" | jq -R . | jq -s .)"
  local inst
  inst="$(jq -n \
    --arg tenant "$tenant" \
    --arg status "$status" \
    --argjson present "$([[ "$present" == true ]] && echo true || echo false)" \
    --argjson record "$([[ "$record_present" == true ]] && echo true || echo false)" \
    --argjson checked "$checked" \
    --argjson lagging "$lagging" \
    --argjson drift "$drift" \
    --argjson issues "$inst_issues_json" \
    '{tenant:$tenant,status:$status,present:$present,record:$record,
      checked:$checked,lagging:$lagging,drift:$drift,issues:$issues}')"
  emit_instance "$tenant" "$status" "$inst_exit" "$inst"
}

discovery="single"
targets=()
if registry="$(resolve_registry)"; then
  discovery="ports-registry"
  if ! jq -e 'type == "object" and ((.tenants // {}) | type == "object")' \
      "$registry" >/dev/null 2>&1; then
    printf '{"component":"extension_artifacts","status":"degraded","timestamp":"%s","metrics":{"enabled":true,"discovery":"ports-registry","target_count":0,"instances":[]},"issues":["ports registry is not valid tenant JSON"]}\n' "$TIMESTAMP"
    exit 1
  fi
  while IFS=$'\t' read -r tenant user; do
    [[ -n "$tenant" ]] || continue
    state_dir="${STATE_ROOT:-/home/$user/lunarwing/state}"
    repo="${REPO_ROOT:-/home/$user/lunarwing/ic}"
    targets+=("$tenant|$state_dir|$repo")
  done < <(jq -r '(.tenants // {}) | to_entries[] | "\(.key)\t\(.value.user // .key)"' "$registry" 2>/dev/null)
else
  base="${LUNARWING_BASE_DIR:-${IRONCLAW_BASE_DIR:-$HOME/.lunarwing}}"
  targets+=("default|$base|$base/../lunarwing/ic")
fi

if [[ ${#targets[@]} -eq 0 ]]; then
  printf '{"component":"extension_artifacts","status":"healthy","timestamp":"%s","metrics":{"enabled":false,"reason":"no_tenants","discovery":"%s","target_count":0,"instances":[]},"issues":[]}\n' \
    "$TIMESTAMP" "$discovery"
  exit 0
fi

for target in "${targets[@]}"; do
  tenant="${target%%|*}"
  rest="${target#*|}"
  probe_one "$tenant" "${rest%%|*}" "${rest#*|}"
done

jq -n \
  --arg status "$overall" \
  --arg timestamp "$TIMESTAMP" \
  --arg discovery "$discovery" \
  --argjson instances "$instances" \
  --argjson issues "$issues" \
  '{component:"extension_artifacts",status:$status,timestamp:$timestamp,
    metrics:{enabled:true,discovery:$discovery,target_count:($instances|length),
             instances:$instances},issues:$issues}'
exit "$exit_code"
