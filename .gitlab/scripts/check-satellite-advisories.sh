#!/usr/bin/env bash
# Advisory and bans sweep over EVERY manifest root with a committed Cargo.lock.
#
# The main cargo-deny job (.gitlab/scripts/cargo-deny-check.sh) gates the ic
# workspace. This sweep makes the release-audit claim "every committed
# lockfile is clean" reproducible from the tree (MR !1371 review A5): it
# discovers each tracked Cargo.lock via git, and runs the same pinned
# cargo-deny binary with the shared ic/deny.toml policy over every root —
# ic satellites (bridges, channels-src, tools-src, openclaw-ports, fixtures,
# unix-socket-client) and the root-level workers/sidecars alike. A new
# satellite root is picked up automatically; removing one shrinks the sweep.
#
# Scope includes advisories and bans (WI#418 IS-1): the ID-keyed ignores
# require the same version/parent restrictions in every manifest root.
# Licenses/sources policy stays with the ic workspace gate. cargo-deny cannot
# audit the manifest-less pebble4lunarwing/upstream lock, so WI#626 scans that
# file directly with pinned cargo-audit after the manifest roots. It reuses
# cargo-deny's advisory checkout with no second fetch and denies vulnerability
# and unsound findings. Yanked-crate denial is best effort: --no-fetch limits
# it to the existing crates.io index cache, so the status line reports every
# inconclusive crate check and whether the index cache was unavailable.
# verify_upstream_lock.py still independently gates the reviewed override
# digest and package delta.
#
# WI#1044: a github.com outage during the advisory-db fetch used to red a root
# outright. Each root now gets one bounded attempt and, if that attempt failed
# with an advisory-db fetch diagnostic, one --offline retry against the cached
# advisory-db. An offline verdict is labelled in the per-root line and in the
# summary so a stale cache is never silently reported as a fresh fetch. When
# the retry also fails (or the fetch never reached the network) the root fails
# as before. A root that fails for any other reason is never retried, so a real
# advisory verdict keeps its cost. cargo-deny's --offline is global (it is a
# cargo global flag), so it must precede the `deny` subcommand.
set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)

if ! command -v taskset >/dev/null 2>&1; then
    echo "ERROR: taskset is required for bounded Cargo execution" >&2
    exit 1
fi

if ! command -v timeout >/dev/null 2>&1; then
    echo "ERROR: timeout is required to bound the advisory-db fetch" >&2
    exit 1
fi

# Matches the decisive cargo-deny diagnostic for a dead advisory-db fetch, e.g.
#   failed to fetch advisory database https://github.com/RustSec/advisory-db ...
#   fatal: unable to access 'https://github.com/RustSec/advisory-db/': ...
fetch_failure_re='failed to fetch advisory database|unable to access .*advisory-db'

deny_bin="cargo-deny"
if [[ -x "$repo_root/.ci-bin/cargo-deny" ]]; then
    deny_bin="$repo_root/.ci-bin/cargo-deny"
fi

audit_bin="cargo-audit"
if [[ -x "$repo_root/.ci-bin/cargo-audit" ]]; then
    audit_bin="$repo_root/.ci-bin/cargo-audit"
fi

config_file="$repo_root/ic/deny.toml"
override_lock="pebble4lunarwing/upstream/Cargo.lock"

