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

# Repository path of a registry source directory: the project-relative path,
# with directory symlinks (the linked WeeChat, DarkIRC and Gotify extensions,
# WI#1195) resolved to their real location outside the project prefix.
source_repo_path() {
    local source_dir="$1"
    local resolved
    resolved=$(cd "$source_dir" 2>/dev/null && pwd -P) || resolved=""
    if [[ -z "$resolved" ]]; then
        # Deleted or dangling link: keep the literal project-relative path.
        printf '%s' "$source_dir"
        return
    fi
    printf '%s' "${resolved#"$REPO_ROOT"/}"
}

# Repository path of any project-relative file, prefix-aware, without
# touching the filesystem.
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

# Registry `source.dir` entries for linked extensions (WeeChat, DarkIRC,
# Gotify) live behind directory symlinks under `ic/`, and the prefix-scoped
# diff above cannot see changes to their repository targets outside `ic/`
# (WI#1195). Re-scan the unscoped diff for those targets and inject the
# logical source paths so the bump checks below select the linked extensions
# exactly like the in-tree ones.
#
# Repointed links (WI#1195): the symlink blob at the registered source path
# changed, so the extension must stay selected even when the delta carries
# no file under its new target yet — the old target's files vanish while the
# new side carries files never scanned before.
REPOINTED_SOURCES=""
LINKED_ALL=""
if [[ -n "$PROJECT_PREFIX" ]]; then
    LINKED_ALL=$(git -C "$REPO_ROOT" diff --name-only "$BASE_REF...HEAD")
