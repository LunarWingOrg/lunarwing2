ARG PEBBLE_REF=2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b
ARG DEBIAN_SNAPSHOT=20261230T083227Z
ARG SOURCE_REVISION=unknown

FROM docker.io/library/rust:1.96.1-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS builder

ARG PEBBLE_REF
ARG DEBIAN_SNAPSHOT
COPY --from=docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

RUN set -eu; \
    test -s /etc/ssl/certs/ca-certificates.crt; \
    rm -f /etc/apt/sources.list.d/debian.sources; \
    printf '%s\n' \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm main" \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm-updates main" \
      "deb https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/ bookworm-security main" \
      > /etc/apt/sources.list; \
    timeout -k 30 240 apt-get -o Acquire::Check-Valid-Until=false -o Acquire::Retries=0 -o Acquire::https::Timeout=60 --error-on=any update; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=0 -o Acquire::https::Timeout=60 install -y --no-install-recommends apt; \
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' apt)" ge 2.6.2; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends git python3; \
    update-ca-certificates; \
    rm -rf /var/lib/apt/lists/* \
      /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache

WORKDIR /build

COPY pebble4lunarwing/scripts/worker-download-retry.sh /build/worker-download-retry.sh
COPY pebble4lunarwing/Cargo.toml pebble4lunarwing/Cargo.lock ./bridge/
COPY pebble4lunarwing/src ./bridge/src
# Test before the release build: the workspace-path confinement and cron
# bootstrap suites (including the FIFO/O_DIRECTORY and transient-classification
# pins) must gate the image, not just host-side runs (MR !1531 DR-3).
RUN cd bridge && cargo test --locked
RUN cd bridge && cargo build --release --locked

RUN printf '%s' "${PEBBLE_REF}" | grep -Eq '^[0-9a-f]{40}$' && \
    . /build/worker-download-retry.sh && \
    wdr_retry "pebble pinned fetch and checkout" "rm -rf /build/pebble" \
      'git init /build/pebble && git -C /build/pebble remote add origin https://github.com/nanogpt-community/pebble.git && git -C /build/pebble fetch --depth 1 origin "${PEBBLE_REF}" && git -C /build/pebble checkout --detach FETCH_HEAD' && \
    test "$(git -C /build/pebble rev-parse HEAD)" = "${PEBBLE_REF}"
# WI#477: opt-in request lifecycle markers let the bridge report accurate
# request indexes and native retry outcomes without changing normal CLI JSON.
COPY pebble4lunarwing/patches/wi477-request-events.patch /tmp/wi477-request-events.patch
RUN git -C /build/pebble apply --check /tmp/wi477-request-events.patch && \
    git -C /build/pebble apply /tmp/wi477-request-events.patch
# WI#1327: parallel tool calls in one assistant turn store one tool_result
# ConversationMessage each; upstream converts them into consecutive user
# messages, which the nano-gpt /v1/messages validator rejects with
# "missing tool_result blocks for tool_use ids". Merge adjacent tool-result
# messages in the conversion so the turn round-trips intact.
COPY pebble4lunarwing/patches/wi1327-merge-tool-results.patch /tmp/wi1327-merge-tool-results.patch
RUN git -C /build/pebble apply --check /tmp/wi1327-merge-tool-results.patch && \
    git -C /build/pebble apply /tmp/wi1327-merge-tool-results.patch
