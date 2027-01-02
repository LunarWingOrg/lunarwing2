# v2.7.0 resolves to this reviewed commit. Both must move together.
# OpenCode 2 is beta in practice (upstream's own migration doc: "server and
# plugin APIs may continue to change"). This lane is deliberately SEPARATE
# from the proven v1 worker (opencode4lunarwing, pinned v1.19.6) so tenants
# opt into v2 explicitly — see docs/plans/history/OPENCODE2_EXTERNAL_WORKER_PLAN.md.
# Re-bump only after re-verifying the bridge against the v2 server API.
ARG OPENCODE_VERSION=v2.7.0
ARG OPENCODE_REF=0bca64a044e2313bc4120aabb9b7eef995dcee1c
ARG DEBIAN_SNAPSHOT=20261230T083227Z
ARG SOURCE_REVISION=unknown

# ──────────────────────
# Stage 1: build opencode from source
# ──────────────────────
FROM docker.io/oven/bun:1.4.4-debian@sha256:93d5032fe06d163427822dc1598f420363759bb18155c9cc90eb1be05a64a19e AS builder

ARG OPENCODE_VERSION
ARG OPENCODE_REF
ARG DEBIAN_SNAPSHOT
WORKDIR /build

COPY scripts/worker-download-retry.sh /build/worker-download-retry.sh

COPY --from=docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

RUN set -eu; \
    test -s /etc/ssl/certs/ca-certificates.crt; \
    rm -f /etc/apt/sources.list.d/debian.sources; \
    printf '%s\n' \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ trixie main" \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ trixie-updates main" \
      "deb https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/ trixie-security main" \
      > /etc/apt/sources.list; \
    timeout -k 30 240 apt-get -o Acquire::Check-Valid-Until=false -o Acquire::Retries=0 -o Acquire::https::Timeout=60 --error-on=any update; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=0 -o Acquire::https::Timeout=60 install -y --no-install-recommends apt; \
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' apt)" ge 3.0.4; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends \
      git python3 make g++ ca-certificates; \
    update-ca-certificates; \
    rm -rf /var/lib/apt/lists/* \
      /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache

RUN printf '%s' "${OPENCODE_REF}" | grep -Eq '^[0-9a-f]{40}$' && \
    . /build/worker-download-retry.sh && \
    wdr_retry "opencode pinned tag fetch and checkout" "rm -rf /build/opencode" \
      'git init /build/opencode && git -C /build/opencode remote add origin https://github.com/anomalyco/opencode.git && git -C /build/opencode fetch --depth 1 origin "refs/tags/${OPENCODE_VERSION}" && git -C /build/opencode checkout --detach "${OPENCODE_REF}"' && \
    test "$(git -C /build/opencode rev-parse HEAD)" = "${OPENCODE_REF}" && \
    git -C /build/opencode tag --force "${OPENCODE_VERSION}" "${OPENCODE_REF}"

WORKDIR /build/opencode
# The Bun 1.4.4 photon-node hunk-10 repair (upstream 61845b0) that this lane
# used to apply at the v2.1.2 pin is retired: v2.2.6 and later carry that
# whitespace repair as a content-equivalent backport, so the fixer is redundant.
RUN . /build/worker-download-retry.sh && \
    wdr_retry "bun install --frozen-lockfile" "rm -rf node_modules" \
      'bun install --frozen-lockfile' && \
    bun pm cache rm

# WI#369 compile-time SDK gate: typecheck the bridge's SDK-facing scripts
# against THIS build's pinned generated @opencode/client types — call
# argument and event payload shapes (the CY-2 residue the runtime-stage
# sdk_surface_assert.ts existence/membership gate cannot see). A pinned-SDK
# argument or payload rename now fails the image build here instead of at
# runtime. The native TypeScript compiler ships in the monorepo's pinned
# devDependencies (@typescript/native, npm:typescript@7.1.0-beta at this pin,
# see bun.lock) so no new fetch is introduced; the binary is tsc and --noEmit
# writes nothing into the layer.
COPY scripts/ /build/lunarwing/scripts/
RUN /build/opencode/node_modules/.bin/tsc --noEmit \
      -p /build/lunarwing/scripts/tsconfig.sdk-surface.json

