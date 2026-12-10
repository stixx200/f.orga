import { z } from 'zod';
import { ExportProfile, type ExportSourceInfo } from '@forga/core-contracts';

/**
 * Handover profiles of the cost recovery (setting `cost-recovery.general.exportProfiles`): the columns of the file for
 * the treasury or accounting that books the notices (receivable, amendment, cancellation). Rendered by the engine
 * `export_profiles.rs` in forga-core; the sources must match `COST_EXPORT_SOURCES` there.
 */

export const COST_EXPORT_SOURCES = [
  { key: 'number', kind: 'verbatim' },
  { key: 'cashReference', kind: 'verbatim' },
  { key: 'debtors', kind: 'data' },
  { key: 'address', kind: 'data' },
  { key: 'amount', kind: 'data' },
  { key: 'amountCents', kind: 'verbatim' },
  { key: 'dueDate', kind: 'verbatim' },
  { key: 'issuedDate', kind: 'verbatim' },
  { key: 'budgetAccount', kind: 'verbatim' },
  { key: 'incident', kind: 'data' },
  { key: 'dispatchNumber', kind: 'verbatim' },
  { key: 'kind', kind: 'data' },
  { key: 'reference', kind: 'verbatim' },
  { key: 'difference', kind: 'data' },
  { key: 'description', kind: 'template' },
  { key: 'positionText', kind: 'template' },
  { key: 'taxCode', kind: 'template' },
  { key: 'costCenter', kind: 'template' },
  { key: 'glAccount', kind: 'template' },
] as const satisfies readonly ExportSourceInfo[];

/** Placeholders of the template texts. */
export const COST_EXPORT_PLACEHOLDERS = ['number', 'cashReference', 'year', 'kind', 'incident', 'dispatchNumber', 'debtor', 'budgetAccount', 'reference'] as const;

/** Keys of the rows a lookup table may use: the kind of the entry. */
export const COST_EXPORT_LOOKUP_KEYS = ['kind'] as const;

/** Kinds of the entries of a handover, as lookup key `kind`: receivable (new notice), amendment (amending notice of a handed over one), cancellation. */
export const COST_EXPORT_KINDS = ['receivable', 'amendment', 'cancellation'] as const;

export const CostExportOptions = z.object({
  /** Language of the texts "Vorgang" (receivable, amendment, cancellation). */
  language: z.enum(['de', 'en']).default('de'),
});
export type CostExportOptions = z.infer<typeof CostExportOptions>;

export const CostExportProfile = ExportProfile.extend({ options: CostExportOptions.default(CostExportOptions.parse({})) });
export type CostExportProfile = z.infer<typeof CostExportProfile>;

const column = (header: string, source: string, value = '') => ({ header, source, value, lookup: null });

/** Built-in profile for the treasury: the former fixed columns, Excel. */
export const DEFAULT_COST_EXPORT_PROFILES: CostExportProfile[] = [
  CostExportProfile.parse({
    key: 'treasury',
    name: 'Kämmerei',
    format: { kind: 'xlsx', delimiter: ';', decimalSeparator: ',', dateFormat: 'DD.MM.YYYY', encoding: 'utf-8', bom: true, header: true, lineEnding: 'crlf' },
    options: { language: 'de' },
    columns: [
      column('Aktenzeichen', 'number'),
      column('Kassenzeichen', 'cashReference'),
      column('Kostenschuldner', 'debtors'),
      column('Anschrift', 'address'),
      column('Betrag (€)', 'amount'),
      column('Fällig am', 'dueDate'),
      column('Haushaltsstelle', 'budgetAccount'),
      column('Einsatz', 'incident'),
      column('Vorgang', 'kind'),
      column('Bezug', 'reference'),
      column('Differenz (€)', 'difference'),
    ],
  }),
];

/** What the notice list shows in the export menu. */
export interface CostExportProfileInfo {
  key: string;
  name: string;
  kind: 'csv' | 'xlsx';
}

/** Preview of a handover: the first rows and the counts by kind. */
export interface CostExportPreview {
  columns: string[];
  rows: string[][];
  rowCount: number;
  receivables: number;
  changes: number;
  cancellations: number;
  sample: 'notices' | 'synthetic';
  unsupportedCharacters?: { character: string; column: string }[];
}