# The pinned upstream checkout ships rustls 0.23.41, which is affected by
# RUSTSEC-2026-0285 (fixed >= 0.23.45). WI#409 raises the override to 0.23.46
# for RUSTSEC-2026-0346/0347/0348/0349. Upstream also pins chacha20 0.10.1,
# which is yanked on crates.io. CVE-2026-111943 (2026-10-20, item 28) raises
# rustls-webpki to 0.103.16 (RUSTSEC-2026-0382) and webpki-roots to 1.0.10
# (RUSTSEC-2026-0381) — the distrusted emSign intermediates pair. The
# reviewed patched lock is supplied as a hashed build input instead of an
# unpinned build-time `cargo update`: it is upstream at PEBBLE_REF with only
# rustls 0.23.41 -> 0.23.46, rustls-webpki 0.103.13 -> 0.103.16,
# webpki-roots 1.0.8 -> 1.0.10, chacha20 0.10.1 -> 0.10.2, and the 2026-10-24
# security refresh (v2.1.7.0 item 3) changed: quinn 0.11.11 -> 0.11.12,
# quinn-proto 0.11.16 -> 0.11.19 (RUSTSEC-2026-0338/0339/0340/0341/0342),
# quinn-udp 0.5.15 -> 0.5.16, tokio 1.52.3 -> 1.53.3 (RUSTSEC-2026-0386)
# and clipboard-win 5.4.1 -> 5.4.3 (yanked). Only those five packages'
# version/checksum lines change; no dependency edge is re-pointed
# (run-214 NX-1) and no package is added or removed.
# 2026-10-28: pulldown-cmark 0.13.4 -> 0.13.5 (RUSTSEC-2026-0414, exponential
# event growth with ENABLE_WIKILINKS; pebble renders model output through
# Options::all(), so the option is on). Same dependency requirements and
# MSRV; only its version/checksum lines change.
# 2026-11-02: pulldown-cmark 0.13.5 -> 0.13.6 (RUSTSEC-2026-0433, quadratic
# parsing of nested image wikilinks with the same enabled option).
# 2026-11-11 (WI#610): rustix 1.1.4 -> 1.1.6 (RUSTSEC-2026-0486, unsound
# xattr functions with a zero-length buffer; affected >= 1.0.0, < 1.1.6),
# which also re-points fd-lock's rustix edge.
# 2026-12-02: pin-project-lite 0.2.17 -> 0.2.19 (0.2.16-0.2.18 yanked on
# crates.io; 0.2.19 fixes macro parsing that broke the drop guarantee).
# Only its version/checksum lines change.
# 2026-12-07 (WI#1087): serde_json 1.0.150 -> 1.0.157 (RUSTSEC-2026-0649
# RawValue-from-Map validation skip and RUSTSEC-2026-0650 stack overflow via
# "$serde_json::private::RawValue"; both patched in 1.0.157, same dependency
# set, so only its version/checksum lines change).
# 2027-01-02 (WI#1358): tokio 1.53.3 -> 1.53.5 (newest patch on the 1.53 LTS
# line), rustls 0.23.46 -> 0.23.49 and hyper 1.10.1 -> 1.13.1. tokio and rustls
# keep their dependency sets, so only their version/checksum lines change.
# hyper 1.13.1 activates futures-channel only behind its client/server
# features, which this lock does not resolve, so hyper's record loses that one
# edge; its raised `want ^0.3.2` requirement moves want 0.3.1 -> 0.3.2. Those
# two names join the verifier allowlist for this refresh; no other record
# changes and h2 stays absent (the http2 feature is off).
# The build fails if the checked-out lock or the pinned digest drift from the
# reviewed inputs, keeping the locked/reproducible-build guarantee.
COPY pebble4lunarwing/upstream/Cargo.lock /tmp/pebble-upstream-Cargo.lock
COPY pebble4lunarwing/scripts/verify_upstream_lock.py /tmp/verify-pebble-lock.py
# Canonical reviewed pin also covers mt-admin, Compose and plain docker builds.
ARG PEBBLE_LOCK_SHA256=692e316d64383df854412f15c566dc27bf2e342e6b18e26dadcf75666dba5388
RUN python3 /tmp/verify-pebble-lock.py pebble/Cargo.lock \
    /tmp/pebble-upstream-Cargo.lock "${PEBBLE_LOCK_SHA256}"
# WI#1327 (BNQ-2): gate the release build on the focused converter tests so
# the parallel tool_result merge is proven during the image build. The grep
# fails the build when the filter matches zero tests (e.g. a dropped test).
RUN cp /tmp/pebble-upstream-Cargo.lock pebble/Cargo.lock && \
    cd pebble && cargo build --release --locked --bin pebble && \
    { cargo test --release --locked --bin pebble convert_messages_ \
        > /tmp/pebble-converter-tests.log 2>&1 \
      || { cat /tmp/pebble-converter-tests.log >&2; false; }; } && \
    tail -n 40 /tmp/pebble-converter-tests.log && \
    grep -Eq 'test result: ok\. [1-9][0-9]* passed' /tmp/pebble-converter-tests.log

# --- Runtime ---
FROM docker.io/library/debian:bookworm-slim@sha256:88200866dfff7ea7f5cbcb6ec7c8a701889efe6fe859fe64d6990e4b07ea4171 AS runtime

