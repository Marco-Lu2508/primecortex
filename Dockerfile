# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS builder
WORKDIR /src

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY . .
RUN cargo build --release --locked -p primecortex-cli --bin primecortex

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.title="PrimeCortex" \
      org.opencontainers.image.description="100% Pure-Rust multimodal AI agent harness with Web UI, Live Voice/Video, Media Suite, Browser CUA & Gateways" \
      org.opencontainers.image.source="https://github.com/Marco-Lu2508/primecortex" \
      org.opencontainers.image.licenses="Apache-2.0"

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash ca-certificates git curl ripgrep chromium xvfb fonts-dejavu-core fonts-liberation \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/primecortex /usr/local/bin/primecortex

RUN mkdir -p /data /workspace
WORKDIR /workspace

ENV PRIMECORTEX_DATA_DIR=/data
ENV PRIMECORTEX_PROFILE=smart
ENV PRIMECORTEX_CHROMIUM=/usr/bin/chromium
ENV SHELL=/bin/bash

EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8765/health || exit 1

ENTRYPOINT ["primecortex", "web", "--host", "0.0.0.0", "--port", "8765", "--data-dir", "/data", "--cwd", "/workspace"]
