# syntax=docker/dockerfile:1
# f.orga Rust server (forga-server), release build.
#
# Build context is the rust/ folder:
#   docker build -t forga-rust:latest rust
#
# Dependencies are compiled in a separate layer (cargo-chef), so a change to the sources only rebuilds the
# workspace crates. The database schema is owned by the Nest server; this image runs no migrations.
ARG RUST_VERSION=1.91

FROM lukemathwalker/cargo-chef:latest-rust-${RUST_VERSION}-bookworm AS chef
WORKDIR /rust

# Reduces the workspace to its dependency graph (recipe.json); changes only when Cargo.toml/Cargo.lock change.
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /rust/recipe.json recipe.json
# Cached layer: all third-party dependencies.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo chef cook --release --locked -p forga-server --recipe-path recipe.json
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo build --release --locked -p forga-server \
 && strip target/release/forga-server

FROM debian:bookworm-slim AS runtime
# ca-certificates: outgoing HTTPS (OIDC, import by URL); curl: container health check.
# postgresql-client: optional for backups (`pg_dump` / `pg_restore`). Match the major version of the DB server
# (Nest image uses postgresql17-client); without it, create/verify answer `backup.toolsMissing`.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 1000 --create-home forga \
 && mkdir -p /backups /plugins \
 && chown forga:forga /backups /plugins
COPY --from=build /rust/target/release/forga-server /usr/local/bin/forga-server

# Same variables as the Nest server (docker/compose.yml). Required: DATABASE_URL. Optional, among others:
#   FORGA_SECRET_KEY, FORGA_SETUP_TOKEN, FORGA_PUBLIC_URL, FORGA_TRUST_PROXY, FORGA_SECURE_COOKIES,
#   FORGA_RUST_MODULES, FORGA_BACKUP_ROOT,
#   FORGA_{RETENTION,DIGEST,STATUS,PRIVACY,BACKUP}_SCHEDULER=off (disable one background job).
# FORGA_LISTEN wins over PORT; the default port of the binary is 3002.
ENV FORGA_STAGE=production \
    FORGA_LISTEN=0.0.0.0:3002 \
    FORGA_BACKUP_ROOT=/backups \
    RUST_LOG=info
USER forga
EXPOSE 3002
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=5 \
  CMD curl -fsS http://127.0.0.1:3002/api/core/health || exit 1
CMD ["forga-server"]
