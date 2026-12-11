#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 18-extension-artifacts.sh — part of the lunarwing-mt-admin library.
#
# Installed WASM extension provenance and drift detection (WI#1085).
#
# `install_wasm_tenant` copies built `<name>.wasm` + capabilities files into
# `<state>/tools` and `<state>/channels`. Before this module, the installed
# artifact carried no record of the release/commit it was built from, and a
# source artifact that was not rebuilt (build failure, skipped extension)
# silently left the previously installed `.wasm` in place forever. An
# extension that reports `env!("CARGO_PKG_VERSION")` then kept naming the old
# product release — e.g. a `shell` tool from a 2.2.2 build (e484a026) in a
# daemon already on the 2.2.3 line. Its build-time version is the *artifact's*
# identity, not the daemon's.
#
# This module writes a versioned provenance record next to the installed
# artifacts and verifies it against the tenant checkout:
#
#   <state>/tools/extension-artifacts.json
#   {
#     "version": 1,
#     "release": "<ic/Cargo.toml version at install>",
#     "source_commit": "<git commit of the tenant checkout at install>",
#     "installed_at": "<UTC ISO-8601>",
#     "artifacts": {
#       "ssh-tool": {"kind":"tool","file":"ssh-tool.wasm","sha256":"…",
#                    "bytes":N,"artifact_version":"0.1.12",
#                    "registry_version":"0.1.12","source":"tools-src/ssh",
#                    "rebuilt":true,"release":"2.2.4","source_commit":"…"}
#     }
#   }
#
# Build-and-install callers supply the installed keys from the successful
# registry build. Standalone installs have no build evidence. They preserve
# matching prior provenance or record the measured artifact as unverified.
#
# A refresh is safe to repeat: only `.wasm`, capabilities and this record are
# rewritten. Tenant configuration, secrets and channel state live elsewhere
# and are never touched here.
#
# `refresh_extensions_tenant` is the periodic rebuild path between daemon
# releases: it recompiles every registered extension (even unchanged sources),
# reinstalls, and rewrites the record under the same host build lock as
# `build-tenant`. `verify_extensions_tenant` is the read-only check; both exit
# nonzero on lagging/drifted artifacts so the maintenance tick can act.
#
# Init-agnostic by construction: no unit is started, stopped or probed.

EXTENSION_ARTIFACTS_RECORD="extension-artifacts.json"
EXTENSION_ARTIFACTS_SCHEMA=1

# Open one path read-only without ever blocking on a FIFO (WI#1116).
#
# `exec {fd}<"$path"` is a blocking open: a FIFO planted at a tenant-writable
# path parks root on a writer that never comes, and verify-extensions has no
# timeout anywhere in its path. The previous guard tested `-f` and *then*
# opened, so a tenant flipping the path between the two steps won the window.
# Bash has no O_NONBLOCK flag for a redirection, so a tiny helper performs the
# open itself with O_NONBLOCK|O_NOFOLLOW, fstat()s the descriptor and only
# reports success for a regular file. The helper then parks with the descriptor
# held so the caller can re-open it through /proc/<pid>/fd, which is the same
# object the open returned: a swap after the open cannot redirect the read.
#
# Returns 0 and sets EXTENSION_ARTIFACT_OPENED_FD to the descriptor number; 1
# when the path is absent or unopenable; 2 when it is present but is not a
# regular file (or python3 is unavailable). The descriptor number travels in a
# fixed global rather than a caller-named variable: an eval into a
# caller-supplied name silently writes this function's own local when the two
# names collide, leaving the caller with an empty descriptor.
extension_artifact_open_nonblocking() {  # <path>
  local path="$1"
  local ready_fd="" status="" holder_pid="" holder_fd="" new_fd=""
  EXTENSION_ARTIFACT_OPENED_FD=""
  if ! command -v python3 >/dev/null 2>&1; then
    say "extension artifacts: python3 is required to open $path safely (WI#1116)" >&2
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
  EXTENSION_ARTIFACT_OPENED_FD="$new_fd"
}

extension_artifacts_file() {  # <state_dir>
  printf '%s/tools/%s' "$1" "$EXTENSION_ARTIFACTS_RECORD"
}

# Open the install record itself for a privileged read (WI#1125).
#
# The record path is tenant-writable, so the type `-f` reports is not the type
# the open sees — the same window WI#1116 closed for the `.wasm` and sidecar
# paths, which the record never went through. A tenant flipping the record
# regular<->FIFO therefore parked root on `verify-extensions`, on the standing
# health tick and on the install path (`extension_artifact_prior_entry` is
# called from `extension_artifacts_write`, which runs inside the host-wide
# build lock), and nothing in that path has a timeout. `-f` also follows
# symlinks, so a record symlinked out of tree was accepted as provenance.
#
# The open is the contained-descriptor rule the artifacts already use: the
# directory must resolve to a real directory directly under the tenant state
# directory, the open is O_NONBLOCK|O_NOFOLLOW and fstat()-checked regular, and
# the descriptor must resolve inside that directory. Callers read through
# /proc/self/fd/<fd>, so a swap after the open cannot redirect the read.
#
# Returns 0 and sets EXTENSION_ARTIFACT_RECORD_FD; 1 when the record is absent
# or unopenable; 2 when it is present but not a contained regular file (never
# read). `-f` stays only as a cheap pre-filter.
extension_artifact_record_open() {  # <state_dir>
  # The caller's descriptor variable must not be named `new_fd`:
  # extension_artifact_open_contained declares that name itself, so an eval
  # into it would silently write that function's own local and leave this one
  # empty.
  local state_dir="$1" opened_fd="" open_rc=0
  EXTENSION_ARTIFACT_RECORD_FD=""
  extension_artifact_open_contained "$state_dir" tools \
    "$EXTENSION_ARTIFACTS_RECORD" opened_fd || open_rc=$?
  if [[ "$open_rc" -ne 0 ]]; then
    return "$open_rc"
  fi
  EXTENSION_ARTIFACT_RECORD_FD="$opened_fd"
}

