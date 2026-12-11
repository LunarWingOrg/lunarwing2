#!/bin/sh
# WI#1097 acceptance item 2 / #1128: probe the BUILT worker image for an ssh
# client in CI, not a Dockerfile string and not a PATH shim on the runner.
#
# mt-admin already probes a freshly built image at tenant-build time
# (worker_ssh_client_smoke -> pebble's smoke script `ssh` mode: networkless,
# --pull=never, entrypoint overridden, run inside the shipped image). That
# probe never ran in CI, so a lane whose Dockerfile installs openssh-client in
# a stage the runtime image never copies passed every CI gate while shipping a
# socket it cannot use — the #1089 shape, one variant over.
#
# This script closes that gap inside the worker candidate job, which has the
# image in the local BuildKit store the build just wrote to. It rebuilds one
# probe stage on top of the candidate image, so the probe executes in the
# filesystem the task container actually runs:
#
#     FROM <candidate ref> AS lunarwing-ssh-probe
#     RUN --network=none set -eu; command -v ssh
#
# `--network=none` keeps the probe offline (it must resolve a binary already in
# the image, never fetch one), and no exporter is given, so nothing is pushed:
# the probe's only output is its exit status.
#
# The lane set is NOT hardcoded. The production allow-list helper decides: a
# lane outside the matrix (kimi, lunardepth) is skipped and is never required
# to ship a client. The helper lives in a bash library, but the candidate job
# image is Alpine — no bash, no python3 — so only the allow-list function is
# extracted and evaluated by this POSIX shell. Its body is plain `printf`, so
# the extraction is faithful; membership is then re-derived here from that one
# list rather than from a second copy of it.
#
# usage: probe-worker-ssh-client.sh <lane> <image-ref>
# env:   WORKER_SSH_PROBE_DOCKERFILE     use this probe Dockerfile (tests)
#        WORKER_SSH_PROBE_BUILDER        builder command (default buildctl-daemonless.sh)
#        WORKER_SSH_PROBE_MT_ADMIN_LIB   mt-admin library to read the allow-list from
set -eu

if [ "$#" -ne 2 ]; then
    echo "usage: probe-worker-ssh-client.sh <lane> <image-ref>" >&2
    exit 2
fi

lane="$1"
image_ref="$2"

repo_root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
mt_admin_lib="${WORKER_SSH_PROBE_MT_ADMIN_LIB:-$repo_root/ic/scripts/mt-admin-lib/05-tenant-build.sh}"

if [ ! -r "$mt_admin_lib" ]; then
    echo "ERROR: the mt-admin allow-list library is unreadable: $mt_admin_lib" >&2
    exit 1
fi

# Extract ONLY worker_ssh_agent_lanes from the production library. A sed range
# that found nothing would make the eval a no-op and the probe would then skip
# every lane — a silently always-green gate — so an empty extraction fails.
lanes_function=$(sed -n '/^worker_ssh_agent_lanes() {/,/^}/p' "$mt_admin_lib")
if [ -z "$lanes_function" ]; then
    echo "ERROR: worker_ssh_agent_lanes was not found in $mt_admin_lib" >&2
    echo "       the built-image ssh probe cannot derive its lane set." >&2
    exit 1
fi
eval "$lanes_function"

if ! worker_ssh_agent_lanes | grep -qx -- "$lane"; then
    echo "INFO: $lane does not receive SSH_AUTH_SOCK — no built-image ssh probe required."
    exit 0
fi

builder="${WORKER_SSH_PROBE_BUILDER:-buildctl-daemonless.sh}"
if ! command -v "$builder" >/dev/null 2>&1; then
    echo "ERROR: $builder is not available; the built-image ssh probe cannot run" >&2
    exit 1
fi

probe_dockerfile="${WORKER_SSH_PROBE_DOCKERFILE:-}"
if [ -z "$probe_dockerfile" ]; then
    probe_dockerfile=$(mktemp "${TMPDIR:-/tmp}/worker-ssh-probe.XXXXXX")
    trap 'rm -f "$probe_dockerfile"' EXIT INT TERM
    # The probe stage derives FROM the candidate image itself, so it runs in
    # the shipped filesystem. No package install and no COPY: the stage can
    # only pass if the image already carries the client.
    {
        printf 'FROM %s AS lunarwing-ssh-probe\n' "$image_ref"
        printf 'RUN --network=none set -eu; command -v ssh\n'
    } >"$probe_dockerfile"
fi

echo "INFO: probing the built $lane image for an ssh client (WI#1097 / #1128) ..."
# --no-cache: the probe must execute now against this image, never replay a
# cached green result from an earlier pipeline whose image shipped a client.
# No --output: the build result stays inside BuildKit and nothing is pushed.
if ! "$builder" build \
    --progress=plain \
    --no-cache \
    --frontend dockerfile.v0 \
    --local "context=$repo_root" \
    --local "dockerfile=$(dirname -- "$probe_dockerfile")" \
    --opt "filename=$(basename -- "$probe_dockerfile")" \
    --opt "image-resolve-mode=prefer-local"; then
    echo "ERROR: the built $lane image ships no usable ssh client." >&2
    echo "       $lane receives SSH_AUTH_SOCK, so its shipped image must" >&2
    echo "       resolve 'command -v ssh' (WI#1097 / #1128)." >&2
    exit 1
fi

echo "INFO: the built $lane image ships an ssh client."
