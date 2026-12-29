# Dockerfile - Optimized for May 2026
# Multi-stage build with proper layer caching and BuildKit optimizations

# Build stage with rustup for toolchain management. The image tag MUST match
# `rust-version` in Cargo.toml: cargo refuses to build when the image's rustc is
# older than the declared MSRV, which fails the deployment-connectivity gate.
FROM rust:1.101.0-bookworm AS builder

WORKDIR /app

# Enable sparse registry protocol for faster downloads
ENV CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse
ENV RUSTFLAGS="-D warnings"

# Copy dependency files first for optimal layer caching
COPY Cargo.toml Cargo.lock ./

# Copy minimal lib.rs for dependency caching
COPY src/lib.rs ./src/lib.rs

# `Cargo.toml` declares `[[bench]] name = "hot_paths"`; `cargo fetch` parses the
# manifest and requires every declared target's source file to exist, so the
# bench directory must be present in this caching layer.
COPY benches ./benches

# Install dependencies - this layer will be reused as long as Cargo.toml/Cargo.lock don't change
RUN cargo fetch --locked

# Copy remaining source files
COPY build.rs ./
COPY src/ ./src/
COPY sqlite_schema.sql ./

# AUDIT.md §25: embed the commit in `/health/smoke`. `.git` is excluded from
# the build context, so the registry build passes the SHA explicitly; a build
# without it reports "unknown" rather than a stale literal.
ARG GATEWAY_GIT_SHA=unknown
ENV GATEWAY_GIT_SHA=$GATEWAY_GIT_SHA

# Build the application. `--locked` pins the dependency graph to Cargo.lock so
# the published image is byte-reproducible and a supply-chain swap in a
# transitive crate cannot slip in between `cargo fetch` and the build.
RUN cargo build --release --locked --bin exchange_gateway

# Runtime stage - ultra-minimal and secure. AUDIT4 item 25: the image
# build is out of scope for the operator task; what matters here is that
# the runtime image carries no build toolchain (the builder's `rustup`
# install stays in stage 1) and installs only the runtime libraries.
FROM debian:bookworm-slim AS runtime

# Install runtime dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    tzdata \
    libsqlite3-0 \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && apt-get purge -y --auto-remove \
    && rm -rf /var/cache/apt/archives /var/lib/dpkg/lists/* /tmp/*

# Create non-root user and directories with proper permissions
RUN groupadd --system --gid 10001 gateway && \
    useradd --system --uid 10001 --gid gateway \
    --shell /usr/sbin/nologin --no-create-home gateway && \
    mkdir -p /etc/exchange-gateway /var/lib/exchange-gateway && \
    chown root:gateway /etc/exchange-gateway /var/lib/exchange-gateway && \
    chmod 750 /etc/exchange-gateway && \
    chmod 770 /var/lib/exchange-gateway

# Copy compiled binary from builder
COPY --from=builder --chown=root:root /app/target/release/exchange_gateway /usr/local/bin/exchange_gateway

# Environment configuration
# Do NOT set RUST_LOG here — it takes priority over GATEWAY_LOG_LEVEL in
# tracing_subscriber's EnvFilter::try_from_default_env(), silently
# overriding the user's explicit log level. The gateway's logging.rs
# already defaults to "info" when neither RUST_LOG nor GATEWAY_LOG_LEVEL
# is set, so a baked-in RUST_LOG=info is redundant AND harmful.
ENV TZ="UTC"

# Switch to non-root user for security
USER gateway

# Network configuration
EXPOSE 8134

# Health check reflects backend readiness, not just the process:
# /health/ready is 200 only when SQLite and the configured Stalwart
# authentication backend are reachable — JMAP is the sole arbiter when
# configured (mirroring the request-time auth contract; CalDAV is arbiter
# only in CalDAV-only deployments). /health/live is process-only liveness
# for orchestrators that want a separate probe. Docker only MARKS the
# container unhealthy here; restarting on readiness failure requires a
# health-aware controller (see docker-compose.yml's optional autoheal block).
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:8134/health/ready || exit 1

# Entrypoint
ENTRYPOINT ["/usr/local/bin/exchange_gateway"]
