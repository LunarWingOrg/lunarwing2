# Keep release inputs immutable: the CLI version is cross-checked against the
# committed npm lock, and package indexes come from one Debian snapshot.
ARG KIMI_CODE_VERSION=2.11.1
# WI#1159: the lane's commit pin. 2.11.1 is an npm version, not a commit, so
# KIMI_CODE_VERSION alone could not satisfy "every lane pin is a commit SHA".
# This is the commit the published 2.11.1 tarball was built from: the upstream
# tag @moonshot-ai/kimi-code@2.11.1 peels to it and the npm SLSA provenance
# statement names the same gitCommit. The installed tarball stays pinned by
# kimi-cli/package-lock.json's integrity hash; this ARG records the source
# commit and is validated as a full 40-hex commit by validate_config.py.
# WI#1190: a global ARG is invisible inside a stage unless that stage
# re-declares it, so the commit must be re-declared in the builder and runtime
# stages before it can be recorded. The runtime stage labels the image with it
# and the builder stage gates the installed package on it, so --build-arg
# KIMI_SOURCE_REF=<x> is a real build input and the shipped image carries the
# commit. validate_config.py ties this value to KIMI_CODE_VERSION through
# kimi-cli/source-ref.json.
ARG KIMI_SOURCE_REF=bb7aaadbc5bc666ec0753274acc8097ed8203462
ARG DEBIAN_SNAPSHOT=20261230T083227Z
ARG SOURCE_REVISION=unknown

# ──────────────────────────────
# Stage 1: build the bridge + tests
# ──────────────────────────────
FROM docker.io/library/node:24.24.0-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202 AS builder

