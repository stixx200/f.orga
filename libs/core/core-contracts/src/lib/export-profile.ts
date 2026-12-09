import { z } from 'zod';

/**
 * Configurable export profiles. A module registers the sources (columns) a profile can use; the profiles are stored in
 * the settings of that module. The Rust engine (`export_profiles.rs` in forga-core) renders them; keep both in sync.
 */

/** Source of a column that every consumer has: fixed text (template) and an empty column. */
export const EXPORT_SOURCE_CONSTANT = 'constant';
export const EXPORT_SOURCE_EMPTY = 'empty';

export const ExportFormat = z.object({
  kind: z.enum(['csv', 'xlsx']).default('csv'),
  /** Delimiter of csv files. */
  delimiter: z.enum(['tab', ';', ',']).default('tab'),
  decimalSeparator: z.enum([',', '.']).default(','),
  dateFormat: z.enum(['DD.MM.YYYY', 'YYYY-MM-DD', 'DD.MM.YY']).default('DD.MM.YYYY'),
  encoding: z.enum(['utf-8', 'windows-1252']).default('utf-8'),
  /** Byte order mark for UTF-8 csv files (Excel then detects the encoding). */
  bom: z.boolean().default(false),
  header: z.boolean().default(true),
  lineEnding: z.enum(['crlf', 'lf']).default('crlf'),
});
export type ExportFormat = z.infer<typeof ExportFormat>;

/** Value of a column by a key of the row (e.g. the kind of an item or the department). */
export const ExportLookup = z.object({
  by: z.string().min(1),
  entries: z.array(z.object({ key: z.string().min(1).max(80), value: z.string().max(500) })).max(200),
});
export type ExportLookup = z.infer<typeof ExportLookup>;

export const ExportColumn = z.object({
  header: z.string().max(80),
  source: z.string().min(1),
  /** Text of `constant` and template sources; `{placeholders}` of the consumer are replaced. */
  value: z.string().max(500).default(''),
  lookup: ExportLookup.nullable().default(null),
});
export type ExportColumn = z.infer<typeof ExportColumn>;

export const exportProfileKey = z.string().regex(/^[a-z0-9][a-z0-9-]*$/).max(40);

export const ExportProfile = z.object({
  key: exportProfileKey,
  name: z.string().trim().min(1).max(80),
  format: ExportFormat.default(ExportFormat.parse({})),
  columns: z.array(ExportColumn).min(1).max(60),
  /** Options of the consumer (e.g. grouping); the consumer validates them. */
  options: z.record(z.string(), z.unknown()).default({}),
});
export type ExportProfile = z.infer<typeof ExportProfile>;

/** What the shared editor needs to know about the sources of a consumer. */
export interface ExportSourceInfo {
  key: string;
  /** `data`: free text from the row; `verbatim`: from the row, exported unchanged (account numbers); `template`: the text of the column. */
  kind: 'data' | 'verbatim' | 'template';
}

/** Rendered preview of a profile (consumer endpoints answer with this shape). */
export interface ExportPreview {
  columns: string[];
  rows: string[][];
  rowCount: number;
  /** `run` for real rows, `synthetic` for made-up example rows. */
  sample?: string;
  /** Characters the character set of the profile cannot represent: the export is refused until they are replaced. */
  unsupportedCharacters?: { character: string; column: string }[];
}