WORKDIR /build/opencode/packages/client
# The bridge imports @opencode/client (promise API) from THIS build's output.
# Do not hide its errors; the runtime-stage import assertion below turns a
# broken build into a failed image instead of a worker that only dies on boot.
RUN bun run build || echo "WARNING: @opencode/client build reported errors (import-verified in runtime stage)"

WORKDIR /build/opencode/packages/cli
COPY scripts/prepare_reproducible_build.py /build/prepare_reproducible_build.py
COPY scripts/compile_out_remote_tunnel.py /build/compile_out_remote_tunnel.py
# Single-bundle source compilation avoids per-build chunk IDs/bytecode in the
# executable. Fail closed if the pinned upstream build options have drifted.
RUN python3 /build/prepare_reproducible_build.py script/build.ts
# WI#357 control 8: compile the OpenTunnel remote-access client out, fail
# closed. The pin deliberately stays past the v2.0.26 boundary: the pinned
# remote-tunnel.ts is replaced with a refusing stub. If upstream
# moves/renames the module or extends its
# export surface the build fails instead of silently shipping the tunnel.
# The same script also trips the WI#947 flag and MCP-event anchors: it compares
# the parsed v2.7.0 registry and three flag-file digests, requires the removed
# aliases to stay absent and the two-statement Console watch gate to survive,
# rewrites the sole event-enabled MCP connection to events=false, and compiles
# out the three surfaces v2.7.0 unflagged (MCP skills, configured identities,
# LiteLLM sign-in — WI#1312). Any drift
# fails before the tunnel stub is written (checklist item 7 has the re-read).
RUN python3 /build/compile_out_remote_tunnel.py /build/opencode
# Build only the native platform target (mirrors the v1 worker's --single
# rationale; the image is distributed same-host via podman save|load).
# WI#1331: --skip-web-ui selects upstream's headless profile. At the v2.7.0 pin
# build.ts always calls buildAppArchive(), and app-assets.ts requires a built
# Rune Web bundle (packages/desktop/target/web) unless it is told to skip it,
# so the previous --single-only invocation aborted at builder step 18/19 with
# "Rune Web bundle not found". The worker talks to the headless server over
# the SDK and never serves that browser interface, so the empty app archive is
# correct here; no desktop artifact is built and no UI is fetched.
# Inject the pinned release version (sans leading v) into the build env:
# upstream's build script takes OPENCODE_VERSION/CHANNEL from the environment,
# and without it derives a preview version from `git branch --show-current` —
# EMPTY on this detached-HEAD checkout — producing a bogus preview version
# (0.0.0--<timestamp>) baked into the binary, which then fails the
# runtime-stage version check below.
RUN OPENCODE_VERSION="${OPENCODE_VERSION#v}" bun run build -- --single --skip-web-ui