# Close a descriptor opened by `extension_artifact_record_open`.
extension_artifact_record_close() {  # [fd]
  extension_artifact_release_fd "${1:-$EXTENSION_ARTIFACT_RECORD_FD}"
  EXTENSION_ARTIFACT_RECORD_FD=""
}

# Run one jq program against the install record through a contained descriptor
# (WI#1125). Prints jq's stdout; returns 1 when the record is absent and 2 when
# it is present but not a contained regular file, so a caller can tell "no
# record" from "a record that must never be trusted". A corrupt record is
# jq's own nonzero exit, unchanged.
extension_artifact_record_query() {  # <state_dir> <jq-filter> [jq-args...]
  local state_dir="$1" filter="$2"
  shift 2
  local fd="" rc=0 out=""
  extension_artifact_record_open "$state_dir" || return $?
  fd="$EXTENSION_ARTIFACT_RECORD_FD"
  out="$(jq -r "$@" "$filter" "/proc/self/fd/$fd" 2>/dev/null)" || rc=$?
  extension_artifact_record_close "$fd"
  printf '%s' "$out"
  return "$rc"
}

# Release the installed artifacts were built from: the workspace package
# version in the tenant checkout's Cargo.toml. "unknown" when unreadable.
extension_release_version() {  # <repo>
  local version=""
  if [[ -f "$1/Cargo.toml" ]]; then
    version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$1/Cargo.toml" | head -n 1)"
  fi
  printf '%s' "${version:-unknown}"
}

# Source commit of the tenant checkout, or "unknown" outside a git tree.
extension_source_commit() {  # <repo>
  local commit=""
  # mt-admin runs as root and tenant checkouts are tenant-owned, so git's
  # dubious-ownership guard refuses the read without a safe.directory entry
  # for exactly this path (read-only, scoped to one command).
  commit="$(git -c safe.directory="$1" -C "$1" rev-parse HEAD 2>/dev/null || true)"
  printf '%s' "${commit:-unknown}"
}

# Registry baseline version shipped by the checkout for one extension.
extension_registry_version() {  # <repo> <tools|channels> <registry_name>
  local manifest="$1/registry/$2/$3.json"
  local version=""
  if [[ -f "$manifest" ]]; then
    version="$(jq -r '.version // empty' "$manifest" 2>/dev/null || true)"
  fi
  printf '%s' "${version:-unknown}"
}

