#!/usr/bin/env bash
# Compares the structure the Rust migrator creates (baseline) with the structure the Nest migrations create, and
# optionally with the structure of a production database. All differences must be empty.
#
#   FORGA_ADMIN_URL=postgresql://forga:forga@localhost:5433/postgres \
#   FORGA_RUST_BIN=rust/target/release/forga-server \
#   tools/schema-diff.sh [--production-structure production-structure.sql]
#
# A: scratch database with the Nest migrations (pnpm run migration:run)   -> pg_dump --schema-only
# B: scratch database with `forga-server migrate` on an empty database    -> pg_dump --schema-only
# P: (optional) pg_dump --schema-only of the production database, taken with the same pg_dump major version
# Dumps are normalised by tools/schema-normalize.py (compare mode: no comments, no bookkeeping tables, statements sorted).
# FORGA_PSQL / FORGA_PG_DUMP override the commands (e.g. to run them in the database container; the dump gets the
# database name as its last argument).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

PRODUCTION=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --production-structure) PRODUCTION=${2:?file missing}; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
ADMIN_URL=${FORGA_ADMIN_URL:?FORGA_ADMIN_URL is missing (superuser URL of any database of the server)}
RUST_BIN=${FORGA_RUST_BIN:-rust/target/release/forga-server}
PSQL=${FORGA_PSQL:-psql}
DUMP=${FORGA_PG_DUMP:-pg_dump}
[[ -x "$RUST_BIN" ]] || { echo "Rust binary not found: $RUST_BIN (cargo build --release -p forga-server)" >&2; exit 2; }

BASE="${ADMIN_URL%/*}"
A=forga_diff_nest_$$
B=forga_diff_rust_$$
WORK=$(mktemp -d)
cleanup() {
  for db in "$A" "$B"; do $PSQL "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true; done
  rm -rf "$WORK"
}
trap cleanup EXIT

$PSQL "$ADMIN_URL" -qc "CREATE DATABASE $A" -c "CREATE DATABASE $B" >/dev/null
DATABASE_URL="$BASE/$A" pnpm run migration:run >/dev/null
DATABASE_URL="$BASE/$B" "$RUST_BIN" migrate >/dev/null 2>&1

dump() { $DUMP --schema-only --no-owner --no-privileges --no-comments "$1" | python3 tools/schema-normalize.py compare; }
dump "$A" > "$WORK/nest.sql"
dump "$B" > "$WORK/rust.sql"
status=0
echo "Rust baseline against the Nest migrations:"
if diff -u "$WORK/nest.sql" "$WORK/rust.sql" > "$WORK/nest-rust.diff"; then echo "  no difference ($(grep -c '^CREATE TABLE' "$WORK/rust.sql") tables)"; else cat "$WORK/nest-rust.diff"; status=1; fi
if [[ -n "$PRODUCTION" ]]; then
  python3 tools/schema-normalize.py compare < "$PRODUCTION" > "$WORK/production.sql"
  echo "Rust baseline against the production structure ($PRODUCTION):"
  if diff -u "$WORK/production.sql" "$WORK/rust.sql" > "$WORK/production.diff"; then echo "  no difference"; else cat "$WORK/production.diff"; status=1; fi
fi
exit $status