fi
is_repointed() {
    local linked_source="$1"
    if [[ -n "$PROJECT_PREFIX" ]]; then
        # The merge-base diff can drop the symlink blob change itself (the
        # link is a tree entry the scoped path filter excludes), so compare
        # the registered path directly against the base tree instead.
        local base_blob head_blob
        base_blob=$(git -C "$REPO_ROOT" rev-parse --verify --quiet "$BASE_REF:$(repo_file_path "$linked_source")" 2>/dev/null || true)
        head_blob=$(git -C "$REPO_ROOT" rev-parse --verify --quiet "HEAD:$(repo_file_path "$linked_source")" 2>/dev/null || true)
        [[ -n "$base_blob" && -n "$head_blob" && "$base_blob" != "$head_blob" ]]
    else
        echo "$CHANGED_FILES" | grep -Fxq "$linked_source"
    fi
}
for linked_registry in registry/tools/*.json registry/channels/*.json; do
    [[ -f "$linked_registry" ]] || continue
    linked_source=$(jq -r '.source.dir // empty' "$linked_registry")
    [[ -n "$linked_source" ]] || continue
    [[ -L "$linked_source" ]] || continue
    if is_repointed "$linked_source"; then
        REPOINTED_SOURCES+="${linked_source}"$'\n'
    fi
done

if [[ -n "$PROJECT_PREFIX" ]]; then
    LINKED_CHANGES=""
    for linked_registry in registry/tools/*.json registry/channels/*.json; do
        [[ -f "$linked_registry" ]] || continue
        linked_source=$(jq -r '.source.dir // empty' "$linked_registry")
        [[ -n "$linked_source" ]] || continue
        linked_repo_dir=$(source_repo_path "$linked_source")
        # Only sources behind a real filesystem redirect need mapping: the
        # prefix-scoped diff cannot see through symlinks. A source that
        # merely uses `..` while staying a real directory (e.g.
        # ../outside-lane/outside) is still covered by the scoped diff, so
        # mapping it again would double-count its changes.
        [[ -L "$linked_source" ]] || continue
        if printf '%s\n' "$REPOINTED_SOURCES" | grep -Fxq "$linked_source"; then
            # The link moved to a new target: files the diff now attributes
            # to it are part of this delta even though the merge-base diff
            # can hide them behind the symlink blob change (WI#1195). Map
            # both directions of the move: deletions from the old target and
            # additions under the new one.
            while IFS= read -r linked_path; do
                [[ "$linked_path" == "$linked_repo_dir"/* ]] || continue
                LINKED_CHANGES+="${linked_source}/${linked_path#"$linked_repo_dir"/}"$'\n'
            done <<< "$LINKED_ALL"
            if [[ -d "$linked_repo_dir" ]]; then
                while IFS= read -r linked_path; do
                    LINKED_CHANGES+="${linked_source}/${linked_path}"$'\n'
                done < <(git -C "$REPO_ROOT" ls-files -- "$linked_repo_dir")
            fi
            continue
        fi
        while IFS= read -r linked_path; do
            [[ "$linked_path" == "$linked_repo_dir"/* ]] || continue
            LINKED_CHANGES+="${linked_source}/${linked_path#"$linked_repo_dir"/}"$'\n'
        done <<< "$LINKED_ALL"
    done
    if [[ -n "$LINKED_CHANGES" ]]; then
        CHANGED_FILES=$(printf '%s\n%s\n' "$CHANGED_FILES" "$LINKED_CHANGES" | grep -v '^$' | sort -u)
    fi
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

# Return 0 when the diff repointed the given linked source at a new target:
# the symlink blob changed and the new side carries files never scanned
# before, so the extension must be selected even without file-level deltas
# under the old target (WI#1195).
linked_source_repointed() {
    local source_dir="$1"
    printf '%s\n' "$REPOINTED_SOURCES" | grep -Fxq "$source_dir"
}

# Return 0 if every changed file under $1/ is a capabilities sidecar whose
# declared version and WIT pin were brought in line with the unchanged
# registry entry. Aligning a sidecar with an existing pin — including adding
# the `wit_version` an older sidecar omitted — is not a new release of that
# extension, so it must not demand yet another registry bump (WI#1077).
capabilities_alignment_only() {
    local source_dir="$1"
    local registry_file="$2"
    local directory_changes capabilities_file sidecar old_sidecar old_registry
    directory_changes=$(printf '%s\n' "$CHANGED_FILES" | grep -F "${source_dir}/" || true)
    capabilities_file=$(jq -r '.source.capabilities // empty' "$registry_file")
    [[ -n "$capabilities_file" ]] || return 1
    sidecar="${source_dir}/${capabilities_file}"
    [[ "$directory_changes" == "$sidecar" ]] || return 1

    # Git cannot resolve a blob through a directory symlink in a commit tree,
    # so for linked sources read the base sidecar through its resolved
    # repository path and fall back to the literal project-relative path
    # (WI#1195 / run 751).
    old_sidecar=$(git show "$BASE_REF:$(source_repo_path "$source_dir")/${capabilities_file}") \
        || old_sidecar=$(git show "$BASE_REF:$(repo_file_path "$sidecar")") \
        || return 1
    old_registry=$(git show "$BASE_REF:$(repo_file_path "$registry_file")") || return 1
    jq -e --argjson old "$old_registry"         '.version == $old.version and .wit_version == $old.wit_version' "$registry_file" >/dev/null || return 1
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

# --- 2. Tool source changes ---------------------------------------------------

TOOL_NAMES=$(echo "$CHANGED_FILES" | sed -n 's|^tools-src/\([^/]*\)/.*|\1|p' | sort -u)

# A repointed linked tool must stay selected even when the delta carries no
# file under its new target yet (WI#1195).
if [[ -n "$REPOINTED_SOURCES" ]]; then
    while IFS= read -r repointed_dir; do
        [[ "$repointed_dir" == tools-src/* ]] || continue
        TOOL_NAMES=$(printf '%s\n%s\n' "$TOOL_NAMES" "${repointed_dir#tools-src/}" | grep -v '^$' | sort -u)
    done <<< "$REPOINTED_SOURCES"
fi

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

# A repointed linked channel must stay selected the same way (WI#1195).
if [[ -n "$REPOINTED_SOURCES" ]]; then
    while IFS= read -r repointed_dir; do
        [[ "$repointed_dir" == channels-src/* ]] || continue
        CHANNEL_NAMES=$(printf '%s\n%s\n' "$CHANNEL_NAMES" "${repointed_dir#channels-src/}" | grep -v '^$' | sort -u)
    done <<< "$REPOINTED_SOURCES"
fi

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
