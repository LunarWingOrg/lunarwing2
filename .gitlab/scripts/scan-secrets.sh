#!/usr/bin/env bash
# Two-pass current-tree secret scan (WI#566). Cleanup preserves scan failures
# and reports each root it cannot remove after bounded retries (WI#1172).
set -uo pipefail

log() { printf 'scan-secrets: %s\n' "$*" >&2; }

# Validate as strings before allocating anything: Bash evaluates arithmetic
# operands as expressions, so a malformed limit could abort the EXIT trap.
readonly cleanup_attempts="${SCAN_SECRETS_CLEANUP_ATTEMPTS-3}"
readonly cleanup_delay="${SCAN_SECRETS_CLEANUP_DELAY-2}"
if [[ $cleanup_attempts != [1-5] ]]; then
    log "ERROR: SCAN_SECRETS_CLEANUP_ATTEMPTS must be a digit from 1 to 5"
    exit 2
fi
if [[ $cleanup_delay != [0-5] ]]; then
    log "ERROR: SCAN_SECRETS_CLEANUP_DELAY must be a digit from 0 to 5 (seconds)"
    exit 2
fi

repo_root=$(git rev-parse --show-toplevel) || exit $?

scan_root=""
vendor_backup=""
script_status=0

# Installed before the first allocation so a later failure still cleans up
# whatever was already created; both roots are empty until then.
trap cleanup EXIT

allocate_root() {
    local root status
    root=$(mktemp -d) || {
        status=$?
        log "ERROR: could not allocate a temporary root"
        return "$status"
    }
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
        if ((attempt == cleanup_attempts)); then
            break
        fi
        attempt=$((attempt + 1))
        log "cleanup attempt $attempt/$cleanup_attempts for $root in ${cleanup_delay}s"
        sleep "$cleanup_delay"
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
    # Persistent cleanup failure only changes an otherwise successful exit.
    if ((failed && status == 0)); then
        status=1
    fi
    exit "$status"
}

scan_root=$(allocate_root) || exit $?
vendor_backup=$(allocate_root) || exit $?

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
