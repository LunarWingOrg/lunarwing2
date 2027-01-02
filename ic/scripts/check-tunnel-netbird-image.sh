#!/usr/bin/env bash
# Network-disabled readiness check for a sandbox tunnel sidecar image
# (WI#1347).
#
# Runs one short-lived container with `--network none` and no enrollment, no
# management service, no setup key and no tenant credentials, and verifies:
#   * the `nft` executable exists and answers `nft --version`,
#   * the image reports the expected NetBird client version,
#   * the acceptance tools `nc`, `wget`, `ping` and `nslookup` are present,
#   * the NetBird entrypoint is still the image entrypoint,
#   * the image platform is linux/amd64 when a platform is required.
#
# Every container runs with `--rm`, `--network none`, `--read-only`,
# `--cap-drop=ALL` and `--security-opt=no-new-privileges`, so the check cannot
# reach anything and leaves nothing behind. It exits non-zero — it never skips
# — when the image is missing `nft`, which is exactly how the upstream NetBird
# 0.85.0 amd64 base behaves.
#
# Usage:
#   ic/scripts/check-tunnel-netbird-image.sh [--expect-missing-nft] <image>
#
# Environment:
#   LUNARWING_TUNNEL_CONTAINER_RUNTIME  podman (default) or docker
#   LUNARWING_TUNNEL_NETBIRD_VERSION    expected `netbird version` (default 0.85.0)
#   LUNARWING_TUNNEL_REQUIRE_AMD64      1 (default) refuses non-amd64 images
#
# `--expect-missing-nft` inverts only the `nft` expectation, so the same
# script demonstrates that the check detects the absent executable on the
# upstream base and passes on the derivative.

set -euo pipefail

readonly runtime="${LUNARWING_TUNNEL_CONTAINER_RUNTIME:-podman}"
readonly expected_version="${LUNARWING_TUNNEL_NETBIRD_VERSION:-0.85.0}"
readonly require_amd64="${LUNARWING_TUNNEL_REQUIRE_AMD64:-1}"
readonly expected_entrypoint="/usr/local/bin/netbird-entrypoint.sh"
readonly acceptance_tools=(nc wget ping nslookup)

expect_missing_nft=0
image=""

log() {
    printf '%s check-tunnel-netbird-image: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2
}

die() {
    log "FAIL: $*"
    exit 1
}

pass() {
    log "PASS: $*"
}

usage() {
    cat >&2 <<'USAGE'
usage: check-tunnel-netbird-image.sh [--expect-missing-nft] <image>
USAGE
}

parse_args() {
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --expect-missing-nft)
                expect_missing_nft=1
                shift
                ;;
            -h | --help)
                usage
                exit 0
                ;;
            --)
                shift
                break
                ;;
            -*)
                usage
                die "unknown option '$1'"
                ;;
            *)
                [[ -z "$image" ]] || die "only one image may be checked"
                image="$1"
                shift
                ;;
        esac
    done
    [[ -n "$image" ]] || {
        usage
        die "no image given"
    }
}

# One container, one probe script: the runtime flags keep it offline and
# read-only, and `--entrypoint /bin/sh` bypasses the NetBird entrypoint so the
# check never starts the daemon.
run_probe() {
    local probe="$1"
    "$runtime" run --rm \
        --network none \
        --read-only \
        --cap-drop=ALL \
        --security-opt=no-new-privileges \
        --entrypoint /bin/sh \
        "$image" -c "$probe"
}

check_platform() {
    local architecture os
    architecture="$("$runtime" image inspect --format '{{.Architecture}}' "$image" 2>/dev/null || true)"
    os="$("$runtime" image inspect --format '{{.Os}}' "$image" 2>/dev/null || true)"
    [[ -n "$architecture" && -n "$os" ]] || die "cannot inspect ${image}"
    log "platform ${os}/${architecture}"
    if [[ "$require_amd64" == "1" && ( "$architecture" != "amd64" || "$os" != "linux" ) ]]; then
        die "${image} is ${os}/${architecture}; this sidecar requires linux/amd64"
    fi
}

check_entrypoint() {
    local entrypoint
    entrypoint="$("$runtime" image inspect --format '{{json .Config.Entrypoint}}' "$image")"
    [[ "$entrypoint" == *"${expected_entrypoint}"* ]] ||
        die "${image} no longer uses the NetBird entrypoint (${entrypoint})"
    pass "NetBird entrypoint preserved"
}

check_nft() {
    local output
    output="$(run_probe 'command -v nft && nft --version')" ||
        die "${image} does not provide a working nft executable"
    if [[ "$expect_missing_nft" == "1" ]]; then
        die "${image} unexpectedly provides nft (${output//$'\n'/ })"
    fi
    pass "nft present: ${output//$'\n'/ }"
}

check_missing_nft() {
    if run_probe 'command -v nft' >/dev/null 2>&1; then
        die "${image} unexpectedly provides nft"
    fi
    pass "nft absent, as expected for the upstream base"
}

check_netbird_version() {
    local version
    version="$(run_probe 'netbird version')" || die "${image} cannot report its NetBird version"
    version="${version//$'\n'/}"
    [[ "$version" == "$expected_version" ]] ||
        die "${image} reports NetBird '${version}', expected '${expected_version}'"
    pass "NetBird ${version}"
}

check_acceptance_tools() {
    local tool missing=()
    for tool in "${acceptance_tools[@]}"; do
        run_probe "command -v ${tool}" >/dev/null 2>&1 || missing+=("$tool")
    done
    [[ ${#missing[@]} -eq 0 ]] || die "${image} lacks acceptance tools: ${missing[*]}"
    pass "acceptance tools present: ${acceptance_tools[*]}"
}

main() {
    parse_args "$@"
    command -v "$runtime" >/dev/null 2>&1 || die "container runtime '${runtime}' not found"
    "$runtime" image exists "$image" 2>/dev/null ||
        "$runtime" image inspect "$image" >/dev/null 2>&1 ||
        die "image ${image} is not present locally"

    check_platform
    check_entrypoint
    if [[ "$expect_missing_nft" == "1" ]]; then
        check_missing_nft
    else
        check_nft
    fi
    check_netbird_version
    check_acceptance_tools
    if [[ "$expect_missing_nft" == "1" ]]; then
        log "image ${image} matches the expected nft-less upstream base (offline check)"
    else
        log "image ${image} is sidecar-ready (offline check; no enrollment performed)"
    fi
}

main "$@"
