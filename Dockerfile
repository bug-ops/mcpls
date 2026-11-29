# Multi-stage build for mcpls
# Build stage uses rust:1.100-slim-bookworm, runtime uses debian:bookworm-slim

# Build stage
FROM rust:1.100-slim-bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo build --release --locked --package mcpls

# Runtime stage
FROM debian:bookworm-slim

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
