# Multi-stage Docker build for BlockDB
# Stage 1: Build environment
FROM rust:1.94-slim AS builder

# Install build dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    build-essential \
    && rm -rf /var/lib/apt/lists/*

# Create app directory
WORKDIR /app

# Copy dependency manifests first for better layer caching.
COPY Cargo.toml Cargo.lock ./

# Create stub sources for every target declared in Cargo.toml (lib + both bins)
# so the dependency-only build succeeds, then remove them before the real build.
RUN mkdir -p src/bin benches && \
    echo "" > src/lib.rs && \
    echo "fn main() {}" > src/bin/server.rs && \
    echo "fn main() {}" > src/bin/simple_cli.rs && \
    echo "fn main() {}" > src/bin/node.rs && \
    echo "fn main() {}" > benches/comprehensive_benchmarks.rs && \
    cargo build --release && \
    rm -rf src benches

# Copy the real source code and build the application. `benches/` is copied so the
# manifest's declared bench target resolves during parsing (it is not compiled here).
# Invalidate the stub crate fingerprints and refresh mtimes so Cargo always recompiles
# the real library and binaries (COPY preserves older host/git timestamps).
COPY src ./src
COPY benches ./benches
RUN rm -rf target/release/.fingerprint/blockdb-* target/release/deps/*blockdb* target/release/blockdb-* && \
    touch src/lib.rs src/bin/*.rs && \
    cargo build --release --bin blockdb-server --bin blockdb-cli --bin blockdb-node

# Stage 2: Runtime environment
FROM debian:bookworm-slim

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create blockdb user with fixed UID/GID 1000 (matches Kubernetes securityContext)
RUN groupadd -g 1000 -r blockdb && useradd -u 1000 -r -g blockdb blockdb

# Create directories
RUN mkdir -p /var/lib/blockdb /var/log/blockdb /etc/blockdb && \
    chown -R blockdb:blockdb /var/lib/blockdb /var/log/blockdb /etc/blockdb

# Copy binaries from builder stage
COPY --from=builder /app/target/release/blockdb-server /usr/local/bin/
COPY --from=builder /app/target/release/blockdb-cli /usr/local/bin/
COPY --from=builder /app/target/release/blockdb-node /usr/local/bin/

# Copy configuration
COPY docker/blockdb.toml /etc/blockdb/blockdb.toml
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh

# Make scripts executable
RUN chmod +x /usr/local/bin/entrypoint.sh

# Set user
USER blockdb

# Health check (liveness endpoint; safe during leader elections)
HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD curl -fsS http://localhost:8080/healthz || exit 1

# Expose HTTP/metrics/Raft port
EXPOSE 8080

# Set work directory
WORKDIR /var/lib/blockdb

# Environment variables
ENV BLOCKDB_CONFIG=/etc/blockdb/blockdb.toml
ENV BLOCKDB_DATA_DIR=/var/lib/blockdb
ENV BLOCKDB_LOG_LEVEL=info

# Use entrypoint script
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
CMD ["server"]