ARG DEBIAN_SNAPSHOT
ARG SOURCE_REVISION
# WI#1200: re-declared in the runtime stage so the shipped image records the
# upstream commit the pinned pebble tree was built from, independent of the
# LunarWing checkout revision in org.opencontainers.image.revision (a global
# ARG is invisible to a stage that does not re-declare it).
ARG PEBBLE_REF
# WITH_TOOLCHAINS=false (default): slim runtime — no Rust/Go/C++ toolchains.
# Pass --build-arg WITH_TOOLCHAINS=true for the fat image (dev containers that
# must compile native code), matching the opencode/kimi toolchain profile.
ARG WITH_TOOLCHAINS=false

LABEL org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.opencontainers.image.toolchain-profile="${WITH_TOOLCHAINS}" \
      org.lunarwing.pebble.revision="${PEBBLE_REF}"
ENV PEBBLE_IMAGE_REF="${PEBBLE_REF}"

COPY --from=docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

RUN set -eu; \
    test -s /etc/ssl/certs/ca-certificates.crt; \
    rm -f /etc/apt/sources.list.d/debian.sources; \
    printf '%s\n' \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm main" \
      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm-updates main" \
      "deb https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/ bookworm-security main" \
      > /etc/apt/sources.list; \
    timeout -k 30 240 apt-get -o Acquire::Check-Valid-Until=false -o Acquire::Retries=0 -o Acquire::https::Timeout=60 --error-on=any update; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=0 -o Acquire::https::Timeout=60 install -y --no-install-recommends apt; \
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' apt)" ge 2.6.2; \
    timeout -k 30 1200 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends ca-certificates git curl procps tini openssh-client; \
    command -v ssh >/dev/null; \
    update-ca-certificates; \
    rm -rf /var/lib/apt/lists/* \
      /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache

# Toolchain packages: only when WITH_TOOLCHAINS=true. Mirrors the opencode
# worker's list so all external workers expose the same dev-tool surface.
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
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo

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
      /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain 1.96.1; \
      rm /tmp/rustup-init; \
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
ENV GOROOT=/usr/local/go \
    GOPATH=/root/go \
    PATH=/usr/local/cargo/bin:/usr/local/go/bin:/root/go/bin:$PATH

# ── Task-shell toolchain anchors (WI#334) ────────────────────────────
# Upstream pebble's Bash tool spawns every task command as
# `/bin/sh -lc <cmd>` with the process environment inherited (no env_clear;
# pebble/crates/runtime/src/bash.rs at the pinned PEBBLE_REF). On this
# Debian base /bin/sh is dash: as a login shell it reads /etc/profile, which
# resets PATH to the system default — dropping the ENV PATH above (the
# WI#320 gauntlet F6 failure) — and then sources /etc/profile.d/*.sh.
# An entrypoint.sh export cannot survive that reset, so the toolchains are
# anchored where a reset shell still finds them:
#   * /etc/profile.d/lunarwing-toolchain.sh restores the toolchain env for
#     login shells, sourcing AFTER the /etc/profile PATH reset. It must stay
#     dash-clean: dash aborts the task command on a syntax error in a
#     sourced profile.d file. Existence-guarded, so inert in the slim image.
#   * Real-binary symlinks in /usr/local/bin (cargo, rustc, go, gofmt) cover
#     sanitised shells whose fallback PATH still includes /usr/local/bin.
#   * /usr/local/bin/rustup is a wrapper that re-exports RUSTUP_HOME/
#     CARGO_HOME before delegating, keeping rustup resolvable from any shell.
#     The snippet restores the image ENV PATH order (rustup proxies, then
#     GOROOT/bin, then GOPATH/bin); the fat image pre-creates /root/go/bin so
#     `go install`ed tools resolve from the very first task command.
COPY pebble4lunarwing/scripts/toolchain-profile.sh /etc/profile.d/lunarwing-toolchain.sh
COPY pebble4lunarwing/scripts/rustup-wrapper.sh /usr/local/share/lunarwing/rustup-wrapper.sh
# RG-1: this profile snippet is *sourced* by the task's `/bin/sh -lc` shells, so
# the task uid (10004) must be able to read it. A restrictive-umask checkout would
# leave it 0600 root:root and dash would silently skip it, dropping the toolchain
# env the WI#320 gauntlet (F6) relies on. Pin the mode independently of context.
RUN chmod 0644 /etc/profile.d/lunarwing-toolchain.sh \
      /usr/local/share/lunarwing/rustup-wrapper.sh

