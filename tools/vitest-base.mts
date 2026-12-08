import { dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vitest/config';

/**
 * Shared Vitest config for packages that are plain TypeScript (the `*-contracts` with Zod, the web SDK). No SWC: only
 * the NestJS backend needs decorator metadata (`vitest-node.mts`, removed with the Node server).
 */
export function baseVitestConfig(metaUrl: string, name: string) {
  return defineConfig({
    root: dirname(fileURLToPath(metaUrl)),
    // Load workspace packages from source, not from a possibly stale dist build.
    ssr: { resolve: { conditions: ['@forga/source'], externalConditions: ['@forga/source'] } },
    test: {
      name,
      include: ['src/**/*.{spec,test}.{ts,tsx}'],
      environment: 'node',
      globals: true,
      passWithNoTests: true,
    },
  });
}