# Keep cross-stage artifacts small. The compiled binary is standalone; the
# bridge only needs the client package source (its exports map points at
# src/*.ts, so the whole src tree travels).
RUN set -e; \
    set -- dist/*/bin/opencode; \
    [ "$#" -eq 1 ] && [ -x "$1" ]; \
    install -D -m 0755 "$1" /out/bin/opencode; \
    install -d /out/client; \
    cp /build/opencode/packages/client/package.json /out/client/package.json; \
    cp -a /build/opencode/packages/client/src /out/client/src; \
    cp -a /build/opencode/packages/schema/src /out/schema-src

# ──────────────────────
# Stage 2: runtime image
# ──────────────────────
FROM docker.io/oven/bun:1.4.4-debian@sha256:93d5032fe06d163427822dc1598f420363759bb18155c9cc90eb1be05a64a19e AS runtime

ARG DEBIAN_SNAPSHOT
ARG SOURCE_REVISION
# WITH_TOOLCHAINS=false (default): slim runtime — no Rust/Go/C++ toolchains.
# Pass --build-arg WITH_TOOLCHAINS=true for the fat image (CI, dev tenants).
ARG WITH_TOOLCHAINS=false

# Expose both the human release and immutable source revision at runtime.
ARG OPENCODE_VERSION
ARG OPENCODE_REF
ENV OPENCODE_IMAGE_REF="${OPENCODE_VERSION}@${OPENCODE_REF}"
# !1735 review KG-3 / !1699 JE-3: the updater's readPolicy() reads only
# config.json/opencode.json/opencode.jsonc in the global config dir and never
# reads OPENCODE_CONFIG, so the lane config's "update": "disable" pin never
# reaches it — the effective policy was the default "notify" and the TUI's
# background check GETs opencode.ai. This kill switch is what upstream
# actually honours (updater.ts inspect() gate). The manual
# `opencode upgrade`/`update` command is NOT covered by this switch — the
# wrapper refuses it (KG-1/JE-2).
ENV OPENCODE_DISABLE_AUTOUPDATE=1
# !1735 review KG-3 / !1699 JE-3: the updater's readPolicy() reads only
# config.json/opencode.json(openc) in the global config dir (updater.ts) and
# never reads OPENCODE_CONFIG, so the lane config's "update": "disable" pin
# never reaches it — the effective policy was the default "notify" and the
# interactive TUI's background check still GETs opencode.ai. This kill
# switch is what upstream actually honours (updater.ts inspect() gate), so
# the background update check is disabled at the source. The manual
# `opencode upgrade`/`update` command is NOT covered by this switch — the
# wrapper refuses it (KG-1/JE-2).
ENV OPENCODE_DISABLE_AUTOUPDATE=1

# WI#357 run-106 GJ-3(a): sha256 of the checkout's
# scripts/opencode-exposure-guard.sh, passed by build-worker-image.sh and
# mt-admin's build_opencode2_worker. The final --image-filesystem assert
# compares it against the installed wrapper's digest: the byte-identity
# reference (/app/scripts) ships inside the image, so a root RUN could
# rewrite both files identically. This detects accidental drift; an adversarial
# Dockerfile edit can still defeat it by replacing the environment or checker
# (run-109 GW-3). Absent or mismatched fails the build with the checker intact.
# WI#425 GX-3: the ARG is declared right above the final assert RUN, so a
# wrapper edit invalidates only that layer instead of every runtime-stage
# layer below the old mid-file declaration.

LABEL org.opencontainers.image.title="LunarWing OpenCode 2 Worker" \
      org.opencontainers.image.description="Persistent OpenCode 2 worker with WebSocket agent communication" \
      org.opencontainers.image.version="1.0.0" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.opencontainers.image.toolchain-profile="${WITH_TOOLCHAINS}"

COPY --from=docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

RUN set -eu; \
    test -s /etc/ssl/certs/ca-certificates.crt; \
    rm -f /etc/apt/sources.list.d/debian.sources; \
    printf '%s\n' \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ trixie main" \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ trixie-updates main" \
      "deb https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/ trixie-security main" \
      > /etc/apt/sources.list; \
    timeout -k 30 240 apt-get -o Acquire::Check-Valid-Until=false -o Acquire::Retries=0 -o Acquire::https::Timeout=60 --error-on=any update; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=0 -o Acquire::https::Timeout=60 install -y --no-install-recommends apt; \
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' apt)" ge 3.0.4; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends \
      tini \
      python3 \
      python3-pip \
      python3-venv \
      git \
      ripgrep \
      curl \
      wget \
      ca-certificates \
      openssh-client \
      jq \
      neovim; \
    command -v ssh >/dev/null; \
    update-ca-certificates; \
    rm -rf /var/lib/apt/lists/* \
      /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache

# Toolchain packages: only when WITH_TOOLCHAINS=true.
RUN if [ "${WITH_TOOLCHAINS}" = "true" ]; then \
      set -eu; \
      timeout -k 30 240 apt-get -o Acquire::Check-Valid-Until=false -o Acquire::Retries=3 -o Acquire::https::Timeout=60 --error-on=any update; \
      timeout -k 30 1800 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends \
        python3-dev \
        build-essential \
        gcc \
        g++ \
        libc-dev \
        binutils \
        cmake \
        ninja-build \
        clang \
        lld \
        llvm \
        libclang-dev \
        pkg-config \
        libssl-dev \
        zlib1g-dev \
        libsqlite3-dev \
        libpq-dev \
        libffi-dev \
        libz-dev \
        liblzma-dev \
        libzstd-dev \
        protobuf-compiler \
        libprotobuf-dev \
        musl-tools \
        libcurl4-openssl-dev \
        libxml2-dev \
        autoconf \
        automake \
        libtool \
        meson \
        nodejs \
        npm; \
      rm -rf /var/lib/apt/lists/* \
        /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache; \
    fi

# ── Rust toolchain (only with WITH_TOOLCHAINS=true) ───────────────────
ENV RUSTUP_HOME=/usr/local/rustup

RUN if [ "${WITH_TOOLCHAINS}" = "true" ]; then \
      set -eu; \
      case "$(dpkg --print-architecture)" in \
        amd64) RUST_TARGET=x86_64-unknown-linux-gnu; RUSTUP_SHA=20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c ;; \
        arm64) RUST_TARGET=aarch64-unknown-linux-gnu; RUSTUP_SHA=e3853c5a252fca15252d07cb23a1bdd9377a8c6f3efa01531109281ae47f841c ;; \
        *) echo "unsupported Rust architecture" >&2; exit 1 ;; \
      esac; \
      rm -f /tmp/rustup-init; \
      curl --retry 2 --retry-delay 5 --retry-connrefused --retry-max-time 180 \
        -fsSLo /tmp/rustup-init \
        "https://static.rust-lang.org/rustup/archive/1.28.2/${RUST_TARGET}/rustup-init"; \
      echo "${RUSTUP_SHA}  /tmp/rustup-init" | sha256sum -c -; \
      chmod +x /tmp/rustup-init; \
      CARGO_HOME=/usr/local/cargo /tmp/rustup-init -y --no-modify-path \
        --profile minimal --default-toolchain 1.96.1 \
      ; rm /tmp/rustup-init; \
      chmod -R a+rX /usr/local/rustup /usr/local/cargo; \
    fi

# ── Go toolchain (only with WITH_TOOLCHAINS=true) ──────────────────────
RUN if [ "${WITH_TOOLCHAINS}" = "true" ]; then \
      set -eu; \
      case "$(dpkg --print-architecture)" in \
        amd64) GO_SHA=174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91 ;; \
        arm64) GO_SHA=6646f0fca41f88090aef3ebbfc2b93a80b33c329f16f8a140302809eea0ebbdb ;; \
        *) echo "unsupported Go architecture" >&2; exit 1 ;; \
      esac; \
      ARCH=$(dpkg --print-architecture); \
      rm -f /tmp/go.tgz; \
      curl --retry 2 --retry-delay 5 --retry-connrefused --retry-max-time 180 \
        -fsSLo /tmp/go.tgz "https://go.dev/dl/go1.27.5.linux-${ARCH}.tar.gz"; \
      echo "${GO_SHA}  /tmp/go.tgz" | sha256sum -c -; \
      tar -C /usr/local -xzf /tmp/go.tgz; \
      rm /tmp/go.tgz; \
    fi

# WI#1346: build-time proof of the Go pin above. `GOTOOLCHAIN=local` (no
# toolchain download) must report the pinned archive version for this image's
# architecture, and a dependency-free program must compile and run with
# GOPROXY=off — no network, no module fetch. The scratch tree is removed
# again, so this layer keeps neither a build cache nor telemetry state.
RUN if [ "${WITH_TOOLCHAINS}" = "true" ]; then \
      set -eu; \
      go_smoke="$(mktemp -d)"; \
      [ "$(HOME="${go_smoke}" GOTOOLCHAIN=local /usr/local/go/bin/go version)" = "go version go1.27.5 linux/$(dpkg --print-architecture)" ]; \
      printf 'package main\n\nimport "fmt"\n\nfunc main() { fmt.Println("lunarwing go smoke ok") }\n' > "${go_smoke}/main.go"; \
      ( cd "${go_smoke}" && HOME="${go_smoke}" GOTOOLCHAIN=local GOPROXY=off GOCACHE="${go_smoke}/cache" GOPATH="${go_smoke}/gopath" /usr/local/go/bin/go run main.go ); \
      rm -rf "${go_smoke}"; \
    fi
ENV GOROOT=/usr/local/go \
    GOPATH=/home/opencode2/go \
    CARGO_HOME=/home/opencode2/.cargo \
    PATH=/home/opencode2/.cargo/bin:/usr/local/cargo/bin:/usr/local/go/bin:/home/opencode2/go/bin:$PATH

# ── non-root user ──────────────────────
# Keep IDs synchronized with ic/scripts/lunarwing-mt-admin.sh (opencode2 =
# 10003, distinct from opencode 10001 and kimi 10002) so two opencode lanes on
# one tenant keep separate userns identities. WI#454 adds the bridge identity.
ARG SOURCE_DATE_EPOCH=0
RUN groupadd --gid 10003 opencode2 \
    && useradd --uid 10003 --gid 10003 -m -d /home/opencode2 opencode2 \
    && useradd --uid 10103 --gid 10003 -m -d /home/opencode2-bridge opencode2-bridge \
    && shadow_entry="$(getent shadow opencode2)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))" \
    && shadow_entry="$(getent shadow opencode2-bridge)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))"

# ── app layout ─────────────────────────
WORKDIR /app

# WI#357: the pinned binary moves aside so the exposure-guard wrapper can own
# /usr/local/bin/opencode. The wrapper refuses the self-exposure command
# surface (service/pair, non-loopback serve) even when invoked through layers
# the session permission ruleset cannot see (bash -c, absolute paths).
COPY --from=builder /out/bin/opencode /usr/local/lib/opencode2/opencode
COPY --from=builder /out/client /app/node_modules/@opencode/client
# @opencode/client's generated types import from @opencode/schema and
# @opencode/protocol; both resolve as source via their exports maps.
COPY --from=builder /out/schema-src /app/node_modules/@opencode/schema/src
COPY --from=builder /build/opencode/packages/schema/package.json /app/node_modules/@opencode/schema/package.json
COPY --from=builder /build/opencode/packages/protocol/src /app/node_modules/@opencode/protocol/src
COPY --from=builder /build/opencode/packages/protocol/package.json /app/node_modules/@opencode/protocol/package.json

COPY entrypoint.sh entrypoint-split.sh health_server.py agent_comm_protocol.json ./
# WI#357 (run-79 EI-5): the exposure controls (wrapper, policy assert,
# compile-out guard, lane config) must be root-owned and read-only — the
# agent user gets edit/write on the workspace, so an agent-writable config
# could append an allow rule or "share":"auto" that the v2 config watcher
# would reload, and an agent-writable bridge ruleset would take effect at
# the next bridge restart. The entrypoint re-derives the runtime config
# from this read-only copy at every boot (workspace copy is untrusted).
# The boot script, health server and protocol are protected too: a container
# restart reuses its filesystem, so an agent edit there would otherwise persist.
COPY scripts/ ./scripts/
COPY config/ ./config/

# RG-1: COPY preserves the build context's modes, so a checkout made under a
# restrictive umask (mt-admin's private tenant clone has 0700 dirs / 0600 files)
# ships /app/config and /app/scripts unreadable by the task uid 10003 even
# though every root-side check passes. Add the read/traverse bits first so the
# read-only pass below cannot turn 0600 into an unreadable 0400.
RUN set -eu; \
    command -v setpriv >/dev/null; \
    chmod -R a+rX /app/config /app/scripts; \
    chmod a+rx /app/entrypoint.sh /app/entrypoint-split.sh /app/health_server.py; \
    chmod a+r /app/agent_comm_protocol.json

# WI#357 (run-79 EI-5): the exposure controls must be root-owned and read-only.
# Kept as the pinned instruction the BuildKit-parser policy gate matches.
# WI#529 rewrite contract: consumers never write these inputs. entrypoint.sh
# copies config/opencode2.json into the workspace and chmods u+w the COPY; the
# baked file stays read-only. See docs/ops/WORKER-CONTAINERS.md →
# "Baked-config rewrite contract (WI#529)".
RUN chmod +x /app/entrypoint.sh /app/entrypoint-split.sh /app/health_server.py \
    && chmod -R a-w /app/scripts /app/config /app/entrypoint.sh /app/entrypoint-split.sh /app/health_server.py /app/agent_comm_protocol.json

# RG-1: prove the task uid can really read what it must, instead of relying on
# root-side checks that pass even when the inputs are 0600 root:root. Fails the
# BUILD on any EACCES or on a non-root-owned / world-writable policy input.
RUN set -eu; \
    test -z "$(find -L /app/scripts /app/config /app/entrypoint.sh /app/entrypoint-split.sh \
      /app/health_server.py /app/agent_comm_protocol.json \
      \( ! -uid 0 -o -perm /222 \) -print)"; \
    setpriv --reuid=10003 --regid=10003 --clear-groups \
      find -L /app/scripts /app/config /app/entrypoint.sh /app/entrypoint-split.sh \
      /app/health_server.py /app/agent_comm_protocol.json \
      -type f -exec cat -- {} + >/dev/null

# WI#665: managed Console-policy. opencode loads /etc/opencode as MANAGED
# settings, above every project, global and explicit config document
# (packages/core/src/config/discovery.ts at the v2.7.0 pin), and
# splits a managed document's `policies` off to load first so they keep final
# authority (packages/core/src/config.ts:347-360). The `integration.use` deny
# therefore holds when the real binary is started without the wrapper, from a
# workspace config, or with a saved Console login. Managed settings also load
# after every project document, so the file's only ordinary setting is the
# WI#947 `automations: false` control; a project `automations: true` cannot
# outrank it. Any other setting could shadow the lane's own and is refused by
# scripts/exposure_policy_assert.py, which also pins the installed copy to
# /app/config/managed/opencode.json.
RUN install -D -m 0444 -o 0 -g 0 \
        /app/config/managed/opencode.json /etc/opencode/opencode.json \
    && test "$(stat -c '%u:%g:%a' /etc/opencode/opencode.json)" = "0:0:444" \
    && test "$(stat -c '%u:%g:%a' /etc/opencode)" = "0:0:755"

# WI#357: install the exposure-guard wrapper as the only PATH-visible
# opencode entrypoint, then fail the BUILD when the policy regresses:
# lane config must pin share/update off, the entrypoint must not invoke
# service mode, the wrapper must refuse service/pair, and the built binary
# must contain no OpenTunnel client markers (the compile-out guard in
# scripts/compile_out_remote_tunnel.py keeps that true on version bumps).
RUN install -D -m 0755 /app/scripts/opencode-exposure-guard.sh /usr/local/bin/opencode \
    && python3 /app/scripts/exposure_policy_assert.py \
        --lane /app \
        --profile opencode2 \
        --binary /usr/local/lib/opencode2/opencode

# Fail the BUILD (not container startup) if the bridge's SDK import can't
# resolve — the client build above is best-effort, so verify the exact import
# the worker depends on. scripts/sdk_surface_assert.ts constructs a client
# (pure construction — no server contact) and asserts typeof for every method
# path the bridge calls, plus asserts every event name the bridge matches on
# is still a member literal of the pinned generated V2Event union shipped
# above (EventSubscribeOutput = V2Event is what event.subscribe yields; a
# literal surviving only in the v1 compat schema no longer counts — WI#369
# DF-2). Both checks are driven by the one committed list in
# scripts/sdk_surface.ts, which the executor self-test binds three ways: to
# the injected mock, to the call sites / event literals extracted from every
# non-test scripts/*.ts source, and — behaviourally, via a recording Proxy
# over the mock — to every client leaf path the suite actually touches
# (WI#329, WI#369 DF-1). Upstream SDK drift like WI#320 F7
# (session.message.list / session.permission.reply do not exist; both are
# top-level groups) or an event rename in the v2 union fails the image build
# instead of dying at runtime (WI#303). Call argument and event payload
# shapes are covered separately at the builder stage by the tsc --noEmit
# gate (WI#369, see tsconfig.sdk-surface.json).
#
# Build-time self-tests run under a throwaway HOME rooted in the trap-cleaned
# TMPDIR: OpenCode 2 appends a timestamped, randomly-IDed line to
# XDG_DATA_HOME/opencode/log/opencode.log on EVERY start (including
# `opencode --version`), and Bun keeps caches under $HOME. With the default
# root HOME both land inside the image layer, so the candidate-vs-rebuild
# whole-image digest gate failed on every pipeline (work item #177).
# Redirecting HOME and the XDG dirs keeps every byte of that per-run state
# out of the image.
RUN set -eu; \
    export TMPDIR=/tmp/opencode2-build-tests; \
    export HOME="$TMPDIR/home"; \
    export XDG_DATA_HOME="$HOME/.local/share" \
           XDG_CACHE_HOME="$HOME/.cache" \
           XDG_CONFIG_HOME="$HOME/.config" \
           XDG_STATE_HOME="$HOME/.local/state"; \
    mkdir -p "$HOME"; \
    trap 'rm -rf /tmp/opencode2-build-tests' EXIT; \
    cd /app && bun scripts/sdk_surface_assert.ts
# `opencode --version` prints "opencode v<semver>" (name + v + version baked
# in at build time above). Compare against exactly that, and LOG the actual
# value on mismatch — a bare `test` fails this step with zero output, which
# made this lane's repeated silent build failures painful to diagnose.
RUN set -eu; \
    export TMPDIR=/tmp/opencode2-build-tests PYTHONDONTWRITEBYTECODE=1; \
    export HOME="$TMPDIR/home"; \
    export XDG_DATA_HOME="$HOME/.local/share" \
           XDG_CACHE_HOME="$HOME/.cache" \
           XDG_CONFIG_HOME="$HOME/.config" \
           XDG_STATE_HOME="$HOME/.local/state"; \
    mkdir -p "$HOME"; \
    trap 'rm -rf /tmp/opencode2-build-tests' EXIT; \
    actual="$(/usr/local/bin/opencode --version)" \
    && expected="opencode v${OPENCODE_VERSION#v}" \
    && { [ "$actual" = "$expected" ] \
         || { echo "FATAL: opencode --version reported '$actual', expected '$expected'" >&2; exit 1; }; } \
    && cd /app \
    && bun scripts/path_expand_test.ts \
    && bun scripts/opencode_result_test.ts \
    && bun scripts/opencode_task_executor_test.ts \
    && bun scripts/sdk_surface_test.ts \
    && bun scripts/sdk_surface_assert_test.ts \
    && bun scripts/lunarwing_tool_proxy_test.ts \
    && bun scripts/lunarwing_tool_plugin_test.ts \
    && bun scripts/lunarwing_bridge_test.ts \
    && bun test scripts/task_runner_test.ts \
    && python3 scripts/prepare_reproducible_build_test.py \
    && python3 scripts/study_notes_config_test.py \
    && python3 scripts/exposure_policy_assert_test.py \
    && python3 scripts/console_policy_eval_test.py \
    && python3 scripts/image_config_policy_test.py \
    && python3 scripts/entrypoint_config_test.py \
    && python3 scripts/compile_out_remote_tunnel_test.py \
    && python3 scripts/runtime_smoke_test.py \
    && python3 scripts/config_integrity_test.py \
    && for leaked in /root/.bun /root/.local /root/.cache /root/.config; do \
           [ ! -e "$leaked" ] \
           || { echo "FATAL: build-time self-tests leaked per-build state at $leaked — refusing to bake a non-reproducible layer" >&2; exit 1; }; \
       done

# ── XDG directories for opencode state ────────────────────────
RUN mkdir -p /home/opencode2/.local/share/opencode \
             /home/opencode2/.config/opencode \
             /workspace \
             /var/log/lunarwing \
             /app/results \
    && chown -R opencode2:opencode2 /home/opencode2 /workspace /var/log/lunarwing /app/results

RUN install -d -o root -g opencode2 -m 3770 /run/lunarwing-shared \
    && install -d -o opencode2 -g opencode2 -m 2711 /run/lunarwing-shared/runner \
    && install -d -o opencode2-bridge -g opencode2 -m 2711 /run/lunarwing-shared/tool-proxy

# cp -a preserves setgid from the builder's source directories. Dependencies
# stay root-owned and readable, with privilege and write bits stripped.
RUN chmod -R a-s,a-w /app/node_modules

# WI#424 control 6: run the smoke against a real started entrypoint, not the
# empty process table and throwaway HOME of a Dockerfile RUN.
#
# WI#511: --network=none gives this step its OWN network namespace, so its
# listener check judges only what the worker starts. mt-admin builds every
# worker with `podman build --network=host` (the host netns is the only one
# that can reach the network on those hosts), and a build step sharing it
# reads the HOST's socket table — sshd, NetBird and every other host listener
# then masquerade as worker exposure and fail the guard. The check logic was
# always right; it was aimed at the wrong namespace.
#
# The step needs nothing but loopback, which both builders bring UP in the
# private netns (verified under podman 5.8.2 rootless/rootful --network=host
# and BuildKit v0.34.1-rootless). Attribution by uid is NOT used: Podman RUN
# steps have a private PID namespace, hiding host socket owners; CI BuildKit
# shares buildkitd's PID namespace with --oci-worker-no-process-sandbox, not
# the host's. Any uid-based narrowing would also let a listener opened as
# another in-container uid escape the gate.
# This gate stays as strict as WI#424 wrote it; only its scope is corrected.
RUN --network=none bash /app/scripts/runtime_smoke_entrypoint.sh

# The split identities are part of the final image configuration. Declare them
# before the filesystem assertion so the policy check validates the metadata
# that the runtime image actually carries.
ENV OPENCODE2_TASK_UID=10003 \
    OPENCODE2_TASK_GID=10003 \
    OPENCODE2_BRIDGE_UID=10103
USER 10003:10003

# Check the final runtime filesystem, after all COPY/chown/chmod operations.
# The wrapper anchor ARG (WI#357 run-106 GJ-3(a), WI#425 GX-3 layer-locality)
# is declared here so the digest comparison is visible at the assert and a
# wrapper edit invalidates only this layer's cache, not the whole runtime
# stage. build-worker-image.sh and mt-admin's build_opencode2_worker pass it.
ARG LUNARWING_WRAPPER_SHA256=
RUN python3 /app/scripts/exposure_policy_assert.py --lane /app --profile opencode2 --image-filesystem

# ── ports ──────────────────────
EXPOSE 8443
EXPOSE 9090

# ── health check ───────────────────────
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD curl -sf http://127.0.0.1:8443/health || exit 1

STOPSIGNAL SIGTERM

ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
CMD ["--mode", "websocket"]