# Build-time proof, two legs mirroring smoke-task-shell-toolchain.sh:
#   1. the real spawn mode — /bin/sh -lc with the image env (login PATH
#      reset + profile.d restore; the rustup proxies answer);
#   2. a fully sanitised shell — env -i /bin/sh -c, where only the
#      /usr/local/bin symlinks and the rustup wrapper can resolve the
#      toolchains. The command -v lines are the resolution evidence.
# WI#1346: the probe also pins the Go toolchain itself — `GOTOOLCHAIN=local
# go version` must report the archive version built above for this image's
# architecture, and a dependency-free program must compile and run with
# GOPROXY=off (no network, no module downloads). Its scratch directory is
# removed again, so the layer keeps no build cache.
RUN if [ "${WITH_TOOLCHAINS}" = "true" ]; then \
      set -eu; \
      toolchain_bins="$(ls -d /usr/local/rustup/toolchains/*/bin)"; \
      [ "$(printf '%s\n' "${toolchain_bins}" | wc -l)" = "1" ] || { \
        echo "expected exactly one rustup toolchain dir" >&2; exit 1; }; \
      ln -s "${toolchain_bins}/cargo" /usr/local/bin/cargo; \
      ln -s "${toolchain_bins}/rustc" /usr/local/bin/rustc; \
      ln -s /usr/local/go/bin/go /usr/local/bin/go; \
      ln -s /usr/local/go/bin/gofmt /usr/local/bin/gofmt; \
      install -m 0755 /usr/local/share/lunarwing/rustup-wrapper.sh /usr/local/bin/rustup; \
      mkdir -p /root/go/bin; \
      /bin/sh -lc 'set -e; go_smoke=$(mktemp -d); trap "rm -rf ${go_smoke}" EXIT; export HOME="${go_smoke}"; command -v cargo; command -v rustc; command -v go; command -v rustup; cargo --version; rustc --version; go version; rustup --version; [ "$(GOTOOLCHAIN=local go version)" = "go version go1.27.5 linux/$(dpkg --print-architecture)" ]; printf "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"lunarwing go smoke ok\") }\n" > "${go_smoke}/main.go"; cd "${go_smoke}"; GOTOOLCHAIN=local GOPROXY=off GOCACHE="${go_smoke}/cache" GOPATH="${go_smoke}/gopath" go run main.go'; \
      env -i /bin/sh -c 'set -e; go_smoke=$(mktemp -d); trap "rm -rf ${go_smoke}" EXIT; export HOME="${go_smoke}"; command -v cargo; command -v rustc; command -v go; command -v rustup; cargo --version; rustc --version; go version; rustup --version; [ "$(GOTOOLCHAIN=local go version)" = "go version go1.27.5 linux/$(dpkg --print-architecture)" ]; printf "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"lunarwing go smoke ok\") }\n" > "${go_smoke}/main.go"; cd "${go_smoke}"; GOTOOLCHAIN=local GOPROXY=off GOCACHE="${go_smoke}/cache" GOPATH="${go_smoke}/gopath" go run main.go'; \
    fi

COPY --from=builder /build/bridge/target/release/pebble4lunarwing /usr/local/bin/pebble4lunarwing
# WI#425 (control 11 pebble residual): the real pinned pebble moves aside so
# the self-update refusal wrapper can own /usr/local/bin/pebble. Task code
# reaching `pebble self-update` (via PATH or the bridge's `pebble_bin`)
# hits the wrapper; the pin stays a reviewed, reproducibly-built binary.
COPY --from=builder /build/pebble/target/release/pebble /usr/local/lib/pebble/pebble
COPY pebble4lunarwing/scripts/pebble-self-update-guard.sh /usr/local/bin/pebble
RUN chmod 0755 /usr/local/bin/pebble /usr/local/lib/pebble/pebble \
    && [ "$(stat -c %a /usr/local/bin/pebble)" = "755" ] \
    && [ "$(stat -c %U /usr/local/bin/pebble)" = "root" ]
COPY pebble4lunarwing/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY pebble4lunarwing/entrypoint-split.sh /usr/local/bin/entrypoint-split.sh
# RG-1: COPY preserves the build context's modes, so a checkout made under a
# restrictive umask ships these as 0700 root:root. The `test -x` readiness
# below runs as root and passes vacuously, but the image's USER is 10004, which
# could then not exec its own entrypoint. Pin the modes independently of the
# context and keep them root-owned and non-writable so task code cannot edit
# the launcher it runs under.
RUN chmod 0555 /usr/local/bin/entrypoint.sh /usr/local/bin/entrypoint-split.sh

