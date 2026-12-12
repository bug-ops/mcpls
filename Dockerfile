# Multi-stage build for mcpls
# Base images are pinned by multi-arch index digest (amd64 and arm64); Dependabot updates them

# Build stage
FROM rust:1.100-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo build --release --locked --package mcpls

# Runtime stage
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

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
