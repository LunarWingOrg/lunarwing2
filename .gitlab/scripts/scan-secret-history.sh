#!/usr/bin/env bash
# Advisory full-history secret scan (WI#1238).
#
# The blocking secret-history gate was retired in v2.2.5.1 because a protected
# release tag failed on historical findings the commit-bound baseline did not
# pin. This restores the detection without that failure mode: the job that runs
# it is scheduled-only and allow_failure, so a finding is reported and never
# fails a pipeline or a release tag. It keeps no baseline and no
# pending-findings file on purpose — there is nothing to refresh and nothing
# to pin, which was the treadmill that caused the removal.
#
# Exit status: 1 when historical findings exist (advisory), 2 when the scan
# could not cover the whole history (a partial scan is never reported clean).
set -uo pipefail

log() { printf 'secret-history: %s\n' "$*" >&2; }

repo_root=$(git rev-parse --show-toplevel) || exit $?

# A truncated history cannot be reported as clean: refuse rather than scan a
# subset and print nothing.
if [[ $(git -C "$repo_root" rev-parse --is-shallow-repository) == "true" ]]; then
    log "refusing to scan a shallow repository"
    exit 2
fi

# Coverage is every ref the remote carries, not only the commits reachable
# from HEAD: a secret on a branch or tag that never merged is still history.
# A failed fetch still scans what the checkout already has — findings must
# stay visible — but a clean result over partial coverage is not reported as
# clean (see the coverage check after the scan).
fetch_complete=1
if ! git -C "$repo_root" fetch --quiet origin \
    '+refs/heads/*:refs/remotes/origin/*' \
    '+refs/tags/*:refs/tags/*' \
    '+refs/merge-requests/*:refs/merge-requests/*'; then
    log "could not fetch the full ref superset; coverage is limited to the refs already present"
    fetch_complete=0
fi

scan_root=$(mktemp -d) || exit $?
trap 'rm -rf "$scan_root"' EXIT
git_dir=$(git -C "$repo_root" rev-parse --absolute-git-dir)
printf 'gitdir: %s\n' "$git_dir" >"$scan_root/.git"

# The current-tree /.gitleaksignore pins path:rule:line fingerprints for the
# tree at HEAD. Keep it out of this view so a current-tree pin cannot suppress
# the same secret in a historical commit.
cd "$scan_root" || exit $?
gitleaks git --redact=100 --no-banner --no-color --log-opts="--all" .
status=$?
if ((status == 0 && fetch_complete == 0)); then
    log "partial coverage reported no findings; a partial history is not clean history"
    status=2
fi
log "advisory scan finished with status $status (1 = historical findings, 2 = incomplete coverage)"
exit "$status"
