#!/usr/bin/env bash
# WI#997: inttest checkouts run cargo with CARGO_HOME=<checkout>/.cargo, so the
# cargo-deny advisory database and cargo's git checkouts end up inside the
# checkout. Each of those directories is a git repository, which means a
# blanket `git add -A` staged them as embedded repositories (mode 160000
# gitlinks) in !2905 and !2920. The root .gitignore must keep them out while
# leaving the tracked .cargo/config.toml alone.
set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)
ignore_file="$repo_root/.gitignore"

FIXTURE=$(mktemp -d "${TMPDIR:-/tmp}/gitignore-cargo-caches.XXXXXX")
trap 'rm -rf "$FIXTURE"' EXIT

failures=0
passes=0

pass() {
    printf 'PASS: %s\n' "$1"
    passes=$((passes + 1))
}

fail() {
    printf 'FAIL: %s\n      %s\n' "$1" "$2"
    failures=$((failures + 1))
}

assert_eq() {
    local label="$1"
    local actual="$2"
    local expected="$3"
    if [[ "$actual" == "$expected" ]]; then
        pass "$label"
    else
        fail "$label" "got [$actual], expected [$expected]"
    fi
}

assert_contains() {
    local label="$1"
    local haystack="$2"
    local needle="$3"
    if grep -qF -- "$needle" <<<"$haystack"; then
        pass "$label"
    else
        fail "$label" "missing [$needle]"
    fi
}

assert_absent() {
    local label="$1"
    local haystack="$2"
    local needle="$3"
    if grep -qF -- "$needle" <<<"$haystack"; then
        fail "$label" "unexpected [$needle]"
    else
        pass "$label"
    fi
}

# No staged path may live under the ignored cargo-cache prefix.
assert_no_staged_prefix() {
    local label="$1"
    local listing="$2"
    local prefix="$3"
    local path hit=''
    while IFS= read -r path; do
        [[ -z "$path" ]] && continue
        if [[ "$path" == "$prefix"* ]]; then
            hit="$path"
            break
        fi
    done <<<"$listing"
    if [[ -n "$hit" ]]; then
        fail "$label" "staged [$hit]"
    else
        pass "$label"
    fi
}

# Scratch checkout shaped like an inttest run: cargo caches as nested git
# repositories next to the tracked .cargo/config.toml.
make_checkout() {
    local dir="$1"
    local nested

    mkdir -p "$dir"
    cp "$ignore_file" "$dir/.gitignore"
    git -C "$dir" init -q

    mkdir -p "$dir/.cargo"
    printf '[profile.dev]\ndebug = "line-tables-only"\n' >"$dir/.cargo/config.toml"

    for nested in \
        '.cargo/advisory-dbs/advisory-db-0123456789ab' \
        '.cargo/git/checkouts/monty-0000000/5c7cf2b' \
        '.cargo/git/checkouts/ruff-1111111/6ded4be' \
        '.cargo/git/checkouts/sherpa-rs-2222222/857bedd' \
        '.cargo/git/db/monty-0000000' \
        '.cargo/registry/index/index.crates.io-33333333' \
        '.cargo/registry/src/index.crates.io-33333333/serde-1.0.0'; do
        # Each cache directory is a real git repository with a checked-out
        # commit, which is what makes `git add -A` stage a 160000 entry.
        init_nested_repo "$dir/$nested"
    done
}

init_nested_repo() {
    local repo="$1"
    mkdir -p "$repo"
    git -C "$repo" init -q
    printf 'cache\n' >"$repo/CACHED"
    git -C "$repo" add CACHED
    git -C "$repo" -c user.name=cargo -c user.email=cargo@example.invalid \
        commit -q -m 'cargo cache'
}

gitlink_paths() {
    git -C "$1" ls-files --stage | awk '$1 == "160000" { print $4 }'
}

printf '%s\n' '=== root .gitignore keeps cargo caches out of a blanket git add -A ==='

# The rule the harness must be exercising is present in the real .gitignore.
ignore_text=$(cat "$ignore_file")
assert_contains 'ignores the cargo-deny advisory database' "$ignore_text" '.cargo/advisory-dbs/'
assert_contains 'ignores cargo git checkouts' "$ignore_text" '.cargo/git/'
assert_contains 'ignores the cargo registry cache' "$ignore_text" '.cargo/registry/'

# Working tree: the ignored paths are matched, the tracked config is not.
for path in \
    '.cargo/advisory-dbs/advisory-db-0123456789ab' \
    '.cargo/git/checkouts/monty-0000000/5c7cf2b' \
    '.cargo/registry/src/index.crates.io-33333333/serde-1.0.0'; do
    if git -C "$repo_root" check-ignore -q -- "$path"; then
        pass "real checkout ignores $path"
    else
        fail "real checkout ignores $path" 'path is not ignored'
    fi
done
if git -C "$repo_root" check-ignore -q -- .cargo/config.toml; then
    fail 'tracked .cargo/config.toml stays trackable' 'path is ignored'
else
    pass 'tracked .cargo/config.toml stays trackable'
fi
assert_eq 'only .cargo/config.toml is tracked under .cargo' \
    "$(git -C "$repo_root" ls-files -- .cargo)" '.cargo/config.toml'
assert_eq 'no cargo-cache gitlinks are tracked in this checkout' \
    "$(git -C "$repo_root" ls-files --stage -- '.cargo/advisory-dbs' '.cargo/git' '.cargo/registry' | awk '$1 == "160000" { count++ } END { print count + 0 }')" '0'

# Fixture: git add -A stages the tracked config and none of the nested repos.
protected="$FIXTURE/checkout"
make_checkout "$protected"
protected_warnings=$(git -C "$protected" add -A 2>&1 >/dev/null || true)
assert_absent 'git add -A reports no embedded repositories' "$protected_warnings" 'adding embedded git repository'
staged=$(git -C "$protected" diff --cached --name-only)
assert_contains 'git add -A stages .cargo/config.toml' "$staged" '.cargo/config.toml'
assert_no_staged_prefix 'git add -A skips the advisory database' "$staged" '.cargo/advisory-dbs/'
assert_no_staged_prefix 'git add -A skips cargo git checkouts' "$staged" '.cargo/git/'
assert_no_staged_prefix 'git add -A skips the cargo registry cache' "$staged" '.cargo/registry/'
assert_eq 'git add -A stages no gitlinks' "$(gitlink_paths "$protected")" ''

# Control: without the three rules the same checkout stages the gitlinks, so
# this harness would have caught the !2905 / !2920 regression.
control="$FIXTURE/checkout-control"
make_checkout "$control"
grep -vE '^\.cargo/(advisory-dbs|git|registry)/$' "$ignore_file" >"$control/.gitignore"
assert_contains 'control ignores file keeps unrelated rules' "$(cat "$control/.gitignore")" 'target/'
assert_absent 'control ignores file drops the cargo cache rules' "$(cat "$control/.gitignore")" '.cargo/git/'
control_warnings=$(git -C "$control" add -A 2>&1 >/dev/null || true)
assert_contains 'control hits the embedded-repository warning' "$control_warnings" 'adding embedded git repository'
control_gitlinks=$(gitlink_paths "$control")
assert_contains 'control stages an advisory-database gitlink' "$control_gitlinks" '.cargo/advisory-dbs/'
assert_contains 'control stages a cargo git checkout gitlink' "$control_gitlinks" '.cargo/git/'
assert_contains 'control stages a cargo registry gitlink' "$control_gitlinks" '.cargo/registry/'

printf '\n%d passed, %d failed\n' "$passes" "$failures"
[[ "$failures" -eq 0 ]]
