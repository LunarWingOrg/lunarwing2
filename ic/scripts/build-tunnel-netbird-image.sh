#!/usr/bin/env bash
# Build the Linux amd64 sandbox tunnel sidecar derivative that adds the `nft`
# executable to the pinned NetBird 0.85.0 base image (WI#1347).
#
# The script refuses anything but linux/amd64, records the base digest, the
# installed nftables package version and the resulting image identity
# separately, and prints a machine-readable summary. It never enrolls a peer,
# never starts a management service and never touches a tenant: it only builds
# a local image.
#
# Usage:
#   ic/scripts/build-tunnel-netbird-image.sh [tag]
#
# Environment:
#   LUNARWING_TUNNEL_CONTAINER_RUNTIME  podman (default) or docker
#   LUNARWING_TUNNEL_NETBIRD_BASE       base image reference (digest-pinned)
#   LUNARWING_TUNNEL_NFTABLES_PACKAGE   apk package spec, e.g. nftables=1.1.6-r1
#   LUNARWING_TUNNEL_NETBIRD_VERSION    expected `netbird version` output
#   LUNARWING_TUNNEL_NETBIRD_TAG        output tag (default
#                                       localhost/lunarwing-tunnel-netbird:0.85.0-nft)
#
# The default tag is local-only. Publish the result to a registry the tenant
# store can reach, or `podman save | podman load` it into each tenant store,
# then pin it by digest through SANDBOX_TUNNEL_IMAGE (see
# docs/guides/SANDBOX_TUNNEL_NETWORKING.md).

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly script_dir
readonly dockerfile="${script_dir}/../docker/tunnel-netbird.Dockerfile"

readonly runtime="${LUNARWING_TUNNEL_CONTAINER_RUNTIME:-podman}"
readonly base_image="${LUNARWING_TUNNEL_NETBIRD_BASE:-docker.io/netbirdio/netbird@sha256:a67bb1e44ef35c52ebf984559f7b273fbb19cdd299168817637adcd14869df5d}"
readonly nftables_package="${LUNARWING_TUNNEL_NFTABLES_PACKAGE:-nftables=1.1.6-r1}"
readonly netbird_version="${LUNARWING_TUNNEL_NETBIRD_VERSION:-0.85.0}"
readonly tag="${1:-${LUNARWING_TUNNEL_NETBIRD_TAG:-localhost/lunarwing-tunnel-netbird:0.85.0-nft}}"
readonly platform="linux/amd64"

log() {
    printf '%s build-tunnel-netbird-image: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2
}

die() {
    log "ERROR: $*"
    exit 1
}

require_digest_pinned_base() {
    case "$base_image" in
        *@sha256:*) ;;
        *) die "base image must be digest-pinned (image@sha256:<64 hex>), got '${base_image}'" ;;
    esac
}

require_amd64_host() {
    local arch
    arch="$(uname -m)"
    case "$arch" in
        x86_64 | amd64) ;;
        *) die "this build targets linux/amd64; host architecture is '${arch}'" ;;
    esac
}

# The digest reported for the base must be the manifest the image was actually
# built from, not a tag that could have moved underneath us.
resolve_base_digest() {
    local digest
    digest="$("$runtime" image inspect --format '{{.Digest}}' "$base_image" 2>/dev/null || true)"
    if [[ -z "$digest" || "$digest" == "<none>" ]]; then
        "$runtime" pull --platform "$platform" "$base_image" >/dev/null
        digest="$("$runtime" image inspect --format '{{.Digest}}' "$base_image")"
    fi
    printf '%s' "$digest"
}

# A local build only gets a stable manifest digest when the timestamps are
# fixed: with the default "now" the image ID stays the same but every rebuild
# produces a different digest, so a recorded `image@sha256:` reference would
# stop resolving. `--timestamp=0` pins the layer/info timestamps and
# `--created-annotation=false` drops the creation annotation that otherwise
# carries the wall clock. Both are supported by podman >= 4 and docker
# buildx; the digest then depends only on the base, the package pin and this
# Dockerfile.
build_image() {
    log "building ${tag} from ${base_image} (${platform})"
    "$runtime" build \
        --platform "$platform" \
        --pull=never \
        --timestamp=0 \
        --created-annotation=false \
        --file "$dockerfile" \
        --tag "$tag" \
        --build-arg "NETBIRD_BASE_IMAGE=${base_image}" \
        --build-arg "NETBIRD_VERSION=${netbird_version}" \
        --build-arg "NFTABLES_PACKAGE=${nftables_package}" \
        "${script_dir}/../docker"
}

# The manifest digest a `podman save | podman load` round trip leaves in the
# destination store. Podman re-serializes the manifest on export, so it is not
# the build store's digest: a reference that resolves where the image was built
# does not resolve after transport. Both are printed, and the image ID is the
# identity that is invariant across both.
resolve_export_digest() {
    local dir digest=""
    dir="$(mktemp -d)"
    if "$runtime" save --format oci-dir -o "$dir" "$tag" >/dev/null 2>&1; then
        digest="$(tr ',' '\n' <"$dir/index.json" |
            sed -n 's/.*"digest":"\(sha256:[0-9a-f]\{64\}\)".*/\1/p' || true)"
        digest="$(printf '%s\n' "$digest" | sed -n '1p')"
    fi
    rm -rf "$dir"
    case "$digest" in
        sha256:*) printf '%s' "$digest" ;;
        *) printf '%s' "(unavailable)" ;;
    esac
}

main() {
    command -v "$runtime" >/dev/null 2>&1 || die "container runtime '${runtime}' not found"
    [[ -f "$dockerfile" ]] || die "missing Dockerfile ${dockerfile}"
    require_digest_pinned_base
    require_amd64_host

    local base_digest base_id image_id image_digest export_digest
    base_digest="$(resolve_base_digest)"
    base_id="$("$runtime" image inspect --format '{{.Id}}' "$base_image")"
    build_image

    image_id="$("$runtime" image inspect --format '{{.Id}}' "$tag")"
    image_digest="$("$runtime" image inspect --format '{{.Digest}}' "$tag" 2>/dev/null || true)"
    [[ -n "$image_digest" && "$image_digest" != "<none>" ]] || image_digest="(unavailable)"
    export_digest="$(resolve_export_digest)"

    printf 'base_image=%s\n' "$base_image"
    printf 'base_digest=%s\n' "$base_digest"
    printf 'base_image_id=%s\n' "$base_id"
    printf 'platform=%s\n' "$platform"
    printf 'nftables_package=%s\n' "$nftables_package"
    printf 'netbird_version=%s\n' "$netbird_version"
    printf 'image_tag=%s\n' "$tag"
    printf 'image_id=%s\n' "$image_id"
    printf 'image_digest=%s\n' "$image_digest"
    printf 'image_export_digest=%s\n' "$export_digest"
    log "built ${tag}; verify it with ic/scripts/check-tunnel-netbird-image.sh ${tag}"
}

main "$@"