# WI#324: register the LunarWing tool-proxy MCP shim for `pebble` runs.
# Pebble discovers mcpServers from $PEBBLE_CONFIG_HOME/settings.json
# (user scope, merged with — and shadowable by — the task workspace's
# .pebble/settings.json; the hub's deny-by-default allowlist stays
# authoritative either way). The shim reads the per-task
# LUNARWING_TOOL_PROXY_SOCKET / LUNARWING_TASK_ID from the env the bridge's
# executor injects into the pebble process (pebble passes its env through
# to MCP children); without them (cli mode, relay setup failure) it
# advertises zero tools. Baked root-owned 0444 in a 0555 directory. WI#400:
# with tasks dropped to PEBBLE_TASK_UID this now DOES protect it from task
# code; the flip side is that pebble's own state writes into its config
# home fail (documented in WORKER-CONTAINERS.md — model state is not
# persisted under the split).
COPY pebble4lunarwing/config/settings.json /etc/lunarwing/pebble/settings.json
RUN chmod 0555 /etc/lunarwing/pebble && chmod 0444 /etc/lunarwing/pebble/settings.json

RUN /usr/local/bin/pebble --version && \
    test -x /usr/local/bin/pebble4lunarwing && \
    test -x /usr/local/bin/entrypoint.sh && \
    test -x /usr/local/bin/entrypoint-split.sh
RUN mkdir -p /workspace && chmod 777 /workspace

# WI#454: task containers use the default non-root identity; mt-admin selects
# the distinct bridge uid for the credential-holding container. Both share a group.
ARG SOURCE_DATE_EPOCH=0
RUN groupadd --gid 10004 pebbletask \
    && useradd --uid 10004 --gid 10004 -m -d /home/pebbletask pebbletask \
    && useradd --uid 10104 --gid 10004 -m -d /home/pebble-bridge pebble-bridge \
    && shadow_entry="$(getent shadow pebbletask)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))" \
    && shadow_entry="$(getent shadow pebble-bridge)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))" \
    && mkdir -p /home/pebbletask/go \
    && chown -R pebbletask:pebbletask /home/pebbletask \
    && command -v setpriv >/dev/null

# RG-1: prove the baked task-side inputs really work as the task uid, not just as
# root. The root-run `test -x` above passes even when a restrictive build context
# left these 0700 root:root, which is exactly how the Kimi lane's 0511 entrypoint
# and unreadable config/hooks shipped unnoticed. Drop to 10004 and require it to
# read the sourced profile snippet and the baked config, and to traverse+execute
# both launchers. Root may retain owner-write on binaries and the profile;
# group/other writes are forbidden, so the task uid cannot alter these inputs.
# Fails the BUILD on any EACCES.
RUN set -eu; \
    task_inputs="/usr/local/bin/entrypoint.sh /usr/local/bin/entrypoint-split.sh \
      /usr/local/bin/pebble /usr/local/bin/pebble4lunarwing \
      /etc/profile.d/lunarwing-toolchain.sh /etc/lunarwing/pebble \
      /etc/lunarwing/pebble/settings.json"; \
    test -z "$(find -L $task_inputs \( ! -uid 0 -o -perm /022 \) -print)"; \
    setpriv --reuid=10004 --regid=10004 --clear-groups \
      find -L $task_inputs -type f -exec cat -- {} + >/dev/null; \
    setpriv --reuid=10004 --regid=10004 --clear-groups \
      /bin/sh -c 'for f in /usr/local/bin/entrypoint.sh \
        /usr/local/bin/entrypoint-split.sh /usr/local/bin/pebble \
        /usr/local/bin/pebble4lunarwing; do \
        [ -x "$f" ] || { printf "not executable as task uid: %s\n" "$f" >&2; exit 1; }; \
      done'

RUN install -d -o root -g pebbletask -m 3770 /run/lunarwing-shared \
    && install -d -o pebbletask -g pebbletask -m 2711 /run/lunarwing-shared/runner \
    && install -d -o pebble-bridge -g pebbletask -m 2711 /run/lunarwing-shared/tool-proxy

ENV PEBBLE_TASK_UID=10004 \
    PEBBLE_TASK_GID=10004 \
    PEBBLE_BRIDGE_UID=10104

ENV PEBBLE_BIN=/usr/local/bin/pebble \
    PEBBLE_MODE=websocket \
    PEBBLE_CONFIG_HOME=/etc/lunarwing/pebble \
    WS_PORT=9090 \
    HEALTH_PORT=8443 \
    WORKSPACE_ROOT=/workspace

EXPOSE 9090 8443

HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -sf http://127.0.0.1:8443/health || exit 1

USER 10004:10004

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
