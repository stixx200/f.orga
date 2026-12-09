import { ExportProfile } from './export-profile.js';

describe('ExportProfile', () => {
  it('fills the format with the defaults', () => {
    const profile = ExportProfile.parse({ key: 'a', name: 'A', columns: [{ header: 'x', source: 'empty' }] });
    expect(profile.format).toEqual({ kind: 'csv', delimiter: 'tab', decimalSeparator: ',', dateFormat: 'DD.MM.YYYY', encoding: 'utf-8', bom: false, header: true, lineEnding: 'crlf' });
    expect(profile.columns[0]).toMatchObject({ value: '', lookup: null });
  });

  it('refuses an unknown delimiter and an empty name', () => {
    expect(ExportProfile.safeParse({ key: 'a', name: 'A', format: { delimiter: '|' }, columns: [{ header: 'x', source: 'empty' }] }).success).toBe(false);
    expect(ExportProfile.safeParse({ key: 'a', name: ' ', columns: [{ header: 'x', source: 'empty' }] }).success).toBe(false);
  });
});
