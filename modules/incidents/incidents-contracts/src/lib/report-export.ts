import { z } from 'zod';

/**
 * Ways to export an incident:
 * - `full`: all reports the reader may see, with personnel, times, vehicles, narrative, statistics and parties;
 * - `redacted`: data protection friendly (no names, no personal times, no addresses of persons, coarse location);
 * - `insurance`: confirmation letter that the incident took place (no persons, no narrative);
 * - `summary`: short report of the primary report and the features of the incident (no personnel, no times).
 */
export const ReportExportVariant = z.enum(['full', 'redacted', 'insurance', 'summary']);
export type ReportExportVariant = z.infer<typeof ReportExportVariant>;

const flag = z.enum(['true', 'false']).transform((v) => v === 'true');

/** Query of `GET incidents/incidents/:id/export`. */
export const ReportExportQuery = z.object({
  variant: ReportExportVariant,
  lang: z.enum(['de', 'en']).optional(),
  /** `json` only with `full`: the machine readable version. */
  format: z.enum(['pdf', 'json']).default('pdf'),
  /** Insurance confirmation: who it is issued for (optional free text). */
  recipient: z.string().trim().max(200).default(''),
  /** Purpose or remark of the export, written to the audit log. */
  note: z.string().trim().max(200).default(''),
  /** `redacted`: also include the free texts (cleaned automatically; the issuer checks them before passing on). */
  narrative: flag.default(false),
});
export type ReportExportQuery = z.infer<typeof ReportExportQuery>;
