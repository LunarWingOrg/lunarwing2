#!/usr/bin/env bash
set -euo pipefail

# CI script: check that version bumps accompany WIT or extension source changes.
# Exit 0 if all checks pass, exit 1 if any version wasn't bumped.

ERRORS=0

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
PROJECT_ROOT=$(cd "${SCRIPT_DIR}/.." && pwd)
REPO_ROOT=$(git -C "$PROJECT_ROOT" rev-parse --show-toplevel)
PROJECT_PREFIX=$(git -C "$PROJECT_ROOT" rev-parse --show-prefix)
PROJECT_PREFIX=${PROJECT_PREFIX%/}

cd "$PROJECT_ROOT"

if ! command -v jq >/dev/null 2>&1; then
    echo "ERROR: jq is required for registry version checks." >&2
    exit 2
fi

repo_file_path() {
    local file="$1"
    if [[ -n "$PROJECT_PREFIX" ]]; then
        printf '%s/%s' "$PROJECT_PREFIX" "$file"
    else
        printf '%s' "$file"
    fi
}

# --- Determine base branch and changed files ----------------------------------

BASE_BRANCH="${BASE_BRANCH:-}"
BASE_SHA="${BASE_SHA:-}"
CHANGE_LABELS="${CHANGE_LABELS:-}"

if [[ -n "$BASE_SHA" ]]; then
    if ! git -C "$REPO_ROOT" rev-parse --verify "$BASE_SHA^{commit}" >/dev/null 2>&1; then
        echo "Fetching base commit $BASE_SHA..."
        git -C "$REPO_ROOT" fetch origin "$BASE_SHA" --depth=1
    fi
    BASE_REF="$BASE_SHA"
    echo "Base commit: $BASE_REF"