# Registry name for one installed artifact stem. Tenant tooling installs every
# tool as `<name>-tool`, but some registry entries are pinned under the
# suffixed name itself (`cavepony-tool.json`). Try the exact stem first and
# strip `-tool` only on a miss, mirroring the daemon's
# `registry_entry_for_installed_stem` (src/extensions/manager.rs) so the record
# writer and the runtime audit agree on which baseline applies. A stem with no
# manifest under either name keeps the historical stripped name.
extension_artifact_registry_name() {  # <repo> <tools|channels> <stem>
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

# Source directory recorded for one installed artifact: the registry entry's
# own `.source.dir` when it exists, else the conventional branch directory.
extension_artifact_source() {  # <repo> <tools|channels> <registry_name>
  local manifest="$1/registry/$2/$3.json" declared=""
  if [[ -f "$manifest" ]]; then
    declared="$(jq -r '.source.dir // empty' "$manifest" 2>/dev/null || true)"
  fi
  if [[ -n "$declared" ]]; then
    printf '%s' "$declared"
  elif [[ "$2" == channels ]]; then
    printf 'channels-src/%s' "$3"
  else
    printf 'tools-src/%s' "$3"
  fi
}

extension_artifact_sha256() {  # <file>
  sha256sum -- "$1" 2>/dev/null | awk '{print $1}'
}

# Published version ordering only: an unparseable version cannot be proven
# older (same rule as the daemon's WI#1077 stale-build check).
extension_version_is_older() {  # <installed> <baseline>
  local installed="$1" baseline="$2"
  [[ -n "$installed" && -n "$baseline" && "$installed" != "$baseline" ]] || return 1
  [[ "$installed" =~ ^[0-9]+(\.[0-9]+)*$ && "$baseline" =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 1
  [[ "$(printf '%s\n%s\n' "$installed" "$baseline" | sort -V | head -n 1)" == "$installed" ]]
}

# Whether a version value names no version at all. `extension_artifact_caps_version`
# prints the empty string for a sidecar that declares none (`{}`, `{"version":null}`),
# while the absent/optional-sidecar paths and `extension_registry_version` use the
# `unknown` sentinel; both mean "no version to compare" and must take the same
# branch (WI#1114). Keying a guard on the sentinel alone left the empty string
# reading as a healthy artifact.
extension_version_is_absent() {  # <version>
  [[ -z "$1" || "$1" == "unknown" ]]
}

# For a state dir with no provenance record (a pre-WI#1085 install), compare
# each installed capabilities version with the registry baseline shipped by the
# checkout. Prints one LAGGING line per artifact behind the baseline and
# returns 1 when any lag, so the CLI surfaces the same real drift the health
# component reports instead of only "no record".
#
# The sidecar loop alone cannot see an artifact whose sidecar is gone: the
# sidecars are tenant-owned, so deleting one makes the artifact contribute
# nothing at all to this check. The installed `*.wasm` files are therefore
# swept too, and an artifact with no usable sidecar is reported as
# unidentifiable rather than silently omitted (WI#1117).
#
# A sidecar that resolves no registry manifest is the same shape one branch
# over: there is no baseline to compare with, so the artifact is reported as
# drift rather than counted as checked (WI#1130).
extension_artifacts_verify_unrecorded() {  # <state_dir> <repo>
  local state_dir="$1" repo="$2" lagging=0
  local kind caps wasm name registry_name installed baseline caps_rc
  for kind in tools channels; do
    for caps in "$state_dir/$kind"/*.capabilities.json; do
      [[ -e "$caps" || -L "$caps" ]] || continue
      name="$(basename -- "$caps" .capabilities.json)"
      # The sidecars are tenant-owned; read them through a contained
      # descriptor rather than resolving a path the tenant controls (WI#1100).
      installed="$(extension_artifact_caps_version "$state_dir" "$kind" \
        "${name}.capabilities.json")"
      caps_rc=$?
      if [[ "$caps_rc" -eq 2 ]]; then
        say "DRIFT: $name: capabilities file ${name}.capabilities.json is not a contained JSON object"
        say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
        lagging=$((lagging + 1))
        continue
      elif [[ "$caps_rc" -ne 0 ]]; then
        continue
      fi
      registry_name="$(extension_artifact_registry_name "$repo" "$kind" "$name")"
      # An installed artifact the checkout cannot resolve has no baseline to
      # compare against, so the lag leg cannot run and the artifact must not
      # read as current: the record branch already treats this identical state
      # as drift, and the two must not disagree (WI#1130). The sweep is not a
      # comparison, so nothing below counts this artifact as checked.
      if [[ ! -f "$repo/registry/$kind/$registry_name.json" ]]; then
        say "DRIFT: $name: no registry entry under $kind resolves installed artifact ${name}.wasm; its baseline cannot be compared"
        say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
        lagging=$((lagging + 1))
        continue
      fi
      baseline="$(extension_registry_version "$repo" "$kind" "$registry_name")"
      if [[ "$baseline" != "unknown" ]] && extension_version_is_older "$installed" "$baseline"; then
        say "LAGGING: $name: installed build $installed lags registry baseline $baseline"
        say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>'"
        lagging=$((lagging + 1))
      fi
    done
    # An installed artifact whose sidecar is absent or unopenable declares no
    # identity, so no baseline comparison is possible and nothing above
    # mentions it. Report it instead of letting it vanish (WI#1117). A sidecar
    # that is present but uncontained was already reported by the loop above.
    for wasm in "$state_dir/$kind"/*.wasm; do
      [[ -e "$wasm" || -L "$wasm" ]] || continue
      name="$(basename -- "$wasm" .wasm)"
      installed="$(extension_artifact_caps_version "$state_dir" "$kind" \
        "${name}.capabilities.json")"
      caps_rc=$?
      if [[ "$caps_rc" -eq 1 ]]; then
        say "UNIDENTIFIED: $name: installed artifact has no capabilities sidecar; its build identity cannot be verified"
        say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
        lagging=$((lagging + 1))
      fi
    done
  done
  [[ "$lagging" -eq 0 ]]
}

# Installed artifact version as declared by its capabilities file. This is the
# artifact's own identity; it is not substituted from the registry baseline
# (doing so made a version-vs-baseline comparison circular) and is "unknown"
# when the file declares nothing.
extension_artifact_version() {  # <capabilities_file>
  local version=""
  if [[ -f "$1" ]]; then
    version="$(jq -r '.version // empty' "$1" 2>/dev/null || true)"
  fi
  printf '%s' "${version:-unknown}"
}

# Recorded install directory for one artifact: `channels` only when the record
# says so, `tools` otherwise (including records written before the field).
extension_artifact_dir() {  # <state_dir> <registry_kind>
  if [[ "$2" == channels ]]; then
    printf '%s/channels' "$1"
  else
    printf '%s/tools' "$1"
  fi
}

# Whether a record's `file` field names one artifact inside its own artifact
# directory. The record is tenant-writable and verification runs as root, so a
# value carrying a path component (`../../id_ed25519`, an absolute path) must
# be rejected before anything resolves it (WI#1100).
extension_artifact_file_is_safe() {  # <file>
  [[ -n "$1" && "$1" != */* && "$1" =~ ^[A-Za-z0-9._-]+\.wasm$ ]]
}

# Whether a record's `registry_kind` names one of the checkout's two registry
# directories. The record is tenant-writable and verification runs as root, so a
# value that is not a real kind must be rejected before it reaches a path: it
# selects the directory component of every registry lookup below (WI#1115).
extension_artifact_kind_is_safe() {  # <registry_kind>
  [[ "$1" == tools || "$1" == channels ]]
}

# Whether a record's `registry_name` names one manifest inside a registry
# directory. `extension_artifact_file_is_safe` contains the record's `file`
# field (WI#1100); this contains its sibling `registry_name`, which reaches
# root's `jq` as a path component and would otherwise let the tenant point the
# baseline lookup outside the checkout (WI#1115).
extension_artifact_registry_name_is_safe() {  # <registry_name>
  [[ -n "$1" && "$1" != */* && "$1" != *..* && "$1" =~ ^[A-Za-z0-9._+-]+$ ]]
}

# Capabilities sidecar a checkout's registry manifest declares for one
# extension. This is trusted checkout policy, unlike the tenant-writable
# record: when it names a sidecar, verification must require that sidecar
# (WI#1100).
extension_registry_capabilities() {  # <repo> <kind> <registry_name>
  local manifest="$1/registry/$2/$3.json"
  [[ -f "$manifest" ]] || return 0
  jq -r '.source.capabilities // empty' "$manifest" 2>/dev/null || true
}

# Whether the checkout's registry says this installed artifact ships a
# capabilities sidecar. Resolved from the artifact actually on disk and the
# trusted checkout, never from the record's own registry identity, which the
# tenant can set to "unknown" to waive the requirement (WI#1100).
extension_artifact_caps_required() {  # <repo> <kind> <file>
  local repo="$1" kind="$2" file="$3"
  [[ "$kind" == channels ]] || kind=tools
  local registry_name
  registry_name="$(extension_artifact_registry_name "$repo" "$kind" "${file%.wasm}")"
  [[ -f "$repo/registry/$kind/$registry_name.json" ]] || return 1
  [[ -n "$(extension_registry_capabilities "$repo" "$kind" "$registry_name")" ]]
}

# Open one tenant-owned file for a privileged read and bind the containment
# check and the read to the same object (WI#1100). The artifact directory must
# resolve to a real directory directly under the tenant's state directory, and
# the opened descriptor must resolve inside that directory; callers read
# through /proc/self/fd/<fd>, so a tenant swapping the path after the check
# cannot redirect the read. The open is read-only and never creates a file:
# absence stays absence. Returns 0 and sets <fdvar>; 1 when absent or
# unopenable; 2 when present but not a contained regular file (never read).
extension_artifact_open_contained() {  # <state_dir> <kind> <name> <fdvar>
  local state_dir="$1" kind="$2" name="$3" fdvar="$4"
  local dir state_canon dir_canon new_fd resolved open_rc
  dir="$(extension_artifact_dir "$state_dir" "$kind")"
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
  extension_artifact_open_nonblocking "$dir/$name" || open_rc=$?
  new_fd="$EXTENSION_ARTIFACT_OPENED_FD"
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

extension_artifact_release_fd() {  # <fd>
  [[ -n "${1:-}" ]] || return 0
  eval "exec ${1}<&-" 2>/dev/null || true
}

# Version declared by one artifact's capabilities sidecar, read through a
# contained descriptor. Prints the version (empty when the sidecar declares
# none); returns 0 when read, 1 when the sidecar is absent, 2 when it is
# present but unusable (outside the artifact directory, or not a JSON object).
extension_artifact_caps_version() {  # <state_dir> <kind> <caps_name>
  local state_dir="$1" kind="$2" caps_name="$3"
  local caps_fd="" open_rc=0 version=""
  if extension_artifact_open_contained "$state_dir" "$kind" "$caps_name" caps_fd; then
    open_rc=0
  else
    open_rc=$?
  fi
  if [[ "$open_rc" -ne 0 ]]; then
    return "$open_rc"
  fi
  if ! jq -e 'type == "object"' "/proc/self/fd/$caps_fd" >/dev/null 2>&1; then
    extension_artifact_release_fd "$caps_fd"
    return 2
  fi
  version="$(jq -r '.version // empty' "/proc/self/fd/$caps_fd" 2>/dev/null || true)"
  extension_artifact_release_fd "$caps_fd"
  printf '%s' "$version"
}

# Decode one base64 field emitted by the record query in
# `extension_artifacts_verify`. The record is tenant-writable, so rows are
# base64-encoded one field per line: no value byte can forge a field or row
# boundary (WI#1100).
extension_artifact_record_field() {  # <base64>
  [[ -n "${1:-}" ]] || return 0
  printf '%s' "$1" | base64 -d 2>/dev/null || true
}

# Whether the kind-qualified key has a successful build in this install.
extension_artifact_was_built() {  # <key> <built-key>...
  local key="$1" candidate
  shift
  for candidate in "$@"; do
    [[ "$candidate" == "$key" ]] && return 0
  done
  return 1
}

# Measured identity of one installed artifact: the bytes actually on disk and
# the version its capabilities file declares. `read_path` is the descriptor
# path of an artifact already checked to resolve inside the artifact directory
# (the writer never hashes a tenant path directly, WI#1100). Nothing here comes
# from the checkout, so the values stay true however the checkout moves. Empty
# when the artifact file is absent.
extension_artifact_measure() {  # <kind> <read_path> <file> <registry_version> <source> <cap_read_path>
  local kind="$1" read_path="$2" file="$3" registry_version="$4" source="$5" cap_read_path="$6"
  [[ -f "$read_path" ]] || return 0
  local sha bytes artifact_version
  sha="$(extension_artifact_sha256 "$read_path")"
  bytes="$(stat -Lc '%s' -- "$read_path" 2>/dev/null || printf '0')"
  artifact_version="unknown"
  [[ -z "$cap_read_path" ]] || artifact_version="$(extension_artifact_version "$cap_read_path")"
  jq -n \
    --arg kind "$kind" \
    --arg file "$file" \
    --arg sha256 "$sha" \
    --argjson bytes "${bytes:-0}" \
    --arg artifact_version "$artifact_version" \
    --arg registry_version "$registry_version" \
    --arg source "$source" \
    '{kind: $kind, file: $file, sha256: $sha256, bytes: $bytes,
      artifact_version: $artifact_version, registry_version: $registry_version,
      source: $source}'
}

# Release recorded for one installed artifact, or "unknown". The record is read
# through a contained descriptor (WI#1125): a tenant flipping the record path
# regular<->FIFO must not park root here, and a record symlinked out of tree is
# refused instead of read.
extension_artifact_recorded_release() {  # <state_dir> <artifact_key>
  extension_artifact_record_query "$1" \
    '.artifacts[$key].release // "unknown"' --arg key "$2" 2>/dev/null \
    || printf 'unknown'
}

# One JSON record entry for an installed artifact rebuilt by this install, or
# empty when the file is absent. Provenance is merged onto the measured fields
# so nothing about the bytes comes from the checkout.
extension_artifact_entry() {  # <measure-json> <registry_name> <registry_kind> <release> <commit>
  local measured="$1" registry_name="$2" registry_kind="$3"
  local release="$4" commit="$5"
  [[ -n "$measured" ]] || return 0
  jq -c --arg name "$registry_name" --arg kind_dir "$registry_kind" \
    --arg release "$release" --arg source_commit "$commit" \
    '. + {registry_name: $name, registry_kind: $kind_dir,
          rebuilt: true, release: $release, source_commit: $source_commit}' \
    <<<"$measured"
}

# Previous record entry for one key, or empty. Used to carry an artifact's real
# provenance across an install that did not rebuild it. This runs on the install
# path under the host-wide build lock, so the record is read through a contained
# descriptor (WI#1125): a tenant flipping the record path must not wedge every
# other tenant's build on a blocking open.
extension_artifact_prior_entry() {  # <state_dir> <key>
  extension_artifact_record_query "$1" \
    '(.artifacts // {})[$key] // empty' -c --arg key "$2" 2>/dev/null \
    || true
}

# Record installed artifacts. Only kind-qualified keys with a successful build
# may claim this checkout's release and commit. The tenant name is supplied by
# the callers (every install path has it in scope) so the record is published
# through the tenant-side atomic writer instead of a root reopen of a
# predictable temp path inside the tenant-owned directory (WI#1099).
extension_artifacts_write() {  # <state_dir> <repo> <tenant_name> [built-key ...]
  local state_dir="$1" repo="$2" name="$3"
  shift 3
  [[ -n "$name" ]] || return 1
  local release commit installed_at record staged skipped_count=0
  release="$(extension_release_version "$repo")"
  commit="$(extension_source_commit "$repo")"
  installed_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  record="$(extension_artifacts_file "$state_dir")"
  # The record is complete or nothing: stage in a root-private mktemp (outside
  # the tenant-writable tree entirely), then publish through the tenant-side
  # writer, which never lets root open the destination by name.
  staged="$(mktemp)" || return 1

  local artifacts='{}' dir file base key entry registry_version measured prior rc=0
  for dir in tools channels; do
    local kind="tool"
    [[ "$dir" == channels ]] && kind="channel"
    for file in "$state_dir/$dir"/*.wasm; do
      [[ -f "$file" ]] || continue
      base="$(basename -- "$file" .wasm)"
      key="$base"
      file="$(basename -- "$file")"
      # tools install as <name>-tool.wasm, channels as <name>.wasm; the
      # registry pins either the exact stem or the -tool-stripped tool name.
      local registry_name source
      registry_name="$(extension_artifact_registry_name "$repo" "$dir" "$base")"
      source="$(extension_artifact_source "$repo" "$dir" "$registry_name")"
      registry_version="$(extension_registry_version "$repo" "$dir" "$registry_name")"
      # Measure only through descriptors checked to resolve inside the
      # artifact directory: a tenant-planted symlink named `<name>.wasm` (or a
      # sidecar) must not make root hash a path outside the state directory
      # (WI#1100). A file that is not a contained regular file is left out of
      # the record, so verify reports it as unrecorded.
      local artifact_fd="" caps_read="" open_rc=0
      if extension_artifact_open_contained "$state_dir" "$dir" "$file" artifact_fd; then
        open_rc=0
      else
        open_rc=$?
      fi
      if [[ "$open_rc" -ne 0 ]]; then
        say "WARNING: skipping installed artifact $dir/$file that is not a contained regular file (WI#1100)" >&2
        continue
      fi
      local caps_fd=""
      if extension_artifact_open_contained "$state_dir" "$dir" "${base}.capabilities.json" caps_fd; then
        caps_read="/proc/self/fd/$caps_fd"
      elif [[ "$?" -eq 2 ]]; then
        extension_artifact_release_fd "$artifact_fd"
        say "WARNING: skipping installed artifact $dir/$file whose capabilities sidecar is outside the artifact directory (WI#1100)" >&2
        continue
      fi
      measured="$(extension_artifact_measure "$kind" "/proc/self/fd/$artifact_fd" "$file" \
        "$registry_version" "$source" "$caps_read")"
      extension_artifact_release_fd "$artifact_fd"
      extension_artifact_release_fd "$caps_fd"
      [[ -n "$measured" ]] || continue
      if ! extension_artifact_was_built "$dir/$key" "$@"; then
        skipped_count=$((skipped_count + 1))
        prior="$(extension_artifact_prior_entry "$state_dir" "$key")"
        if [[ -n "$prior" ]] && jq -e --argjson measured "$measured" '
            .sha256 == $measured.sha256 and .kind == $measured.kind
            and .artifact_version == $measured.artifact_version
          ' <<<"$prior" >/dev/null; then
          # Keep the prior build provenance (release, commit, rebuilt) but not
          # a stale registry identity: a record written before the exact-first
          # resolution names a `cavepony-tool` artifact `cavepony`, which makes
          # the baseline lookup unknown and silently disables the lag checks
          # (WI#1106). The identity above was just re-resolved from the
          # checkout.
          entry="$(jq -c --arg name "$registry_name" --arg kind_dir "$dir" \
            --arg version "$registry_version" --arg source "$source" \
            --arg file "$file" \
            '. + {registry_name: $name, registry_kind: $kind_dir,
                  registry_version: $version, source: $source, file: $file}' \
            <<<"$prior")" \
            || { rc=1; break 2; }
        else
          entry="$(jq -c --arg name "$registry_name" --arg kind_dir "$dir" \
            '. + {registry_name: $name, registry_kind: $kind_dir,
                  rebuilt: false, release: "unknown",
                  source_commit: "unknown"}' <<<"$measured")" || { rc=1; break 2; }
        fi
      else
        entry="$(extension_artifact_entry "$measured" "$registry_name" \
          "$dir" "$release" "$commit")" || { rc=1; break 2; }
      fi
      [[ -n "$entry" ]] || continue
      artifacts="$(jq --arg key "$key" --argjson entry "$entry" \
        '. + {($key): $entry}' <<<"$artifacts")" || { rc=1; break 2; }
    done
  done

  if (( rc != 0 )); then
    rm -f -- "$staged"
    return 1
  fi
  if ! jq -n \
    --argjson schema "$EXTENSION_ARTIFACTS_SCHEMA" \
    --arg release "$release" \
    --arg source_commit "$commit" \
    --arg installed_at "$installed_at" \
    --argjson skipped "$skipped_count" \
    --argjson artifacts "$artifacts" \
    '{version: $schema, release: $release, source_commit: $source_commit,
      installed_at: $installed_at, skipped: $skipped, artifacts: $artifacts}' \
    >"$staged"; then
    rm -f -- "$staged"
    return 1
  fi
  # 644 keeps the historical root-umask-022 mode; owned-parent accepts the
  # tenant-owned <state>/tools directory without the private-0700 rule — but
  # only once that directory carries no group/other write bits. It takes the
  # tenant account's umask at creation, so a umask-002 host leaves it 0775 and
  # the publish is refused with nothing written. Normalize it here too: this
  # writer is the one that must never fail for a reason the parent mode alone
  # explains, and its callers (the installers) already normalize before
  # calling, so this is a no-op there (WI#1113).
  tenant_dir_owned_parent_ok "$name" "${record%/*}" || rc=1
  write_tenant_file_atomic "$name" "$record" 644 owned-parent <"$staged" || rc=1
  rm -f -- "$staged"
  return "$rc"
}

# Verify installed artifacts against their provenance record and the checkout.
# Prints one line per artifact (OK / LAGGING / DRIFT / UNRECORDED) plus a
# summary, and returns 1 when any artifact cannot be proven current.
#
# The record is tenant-writable, so nothing in it is ground truth. Every
# recorded `file` must be a bare `<name>.wasm`; bytes and capabilities are read
# through descriptors checked to resolve inside the tenant's artifact directory
# (WI#1100); the directories are enumerated so an installed artifact the record
# omits degrades the check instead of disappearing from it.
extension_artifacts_verify() {  # <state_dir> <repo>
  local state_dir="$1" repo="$2"
  local record record_fd="" record_rc=0
  local release commit drift=0 checked=0 artifact_count
  record="$(extension_artifacts_file "$state_dir")"
  release="$(extension_release_version "$repo")"
  commit="$(extension_source_commit "$repo")"

  # `-f` is only a cheap pre-filter: the record path is tenant-writable, so the
  # type it reports is not the type the open sees (WI#1125). The record itself
  # is opened through the same contained-descriptor rule the artifacts use, and
  # every read below goes through that one descriptor — a tenant flipping the
  # path regular<->FIFO cannot park root here, and a symlinked record is
  # refused instead of read.
  if [[ ! -f "$record" ]]; then
    say "UNVERIFIED: no installed-artifact record at $record"
    extension_artifacts_verify_unrecorded "$state_dir" "$repo" || true
    say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to refresh installed extensions"
    return 1
  fi
  extension_artifact_record_open "$state_dir" || record_rc=$?
  if [[ "$record_rc" -eq 1 ]]; then
    say "UNVERIFIED: no installed-artifact record at $record"
    extension_artifacts_verify_unrecorded "$state_dir" "$repo" || true
    say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to refresh installed extensions"
    return 1
  elif [[ "$record_rc" -ne 0 ]]; then
    say "UNVERIFIED: install record at $record is not a contained regular file inside $state_dir/tools"
    extension_artifacts_verify_unrecorded "$state_dir" "$repo" || true
    say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to rewrite it"
    return 1
  fi
  record_fd="$EXTENSION_ARTIFACT_RECORD_FD"

  # A record that does not parse as {.artifacts: {<key>: {…}}} is corrupt, not
  # an empty install: the loop below would otherwise see no rows and report the
  # empty-record success, hiding every artifact that cannot be verified.
  if ! artifact_count="$(jq -er '
    if type == "object" and (.artifacts | type) == "object"
       and ([.artifacts[] | type] | all(. == "object")) then (.artifacts | length)
    else error("invalid install record") end
  ' "/proc/self/fd/$record_fd" 2>/dev/null)"; then
    extension_artifact_record_close "$record_fd"
    say "UNVERIFIED: install record at $record is corrupt or unreadable"
    # The record proves nothing here, so fall back to the record-independent
    # baseline scan instead of leaving a lagging artifact unnamed behind the
    # corrupt-record diagnostic. WI#1100 gave that scan its containment
    # boundary — the tenant-owned capabilities sidecars are read through a
    # descriptor checked to resolve inside the artifact directory — which is
    # what unblocked running it on this path (AWL-1 on !3120). The corrupt
    # record stays the reported cause and the verdict stays fail-closed.
    extension_artifacts_verify_unrecorded "$state_dir" "$repo" || true
    say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to rewrite it"
    return 1
  fi

  local row_key row_file row_sha row_release row_commit row_registry
  local row_artifact row_name row_kind row_rebuilt
  local key file expected_sha expected_release expected_commit
  local expected_registry expected_artifact expected_registry_name expected_registry_kind
  local expected_rebuilt actual_sha actual_version current_registry baseline
  local artifact_dir caps_name caps_required fd open_rc
  local -A accounted_paths=()
  # Rows are base64 fields, one per line: the record is tenant-writable and no
  # field byte may forge a column or a row boundary.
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
    key="$(extension_artifact_record_field "$row_key")"
    file="$(extension_artifact_record_field "$row_file")"
    expected_sha="$(extension_artifact_record_field "$row_sha")"
    expected_release="$(extension_artifact_record_field "$row_release")"
    expected_commit="$(extension_artifact_record_field "$row_commit")"
    expected_registry="$(extension_artifact_record_field "$row_registry")"
    expected_artifact="$(extension_artifact_record_field "$row_artifact")"
    expected_registry_name="$(extension_artifact_record_field "$row_name")"
    expected_registry_kind="$(extension_artifact_record_field "$row_kind")"
    expected_rebuilt="$(extension_artifact_record_field "$row_rebuilt")"
    checked=$((checked + 1))
    if ! extension_artifact_kind_is_safe "$expected_registry_kind"; then
      # The kind selects the artifact directory and the directory component of
      # every registry lookup below, so a value that is not one of the two real
      # kinds is reported instead of resolved (WI#1115).
      say "DRIFT: install record entry key '$(printf '%q' "$key")': recorded registry_kind '$(printf '%q' "$expected_registry_kind")' is not tools or channels"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    artifact_dir="$(extension_artifact_dir "$state_dir" "$expected_registry_kind")"
    if [[ ! "$key" =~ ^[A-Za-z0-9._+-]+$ ]]; then
      # The key is display text in every row below; a value carrying control
      # bytes could forge log lines. Installed artifact names are plain tokens.
      say "DRIFT: install record entry key '$(printf '%q' "$key")' is not a plain artifact key"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if [[ -z "$file" ]]; then
      say "DRIFT: ${key:-<empty key>}: install record entry names no artifact file"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if ! extension_artifact_file_is_safe "$file"; then
      # Report instead of resolving: root must never stat or hash a path the
      # tenant-authored record points at outside the artifact directory.
      say "DRIFT: ${key:-<empty key>}: recorded file '$(printf '%q' "$file")' is not a bare <name>.wasm artifact"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    accounted_paths["$artifact_dir/$file"]=1
    fd=""
    if extension_artifact_open_contained "$state_dir" "$expected_registry_kind" "$file" fd; then
      open_rc=0
    else
      open_rc=$?
    fi
    if [[ "$open_rc" -ne 0 ]]; then
      if [[ "$open_rc" -eq 1 ]]; then
        say "DRIFT: $key: recorded artifact $file is missing from $artifact_dir"
      else
        say "DRIFT: $key: recorded artifact $file is not a contained regular file inside $artifact_dir"
      fi
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    actual_sha="$(extension_artifact_sha256 "/proc/self/fd/$fd")"
    extension_artifact_release_fd "$fd"
    if [[ -n "$expected_sha" && "$actual_sha" != "$expected_sha" ]]; then
      say "DRIFT: $key: $file does not match its install record (sha256 $actual_sha != $expected_sha)"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    # The capabilities sidecar is where the artifact declares its identity.
    # Require it whenever the checkout's registry says this extension ships
    # one; the tenant-writable record cannot waive that (WI#1100). It is read
    # through the same contained-descriptor rule as the WASM so a symlinked
    # sidecar never becomes a privileged read.
    caps_name="${file%.wasm}.capabilities.json"
    caps_required=false
    if extension_artifact_caps_required "$repo" "$expected_registry_kind" "$file"; then
      caps_required=true
    elif [[ "$expected_artifact" != "unknown" ]]; then
      caps_required=true
    fi
    actual_version="$(extension_artifact_caps_version "$state_dir" \
      "$expected_registry_kind" "$caps_name")"
    open_rc=$?
    if [[ "$open_rc" -eq 2 ]]; then
      say "DRIFT: $key: capabilities file $caps_name is not a contained JSON object inside $artifact_dir"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    elif [[ "$open_rc" -ne 0 ]]; then
      if [[ "$caps_required" == "true" ]]; then
        say "DRIFT: $key: capabilities file $caps_name is missing"
        say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
        drift=$((drift + 1))
        continue
      fi
      actual_version="unknown"
    fi
    if [[ "$expected_rebuilt" == "false" ]]; then
      # Kept across an install that did not rebuild it: there is no build
      # provenance to prove it belongs to this checkout, so it cannot be
      # reported current just because its bytes are unchanged.
      say "LAGGING: $key: artifact was not rebuilt by the last install; its build provenance is unknown"
      say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if ! extension_version_is_absent "$actual_version" \
      && ! extension_version_is_absent "$expected_artifact" \
      && [[ "$actual_version" != "$expected_artifact" ]]; then
      # A sidecar that declares no version is not compared with the record here:
      # the no-version guard below names the registry baseline and the
      # install-wasm remedy, which is what the health component reports for the
      # same state (WI#1114). A record claiming a version must not turn a
      # stripped sidecar into a record-mismatch line with an empty version.
      say "DRIFT: $key: capabilities version $actual_version != recorded $expected_artifact"
      drift=$((drift + 1))
      continue
    fi
    # The recorded registry identity is never resolved into a path. A tenant
    # that names `../../../../etc/hostname` would otherwise make root's jq read
    # a file outside the checkout, and — when that file does not parse as a
    # manifest — leave the baseline unknown, which silently skips the lag leg
    # below and reports a stale build OK (WI#1115). A recorded name that is not
    # a bare registry token is drift, and the baseline comparison below still
    # runs: it must not depend on the tenant's field.
    local resolve_kind resolve_name registry_name_unsafe=0
    if [[ "$expected_registry_name" != "unknown" ]] \
      && ! extension_artifact_registry_name_is_safe "$expected_registry_name"; then
      say "DRIFT: $key: recorded registry_name '$(printf '%q' "$expected_registry_name")' is not a bare registry entry name"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      registry_name_unsafe=1
    fi
    # The recorded registry name can also be merely stale: records written
    # before the exact-first resolution name a `cavepony-tool` artifact
    # `cavepony`, which makes the baseline lookup unknown and disables both
    # baseline legs (WI#1106). The baseline identity is therefore re-resolved
    # from the installed file stem against the trusted checkout, and the record
    # never contributes to it.
    resolve_kind="$expected_registry_kind"
    [[ "$resolve_kind" == channels ]] || resolve_kind=tools
    resolve_name="$(extension_artifact_registry_name "$repo" "$resolve_kind" \
      "${file%.wasm}")"
    expected_registry_kind="$resolve_kind"
    expected_registry_name="unknown"
    if [[ -f "$repo/registry/$resolve_kind/$resolve_name.json" ]]; then
      expected_registry_name="$resolve_name"
    fi
    # The installed artifact's own declared version is compared with the
    # registry baseline shipped by the checkout, record or no record. Comparing
    # it with the record's artifact_version instead would be circular: that
    # field was copied from this same caps file at write time, and a record
    # would then suppress the only check that still catches a stale build.
    baseline="unknown"
    if [[ "$expected_registry_name" == "unknown" ]]; then
      # The lag leg depends on this identity, so an installed artifact the
      # checkout cannot resolve is not current: reporting it as unresolvable
      # keeps a stale build from hiding behind a record that names nothing.
      say "DRIFT: $key: no registry entry under $resolve_kind resolves installed artifact $file; its baseline cannot be compared"
      say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    baseline="$(extension_registry_version "$repo" "$expected_registry_kind" \
      "$expected_registry_name")"
    if extension_version_is_absent "$actual_version"; then
      # No declared version while the checkout ships a baseline: the artifact's
      # identity cannot be compared with anything trusted, so it is not current
      # (WI#1100). A stripped capabilities file must not read as healthy. The
      # predicate covers both shapes a missing version takes: the empty string
      # `extension_artifact_caps_version` prints and the `unknown` sentinel
      # (WI#1114). Keying on the sentinel alone let `{}` verify OK.
      if ! extension_version_is_absent "$baseline"; then
        say "DRIFT: $key: capabilities declare no version; cannot compare with registry baseline $baseline"
        say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>'"
        drift=$((drift + 1))
        continue
      fi
    elif ! extension_version_is_absent "$baseline" \
      && extension_version_is_older "$actual_version" "$baseline"; then
      say "LAGGING: $key: installed build $actual_version lags registry baseline $baseline"
      say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if [[ "$expected_release" != "unknown" && "$release" != "unknown" \
      && "$expected_release" != "$release" ]]; then
      say "LAGGING: $key: artifact built by release $expected_release; checkout is $release"
      say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if [[ "$expected_commit" != "unknown" && "$commit" != "unknown" \
      && "$expected_commit" != "$commit" ]]; then
      say "LAGGING: $key: artifact built from ${expected_commit:0:12}; checkout is ${commit:0:12}"
      say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>'"
      drift=$((drift + 1))
      continue
    fi
    if [[ "$expected_registry" != "unknown" ]]; then
      current_registry="$(extension_registry_version "$repo" "$expected_registry_kind" "$expected_registry_name")"
      if [[ "$current_registry" != "unknown" && "$expected_registry" != "$current_registry" ]]; then
        say "LAGGING: $key: installed against registry baseline $expected_registry; checkout expects $current_registry"
        say "  action: re-run 'lunarwing-mt-admin.sh refresh-extensions <tenant>' after a fresh build"
        drift=$((drift + 1))
        continue
      fi
    fi
    if [[ "$registry_name_unsafe" -eq 1 ]]; then
      # Already reported as drift above; an unsafe recorded registry identity
      # must never end the row with an OK.
      continue
    fi
    say "OK: $key ($actual_version)"
  done < <(jq -r '
    .artifacts // {} | to_entries[] |
    [.key, (.value.file // ""), (.value.sha256 // ""), (.value.release // "unknown"),
     (.value.source_commit // "unknown"), (.value.registry_version // "unknown"),
     (.value.artifact_version // "unknown"), (.value.registry_name // "unknown"),
     (.value.registry_kind // "unknown"),
     (if .value.rebuilt == false then "false" else "true" end)] |
    .[] | @base64
  ' "/proc/self/fd/$record_fd")
  extension_artifact_record_close "$record_fd"

  # An installed artifact the record does not mention must not become
  # invisible: the record is tenant-writable, and this check exists to prove
  # the installed set is current, not to vouch for the record with itself
  # (WI#1100). Enumerate the directories and report every unrecorded artifact.
  local dir wasm wasm_name
  for dir in tools channels; do
    artifact_dir="$(extension_artifact_dir "$state_dir" "$dir")"
    for wasm in "$artifact_dir"/*.wasm; do
      [[ -e "$wasm" || -L "$wasm" ]] || continue
      wasm_name="$(basename -- "$wasm")"
      [[ -z "${accounted_paths["$artifact_dir/$wasm_name"]+set}" ]] || continue
      say "UNRECORDED: ${wasm_name%.wasm}: installed artifact has no entry in the install record"
      say "  action: remove it if it is no longer built, or re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to record it"
      checked=$((checked + 1))
      drift=$((drift + 1))
    done
  done

  if [[ "$artifact_count" -eq 0 && "$drift" -eq 0 ]]; then
    # A valid record with an empty artifacts object means no extensions were
    # installed, not a stale artifact set. A corrupt record was rejected above.
    say "OK: the install record lists no artifacts (no extensions installed)"
    return 0
  fi
  if [[ "$checked" -lt "$artifact_count" ]]; then
    say "DRIFT: install record lists $artifact_count artifacts but only $checked have a recorded file"
    say "  action: re-run 'lunarwing-mt-admin.sh install-wasm <tenant>' to rewrite the record"
    drift=$((drift + 1))
  fi
  if [[ "$drift" -ne 0 ]]; then
    say "extension artifacts: $drift of $checked need a refresh (record release $release)"
    return 1
  fi
  say "extension artifacts: all $checked verified against release $release"
}

# Operator verb: verify the installed extensions of one tenant.
verify_extensions_tenant() {  # <name>
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  local state_dir repo
  state_dir="$(tenant_state_dir "$name")"
  repo="$(tenant_repo "$name")"
  [[ -d "$state_dir" ]] || die "tenant state directory not found: $state_dir"
  extension_artifacts_verify "$state_dir" "$repo"
}

# Operator verb: rebuild one tenant's extensions from its checkout and reinstall
# them, refreshing the provenance record even when no extension source changed
# (WI#1085). A daemon release transition does this through `build-tenant
# --with-wasm`, but a tenant that stays on one release still needs a periodic
# reinstall so its artifacts cannot strand on an older identity. Repeatable:
# only `.wasm` files, capabilities files and the record are replaced.
refresh_extensions_tenant() {  # <name>
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  local repo state_dir
  repo="$(tenant_repo "$name")"
  state_dir="$(tenant_state_dir "$name")"
  [[ -d "$state_dir" ]] || die "tenant state directory not found: $state_dir"
  [[ -d "$repo" ]] || die "tenant checkout not found: $repo"

  # Build and install under the same host-wide lock as build-tenant so a
  # periodic refresh cannot race a tenant build. The record write happens inside
  # install, so the lock is held through it.
  (
    local build_lock_fd
    _lw_lock_open_fd "$BUILD_LOCK" build_lock_fd \
      || die "failed to open build lock for extension refresh"
    flock -x "$build_lock_fd" || die "failed to acquire build lock for extension refresh"

    ensure_tenant_wasm_toolchain "$name" \
      || die "WASM toolchain incomplete for $name; installed artifacts were left unchanged"
    say "rebuilding WASM extensions for $name (unchanged sources are recompiled too) ..."
    local cargo_env="if [ -f \"\$HOME/.cargo/env\" ]; then . \"\$HOME/.cargo/env\"; else export PATH=\"\$HOME/.cargo/bin:\$PATH\"; fi;"
    _run_tenant_build "$name" \
      "$cargo_env cd '$repo' && CARGO_BUILD_JOBS=$BUILD_JOBS bash scripts/build-wasm-extensions.sh" \
      || die "WASM extension build failed for $name; installed artifacts were left unchanged"
    install_wasm_tenant "$name" built
    eval "exec $build_lock_fd>&-"
  ) || return 1

  extension_artifacts_verify "$state_dir" "$repo"
}

# Rebuild and reinstall every registered tenant's extensions, tolerating one
# tenant's failure so the rest still refresh. Returns nonzero if any failed.
refresh_extensions_all() {
  local names
  names="$(all_tenant_names)"
  if [[ -z "$names" ]]; then
    say "no tenants registered"
    return 0
  fi

  local failures=() name
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    say ""
    say "=== Refreshing extensions for tenant: $name ==="
    if ! ( set +e; refresh_extensions_tenant "$name" ); then
      failures+=("$name")
    fi
  done <<<"$names"

  if ((${#failures[@]} > 0)); then
    say "WARNING: extension refresh failed for: ${failures[*]}" >&2
    return 1
  fi
  return 0
}
