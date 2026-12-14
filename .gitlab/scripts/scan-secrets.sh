#!/usr/bin/env bash
# Two-pass current-tree secret scan (WI#566) with cleanup that can never
# replace a scanner result or leak a temporary root (WI#1172).
set -uo pipefail

repo_root=$(git rev-parse --show-toplevel) || exit $?

scan_root=""
vendor_backup=""
cleanup_attempt=0
script_status=0
readonly cleanup_attempts="${SCAN_SECRETS_CLEANUP_ATTEMPTS:-3}"
readonly cleanup_delay="${SCAN_SECRETS_CLEANUP_DELAY:-2}"

log() { printf 'scan-secrets: %s\n' "$*" >&2; }

# Both roots have to outlive the exit handler, so never leave one behind: the
# caller's own exit handler stays installed and an EXIT trap is not inherited
# by subshells, which makes a second allocation failure safe to recover from.
allocate_root() {
    local root
    if ! root=$(mktemp -d); then
        log "ERROR: could not allocate a temporary root"
        return 37
    fi
    printf '%s\n' "$root"
}

# Every mktemp -d root is self-owned. Removing it can still fail transiently
# (ENOTEMPTY on a vendor tree, NFS/RSS races), so retry a bounded number of
# times and only report a failure that survives every attempt.
remove_root() {
    local root="$1" attempt=1
    [[ -n "$root" ]] || return 0
    while ((attempt <= cleanup_attempts)); do
        if rm -rf -- "$root"; then
            return 0
        fi
        ((attempt < cleanup_attempts)) || break
        log "cleanup attempt $((attempt + 1))/$cleanup_attempts for $root in ${cleanup_delay}s"
        ((cleanup_attempt++)) && sleep "$cleanup_delay"
    done
    log "ERROR: could not remove $root after $cleanup_attempts attempts"
    return 1
}

cleanup() {
    local status=$? failed=0 root
    trap - EXIT
    # If the vendor tree is still parked in the backup, restore it into the
    # scan root before removal; a restore failure must not hide removal.
    if [[ -n "$vendor_backup" && -d "$vendor_backup/vendor" && -n "$scan_root" ]]; then
        mv -- "$vendor_backup/vendor" "$scan_root/ic/vendor" 2>/dev/null || true
    fi
    for root in "$scan_root" "$vendor_backup"; do
        [[ -n "$root" ]] || continue
        remove_root "$root" || failed=1
    done
    # A clean scan cannot pass on cleanup alone, and a failing scan keeps its
    # own status.
    if ((failed)); then
        ((status == 0)) && status=1
    fi
    exit "$status"
}

scan_root=$(allocate_root) || exit $?
vendor_backup=$(allocate_root) || exit $?
trap cleanup EXIT

cd "$repo_root" || exit $?
git archive --format=tar "${CI_COMMIT_SHA:-HEAD}" | tar -xf - -C "$scan_root" || exit $?
# ic/vendor/ is pinned third-party crates.io source (ic/.cargo/config.toml,
# managed by ic/scripts/refresh-vendor.sh). Its test fixtures legitimately
# contain key/cert-shaped material, so keep it out of the primary scan.
mv -- "$scan_root/ic/vendor" "$vendor_backup/vendor" || exit $?
cd "$scan_root" || exit $?
gitleaks dir --redact=100 --no-banner --no-color .
script_status=$?
if ((script_status != 0)); then
    # Primary pass short circuit: keep its status and skip the vendor pass.
    exit "$script_status"
fi
mv -- "$vendor_backup/vendor" "$scan_root/ic/vendor" || exit $?
# Scan vendor separately with only its noisiest fixture rules disabled. Exact
# fingerprints in .gitleaksignore cover the remaining known fixture findings.
gitleaks dir --redact=100 --no-banner --no-color \
    --config "$scan_root/.gitlab/gitleaks-vendor.toml" ic/vendor
script_status=$?
exit "$script_status"