ARG DEBIAN_SNAPSHOT
WORKDIR /build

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
    timeout -k 30 1200 apt-get -o Acquire::Retries=3 -o Acquire::https::Timeout=60 install -y --no-install-recommends \
      python3 make g++ ca-certificates; \
    update-ca-certificates; \
    rm -rf /var/lib/apt/lists/* \
      /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache

COPY scripts/package.json scripts/package-lock.json scripts/tsconfig.json ./scripts/
COPY scripts/*.ts ./scripts/
# entrypoint_config_test.js reads ../entrypoint.sh — ship it in the build
# stage so the in-build test gate validates the actual shipped entrypoint.
COPY entrypoint.sh entrypoint-split.sh /build/
# WI#400: entrypoint_config_test.js also reads ../entrypoint-task-setup.sh
# (the config section moved there); ship it beside entrypoint.sh so the
# in-build npm test gate validates the actual shipped setup script.
COPY entrypoint-task-setup.sh /build/entrypoint-task-setup.sh
# WI#454 (!1873 run-202 NM-1): the /ready tests in entrypoint_config_test.js
# load ../health_server.py and the runner-launch tests run
# ../task_runner_bind.py; without these COPYs the in-build npm test gate
# fails with ENOENT and the image build with it.
COPY health_server.py task_runner_bind.py /build/
# WI#206 fixtures: the headless-guard tests read /build/hooks/ and
# /build/config/ during the in-build npm test gate (same builder-stage
# pattern as entrypoint.sh above). Without these COPYs the 7 new
# headless_command_guard / entrypoint policy tests fail with ENOENT and
# the image build gate fails (inttest 2026-09-22 15:16, barracuda).
COPY hooks/ /build/hooks/
COPY config/ /build/config/
COPY scripts/worker-download-retry.sh /build/worker-download-retry.sh

WORKDIR /build/scripts
RUN set -eu; \
    . /build/worker-download-retry.sh; \
    wdr_retry "npm ci (bridge scripts)" "rm -rf node_modules" 'npm ci --ignore-scripts'; \
    npx tsc -p tsconfig.json; \
    npm test; \
    rm -rf node_modules/.cache

# ── Locked CLI and offline contract gate ─────────────────────────────────────
# The general worker suite uses CLI shims. Install the locked CLI, apply the
# worker feedback patch, and pass the installed binary to the real-CLI suite.
# Only this gate requires a runnable CLI; the general host suite can self-skip
# the upstream invocations if the CLI is absent. The feedback route probe
# binds only on loopback, with external networking disabled for the test.
# WI#1190: re-declared here so the stage can read the commit; the install
# below refuses a lock entry whose version does not carry the reviewed commit
# pin, so the pin gates the build instead of riding along as metadata.
ARG KIMI_CODE_VERSION
ARG KIMI_SOURCE_REF
COPY kimi-cli/package.json kimi-cli/package-lock.json kimi-cli/source-ref.json kimi-cli/verify-source-ref.mjs /opt/kimi-cli/
RUN set -eu; \
    . /build/worker-download-retry.sh; \
    wdr_retry "npm ci (kimi CLI)" "rm -rf /opt/kimi-cli/node_modules" \
      'npm ci --omit=dev --prefix /opt/kimi-cli'; \
    node /build/scripts/disable_kimi_feedback.js "$KIMI_CODE_VERSION" /opt/kimi-cli
# WI#1190: the commit pin gates the build instead of riding along as metadata.
# The reviewed map names the commit, tarball and integrity for the installed
# version; a version bump that leaves KIMI_SOURCE_REF behind, a pin that names
# another project's commit, or a lockfile tarball the map does not review all
# fail here, and so does a pin that is not a full 40-hex commit. Network-free:
# the gate only reads the committed files.
RUN --network=none node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli
RUN --network=none KIMI_WORKER_TEST_BUNDLE=/opt/kimi-cli/node_modules/@moonshot-ai/kimi-code/dist/main.mjs \
    KIMI_BIN=/opt/kimi-cli/node_modules/.bin/kimi \
    node --test --test-timeout=120000 /build/scripts/kimi_cli_contract_test.js

# ──────────────────────────────
# Stage 2: runtime image
# ──────────────────────────────
FROM docker.io/library/node:24.24.0-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202 AS runtime

ARG DEBIAN_SNAPSHOT
ARG SOURCE_REVISION
# WI#1190: re-declared in the runtime stage so the shipped image records the
# commit the installed tarball was built from, independent of the LunarWing
# checkout revision in org.opencontainers.image.revision.
ARG KIMI_SOURCE_REF
# WITH_TOOLCHAINS=false (default): slim runtime — no Rust/Go/C++ toolchains.
# Pass --build-arg WITH_TOOLCHAINS=true for the fat image (CI, dev tenants).
ARG WITH_TOOLCHAINS=false

LABEL org.opencontainers.image.title="LunarWing Kimi Code Worker" \
      org.opencontainers.image.description="Persistent Kimi Code CLI worker with WebSocket agent communication" \
      org.opencontainers.image.version="1.0.0" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.opencontainers.image.toolchain-profile="${WITH_TOOLCHAINS}" \
      org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"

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
        libcurl4-openssl-dev \
        libxml2-dev \
        protobuf-compiler \
        libprotobuf-dev \
        musl-tools \
        autoconf \
        automake \
        libtool \
        meson \
        nodejs \
        npm; \
      rm -rf /var/lib/apt/lists/* \
        /var/log/apt/* /var/log/dpkg.log* /var/log/alternatives.log* /var/cache/ldconfig/aux-cache; \
    fi

# ── Rust toolchain (only with WITH_TOOLCHAINS=true) ───────────────────────────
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

# ── Go toolchain (only with WITH_TOOLCHAINS=true) ──────────────────────────────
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
# WI#454/ME-1: the image-wide PATH carries ONLY root-owned directories.
# Since WI#400 the container runs as root, and every root-side command
# resolution (the image HEALTHCHECK, the root entrypoint on an in-place
# restart, the bridge's setpriv lookup) walks this PATH — task-owned
# entries first would let the task uid plant a file that root executes.
# The task gets its toolchain directories at the privilege drop instead
# (as_task in entrypoint.sh; the executor's child env).
ENV GOROOT=/usr/local/go \
    GOPATH=/home/kimi/go \
    CARGO_HOME=/home/kimi/.cargo \
    PATH=/usr/local/cargo/bin:/usr/local/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# ── non-root user ──────────────────────
# Keep IDs synchronized with ic/scripts/lunarwing-mt-admin.sh. Rootless Podman
# maps the tenant's host identity onto these IDs so private read-only mounts
# remain accessible without making state world-readable.
# WI#454: the image defaults to the task identity. mt-admin starts a second
# container as the distinct bridge uid; both share this group for the workspace
# and IPC volume, and neither container runs its long-lived workload as root.
ARG SOURCE_DATE_EPOCH=0
RUN groupadd --gid 10002 kimi \
    && useradd --uid 10002 --gid 10002 -m -d /home/kimi kimi \
    && useradd --uid 10102 --gid 10002 -m -d /home/kimi-bridge kimi-bridge \
    && shadow_entry="$(getent shadow kimi)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))" \
    && shadow_entry="$(getent shadow kimi-bridge)" \
    && shadow_day="$(printf '%s' "$shadow_entry" | cut -d: -f3)" \
    && test "${shadow_day:-0}" = "$((SOURCE_DATE_EPOCH / 86400))"

# ── app layout ─────────────────
WORKDIR /app

COPY --from=builder /build/scripts/ /app/scripts/
# /app stays root-owned and read-only to both runtime identities.
COPY entrypoint.sh entrypoint-split.sh entrypoint-task-setup.sh health_server.py task_runner_bind.py agent_comm_protocol.json ./
COPY config/ ./config/
COPY hooks/ ./hooks/

RUN chmod +x /app/entrypoint.sh /app/entrypoint-split.sh /app/entrypoint-task-setup.sh /app/health_server.py \
    && command -v setpriv >/dev/null

# ── Kimi Code CLI ─────────────────────────────────────────────────────────────
# npm ci verifies every bridge and CLI dependency against committed integrity
# hashes. An override that disagrees with the lock fails instead of re-resolving.
ARG KIMI_CODE_VERSION
ENV KIMI_CODE_IMAGE_VERSION="${KIMI_CODE_VERSION}"
COPY kimi-cli/package.json kimi-cli/package-lock.json kimi-cli/source-ref.json kimi-cli/verify-source-ref.mjs /opt/kimi-cli/
# Node 24.24.0 ships npm 11.21.3 with tar 7.5.22. The runtime install below
# pins npm 12.0.2 with tar 7.5.19. Both meet the 7.5.19 floor for CVE-2026-59873.
# The trailing touch pins the /usr/local directory mtime: this step does not
# always modify the directory itself, so depending on the run the layer tar
# records either the base image mtime or SOURCE_DATE_EPOCH (clamped by
# rewrite-timestamp) — flaking the candidate vs clean-rebuild digest gate
# (worker-kimi-candidate in pipelines 5158, 5263, 5390, 5481, 5734).
# Bind the builder's retry helper only for this RUN; it is not a runtime input.
RUN --mount=type=bind,from=builder,source=/build/worker-download-retry.sh,target=/tmp/worker-download-retry.sh,ro \
    test "$(node -p "require('/opt/kimi-cli/package.json').dependencies['@moonshot-ai/kimi-code']")" = "${KIMI_CODE_VERSION}" && \
    . /tmp/worker-download-retry.sh && \
    wdr_retry "npm install -g npm@12.0.2" "-" 'npm install -g npm@12.0.2' && \
    wdr_retry "npm ci (kimi CLI runtime)" "rm -rf /opt/kimi-cli/node_modules" \
      'npm ci --omit=dev --prefix /opt/kimi-cli' && \
    node /app/scripts/disable_kimi_feedback.js "$KIMI_CODE_VERSION" /opt/kimi-cli && \
    ln -s /opt/kimi-cli/node_modules/.bin/kimi /usr/local/bin/kimi && \
    kimi --version && \
    npm cache clean --force && \
    rm -rf /root/.npm/_logs /tmp/node-compile-cache && \
    touch -d "@${SOURCE_DATE_EPOCH}" /usr/local
# WI#1190: the runtime install runs the same gate as the builder, so an
# override of either build-arg cannot publish an image whose provenance record
# names a commit the installed tarball was not built from.
RUN --network=none node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli

# ── XDG directories for kimi state ────────────────────────────────────────────
RUN mkdir -p /home/kimi/.kimi-code \
             /home/kimi/.cargo \
             /home/kimi/go \
             /workspace \
             /var/log/lunarwing \
             /app/results \
    && chown -R kimi:kimi /home/kimi /workspace /var/log/lunarwing /app/results

# WI#206: task-side inputs must be readable but remain root-owned and read-only.
# WI#529 rewrite contract: consumers never write these inputs. The task setup
# writes $KIMI_CODE_HOME/config.toml from a temp file and leaves the baked
# /app/config/config.toml untouched; see docs/ops/WORKER-CONTAINERS.md →
# "Baked-config rewrite contract (WI#529)".
RUN set -eu; \
    chmod -R a+rX /app/config /app/hooks /app/scripts; \
    chmod a+r /app/health_server.py /app/task_runner_bind.py /app/agent_comm_protocol.json; \
    chmod 0555 /app/entrypoint.sh /app/entrypoint-task-setup.sh /app/health_server.py; \
    chmod -R a-w /app/config /app/hooks /app/scripts \
      /app/health_server.py /app/task_runner_bind.py /app/agent_comm_protocol.json; \
    probe_dir="$(mktemp -d)"; \
    trap 'rm -rf "$probe_dir"' EXIT; \
    chown 10002:10002 "$probe_dir"; \
    test -z "$(find -L /app/config /app/hooks /app/scripts /app/entrypoint.sh /app/entrypoint-task-setup.sh \
      /app/health_server.py /app/task_runner_bind.py /app/agent_comm_protocol.json \
      \( ! -uid 0 -o -perm /222 \) -print)"; \
    setpriv --reuid=10002 --regid=10002 --clear-groups \
      find -L /app/config /app/hooks /app/scripts /app/entrypoint.sh /app/entrypoint-task-setup.sh \
      /app/health_server.py /app/task_runner_bind.py /app/agent_comm_protocol.json \
      -type f -exec cat -- {} + >/dev/null; \
    setpriv --reuid=10002 --regid=10002 --clear-groups \
      env -i PATH="$PATH" HOME="$probe_dir" KIMI_CODE_HOME="$probe_dir/state" \
      KIMI_BASE_URL=https://example.test/v1 /app/entrypoint-task-setup.sh; \
    test -s "$probe_dir/state/config.toml"; \
    test -s "$probe_dir/state/mcp.json"

# An empty named volume inherits this group-shared mountpoint. Only the bridge
# and task containers of one lane mount it; the hub credential never lives here.
RUN install -d -o root -g kimi -m 3770 /run/lunarwing-shared \
    && install -d -o kimi -g kimi -m 2711 /run/lunarwing-shared/runner \
    && install -d -o kimi-bridge -g kimi -m 2711 /run/lunarwing-shared/tool-proxy

# WI#206: the baked policy (guard config + PreToolUse hook) must not be
# editable by either runtime identity.
RUN find /app/config /app/hooks /app/scripts -type d -exec chmod 0555 {} + \
    && find /app/config /app/hooks /app/scripts -type f -exec chmod 0444 {} + \
    && chmod 0555 /app/entrypoint.sh /app/entrypoint-split.sh /app/entrypoint-task-setup.sh \
    && test "$(stat -c %a /app/entrypoint.sh)" = 555 \
    && test "$(stat -c %a /app/entrypoint-split.sh)" = 555 \
    && test "$(stat -c %a /app/entrypoint-task-setup.sh)" = 555

# ── ports ──────────────────────
EXPOSE 8443
EXPOSE 9090

# ── health check ───────────────────────
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD /usr/bin/curl -sf http://127.0.0.1:8443/ready || exit 1

# WI#454: task containers use this default; mt-admin explicitly selects the
# bridge uid and split-bridge role for the credential-holding container.
ENV KIMI_TASK_UID=10002 \
    KIMI_TASK_GID=10002 \
    KIMI_BRIDGE_UID=10102
USER 10002:10002

ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
CMD ["--mode", "websocket"]
