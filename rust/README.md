# f.orga Rust backend

The f.orga server: one crate per module, one binary (`forga-server`). It owns the PostgreSQL schema (`crates/forga-core/migrations`).

## Layout

```
rust/
  Cargo.toml
  crates/forga-core/       config, db, auth, errors, history, migrator and migrations
  crates/forga-contracts/  serde DTOs
  crates/forga-module-*/   one crate per module
  apps/forga-server/       binary (`forga-server`, `forga-server migrate`, `forga-server backup info|decrypt <file>`)
```

## Run

From the repository root `pnpm run dev:server` loads `apps/server/.env` and starts the server on port 3000. By hand:

```bash
cd rust
DATABASE_URL=postgresql://forga:forga@localhost:5433/forga \
FORGA_STAGE=development \
FORGA_SETUP_TOKEN=dev-setup-token \
FORGA_SECRET_KEY='ZGV2LW9ubHktZm9yZ2Etc2VjcmV0LWtleS0zMmJ5dGU=' \
PORT=3000 \
cargo run -p forga-server
```

The server migrates the database at its start. The default listen port is 3002 (`FORGA_LISTEN` or `PORT` change it; the Docker image listens on 3000).

## Environment

`DATABASE_URL`, `FORGA_STAGE`, `FORGA_PUBLIC_URL`, `FORGA_TRUST_PROXY`, `FORGA_SECURE_COOKIES`, `FORGA_SECRET_KEY`,
`FORGA_SETUP_TOKEN`, … (see `crates/forga-core/src/config.rs` and `dokumentation/technik/betrieb.md`).

## Password hashing

`scrypt$N$r$p$salt$hash` (not argon2).
