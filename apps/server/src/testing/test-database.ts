import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { resolve } from 'node:path';
import { Client } from 'pg';

export const TEST_DATABASE_URL =
  process.env.TEST_DATABASE_URL ?? 'postgresql://forga:forga@localhost:5433/forga_test';

/** The Rust server binary the tests run against: `FORGA_RUST_BIN`, else the release build of the workspace. */
export function rustBinary(): string {
  const bin = process.env.FORGA_RUST_BIN ?? resolve(process.cwd(), '../../rust/target/release/forga-server');
  if (!existsSync(bin)) {
    throw new Error(`The Rust server binary was not found (${bin}). Build it with \`cargo build --release\` in rust/ or set FORGA_RUST_BIN.`);
  }
  return bin;
}

/** Empties the test database and lets the migrator of the Rust server create the schema (baseline). */
export async function resetTestDatabase(): Promise<void> {
  await ensureDatabase();
  const db = new Client({ connectionString: TEST_DATABASE_URL });
  await db.connect();
  try {
    await db.query(
      'drop schema if exists core, masterdata, incidents, training, respiratory_protection, compensation, equipment, cost_recovery, promotions, clothing, duty_officer, info_terminal, mp_feuer, backup, privacy, personal cascade; drop table if exists forga_migrations; drop table if exists forga_schema_migrations;',
    );
  } finally {
    await db.end();
  }
  migrateTestDatabase();
}

/** Creates the test database when it does not exist yet. */
async function ensureDatabase(): Promise<void> {
  const url = new URL(TEST_DATABASE_URL);
  const name = url.pathname.slice(1);
  url.pathname = '/postgres';
  const admin = new Client({ connectionString: url.toString() });
  await admin.connect();
  try {
    const found = await admin.query('select 1 from pg_database where datname = $1', [name]);
    if (!found.rowCount) await admin.query(`create database "${name.replaceAll('"', '""')}"`);
  } finally {
    await admin.end();
  }
}

/** Brings the schema of the test database to the current version (`forga-server migrate`). */
export function migrateTestDatabase(): void {
  const result = spawnSync(rustBinary(), ['migrate'], { env: { ...process.env, DATABASE_URL: TEST_DATABASE_URL, RUST_LOG: 'warn' }, encoding: 'utf8' });
  if (result.status !== 0) throw new Error(`forga-server migrate failed: ${result.stderr || result.stdout}`);
}
