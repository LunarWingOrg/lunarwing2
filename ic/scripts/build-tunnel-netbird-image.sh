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
#   LUNARWING_TUNNEL_CONTAINER_RUNTIME  local Podman executable (default: podman)
#   LUNARWING_TUNNEL_NETBIRD_BASE       base image reference (digest-pinned)
#   LUNARWING_TUNNEL_NFTABLES_PACKAGE   apk package spec, e.g. nftables=1.1.6-r1
#   LUNARWING_TUNNEL_NETBIRD_VERSION    expected `netbird version` output
#   LUNARWING_TUNNEL_NETBIRD_TAG        output tag (default
#                                       localhost/lunarwing-tunnel-netbird:0.85.0-nft)
#
# The default tag is local-only. Publish the result to a registry the tenant
# store can reach, or use `podman save --format oci-archive` and `podman load`.
# Verify the image ID and full repository@digest in the destination store
# before setting SANDBOX_TUNNEL_IMAGE (docs/guides/SANDBOX_TUNNEL_NETWORKING.md).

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
readonly export_format="oci-archive"

log() {
    printf '%s build-tunnel-netbird-image: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2
}

die() {
    log "ERROR: $*"
    exit 1
}

require_digest_pinned_base() {
    [[ "$base_image" =~ ^[^@[:space:]]+@sha256:[0-9a-f]{64}$ ]] ||
        die "base image must be digest-pinned (image@sha256:<64 hex>), got '${base_image}'"
}

# Check before any pull. Docker Buildx has different pull and timestamp flags.
require_podman() {
    local version flags
    version="$("$runtime" --version)" || die "cannot identify Podman"
    [[ "$version" == "podman version "* ]] || die "this builder requires local Podman"
    flags="$("$runtime" build --help)" || die "cannot inspect Podman build options"
    [[ "$flags" == *--timestamp* && "$flags" == *--created-annotation* ]] ||
        die "Podman build must support --timestamp and --created-annotation (tested with Podman 6.1.4)"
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
# carries the wall clock.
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

# Read the single manifest descriptor from the same format operators transfer.
# A plain `podman save` writes docker-archive, which can load with a different
# manifest digest even when the image ID matches.
resolve_export_digest() {
    "$runtime" save --format "$export_format" "$tag" |
        tar -xOf - index.json |
        jq -er '.manifests | select(length == 1) | .[0].digest | select(test("^sha256:[0-9a-f]{64}$"))'
}

main() {
    command -v "$runtime" >/dev/null 2>&1 || die "container runtime '${runtime}' not found"
    [[ -f "$dockerfile" ]] || die "missing Dockerfile ${dockerfile}"
    require_podman
    command -v tar >/dev/null || die "tar is required to read the OCI archive"
    command -v jq >/dev/null || die "jq is required to read the OCI archive"
    require_digest_pinned_base
    require_amd64_host

    local base_digest base_id image_id image_digest export_digest
    base_digest="$(resolve_base_digest)"
    base_id="$("$runtime" image inspect --format '{{.Id}}' "$base_image")"
    build_image >&2  # Keep stdout limited to the summary used for transfer.

    image_id="$("$runtime" image inspect --format '{{.Id}}' "$tag")"
    image_digest="$("$runtime" image inspect --format '{{.Digest}}' "$tag" 2>/dev/null || true)"
    [[ -n "$image_digest" && "$image_digest" != "<none>" ]] || image_digest="(unavailable)"
    export_digest="$(resolve_export_digest)" || die "could not resolve a single OCI archive manifest digest"

    printf 'base_image=%s\n' "$base_image"
    printf 'base_digest=%s\n' "$base_digest"
    printf 'base_image_id=%s\n' "$base_id"
    printf 'platform=%s\n' "$platform"
    printf 'nftables_package=%s\n' "$nftables_package"
    printf 'netbird_version=%s\n' "$netbird_version"
    printf 'image_tag=%s\n' "$tag"
    printf 'image_id=%s\n' "$image_id"
    printf 'image_digest=%s\n' "$image_digest"
    printf 'image_export_format=%s\n' "$export_format"
    printf 'image_export_digest=%s\n' "$export_digest"
    log "built ${tag}; verify it with ic/scripts/check-tunnel-netbird-image.sh ${tag}"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
