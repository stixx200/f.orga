import type { MigrationObject } from '@mikro-orm/core';
import { Migration20261201050624_attachment_source } from './Migration20261201050624_attachment_source.js';
import { Migration20261123192857_initial } from './Migration20261123192857_initial.js';

// Maintained by `pnpm run migration:create`.
export const CORE_MIGRATIONS: MigrationObject[] = [
  { name: 'core/Migration20261123192857_initial', class: Migration20261123192857_initial },
  { name: 'core/Migration20261201050624_attachment_source', class: Migration20261201050624_attachment_source },
];
