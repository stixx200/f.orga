import { CompensationSettings } from './compensation.js';
import { DEFAULT_PAYOUT_EXPORT_PROFILES, PAYOUT_EXPORT_SOURCES, PayoutExportProfile } from './payout-export.js';

describe('payout export profiles', () => {
  it('has the built-in profile with the 17 columns in order', () => {
    const [profile] = DEFAULT_PAYOUT_EXPORT_PROFILES;
    expect(profile!.columns.map((c) => c.header)).toEqual([
      'Vorname', 'Name', 'Vertrag', 'Geschäftspartner', 'Beschreibung', 'Betrag', 'Nettofälligkeit', 'HV', 'TV', 'Positionstext', 'Z', 'Steuer', 'Steuerbetrag', 'SK-BK', 'Sachkonto', 'Kostenstelle', 'Auftrag',
    ]);
    expect(profile!.format).toMatchObject({ kind: 'csv', delimiter: 'tab', decimalSeparator: ',', encoding: 'utf-8', header: true });
    expect(profile!.options).toMatchObject({ grouping: 'per-person-and-kind', accountKind: 'business-partner', dueDays: null });
  });

  it('only uses known sources', () => {
    const keys = new Set<string>(PAYOUT_EXPORT_SOURCES.map((s) => s.key));
    for (const column of DEFAULT_PAYOUT_EXPORT_PROFILES[0]!.columns) expect(column.source === 'empty' || keys.has(column.source)).toBe(true);
  });

  it('loads old settings without profiles with the built-in profile', () => {
    expect(CompensationSettings.parse({}).exportProfiles).toEqual(DEFAULT_PAYOUT_EXPORT_PROFILES);
  });

  it('rejects broken profiles', () => {
    expect(PayoutExportProfile.safeParse({ key: 'Bad Key', name: 'x', columns: [{ header: 'a', source: 'empty' }] }).success).toBe(false);
    expect(PayoutExportProfile.safeParse({ key: 'ok', name: 'x', columns: [] }).success).toBe(false);
    expect(PayoutExportProfile.safeParse({ key: 'ok', name: 'x', columns: [{ header: 'a', source: 'empty' }], options: { dueDays: 400 } }).success).toBe(false);
  });
});
