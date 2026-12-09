/**
 * Writes the navigation of every module manifest (`ModuleManifest.navigation` of the `*-contracts`) to
 * `rust/crates/forga-core/src/module_navigation.json`, so the Rust backend answers `GET /api/core/modules`. Run after changing a manifest:
 *   pnpm exec tsx --conditions=@forga/source --tsconfig tools/tsconfig.json rust/tools/export-navigation.mts
 */
import { writeFileSync } from 'node:fs';
import { BACKUP_MANIFEST } from '@forga/backup-contracts';
import { CLOTHING_MANIFEST } from '@forga/clothing-contracts';
import { COMPENSATION_MANIFEST } from '@forga/compensation-contracts';
import { COST_RECOVERY_MANIFEST } from '@forga/cost-recovery-contracts';
import { DUTY_OFFICER_MANIFEST } from '@forga/duty-officer-contracts';
import { EQUIPMENT_MANIFEST } from '@forga/equipment-contracts';
import { INCIDENTS_MANIFEST } from '@forga/incidents-contracts';
import { INFO_TERMINAL_MANIFEST } from '@forga/info-terminal-contracts';
import { MASTERDATA_MANIFEST } from '@forga/masterdata-contracts';
import { MCP_MANIFEST } from '@forga/mcp-contracts';
import { MP_FEUER_MANIFEST } from '@forga/mp-feuer-contracts';
import { PERSONAL_MANIFEST } from '@forga/personal-contracts';
import { PRIVACY_MANIFEST } from '@forga/privacy-contracts';
import { PROMOTIONS_MANIFEST } from '@forga/promotions-contracts';
import { RESPIRATORY_PROTECTION_MANIFEST } from '@forga/respiratory-protection-contracts';
import { TRAINING_MANIFEST } from '@forga/training-contracts';

const manifests = [
  BACKUP_MANIFEST, CLOTHING_MANIFEST, COMPENSATION_MANIFEST, COST_RECOVERY_MANIFEST, DUTY_OFFICER_MANIFEST, EQUIPMENT_MANIFEST,
  INCIDENTS_MANIFEST, INFO_TERMINAL_MANIFEST, MASTERDATA_MANIFEST, MCP_MANIFEST, MP_FEUER_MANIFEST, PERSONAL_MANIFEST, PRIVACY_MANIFEST,
  PROMOTIONS_MANIFEST, RESPIRATORY_PROTECTION_MANIFEST, TRAINING_MANIFEST,
];
const out = Object.fromEntries(manifests.map((m) => [m.id, (m as { navigation?: unknown[] }).navigation ?? []]));
writeFileSync(new URL('../crates/forga-core/src/module_navigation.json', import.meta.url), JSON.stringify(out, null, 2) + '\n');
console.log(`navigation of ${manifests.length} modules written`);
