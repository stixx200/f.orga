#!/usr/bin/env bash
# Compares the structure the Rust migrator creates on an empty database (baseline and all later files) with the
# structure of another database, e.g. the production database. The difference must be empty.
#
#   FORGA_ADMIN_URL=postgresql://forga:forga@localhost:5433/postgres \
#   FORGA_RUST_BIN=rust/target/release/forga-server \
#   tools/schema-diff.sh production-structure.sql
#
# B: scratch database with `forga-server migrate` on an empty database   -> pg_dump --schema-only
# P: the given file, a `pg_dump --schema-only` of the other database, taken with the same pg_dump major version
# Dumps are normalised by tools/schema-normalize.py (compare mode: no comments, no bookkeeping tables, statements sorted).
# FORGA_PSQL / FORGA_PG_DUMP override the commands (e.g. to run them in the database container; the dump gets the
# database name as its last argument).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

PRODUCTION=${1:?usage: tools/schema-diff.sh <structure.sql> (pg_dump --schema-only of the database to compare)}
ADMIN_URL=${FORGA_ADMIN_URL:?FORGA_ADMIN_URL is missing (superuser URL of any database of the server)}
RUST_BIN=${FORGA_RUST_BIN:-rust/target/release/forga-server}
PSQL=${FORGA_PSQL:-psql}
DUMP=${FORGA_PG_DUMP:-pg_dump}
[[ -x "$RUST_BIN" ]] || { echo "Rust binary not found: $RUST_BIN (cargo build --release -p forga-server)" >&2; exit 2; }
[[ -f "$PRODUCTION" ]] || { echo "File not found: $PRODUCTION" >&2; exit 2; }

BASE="${ADMIN_URL%/*}"
B=forga_diff_rust_$$
WORK=$(mktemp -d)
cleanup() {
  $PSQL "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $B WITH (FORCE)" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

$PSQL "$ADMIN_URL" -qc "CREATE DATABASE $B" >/dev/null
DATABASE_URL="$BASE/$B" "$RUST_BIN" migrate >/dev/null 2>&1

$DUMP --schema-only --no-owner --no-privileges --no-comments "$B" | python3 tools/schema-normalize.py compare > "$WORK/rust.sql"
python3 tools/schema-normalize.py compare < "$PRODUCTION" > "$WORK/other.sql"
echo "Structure of the Rust migrator against $PRODUCTION:"
if diff -u "$WORK/other.sql" "$WORK/rust.sql"; then
  echo "  no difference ($(grep -c '^CREATE TABLE' "$WORK/rust.sql") tables)"
else
  exit 1
fi
