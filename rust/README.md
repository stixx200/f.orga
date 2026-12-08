# f.orga Rust backend (in progress)

Strangler-fig port of the NestJS server. Shares the same PostgreSQL database.

## Layout

```
rust/
  Cargo.toml
  crates/forga-core/       config, db, auth, errors, history helpers
  crates/forga-contracts/  serde DTOs
  apps/forga-server/       binary
  tests/contract/          golden-file contract tests (later)
```

## Run (Phase 1)

```bash
cd rust
DATABASE_URL=postgresql://forga:forga@localhost:5433/forga \
FORGA_STAGE=test \
FORGA_SETUP_TOKEN=dev-setup-token \
FORGA_SECRET_KEY='ZGV2LW9ubHktZm9yZ2Etc2VjcmV0LWtleS0zMmJ5dGU=' \
PORT=3002 \
cargo run -p forga-server
```

Default listen port is **3002** (`FORGA_LISTEN` or `PORT` change it; the Docker image listens on 3000).

## Environment

Same variables as Nest (`DATABASE_URL`, `FORGA_STAGE`, `FORGA_PUBLIC_URL`, `FORGA_TRUST_PROXY`,
`FORGA_SECURE_COOKIES`, `FORGA_SECRET_KEY`, `FORGA_SETUP_TOKEN`, …). Optional `FORGA_RUST_MODULES`
lists module IDs this process owns (strangler).

## Password hashing

Uses Nest-compatible `scrypt$N$r$p$salt$hash` (not argon2) so sessions and users work against the
same `core."user"` rows.
