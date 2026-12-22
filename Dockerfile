# syntax=docker/dockerfile:1
# Pinned to the CI toolchain (ci.yml installs 1.100.1). The
# 1.100.1-slim-bookworm tag was verified on Docker Hub on 2026-12-15;
# if it ever disappears, bump RUST_VERSION and ci.yml together.
ARG RUST_VERSION=1.100.1
FROM rust:${RUST_VERSION}-slim-bookworm AS builder
WORKDIR /src

# No libssl-dev: the workspace is rustls-only (no openssl-sys in
# Cargo.lock; openssl-probe only locates system root stores at
# runtime). gcc/libc6-dev serve ring's build script (via cc);
# pkg-config serves the remaining *-sys probe/build scripts.
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config ca-certificates gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*

# Dependency layer: manifests only, then stub sources per crate, so
# external-dependency artifacts are cached independently of real
# sources. Keep this list in sync with [workspace] members in
# Cargo.toml when a crate is added or removed.
COPY Cargo.toml Cargo.lock ./
COPY crates/primecortex-types/Cargo.toml crates/primecortex-types/Cargo.toml
COPY crates/primecortex-provider/Cargo.toml crates/primecortex-provider/Cargo.toml
COPY crates/primecortex-tools/Cargo.toml crates/primecortex-tools/Cargo.toml
COPY crates/primecortex-memory/Cargo.toml crates/primecortex-memory/Cargo.toml
COPY crates/primecortex-skills/Cargo.toml crates/primecortex-skills/Cargo.toml
COPY crates/primecortex-core/Cargo.toml crates/primecortex-core/Cargo.toml
COPY crates/primecortex-orchestrate/Cargo.toml crates/primecortex-orchestrate/Cargo.toml
COPY crates/primecortex-acp/Cargo.toml crates/primecortex-acp/Cargo.toml
COPY crates/primecortex-a2a/Cargo.toml crates/primecortex-a2a/Cargo.toml
COPY crates/primecortex-vault/Cargo.toml crates/primecortex-vault/Cargo.toml
COPY crates/primecortex-eval/Cargo.toml crates/primecortex-eval/Cargo.toml
COPY crates/primecortex-db/Cargo.toml crates/primecortex-db/Cargo.toml
COPY crates/primecortex-desktop-control/Cargo.toml crates/primecortex-desktop-control/Cargo.toml
COPY crates/primecortex-cli/Cargo.toml crates/primecortex-cli/Cargo.toml
RUN for crate in primecortex-types primecortex-provider primecortex-tools primecortex-memory primecortex-skills primecortex-core primecortex-orchestrate primecortex-acp primecortex-a2a primecortex-vault primecortex-eval primecortex-db primecortex-desktop-control primecortex-cli; do \
      mkdir -p "crates/$crate/src"; \
      : > "crates/$crate/src/lib.rs"; \
    done \
 && mkdir -p crates/primecortex-tools/src/bin \
 && printf 'fn main() {}\n' > crates/primecortex-tools/src/bin/primecortex-mcp-fake.rs \
 && printf 'fn main() {}\n' > crates/primecortex-cli/src/main.rs \
 && cargo build --release --locked -p primecortex-cli --bin primecortex

COPY . .
# Copied sources can carry host mtimes older than the stub-build
# artifacts, which would make cargo reuse stub rlibs. Touch the
# sources so workspace crates recompile against the cached deps.
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p primecortex-cli --bin primecortex

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.title="PrimeCortex" \
      org.opencontainers.image.description="100% Pure-Rust multimodal AI agent harness with Web UI, Live Voice/Video, Media Suite, Browser CUA & Gateways" \
      org.opencontainers.image.source="https://github.com/Marco-Lu2508/primecortex" \
      org.opencontainers.image.licenses="Apache-2.0"

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash ca-certificates git curl ripgrep chromium xvfb fonts-dejavu-core fonts-liberation \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/primecortex /usr/local/bin/primecortex

# Run unprivileged. /data and /workspace are owned by uid 10001;
# bind-mounted host workspaces must be writable by that uid.
RUN useradd -r -u 10001 primecortex \
 && mkdir -p /data /workspace \
 && chown -R primecortex:primecortex /data /workspace
USER primecortex
WORKDIR /workspace

ENV PRIMECORTEX_DATA_DIR=/data
ENV PRIMECORTEX_PROFILE=smart
ENV PRIMECORTEX_CHROMIUM=/usr/bin/chromium
# The container is the sandbox boundary for the browser tool, and
# Docker's default seccomp profile blocks Chromium's own sandbox for
# non-root users. This explicit opt-in makes the binary pass
# --no-sandbox (it does so otherwise only for root); remove it if you
# run Chromium under a seccomp profile that permits the sandbox.
ENV PRIMECORTEX_CHROMIUM_NO_SANDBOX=1
ENV HOME=/data
ENV SHELL=/bin/bash

EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8765/health || exit 1

ENTRYPOINT ["primecortex", "web", "--host", "0.0.0.0", "--port", "8765", "--data-dir", "/data", "--cwd", "/workspace"]