else
    if [[ -z "$BASE_BRANCH" ]]; then
        remote_head=$(git -C "$REPO_ROOT" symbolic-ref --quiet --short refs/remotes/origin/HEAD 2>/dev/null || true)
        BASE_BRANCH=${remote_head#origin/}
    fi
    if [[ -z "$BASE_BRANCH" ]]; then
        if git -C "$REPO_ROOT" rev-parse --verify origin/master >/dev/null 2>&1; then
            BASE_BRANCH=master
        elif git -C "$REPO_ROOT" rev-parse --verify origin/main >/dev/null 2>&1; then
            BASE_BRANCH=main
        else
            echo "ERROR: set BASE_BRANCH or BASE_SHA to a valid comparison base." >&2
            exit 2
        fi
    fi

    BASE_REF="origin/${BASE_BRANCH}"
    echo "Base branch: $BASE_BRANCH"
    if ! git -C "$REPO_ROOT" rev-parse --verify "$BASE_REF^{commit}" >/dev/null 2>&1; then
        echo "Fetching $BASE_REF..."
        git -C "$REPO_ROOT" fetch origin "$BASE_BRANCH:refs/remotes/origin/$BASE_BRANCH" --depth=1
    fi
fi

# --- Skip mechanism -----------------------------------------------------------

if [[ ",${CHANGE_LABELS}," == *",skip-version-check,"* ]]; then
    if [[ "${ALLOW_VERSION_CHECK_SKIP:-0}" != "1" ]]; then
        echo "ERROR: skip-version-check requires maintainer-controlled ALLOW_VERSION_CHECK_SKIP=1." >&2
        exit 1
    fi
    echo "Authorized skip-version-check label detected - skipping all version checks."
    exit 0
fi

# Keep both sides of moves and literal filenames, including embedded newlines.
# Don't hide a failed Git command behind a process substitution.
changes=$(mktemp)
trap 'rm -f "$changes"' EXIT
git -C "$REPO_ROOT" diff --no-renames --name-only -z "$BASE_REF...HEAD" -- > "$changes"
mapfile -d '' -t repo_changes < "$changes"
project_paths=()
prefix=${PROJECT_PREFIX:+$PROJECT_PREFIX/}
for path in "${repo_changes[@]}"; do
    if [[ "$path" == "$prefix"* ]]; then
        project_paths+=("${path#"$prefix"}")
    fi
done

# A registered link may point directly to a tracked directory elsewhere in
# this checkout. Reject indirect links rather than silently overlooking a
# change to an intermediate link. Validate before opening any sidecar.
declare -A source_roots=()
map_source() {
    local source=$1 capabilities=$2 target resolved relative path
    resolved=$(realpath -e -- "$source") || return 1
    [[ "$resolved" == "$REPO_ROOT/"* && -d "$resolved" ]] || return 1
    relative=${resolved#"$REPO_ROOT/"}
    if [[ -L "$source" ]]; then
        target=$(readlink -- "$source") || return 1
        [[ "$target" != /* && "$source" == */* ]] || return 1
        [[ "$(realpath -ms -- "${source%/*}/$target")" == "$resolved" ]] || return 1
        [[ "$(git show "HEAD:$(repo_file_path "$source")")" == "$target" ]] || return 1
        for path in "${repo_changes[@]}"; do
            if [[ "$path" == "$relative/"* ]]; then
                project_paths+=("$source/${path#"$relative/"}")
            fi
        done
    else
        # Literal ../ lanes still participate in unconditional agreement.
        [[ "$(realpath -ms -- "$source")" == "$resolved" ]] || return 1
    fi
    [[ "$capabilities" != */* && ! -L "$resolved/$capabilities" ]] || return 1
    git -C "$REPO_ROOT" cat-file -e "HEAD:$relative/$capabilities" || return 1
    source_roots["$source"]=$relative
}

# --- Helper functions ---------------------------------------------------------

# Extract the version from a WIT package line like: package lunarwing:agent@1.2.3;
extract_wit_version() {
    local file="$1"
    if [[ ! -f "$file" ]]; then
        echo ""
        return
    fi
    sed -n 's/^[[:space:]]*package[[:space:]]\+[^@]*@\([0-9][0-9.]*[0-9]\)[[:space:]]*;.*/\1/p' "$file" \
        | head -n1
}

# Extract version from the base branch copy of a file
extract_wit_version_base() {
    local file="$1"
    git show "$BASE_REF:$(repo_file_path "$file")" 2>/dev/null \
        | sed -n 's/^[[:space:]]*package[[:space:]]\+[^@]*@\([0-9][0-9.]*[0-9]\)[[:space:]]*;.*/\1/p' \
        | head -n1 || true
}

# Extract a Rust string constant value: pub const NAME: &str = "value";
extract_rust_const() {
    local file="$1"
    local const_name="$2"
    if [[ ! -f "$file" ]]; then
        echo ""
        return
    fi
    sed -n "s/^.*${const_name}[[:space:]]*:[[:space:]]*&str[[:space:]]*=[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$file" \
        | head -n1
}

# Extract JSON "version" field using jq
extract_json_version() {
    local file="$1"
    if [[ ! -f "$file" ]]; then
        echo ""
        return
    fi
    jq -r '.version // empty' "$file" 2>/dev/null || true
}

# Extract JSON "version" from the base branch copy of a file
extract_json_version_base() {
    local file="$1"
    git show "$BASE_REF:$(repo_file_path "$file")" 2>/dev/null | jq -r '.version // empty' 2>/dev/null || true
}

# Extract JSON "wit_version" field using jq (empty when absent).
extract_json_wit_version() {
    local file="$1"
    if [[ ! -f "$file" ]]; then
        echo ""
        return
    fi
    jq -r '.wit_version // empty' "$file" 2>/dev/null || true
}

# Shipped WIT packages use stable numeric versions. Reject other forms
# explicitly instead of approximating prerelease or build-metadata ordering.
wit_version_compatible() {
    local declared="$1" host="$2" highest
    local stable='^(0|[1-9][0-9]*)[.](0|[1-9][0-9]*)[.](0|[1-9][0-9]*)$'
    [[ -z "$declared" ]] && return 0
    [[ "$declared" =~ $stable && "$host" =~ $stable ]] || return 1
    [[ "${declared%%.*}" == "${host%%.*}" ]] || return 1
    if [[ "$declared" == 0.* && "${declared%.*}" != "${host%.*}" ]]; then
        return 1
    fi
    highest=$(printf '%s\n%s\n' "$declared" "$host" | sort -V | tail -n1)
    [[ "$highest" == "$host" ]]
}

find_registry_file() {
    local registry_dir="$1"
    local source_dir="$2"
    local registry_file

    for registry_file in "$registry_dir"/*.json; do
        [[ -f "$registry_file" ]] || continue
        if [[ "$(jq -r '.source.dir // empty' "$registry_file" 2>/dev/null)" == "$source_dir" ]]; then
            printf '%s' "$registry_file"
            return 0
        fi
    done

    return 1
}

# Return 0 if $1 (new) is strictly greater than $2 (old) via sort -V, or old is empty.
version_was_bumped() {
    local new="$1"
    local old="$2"
    if [[ -z "$old" ]]; then
        # No prior version — treat as new, no bump required
        return 0
    fi
    if [[ -z "$new" ]]; then
        # Version was removed — that's a problem
        return 1
    fi
    if [[ "$new" == "$old" ]]; then
        return 1
    fi
    # Check new > old via sort -V
    local highest
    highest=$(printf '%s\n%s\n' "$new" "$old" | sort -V | tail -n1)
    [[ "$highest" == "$new" ]]
}

# Return 0 if every changed file under $1/ is a capabilities sidecar whose
# declared version and WIT pin were brought in line with the unchanged
# registry entry. Aligning a sidecar with an existing pin — including adding
# the `wit_version` an older sidecar omitted — is not a new release of that
# extension, so it must not demand yet another registry bump (WI#1077).
capabilities_alignment_only() {
    local source_dir="$1"
    local registry_file="$2"
    local path capabilities_file sidecar old_sidecar old_registry
    capabilities_file=$(jq -r '.source.capabilities // empty' "$registry_file")
    [[ -n "$capabilities_file" ]] || return 1
    sidecar="${source_dir}/${capabilities_file}"
    for path in "${project_paths[@]}"; do
        # A changed link itself is a release change, even if the only file
        # changed under its new target is a legitimate alignment (WI#1195).
        [[ "$path" != "$source_dir" ]] || return 1
        [[ "$path" != "$source_dir/"* || "$path" == "$sidecar" ]] || return 1
    done

    old_sidecar=$(git show "$BASE_REF:${source_roots[$source_dir]}/$capabilities_file") || return 1
    old_registry=$(git show "$BASE_REF:$(repo_file_path "$registry_file")") || return 1
    jq -e --argjson old "$old_registry" \
        '.version == $old.version and .wit_version == $old.wit_version and .source == $old.source' \
        "$registry_file" >/dev/null || return 1
    jq -e --argjson old "$old_sidecar" --slurpfile pin "$registry_file" '
        .version == $pin[0].version and .wit_version == $pin[0].wit_version
        and (.version != $old.version or .wit_version != $old.wit_version)
        and (del(.version, .wit_version) == ($old | del(.version, .wit_version)))
    ' "$sidecar" >/dev/null
}

# --- 0. Registry/source build-identity agreement ------------------------------
#
# `version` in a registry manifest is the release pin for the extension built
# from `source.dir`. Install copies the source capabilities sidecar verbatim,
# so a source capabilities file with a stale `version` makes every rebuilt
# guest report the old build identity: `needs_upgrade` and the startup
# stale-build audit compare against the pin and keep flagging it, and the
# warning can never be cleared by reinstalling. Every channel manifest had
# drifted ahead of its source capabilities while every tool matched (WI#1077),
# so check the agreement unconditionally rather than only for changed dirs.
#
# `wit_version` is the companion pin: it must name the WIT interface the
# shipped artifact was built against, so the registry cannot claim a contract
# the sidecar does not declare (and vice versa).

echo ""
echo "=== Registry/source build-identity agreement ==="

tool_host_wit=$(extract_rust_const "src/tools/wasm/mod.rs" "WIT_TOOL_VERSION")
channel_host_wit=$(extract_rust_const "src/tools/wasm/mod.rs" "WIT_CHANNEL_VERSION")
for registry_file in registry/tools/*.json registry/channels/*.json; do
    [[ -f "$registry_file" ]] || continue

    source_dir=$(jq -r '.source.dir // empty' "$registry_file")
    capabilities=$(jq -r '.source.capabilities // empty' "$registry_file")
    [[ -n "$source_dir" && -n "$capabilities" ]] || continue
    if ! map_source "$source_dir" "$capabilities"; then
        echo "  ERROR: ${registry_file} requires a direct, tracked source and sidecar inside the repository: ${source_dir}/${capabilities}." >&2
        exit 1
    fi

    registry_version=$(extract_json_version "$registry_file")
    capabilities_path="${source_dir}/${capabilities}"

    if [[ ! -f "$capabilities_path" ]]; then
        echo "  ERROR: ${registry_file} points at missing ${capabilities_path}."
        ERRORS=$((ERRORS + 1))
        continue
    fi

    source_version=$(extract_json_version "$capabilities_path")
    if [[ -z "$registry_version" || "$source_version" != "$registry_version" ]]; then
        echo "  ERROR: ${registry_file} pins '${registry_version:-<missing>}' but ${capabilities_path} declares '${source_version:-<missing>}'. Install copies the sidecar verbatim, so a rebuild would still report the old build identity."
        ERRORS=$((ERRORS + 1))
    fi

    if ! jq -e '.wit_version == null or (.wit_version | type == "string" and length > 0)' "$registry_file" "$capabilities_path" | awk '$0 != "true" { bad=1 } END { exit (bad || NR != 2) }'; then
        echo "  ERROR: ${registry_file} and ${capabilities_path} must declare WIT as a non-empty string when present."
        ERRORS=$((ERRORS + 1))
        continue
    fi
    host_wit="$tool_host_wit"
    [[ "$registry_file" != registry/channels/* ]] || host_wit="$channel_host_wit"
    registry_wit=$(extract_json_wit_version "$registry_file")
    source_wit=$(extract_json_wit_version "$capabilities_path")
    if [[ "$registry_wit" != "$source_wit" ]]; then
        echo "  ERROR: ${registry_file} declares WIT '${registry_wit:-<none>}' but ${capabilities_path} declares '${source_wit:-<none>}'. The WIT pin must name the interface the shipped artifact was built against."
        ERRORS=$((ERRORS + 1))
    fi
    if ! wit_version_compatible "$source_wit" "$host_wit"; then
        echo "  ERROR: ${capabilities_path} declares WIT '${source_wit}' but the host supports '${host_wit}'."
        ERRORS=$((ERRORS + 1))
    fi
done

if [[ $ERRORS -eq 0 ]]; then
    echo "  OK: every registry pin matches its source capabilities version."
fi

if [[ ${#project_paths[@]} -eq 0 ]]; then
    echo "No changed files detected. Nothing else to check."
    # The agreement loop above runs unconditionally, so it can have recorded
    # errors even though nothing under this project prefix changed. Honour them
    # here instead of exiting 0 past a red ERROR line (WI#1077).
    if [[ $ERRORS -gt 0 ]]; then
        echo "FAILED: ${ERRORS} version check(s) did not pass. See errors above."
        exit 1
    fi
    exit 0
fi

# --- 1. WIT changes ----------------------------------------------------------

WIT_TOOL_CHANGED=false
WIT_CHANNEL_CHANGED=false

declare -A changed_sources=()
for path in "${project_paths[@]}"; do
    case "$path" in
        wit/tool.wit) WIT_TOOL_CHANGED=true ;;
        wit/channel.wit) WIT_CHANNEL_CHANGED=true ;;
        tools-src/*|channels-src/*)
            # A source link is a file in Git, with no trailing slash.
            name=${path#*/}
            source_dir="${path%%/*}/${name%%/*}"
            if [[ "$path" == "$source_dir/"* || -L "$source_dir" || -n "${source_roots[$source_dir]+x}" ]]; then
                changed_sources["$source_dir"]=1
            fi
            ;;
    esac
done

if $WIT_TOOL_CHANGED; then
    echo ""
    echo "=== wit/tool.wit changed ==="

    NEW_VER=$(extract_wit_version "wit/tool.wit")
    OLD_VER=$(extract_wit_version_base "wit/tool.wit")
    echo "  WIT package version: ${OLD_VER:-<none>} -> ${NEW_VER:-<missing>}"

    if ! version_was_bumped "${NEW_VER}" "${OLD_VER}"; then
        echo "  ERROR: wit/tool.wit package version was not bumped (${OLD_VER} -> ${NEW_VER:-<missing>})."
        ERRORS=$((ERRORS + 1))
    else
        echo "  OK: WIT package version bumped."
    fi

    # Check WIT_TOOL_VERSION constant matches
    CONST_VER=$(extract_rust_const "src/tools/wasm/mod.rs" "WIT_TOOL_VERSION")
    if [[ -n "$NEW_VER" && "$CONST_VER" != "$NEW_VER" ]]; then
        echo "  ERROR: WIT_TOOL_VERSION in src/tools/wasm/mod.rs is '${CONST_VER}' but wit/tool.wit has '${NEW_VER}'. They must match."
        ERRORS=$((ERRORS + 1))
    elif [[ -n "$NEW_VER" ]]; then
        echo "  OK: WIT_TOOL_VERSION matches wit/tool.wit."
    fi

fi

if $WIT_CHANNEL_CHANGED; then
    echo ""
    echo "=== wit/channel.wit changed ==="

    NEW_VER=$(extract_wit_version "wit/channel.wit")
    OLD_VER=$(extract_wit_version_base "wit/channel.wit")
    echo "  WIT package version: ${OLD_VER:-<none>} -> ${NEW_VER:-<missing>}"

    if ! version_was_bumped "${NEW_VER}" "${OLD_VER}"; then
        echo "  ERROR: wit/channel.wit package version was not bumped (${OLD_VER} -> ${NEW_VER:-<missing>})."
        ERRORS=$((ERRORS + 1))
    else
        echo "  OK: WIT package version bumped."
    fi

    # Check WIT_CHANNEL_VERSION constant matches
    CONST_VER=$(extract_rust_const "src/tools/wasm/mod.rs" "WIT_CHANNEL_VERSION")
    if [[ -n "$NEW_VER" && "$CONST_VER" != "$NEW_VER" ]]; then
        echo "  ERROR: WIT_CHANNEL_VERSION in src/tools/wasm/mod.rs is '${CONST_VER}' but wit/channel.wit has '${NEW_VER}'. They must match."
        ERRORS=$((ERRORS + 1))
    elif [[ -n "$NEW_VER" ]]; then
        echo "  OK: WIT_CHANNEL_VERSION matches wit/channel.wit."
    fi

fi

if $WIT_TOOL_CHANGED || $WIT_CHANNEL_CHANGED; then
    echo ""
    echo "  WARNING: WIT interface changed. All published registry extensions should bump their versions for compatibility."
fi

# --- 2. Tool and channel source changes ---------------------------------------
for SOURCE_DIR in "${!changed_sources[@]}"; do
    registry_dir="registry/${SOURCE_DIR%%-src/*}"
    echo ""
    echo "  --- ${SOURCE_DIR}/ changed ---"

    if ! REGISTRY_FILE=$(find_registry_file "$registry_dir" "$SOURCE_DIR"); then
        echo "  ERROR: ${registry_dir} entry with source.dir '${SOURCE_DIR}' is required."
        ERRORS=$((ERRORS + 1))
        continue
    fi

    NEW_VER=$(extract_json_version "$REGISTRY_FILE")
    OLD_VER=$(extract_json_version_base "$REGISTRY_FILE")

    echo "  Registry version: ${OLD_VER:-<none>} -> ${NEW_VER:-<missing>}"

    if [[ "$NEW_VER" == "$OLD_VER" ]] && capabilities_alignment_only "$SOURCE_DIR" "$REGISTRY_FILE"; then
        echo "  OK: registry pin unchanged; only the capabilities metadata was aligned to it."
        continue
    fi

    if ! version_was_bumped "${NEW_VER}" "${OLD_VER}"; then
        echo "  ERROR: ${REGISTRY_FILE} version was not bumped (${OLD_VER} -> ${NEW_VER:-<missing>}). Bump the version when changing ${SOURCE_DIR}/."
        ERRORS=$((ERRORS + 1))
    else
        echo "  OK: version bumped."
    fi
done

# --- Summary ------------------------------------------------------------------

echo ""
if [[ $ERRORS -gt 0 ]]; then
    echo "FAILED: ${ERRORS} version check(s) did not pass. See errors above."
    exit 1
else
    echo "All version checks passed."
    exit 0
fi
