import { defineConfig } from 'vitest/config';

/**
 * Integration tests against the Rust server (`FORGA_RUST_BIN`, default `rust/target/release/forga-server`) and
 * PostgreSQL (TEST_DATABASE_URL).
 */
export default defineConfig({
  // Load workspace packages from source, not from a possibly stale dist build.
  ssr: { resolve: { conditions: ['@forga/source'], externalConditions: ['@forga/source'] } },
  test: {
    include: ['src/**/*.integration.ts'],
    environment: 'node',
    fileParallelism: false,
    testTimeout: 30000,
    hookTimeout: 60000,
  },
});