checked=0
skipped=0
failed=0
offline_roots=0
deny_extra=()
# One bounded attempt per root; a fetch-failure diagnostic earns a second
# (offline, cached-db) attempt. `timeout` keeps a hung fetch from eating the
# 2-hour job budget: 600s for the online attempt, 300s for the offline one.
run_root() {
    local root=$1
    shift
    (cd "$repo_root" && taskset -c 0-11 timeout "$@" "$deny_bin" deny \
        "${deny_extra[@]}" \
        --manifest-path "$repo_root/$root/Cargo.toml" \
        --config "$config_file" \
        --workspace --all-features \
        check advisories bans --hide-inclusion-graph 2>&1)
}
while IFS= read -r lock; do
    root=$(dirname "$lock")
    if [[ ! -f "$repo_root/$root/Cargo.toml" ]]; then
        if [[ "$lock" == "$override_lock" ]]; then
            echo "SKIP (manifest-less cargo-deny; cargo-audit below): $lock"
        else
            echo "SKIP (manifest-less): $lock"
        fi
        skipped=$((skipped + 1))
        continue
    fi
    status=0
    out=$(run_root "$root" 600) || status=$?
    if ((status != 0)) && grep -qE "$fetch_failure_re" <<<"$out"; then
        echo "RETRY $root (advisory-db fetch failed; retrying offline against the cached db)" >&2
        status=0
        deny_extra=(--offline)
        out=$(run_root "$root" 300) || status=$?
        deny_extra=()
        if ((status == 0)); then
            offline_roots=$((offline_roots + 1))
            echo "OK   $root (audited against the cached db: fetch failed, offline retry)"
            checked=$((checked + 1))
            continue
        fi
        echo "FAIL $root (online fetch and cached-db offline retry both failed)"
    elif ((status != 0)); then
        echo "FAIL $root"
    fi
    if ((status != 0)); then
        # WI#610: name each failing advisory up front. cargo-deny puts its
        # error block above the advisory-not-detected warnings for ignore
        # entries that do not apply to this root, so the old tail -n 20 hid
        # the advisory ID and the crate. Print the whole output as well.
        grep -E '^error(\[|: )' <<<"$out" | sed 's/^/  /' || true
        printf '%s\n' "$out"
        failed=1
        continue
    fi
    echo "OK   $root"
    checked=$((checked + 1))
done < <(git -C "$repo_root" ls-files '**/Cargo.lock' | grep -v '^ic/vendor/' | sort)

db_dirs=()
mapfile -t db_dirs < <(find "${CARGO_HOME:-$HOME/.cargo}"/advisory-dbs -maxdepth 1 -mindepth 1 \
    -type d -name 'advisory-db-*' 2>/dev/null | sort)
if ((${#db_dirs[@]} == 0)); then
    echo "ERROR: cargo-deny left no advisory database for the Pebble override audit" >&2
    exit 1
fi
if ((${#db_dirs[@]} > 1)); then
    echo "ERROR: expected exactly one advisory database for the Pebble override audit; found ${#db_dirs[@]}" >&2
    printf '  %s\n' "${db_dirs[@]}" >&2
    exit 1
fi
db_dir=${db_dirs[0]}
echo "advisory-db commit: $(git -C "$db_dir" rev-parse HEAD) ($(git -C "$db_dir" log -1 --format=%cs))"

if [[ ! -f "$repo_root/$override_lock" ]]; then
    echo "ERROR: missing Pebble override lock: $override_lock" >&2
    exit 1
fi
if ! command -v "$audit_bin" >/dev/null 2>&1; then
    echo "ERROR: cargo-audit is required for the Pebble override advisory audit" >&2
    exit 1
fi

# cargo-deny cannot inspect a lockfile without a manifest. Reuse its exact
# advisory checkout and forbid another fetch. Vulnerabilities and unsound
# findings deny; cached yanked findings also deny, but cache misses remain
# inconclusive and are counted in the status line (WI#653).
audit_status=0
audit_out=$(cd "$repo_root" && taskset -c 0-11 "$audit_bin" audit \
    --file "$repo_root/$override_lock" \
    --db "$db_dir" \
    --no-fetch --stale \
    -D unsound -D yanked \
    --color never 2>&1) || audit_status=$?
yank_unchecked=$(grep -cF "couldn't check if the package is yanked" <<<"$audit_out" || true)
yank_summary="yank status best-effort from the cached crates.io index; $yank_unchecked crate check(s) inconclusive"
if grep -qF "couldn't open crates.io index" <<<"$audit_out"; then
    yank_summary="yank status unavailable: could not open the cached crates.io index; no crates checked for yanks"
fi
if ((audit_status != 0)); then
    echo "FAIL $override_lock (cargo-audit); $yank_summary"
    grep -E 'RUSTSEC-|error(\[|:)|vulnerability|unsound|yanked' <<<"$audit_out" | sed 's/^/  /' || true
    printf '%s\n' "$audit_out"
    failed=1
else
    if [[ -n "$audit_out" ]]; then
        printf '%s\n' "$audit_out"
    fi
    echo "OK   $override_lock (cargo-audit); $yank_summary"
fi

echo "satellite advisory sweep: $checked manifest roots ok, $skipped manifest-less cargo-deny skips; $offline_roots root(s) audited against the cached db only; Pebble override cargo-audit status above"
if ((failed)); then
    exit 1
fi
