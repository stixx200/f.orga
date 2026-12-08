#!/usr/bin/env bash
# Runs the Rust migrator with the role the application uses in operation (forga_app: owns its database, may create
# databases, is no superuser: docker/db/10-app-role.sh) against an empty database, twice. The first run must build the
# schema (fresh), the second must change nothing (current). Superuser connections (CI, docker/compose.dev.yml) hide
# missing privileges: this check does not.
#
#   FORGA_ADMIN_URL=postgresql://forga:forga@localhost:5433/postgres \
#   FORGA_RUST_BIN=rust/target/release/forga-server tools/migrate-app-role-check.sh
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

ADMIN_URL=${FORGA_ADMIN_URL:?FORGA_ADMIN_URL is missing (superuser URL of any database of the server)}
RUST_BIN=${FORGA_RUST_BIN:-rust/target/release/forga-server}
PSQL=${FORGA_PSQL:-psql}
[[ -x "$RUST_BIN" ]] || { echo "Rust binary not found: $RUST_BIN" >&2; exit 2; }

BASE="${ADMIN_URL%/*}"
HOSTPART="${BASE#*://}"; HOSTPART="${HOSTPART#*@}"
DB=forga_approle_$$
ROLE=forga_app_check_$$
PASSWORD=check-$$-pw
cleanup() {
  $PSQL "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $DB WITH (FORCE)" >/dev/null 2>&1 || true
  $PSQL "$ADMIN_URL" -qc "DROP ROLE IF EXISTS $ROLE" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# The same attributes as docker/db/10-app-role.sh.
$PSQL "$ADMIN_URL" -qc "CREATE ROLE $ROLE LOGIN CREATEDB NOSUPERUSER NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD '$PASSWORD'" >/dev/null
$PSQL "$ADMIN_URL" -qc "CREATE DATABASE $DB OWNER $ROLE" >/dev/null
URL="postgresql://$ROLE:$PASSWORD@$HOSTPART/$DB"

first=$(NO_COLOR=1 DATABASE_URL="$URL" "$RUST_BIN" migrate 2>&1) || { echo "$first" >&2; echo "first run failed" >&2; exit 1; }
grep -q 'kind="fresh"' <<<"$first" || { echo "$first" >&2; echo "expected a fresh run" >&2; exit 1; }
second=$(NO_COLOR=1 DATABASE_URL="$URL" "$RUST_BIN" migrate 2>&1) || { echo "$second" >&2; echo "second run failed" >&2; exit 1; }
grep -q 'kind="current"' <<<"$second" || { echo "$second" >&2; echo "expected a current run" >&2; exit 1; }
echo "forga_app role: fresh, then current: ok"
