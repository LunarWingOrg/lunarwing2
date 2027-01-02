#!/usr/bin/env bash
# WI#1347: exercise both scripts without an image, tenant, or container engine.
set -euo pipefail
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
build="$scripts/build-tunnel-netbird-image.sh"
check="$scripts/check-tunnel-netbird-image.sh"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
export LUNARWING_TUNNEL_CONTAINER_RUNTIME="$tmp/runtime"
unset LUNARWING_TUNNEL_NETBIRD_BASE LUNARWING_TUNNEL_NETBIRD_VERSION
export fixture="$tmp"
export id digest
id="$(printf 'a%.0s' {1..64})"
digest="sha256:$(printf 'b%.0s' {1..64})"
ref="localhost/sidecar@$digest"
mkdir "$tmp/tools"
for tool in nc wget ping nslookup; do ln -s /bin/true "$tmp/tools/$tool"; done
printf '#!/bin/sh\necho nftables\n' >"$tmp/tools/nft"
printf '#!/bin/sh\necho 0.85.0\n' >"$tmp/tools/netbird"
cat >"$tmp/runtime" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
    --version) echo "${engine:-podman} version 6.2.0" ;;
    build)
        if [[ "$2" == --help ]]; then
            echo "${build_flags:---timestamp --created-annotation}"
        else
            touch "$fixture/built"
            echo 'build progress'
        fi ;;
    save)
        [[ "$2 $3" == '--format oci-archive' ]] || exit 2
        tar -cf - -C "$fixture" index.json ;;
    image)
        [[ "$2" == inspect ]] || exit 2
        if [[ "${missing_ref:-}" == "$5" ]]; then exit 125; fi
        case "$4" in
            '{{.Id}}') echo "$id" ;;
            '{{.Digest}}') printf 'sha256:%064d\n' 1 ;;
            '{{.Architecture}}') echo amd64 ;;
            '{{.Os}}') echo linux ;;
            '{{json .Config.Entrypoint}}')
                echo "${entrypoint:-[\"/usr/local/bin/netbird-entrypoint.sh\"]}" ;;
            *) exit 2 ;;
        esac ;;
    run)
        echo "$*" >>"$fixture/runs"
        if [[ "${!#}" == *'command -v nft'* && -n "${nft_status:-}" ]]; then exit "$nft_status"; fi
        PATH="$fixture/tools" /bin/sh -c "${!#}" ;;
    *) exit 2 ;;
esac
EOF
chmod +x "$tmp/runtime" "$tmp/tools/netbird" "$tmp/tools/nft"

reject() {
    local reason="$1"
    shift
    if "$@" >"$tmp/out" 2>&1 || ! grep -Fq -- "$reason" "$tmp/out"; then
        echo "expected failure containing '$reason': $(<"$tmp/out")" >&2
        exit 1
    fi
}

entrypoint='["/other","/usr/local/bin/netbird-entrypoint.sh"]' reject 'entrypoint' "$check" "$ref"
entrypoint='["/usr/local/bin/netbird-entrypoint.sh","extra"]' reject 'entrypoint' "$check" "$ref"
missing_ref="$ref" reject 'not present locally' "$check" --expected-image-id "$id" "$ref"
reject 'image ID' "$check" --expected-image-id "${digest#sha256:}" "$ref"
reject 'digest' "$check" --expected-image-id "$id" localhost/sidecar:tag
[[ ! -e "$tmp/runs" ]]
nft_status=125 reject 'cannot check whether nft is absent' "$check" --expect-missing-nft "$ref"
nft_status=0 reject 'inconclusive nft check' "$check" --expect-missing-nft "$ref"
reject 'unexpectedly provides nft' "$check" --expect-missing-nft "$ref"
"$check" --expected-image-id "sha256:$id" "$ref"
rm "$tmp/tools/nft"
"$check" --expect-missing-nft "$ref"
reject 'working nft' "$check" "$ref"
[[ -s "$tmp/runs" ]]
while IFS= read -r args; do
    for flag in '--rm' '--pull=never' '--network none' '--read-only' '--cap-drop=ALL' \
        '--security-opt=no-new-privileges' "--entrypoint /bin/sh $ref -c"; do
        [[ "$args" == *"$flag"* ]] || { echo "missing '$flag' in $args" >&2; exit 1; }
    done
done <"$tmp/runs"

engine=Docker reject 'Podman' "$build"
build_flags=--timestamp reject '--created-annotation' "$build"
LUNARWING_TUNNEL_NETBIRD_BASE=localhost/base@sha256:bad reject 'digest-pinned' "$build"
[[ ! -e "$tmp/built" ]]
if [[ "$(uname -m)" == x86_64 ]]; then
    printf '{"manifests":[{"digest": "%s"}]}\n' "$digest" >"$tmp/index.json"
    "$build" >"$tmp/summary"
    [[ -f "$tmp/built" ]]
    ! grep -Fq 'build progress' "$tmp/summary" || exit 1
    grep -Fxq "image_id=$id" "$tmp/summary"
    grep -Fxq 'image_export_format=oci-archive' "$tmp/summary"
    grep -Fxq "image_export_digest=$digest" "$tmp/summary"
    printf '{"manifests":[{"digest":"%s"},{"digest":"%s"}]}\n' "$digest" "$digest" >"$tmp/index.json"
    reject 'OCI' "$build"
fi
echo 'PASS: NetBird builder and offline image checks'
