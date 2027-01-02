# Multi-stage Dockerfile for the LunarWing agent (cloud deployment).
#
# Build:
#   docker build --platform linux/amd64 -t lunarwing:latest .
#
# Run:
#   docker run --env-file .env -p 3000:3000 lunarwing:latest

# Stage 1: Build
FROM rust:1.96.1-slim-bookworm AS builder

# libsignal-protocol-sys uses CMake's Unix Makefiles generator. Bookworm only recommends make.
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev cmake make gcc g++ \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-wasip2 \
    && cargo install wasm-tools

WORKDIR /app

# Copy manifests first for layer caching
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

# WI#1349: local dependency inputs a registry cache cannot supply. `.cargo/config.toml`
# source-replaces crates-io and every git source with `vendor/` (which also holds the
# `libsignal-protocol{,-sys}` path crates), and `patches/` supplies the four `[patch]`
# path crates. Without these three the workspace cannot resolve at all.
COPY .cargo/config.toml .cargo/config.toml
COPY vendor/ vendor/
COPY patches/ patches/

# Copy source, build script, tests, and supporting directories
COPY build.rs build.rs
COPY src/ src/
COPY tests/ tests/
COPY migrations/ migrations/
COPY registry/ registry/
COPY channels-src/ channels-src/
COPY wit/ wit/
COPY providers.json providers.json
# [[bench]] and [[example]] entries in Cargo.toml require their sources to exist for
# cargo to parse the manifest — a missing target file fails the build before any
# dependency is resolved.
COPY benches/ benches/
COPY examples/ examples/

# WI#1349: files `include_str!`ed by the release binary. Each is a hard compile error
# when absent, so they must be staged before `cargo build`.
COPY config/hooks/ config/hooks/
COPY systemd/lunarwing.openrc systemd/xmpp-bridge.openrc systemd/
COPY deploy/config.toml deploy/config.toml
COPY deploy/workspace-template/ deploy/workspace-template/
# build.rs embeds `skills/*/SKILL.md`; an absent `skills/` silently writes an empty
# catalog instead of failing, so the image would ship zero bundled skills.
COPY skills/ skills/

# WI#870: `.git/` is dockerignored, so build.rs cannot derive the commit.
# Pass it in, e.g. `--build-arg LUNARWING_BUILD_COMMIT=$(git rev-parse --short=8 HEAD)`,
# so the startup banner identifies the code the image was built from.
ARG LUNARWING_BUILD_COMMIT=unknown
ENV LUNARWING_BUILD_COMMIT=${LUNARWING_BUILD_COMMIT}

RUN cargo build --release --locked --offline --bin lunarwing

# Stage 2: Runtime
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/lunarwing /usr/local/bin/lunarwing
COPY --from=builder /app/migrations /app/migrations

# Non-root user
RUN useradd -m -u 1000 -s /bin/bash lunarwing
USER lunarwing

EXPOSE 3000

ENV RUST_LOG=lunarwing=info

ENTRYPOINT ["lunarwing"]
