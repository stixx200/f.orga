# syntax=docker/dockerfile:1
# f.orga Rust server (forga-server), release build.
#
# Build context is the repository root (the image also contains the built frontends):
#   docker build -f rust/Dockerfile -t forga-rust:latest .
#
# Dependencies are compiled in a separate layer (cargo-chef), so a change to the sources only rebuilds the
# workspace crates. The database schema is owned by the Nest server; this image runs no migrations.
ARG RUST_VERSION=1.91

FROM lukemathwalker/cargo-chef:latest-rust-${RUST_VERSION}-bookworm AS chef
WORKDIR /rust

# Reduces the workspace to its dependency graph (recipe.json); changes only when Cargo.toml/Cargo.lock change.
FROM chef AS planner
COPY rust/ .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /rust/recipe.json recipe.json
# Cached layer: all third-party dependencies.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo chef cook --release --locked -p forga-server --recipe-path recipe.json
COPY rust/ .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    cargo build --release --locked -p forga-server \
 && strip target/release/forga-server

# Frontends (shell and module apps), built exactly as in the Node image (docker/Dockerfile).
FROM node:24-alpine AS web
WORKDIR /repo
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml .npmrc ./
COPY apps apps
COPY libs libs
COPY modules modules
COPY tools tools
COPY e2e e2e
COPY nx.json tsconfig.base.json tsconfig.json ./
RUN corepack enable && pnpm install --frozen-lockfile
ENV NX_DAEMON=false NX_NO_CLOUD=true
RUN pnpm exec nx run-many -t build -p shell masterdata-web incidents-web training-web respiratory-protection-web compensation-web equipment-web cost-recovery-web promotions-web clothing-web duty-officer-web info-terminal-web mp-feuer-web backup-web privacy-web personal-web
RUN mkdir -p /web/modules \
 && cp -r apps/shell/dist /web/shell \
 && for m in modules/*/*-web; do cp -r "$m/dist" "/web/modules/$(basename "$m" -web)"; done

FROM debian:bookworm-slim AS runtime
# ca-certificates: outgoing HTTPS (OIDC, import by URL); curl: container health check.
# postgresql-client-17 (PGDG): pg_dump, pg_restore and psql in the version of the database server (module backup;
# the Nest image uses postgresql17-client). Without them, create/verify answer `backup.toolsMissing`.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
 && install -d /usr/share/keyrings \
 && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc | gpg --dearmor -o /usr/share/keyrings/pgdg.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/pgdg.gpg] https://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" > /etc/apt/sources.list.d/pgdg.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends postgresql-client-17 \
 && apt-get purge -y gnupg && apt-get autoremove -y \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 1000 --create-home forga \
 && mkdir -p /backups /plugins \
 && chown forga:forga /backups /plugins
COPY --from=build /rust/target/release/forga-server /usr/local/bin/forga-server
COPY --from=web /web /app/web

# Same variables as the Nest server (docker/compose.yml). Required: DATABASE_URL. Optional, among others:
#   FORGA_SECRET_KEY, FORGA_SETUP_TOKEN, FORGA_PUBLIC_URL, FORGA_TRUST_PROXY, FORGA_SECURE_COOKIES,
#   FORGA_RUST_MODULES, FORGA_BACKUP_ROOT,
#   FORGA_{RETENTION,DIGEST,STATUS,PRIVACY,BACKUP}_SCHEDULER=off (disable one background job).
# FORGA_LISTEN wins over PORT; the default port of the binary is 3002.
ENV FORGA_STAGE=production \
    FORGA_WEB_DIR=/app/web \
    FORGA_LISTEN=0.0.0.0:3002 \
    FORGA_BACKUP_ROOT=/backups \
    RUST_LOG=info
USER forga
EXPOSE 3002
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=5 \
  CMD curl -fsS http://127.0.0.1:3002/api/core/health || exit 1
CMD ["forga-server"]
