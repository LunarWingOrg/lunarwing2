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
# The record is tenant-writable, so it is not trusted as the definition of what
# is installed (WI#1100). A `file` value that is not a bare `<name>.wasm` is
# reported instead of resolved (a tenant must not be able to point root's
# hashing at an arbitrary host path), a recorded artifact whose capabilities
# file is missing is drift, and every installed `.wasm` with no record entry is
# reported as unrecorded.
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
#                                    still degrades (the pre-record check)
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

artifact_sha256() { sha256sum -- "$1" 2>/dev/null | awk '{print $1}'; }

# Whether a record's `file` field names one artifact inside its own artifact
# directory. The record is tenant-writable and this check runs as root, so a
# `file` with a path component (e.g. `../../id_ed25519`) must be rejected
# before it is resolved: otherwise root hashes an arbitrary host path named by
# the tenant (WI#1100).
artifact_file_is_safe() {  # <file>
  [[ -n "$1" && "$1" != */* && "$1" == *.wasm ]]
}

# Whether the artifact path resolves (through any symlink the tenant planted in
# its own state dir) inside the directory it was looked up in. A bare basename
# alone is not enough: `<state>/tools/x.wasm` can be a symlink to a host file,
# and root would hash that file for the tenant (WI#1100).
artifact_path_is_contained() {  # <artifact_dir> <file>
  local real_dir real_file
  real_dir="$(realpath -e -- "$1" 2>/dev/null)" || return 1
  real_file="$(realpath -e -- "$1/$2" 2>/dev/null)" || return 1
  [[ "$real_file" == "$real_dir"/* ]]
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

instances='[]'
issues='[]'
overall="healthy"
exit_code=0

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
  if [[ "$present" == true && -f "$record" ]]; then
    record_present=true
    # A record that does not parse as {.artifacts: object} is corrupt, not an
    # empty install. Without this check the row loop below sees nothing and the
    # tenant reports healthy with checked=0, hiding every unverifiable artifact.
    local record_corrupt=false artifact_count=""
    if ! artifact_count="$(jq -er '
      if type == "object" and (.artifacts | type) == "object" then (.artifacts | length)
      else error("invalid install record") end
    ' "$record" 2>/dev/null)"; then
      inst_issues+=("$tenant: install record $record is corrupt or unreadable (action: $ACTION <tenant>)")
      drift=$((drift + 1))
      record_corrupt=true
      artifact_count=0
    fi
    local key file expected_sha expected_release expected_commit
    local expected_registry expected_artifact expected_name expected_kind expected_rebuilt
    local dir installed actual_sha actual_version current_registry
    # Fields are separated by US (0x1f), not tab: `read` collapses runs of
    # whitespace IFS characters, which would shift every column after an empty
    # `file` and make a fileless entry look like it names the next column.
    local -A accounted_paths=()
    while IFS=$'\x1f' read -r key file expected_sha expected_release expected_commit \
      expected_registry expected_artifact expected_name expected_kind expected_rebuilt; do
      checked=$((checked + 1))
      if [[ -z "${file:-}" ]]; then
        inst_issues+=("$key: install record entry names no artifact file (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if ! artifact_file_is_safe "$file"; then
        # Report instead of resolving: root must never hash or stat a path the
        # tenant-authored record points at outside the artifact directory.
        inst_issues+=("$key: recorded file '$file' is not a bare artifact name (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      dir="$state_dir/tools"
      [[ "$expected_kind" != "channels" ]] || dir="$state_dir/channels"
      installed="$dir/$file"
      accounted_paths["$installed"]=1
      if [[ ! -f "$installed" ]]; then
        inst_issues+=("$key: recorded artifact $file is missing from $dir (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if ! artifact_path_is_contained "$dir" "$file"; then
        inst_issues+=("$key: recorded artifact $file resolves outside $dir (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      actual_sha="$(artifact_sha256 "$installed")"
      if [[ -n "$expected_sha" && "$actual_sha" != "$expected_sha" ]]; then
        inst_issues+=("$key: $file does not match its install record (sha256 $actual_sha != $expected_sha; action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      if [[ "$expected_rebuilt" == "false" ]]; then
        # Kept across an install that did not rebuild it: no build provenance
        # exists to prove it belongs to this checkout.
        inst_issues+=("$key: artifact was not rebuilt by the last install; its build provenance is unknown (action: $ACTION <tenant>)")
        lagging=$((lagging + 1))
        continue
      fi
      if [[ ! -f "${installed%.wasm}.capabilities.json" && "$expected_artifact" != "unknown" ]]; then
        # The record names a version that only the capabilities file declares,
        # but the file is gone. A missing capabilities file loads the runtime's
        # defaults, so the installed artifact cannot be reported current.
        inst_issues+=("$key: capabilities file $(basename -- "${installed%.wasm}.capabilities.json") is missing (action: $ACTION <tenant>)")
        drift=$((drift + 1))
        continue
      fi
      actual_version="$(jq -r '.version // empty' "${installed%.wasm}.capabilities.json" 2>/dev/null || true)"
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
      if [[ -n "$expected_name" && "$expected_name" != "unknown" && "$expected_kind" != "unknown" ]]; then
        current_registry="$(registry_baseline "$repo" "$expected_kind" "$expected_name")"
        # The installed build's own version against the baseline the checkout
        # ships. Comparing it with the record instead is circular: that field
        # was copied from this same caps file when the record was written.
        if [[ -n "$actual_version" && -n "$current_registry" ]] \
          && version_is_older "$actual_version" "$current_registry"; then
          inst_issues+=("$key: installed build $actual_version lags registry baseline $current_registry (action: $ACTION <tenant>)")
          lagging=$((lagging + 1))
          continue
        fi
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
       (if .value.rebuilt == false then "false" else "true" end)] | join("\u001f")
    ' "$record" 2>/dev/null)
    if ((checked < artifact_count)); then
      inst_issues+=("$tenant: install record lists $artifact_count artifacts but only $checked have a recorded file (action: $ACTION <tenant>)")
      drift=$((drift + 1))
    fi
    # The record is tenant-writable, so an artifact it does not mention must
    # not become invisible to this check (WI#1100). Enumerate what is actually
    # installed and report every artifact with no record entry. A corrupt
    # record is already one issue; its rows cannot be attributed, so it is not
    # also swept for omissions.
    local wasm unrecorded_name kind
    if [[ "$record_corrupt" != true ]]; then
      for kind in tools channels; do
        for wasm in "$state_dir/$kind"/*.wasm; do
          [[ -f "$wasm" ]] || continue
          [[ -z "${accounted_paths["$wasm"]+set}" ]] || continue
          unrecorded_name="$(basename -- "$wasm" .wasm)"
          inst_issues+=("$unrecorded_name: installed artifact has no entry in the install record (action: remove it if it is no longer built, else $ACTION <tenant>)")
          checked=$((checked + 1))
          drift=$((drift + 1))
        done
      done
    fi
  elif [[ "$present" == true ]]; then
    # No record (a pre-WI#1085 install). The capabilities version is still
    # comparable with the registry baseline shipped by the checkout, which
    # catches an artifact stranded across a release that re-pinned it.
    local kind caps name registry_name installed_version baseline
    for kind in tools channels; do
      for caps in "$state_dir/$kind"/*.capabilities.json; do
        [[ -f "$caps" ]] || continue
        checked=$((checked + 1))
        name="$(basename -- "$caps" .capabilities.json)"
        registry_name="$name"
        [[ "$kind" != tools || "$name" != *-tool ]] || registry_name="${name%-tool}"
        installed_version="$(jq -r '.version // empty' "$caps" 2>/dev/null || true)"
        baseline="$(registry_baseline "$repo" "$kind" "$registry_name")"
        if [[ -n "$installed_version" && -n "$baseline" ]] \
          && version_is_older "$installed_version" "$baseline"; then
          inst_issues+=("$name: installed build $installed_version lags registry baseline $baseline (action: $ACTION <tenant>)")
          lagging=$((lagging + 1))
        fi
      done
    done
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
