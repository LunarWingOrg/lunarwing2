#!/usr/bin/env bash
# WI#1347: exercise real archive formats without building or running a container.
set -euo pipefail
if ! command -v podman >/dev/null; then
    echo 'SKIP: NetBird image transfer fixture requires local Podman'
    exit 0
fi
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
umask 077
tmp="$(mktemp -d)"
cleanup() {
    # VFS makes the fixture's layer directories read-only, even for their owner.
    find "$tmp" -type d -exec chmod u+w {} +
    rm -rf -- "$tmp"
}
trap cleanup EXIT
repo=localhost/lw-netbird-transfer
image="$repo:fixture"

# Never consult the operator's store or inherit a remote Podman connection.
store() {
    local dir="$tmp/$1"
    shift
    mkdir -p "$dir"/{home,run,tmp}
    env -i PATH="$PATH" HOME="$dir/home" XDG_RUNTIME_DIR="$dir/run" TMPDIR="$dir/tmp" \
        podman --remote=false --root="$dir/root" --runroot="$dir/runroot" --tmpdir="$dir/tmp" \
        --storage-driver=vfs --events-backend=none --cgroup-manager=cgroupfs "$@"
}
source_store() { store source "$@"; }
inspect() { store "$1" image inspect --format "$2" "$3"; }

echo 'inert transfer fixture' >"$tmp/fixture"
tar --owner=0 --group=0 -cf "$tmp/rootfs.tar" -C "$tmp" fixture
source_store import -q "$tmp/rootfs.tar" "$image" >/dev/null
build_id="$(inspect source '{{.Id}}' "$image")"
[[ "$build_id" =~ ^(sha256:)?[0-9a-f]{64}$ ]]
predicted="$(
    export LUNARWING_TUNNEL_CONTAINER_RUNTIME=source_store
    # shellcheck disable=SC1091 # Source the builder relative to this harness.
    source "$scripts/build-tunnel-netbird-image.sh" "$image"
    resolve_export_digest
)"
for format in oci-archive docker-archive; do
    # Leave --format off for the Docker archive to exercise Podman's default.
    flags=()
    if [[ "$format" == oci-archive ]]; then flags=(--format oci-archive); fi
    source_store save -q "${flags[@]}" "$image" | store "$format" load -q
    digest="$(inspect "$format" '{{.Digest}}' "$image")"
    [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
    [[ "$(inspect "$format" '{{.Id}}' "$image")" == "$build_id" ]]
    [[ "$(inspect "$format" '{{.Id}}' "$repo@$digest")" == "$build_id" ]]
    if [[ "$format" == oci-archive ]]; then
        [[ "$digest" == "$predicted" ]] || { echo 'OCI export digest mismatch' >&2; exit 1; }
    elif [[ "$digest" != "$predicted" ]] && store "$format" image inspect "$repo@$predicted" &>/dev/null; then
        echo 'unexpected OCI reference in the fresh Docker archive store' >&2
        exit 1
    fi
    echo "PASS: $format $repo@$digest resolves to $build_id"
done
