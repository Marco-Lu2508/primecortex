# syntax=docker/dockerfile:1
FROM rust:1.89-slim-bookworm AS builder
WORKDIR /src

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY . .
RUN cargo build --release -p primecortex-cli

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates git curl ripgrep chromium xvfb fonts-dejavu-core fonts-liberation \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/primecortex /usr/local/bin/primecortex

RUN mkdir -p /data /workspace
WORKDIR /workspace

ENV PRIMECORTEX_DATA_DIR=/data
ENV PRIMECORTEX_PROFILE=smart
ENV PRIMECORTEX_CHROMIUM=/usr/bin/chromium

EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8765/health || exit 1

ENTRYPOINT ["primecortex", "web", "--host", "0.0.0.0", "--port", "8765", "--data-dir", "/data", "--cwd", "/workspace"]
