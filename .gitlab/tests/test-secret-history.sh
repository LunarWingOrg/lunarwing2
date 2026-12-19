#!/usr/bin/env bash
# Real-scanner regression harness for the advisory history scan (WI#1238).
#
# Runs the pinned Gitleaks against synthetic repositories so scanner or
# isolation regressions surface here instead of on the next schedule. The
# scan is advisory: its non-zero findings status must stay non-zero (so the
# scheduled job reports history) and a shallow or unreachable-coverage run
# must never look clean.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
scan_script="$script_dir/../scripts/scan-secret-history.sh"
gitleaks_bin="${GITLEAKS_BIN:-gitleaks}"
if ! command -v "$gitleaks_bin" >/dev/null 2>&1; then
    printf 'secret-history test: %s is not on PATH\n' "$gitleaks_bin" >&2
    exit 2
fi

temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT

secret="sk_"
secret+="live_"
secret+="aB3dE5fG7hJ9kL1mN3pQ5rS7"

commit_fixture() {
    local repo=$1 message=$2
    git -C "$repo" -c "user.name=SweetieBot (autonomous)" \
        -c "user.email=sweetiebot@lunarwing.org" \
        -c commit.gpgsign=false -c core.hooksPath=/dev/null \
        commit -qm "$message"
}

assert_redacted() {
    local log=$1
    if grep -Fq -- "$secret" "$log"; then
        printf 'secret-history test: scanner output was not fully redacted\n' >&2
        return 1
    fi
}

# The script fetches from `origin`, so every fixture is cloned from a bare
# remote rather than scanned in place. Publishing also points the remote's
# HEAD at the pushed branch, otherwise later clones check out the bare
# repository's empty default branch instead of the fixture history.
make_remote() {
    local remote=$1
    git init -q --bare "$remote"
}

publish() {
    local repo=$1 remote=$2
    git -C "$repo" push -q origin HEAD:refs/heads/main
    git -C "$remote" symbolic-ref HEAD refs/heads/main
}

run_scan() {
    local repo=$1 expected=$2 label=$3 log=$4 rc
    if (cd "$repo" && bash "$scan_script") >"$log" 2>&1; then
        rc=0
    else
        rc=$?
    fi
    assert_redacted "$log"
    if [[ $rc -ne $expected ]]; then
        printf 'secret-history test: %s returned %s, expected %s\n' \
            "$label" "$rc" "$expected" >&2
        return 1
    fi
}

# Case 1: history with no secret at all is clean.
clean_remote="$temporary/clean.git"
make_remote "$clean_remote"
clean="$temporary/clean"
git clone -q "$clean_remote" "$clean"
git -C "$clean" config user.name "SweetieBot (autonomous)"
git -C "$clean" config user.email "sweetiebot@lunarwing.org"
printf 'nothing to see\n' >"$clean/fixture.txt"
git -C "$clean" add fixture.txt
commit_fixture "$clean" "clean fixture"
publish "$clean" "$clean_remote"
run_scan "$clean" 0 "clean history" "$temporary/clean.log"

# Case 2: a secret committed and then removed from the tree is still history,
# and the current-tree gate cannot see it — this is the WI#1238 exposure.
leak_remote="$temporary/leak.git"
make_remote "$leak_remote"
leak="$temporary/leak"
git clone -q "$leak_remote" "$leak"
git -C "$leak" config user.name "SweetieBot (autonomous)"
git -C "$leak" config user.email "sweetiebot@lunarwing.org"
printf 'token = "%s"\n' "$secret" >"$leak/leaked.txt"
git -C "$leak" add leaked.txt
commit_fixture "$leak" "commit a synthetic secret"
git -C "$leak" rm -q leaked.txt
commit_fixture "$leak" "remove it from the tree"
publish "$leak" "$leak_remote"
if [[ -e "$leak/leaked.txt" ]]; then
    printf 'secret-history test: fixture still holds the secret in its tree\n' >&2
    exit 1
fi
run_scan "$leak" 1 "removed-from-tree historical finding" "$temporary/leak.log"

# Case 3: a shallow checkout cannot cover history and must fail closed rather
# than report a partial scan as clean.
shallow="$temporary/shallow"
git clone -q --depth 1 "file://$leak_remote" "$shallow"
run_scan "$shallow" 2 "shallow checkout" "$temporary/shallow.log"

# Case 4: an unreachable remote leaves coverage incomplete; a clean result
# over partial coverage must not be reported as clean.
unreachable="$temporary/unreachable"
git clone -q "$clean_remote" "$unreachable"
git -C "$unreachable" remote set-url origin "$temporary/does-not-exist.git"
run_scan "$unreachable" 2 "incomplete ref coverage" "$temporary/unreachable.log"

printf 'secret-history: 4 regression tests passed\n'
