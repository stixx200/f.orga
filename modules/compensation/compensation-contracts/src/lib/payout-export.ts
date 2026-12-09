import { z } from 'zod';
import { ExportProfile, type ExportSourceInfo } from '@forga/core-contracts';

/**
 * Payout export profiles of the compensation module (setting `compensation.general.exportProfiles`): the columns of the
 * file for the treasury or accounting that pays the persons to a business partner account (or to a bank account).
 * Rendered by the engine `export_profiles.rs` in forga-core; the sources must match `PAYOUT_EXPORT_SOURCES` there.
 */

export const PAYOUT_EXPORT_SOURCES = [
  { key: 'firstName', kind: 'data' },
  { key: 'lastName', kind: 'data' },
  { key: 'fullName', kind: 'data' },
  { key: 'personnelNumber', kind: 'verbatim' },
  { key: 'contractAccount', kind: 'verbatim' },
  { key: 'businessPartner', kind: 'verbatim' },
  { key: 'iban', kind: 'verbatim' },
  { key: 'amount', kind: 'data' },
  { key: 'amountCents', kind: 'verbatim' },
  { key: 'dueDate', kind: 'verbatim' },
  { key: 'period', kind: 'verbatim' },
  { key: 'runNumber', kind: 'verbatim' },
  { key: 'kind', kind: 'data' },
  { key: 'department', kind: 'data' },
  { key: 'description', kind: 'template' },
  { key: 'positionText', kind: 'template' },
  { key: 'taxCode', kind: 'template' },
  { key: 'taxAmount', kind: 'template' },
  { key: 'costCenter', kind: 'template' },
  { key: 'glAccount', kind: 'template' },
  { key: 'order', kind: 'template' },
] as const satisfies readonly ExportSourceInfo[];

/** Placeholders of the template texts. */
export const PAYOUT_EXPORT_PLACEHOLDERS = ['period', 'year', 'halfYear', 'quarter', 'month', 'kind', 'department', 'number', 'from', 'to', 'firstName', 'lastName', 'personnelNumber', 'label', 'date'] as const;

/** Keys of the rows a lookup table may use: the kind group of the items and the department (ID). */
export const PAYOUT_EXPORT_LOOKUP_KEYS = ['kind', 'department'] as const;

/** Kind groups of the items, as `{kind}` and the lookup key `kind`. */
export const PAYOUT_ITEM_KINDS = ['incidents', 'training', 'duty', 'function', 'courses', 'loss-of-earnings', 'expenses', 'other'] as const;

export const PayoutExportOptions = z.object({
  /** One row per person, per person and kind of item (and department), or per item. */
  grouping: z.enum(['per-person', 'per-person-and-kind', 'per-item']).default('per-person-and-kind'),
  /** Which persons the file covers: business partner accounts, bank accounts, or both. */
  accountKind: z.enum(['business-partner', 'bank', 'any']).default('business-partner'),
  /** Net due date = end of the run plus this many days; `null`: the column stays empty. */
  dueDays: z.number().int().min(0).max(365).nullable().default(null),
  /** Language of the kind and period texts. */
  language: z.enum(['de', 'en']).default('de'),
});
export type PayoutExportOptions = z.infer<typeof PayoutExportOptions>;

export const PayoutExportProfile = ExportProfile.extend({ options: PayoutExportOptions.default(PayoutExportOptions.parse({})) });
export type PayoutExportProfile = z.infer<typeof PayoutExportProfile>;

const column = (header: string, source: string, value = '') => ({ header, source, value, lookup: null });

/** Built-in profile for a posting upload with business partner and contract account (SAP style); the accounts of the ledger are entered in the settings. */
export const DEFAULT_PAYOUT_EXPORT_PROFILES: PayoutExportProfile[] = [
  PayoutExportProfile.parse({
    key: 'business-partner',
    name: 'SAP Geschäftspartner',
    format: { kind: 'csv', delimiter: 'tab', decimalSeparator: ',', dateFormat: 'DD.MM.YYYY', encoding: 'utf-8', bom: false, header: true, lineEnding: 'crlf' },
    options: { grouping: 'per-person-and-kind', accountKind: 'business-partner', dueDays: null },
    columns: [
      column('Vorname', 'firstName'),
      column('Name', 'lastName'),
      column('Vertrag', 'contractAccount'),
      column('Geschäftspartner', 'businessPartner'),
      column('Beschreibung', 'description'),
      column('Betrag', 'amount'),
      column('Nettofälligkeit', 'dueDate'),
      column('HV', 'empty'),
      column('TV', 'empty'),
      column('Positionstext', 'positionText', 'Aufwandsentsch. {kind} {period}'),
      column('Z', 'empty'),
      column('Steuer', 'taxCode'),
      column('Steuerbetrag', 'taxAmount'),
      column('SK-BK', 'empty'),
      column('Sachkonto', 'glAccount'),
      column('Kostenstelle', 'costCenter'),
      column('Auftrag', 'order'),
    ],
  }),
];

/** What the run page lists in the export menu. */
export interface PayoutExportProfileInfo {
  key: string;
  name: string;
  kind: 'csv' | 'xlsx';
  accountKind: PayoutExportOptions['accountKind'];
}

/** Preview of a payout export: the first rows and the persons the file leaves out. */
export interface PayoutExportPreview {
  columns: string[];
  rows: string[][];
  rowCount: number;
  persons: number;
  sample: 'run' | 'synthetic';
  leftOut: { personId: string; name: string; reason: 'bank-account' | 'business-partner' | 'other-payment' | 'no-account' }[];
  unsupportedCharacters?: { character: string; column: string }[];
}
