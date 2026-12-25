# Multi-stage build for mcpls
# Base images are pinned by multi-arch index digest (amd64 and arm64); Dependabot updates them

# Build stage
FROM rust:1.100-slim-trixie@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo build --release --locked --package mcpls

# Runtime stage
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

RUN apt-get update && apt-get install -y \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/mcpls /usr/local/bin/mcpls

RUN mkdir -p /etc/mcpls && \
    useradd -m -u 1000 mcpls && \
    chown mcpls:mcpls /etc/mcpls

ENV MCPLS_CONFIG=/etc/mcpls/mcpls.toml
ENV MCPLS_LOG=info

USER mcpls
WORKDIR /home/mcpls

ENTRYPOINT ["mcpls"]
