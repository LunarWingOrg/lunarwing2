# Sandbox tunnel sidecar derivative for NetBird 0.85.0 on Linux amd64.
#
# The upstream Linux amd64 image behind the pinned 0.85.0 index ships
# `iptables` and `libnftnl` but no `nft` executable. LunarWing installs and
# verifies its egress firewall inside the sidecar with `nft`, so startup fails
# closed on the upstream base (WI#1347, prerequisite for WI#1313).
#
# This file adds the Alpine `nftables` package at build time and nothing else:
# the NetBird entrypoint, the image environment, the working directory, the
# root user and therefore the sidecar's privileges and read-only runtime are
# inherited unchanged from the base. LunarWing still runs the sidecar with
# `--cap-drop=ALL --cap-add=NET_ADMIN --cap-add=NET_RAW --cap-add=NET_BIND_SERVICE
# --security-opt=no-new-privileges --read-only`; nothing here widens that.
#
# Build it with ic/scripts/build-tunnel-netbird-image.sh, which pins the
# platform, records the base digest, the package version and the resulting
# image identity separately. Then run ic/scripts/check-tunnel-netbird-image.sh
# against the result as a separate offline verification step.
#
# The base digest below is the OCI multi-architecture index that
# `TunnelProvider::default_image` pins. Keep the two in sync when the NetBird
# client is bumped; do not silently change either one.
#
# The package is version-pinned so a rebuild resolves the same `nft` binary
# instead of whatever the Alpine mirror currently serves. Override
# NFTABLES_PACKAGE only with a version that exists in the base's repositories.

ARG NETBIRD_BASE_IMAGE=docker.io/netbirdio/netbird@sha256:a67bb1e44ef35c52ebf984559f7b273fbb19cdd299168817637adcd14869df5d
ARG NETBIRD_VERSION=0.85.0
ARG NFTABLES_PACKAGE=nftables=1.1.6-r1

FROM --platform=linux/amd64 ${NETBIRD_BASE_IMAGE}

ARG NETBIRD_BASE_IMAGE
ARG NETBIRD_VERSION
ARG NFTABLES_PACKAGE

LABEL org.opencontainers.image.title="lunarwing-tunnel-netbird" \
      org.opencontainers.image.description="NetBird sandbox tunnel sidecar with nftables for LunarWing" \
      org.opencontainers.image.base.name="${NETBIRD_BASE_IMAGE}" \
      org.opencontainers.image.version="${NETBIRD_VERSION}-nft" \
      io.lunarwing.netbird.version="${NETBIRD_VERSION}" \
      io.lunarwing.nftables.package="${NFTABLES_PACKAGE}"

# Fail the build, not the sidecar, when the base is not the expected client or
# the package does not provide a working `nft`. `/var/log/apk.log` records the
# wall clock, so it is the one file that makes two clean builds differ; drop it
# to keep the layer content reproducible.
RUN set -eux; \
    apk add --no-cache "${NFTABLES_PACKAGE}"; \
    nft --version; \
    test "$(netbird version)" = "${NETBIRD_VERSION}"; \
    apk info -e -v nftables; \
    rm -f /var/log/apk.log; \
    test ! -e /var/log/apk.log
