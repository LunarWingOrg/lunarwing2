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

if [[ -n "$PROJECT_PREFIX" ]]; then
    CHANGED_FILES=$(git -C "$REPO_ROOT" diff --name-only --relative="$PROJECT_PREFIX" "$BASE_REF...HEAD" -- "$PROJECT_PREFIX")
else
    CHANGED_FILES=$(git -C "$REPO_ROOT" diff --name-only "$BASE_REF...HEAD")
fi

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

# Extract JSON "wit_version" from the base branch copy of a file.
extract_json_wit_version_base() {
    local file="$1"
    git show "$BASE_REF:$(repo_file_path "$file")" 2>/dev/null | jq -r '.wit_version // empty' 2>/dev/null || true
}

# Return 0 when a sidecar WIT version $1 can load on a host at WIT $2, using
# the same rules as check_wit_version_compat(): same major, the same minor for
# 0.x, and never newer than the host. An absent declaration is a
# pre-versioning extension and is skipped.
wit_version_compatible() {
    local declared="$1"
    local host="$2"
    if [[ -z "$declared" ]]; then
        return 0
    fi
    [[ -n "$host" ]] || return 1

    local declared_major declared_minor host_major host_minor highest
    declared_major=${declared%%.*}
    declared_minor=${declared#*.}
    declared_minor=${declared_minor%%.*}
    host_major=${host%%.*}
    host_minor=${host#*.}
    host_minor=${host_minor%%.*}

    [[ "$declared_major" == "$host_major" ]] || return 1
    if [[ "$declared_major" == "0" && "$declared_minor" != "$host_minor" ]]; then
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
    local directory_changes
    directory_changes=$(printf '%s\n' "$CHANGED_FILES" | grep "^${source_dir}/" || true)
    [[ -n "$directory_changes" ]] || return 1

    local changed_file
    while IFS= read -r changed_file; do
        [[ "$changed_file" == *.capabilities.json ]] || return 1
    done <<< "$directory_changes"

    local capabilities_file
    capabilities_file=$(jq -r '.source.capabilities // empty' "$registry_file")
    [[ -n "$capabilities_file" ]] || return 1

    local new_caps old_caps new_wit old_wit
    new_caps=$(extract_json_version "${source_dir}/${capabilities_file}")
    old_caps=$(extract_json_version_base "${source_dir}/${capabilities_file}")
    new_wit=$(extract_json_wit_version "${source_dir}/${capabilities_file}")
    old_wit=$(extract_json_wit_version_base "${source_dir}/${capabilities_file}")

    [[ "$new_caps" == "$(extract_json_version "$registry_file")" && \
       "$new_wit" == "$(extract_json_wit_version "$registry_file")" ]] || return 1
    [[ "$old_caps" != "$new_caps" || "$old_wit" != "$new_wit" ]]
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

for registry_file in registry/tools/*.json registry/channels/*.json; do
    [[ -f "$registry_file" ]] || continue

    source_dir=$(jq -r '.source.dir // empty' "$registry_file")
    capabilities=$(jq -r '.source.capabilities // empty' "$registry_file")
    [[ -n "$source_dir" && -n "$capabilities" ]] || continue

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

    registry_wit=$(extract_json_wit_version "$registry_file")
    source_wit=$(extract_json_wit_version "$capabilities_path")
    if [[ "$registry_wit" != "$source_wit" ]]; then
        echo "  ERROR: ${registry_file} declares WIT '${registry_wit:-<none>}' but ${capabilities_path} declares '${source_wit:-<none>}'. The WIT pin must name the interface the shipped artifact was built against."
        ERRORS=$((ERRORS + 1))
    fi
done

if [[ $ERRORS -eq 0 ]]; then
    echo "  OK: every registry pin matches its source capabilities version."
fi

if [[ -z "$CHANGED_FILES" ]]; then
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

# Error when any shipped sidecar under $1 declares a WIT version the host at
# $2 cannot load. A 0.x minor WIT bump greens this gate otherwise, and every
# channel/tool then fails to start with WitVersionMismatch (WI#1077), so the
# bump must either stay loadable or rebuild the guests in the same change.
check_shipped_wit_compatibility() {
    local registry_dir="$1"
    local host_wit="$2"
    local registry_file source_dir capabilities capabilities_path declared
    for registry_file in "$registry_dir"/*.json; do
        [[ -f "$registry_file" ]] || continue
        source_dir=$(jq -r '.source.dir // empty' "$registry_file")
        capabilities=$(jq -r '.source.capabilities // empty' "$registry_file")
        [[ -n "$source_dir" && -n "$capabilities" ]] || continue
        capabilities_path="${source_dir}/${capabilities}"
        [[ -f "$capabilities_path" ]] || continue
        declared=$(extract_json_wit_version "$capabilities_path")
        if ! wit_version_compatible "$declared" "$host_wit"; then
            echo "  ERROR: ${capabilities_path} declares WIT '${declared}' but the host is moving to '${host_wit}'. Rebuild it against the new WIT and raise its wit_version before landing this bump."
            ERRORS=$((ERRORS + 1))
        fi
    done
}

# --- 1. WIT changes ----------------------------------------------------------

WIT_TOOL_CHANGED=false
WIT_CHANNEL_CHANGED=false

if echo "$CHANGED_FILES" | grep -qx 'wit/tool\.wit'; then
    WIT_TOOL_CHANGED=true
fi
if echo "$CHANGED_FILES" | grep -qx 'wit/channel\.wit'; then
    WIT_CHANNEL_CHANGED=true
fi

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

    if [[ -n "$NEW_VER" ]]; then
        check_shipped_wit_compatibility registry/tools "$NEW_VER"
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

    if [[ -n "$NEW_VER" ]]; then
        check_shipped_wit_compatibility registry/channels "$NEW_VER"
    fi
fi

if $WIT_TOOL_CHANGED || $WIT_CHANNEL_CHANGED; then
    echo ""
    echo "  WARNING: WIT interface changed. All published registry extensions should bump their versions for compatibility."
fi

# --- 2. Tool source changes ---------------------------------------------------

TOOL_NAMES=$(echo "$CHANGED_FILES" | sed -n 's|^tools-src/\([^/]*\)/.*|\1|p' | sort -u)

if [[ -n "$TOOL_NAMES" ]]; then
    echo ""
    echo "=== Tool source changes ==="
fi

for tool in $TOOL_NAMES; do
    SOURCE_DIR="tools-src/${tool}"
    echo ""
    echo "  --- ${SOURCE_DIR}/ changed ---"

    if ! REGISTRY_FILE=$(find_registry_file "registry/tools" "$SOURCE_DIR"); then
        echo "  ERROR: registry/tools entry with source.dir '${SOURCE_DIR}' is required."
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

# --- 3. Channel source changes ------------------------------------------------

CHANNEL_NAMES=$(echo "$CHANGED_FILES" | sed -n 's|^channels-src/\([^/]*\)/.*|\1|p' | sort -u)

if [[ -n "$CHANNEL_NAMES" ]]; then
    echo ""
    echo "=== Channel source changes ==="
fi

for channel in $CHANNEL_NAMES; do
    SOURCE_DIR="channels-src/${channel}"
    echo ""
    echo "  --- ${SOURCE_DIR}/ changed ---"

    if ! REGISTRY_FILE=$(find_registry_file "registry/channels" "$SOURCE_DIR"); then
        echo "  ERROR: registry/channels entry with source.dir '${SOURCE_DIR}' is required."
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
