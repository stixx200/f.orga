import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Person import: the payout account (IBAN, account holder, business partner with contract account) is read from the
 * file, validated like in the person file (check digits of the IBAN, number formats, one kind of account) and set
 * without showing the numbers in the preview. It is sensitive: without the permission it is not taken over.
 */
let test: TestApp;
let admin: string;

const post = (path: string, body: unknown) => test.http.post(`/api${path}`).set('Cookie', admin).set(UI).send(body as object);
const get = (path: string) => test.http.get(`/api${path}`).set('Cookie', admin);

type Row = { row: number; action: string; messages: { code: string }[] };
const HEADER = 'Vorname;Nachname;Abteilung;IBAN;Kontoinhaber;Geschäftspartner;Vertragskonto';
const IBAN = 'DE02120300000000202051';

async function importCsv(step: 'apply' | 'preview', lines: string[], cookie = admin) {
  const upload = await test.http.post('/api/core/imports').set('Cookie', cookie).set(UI).attach('file', Buffer.from([HEADER, ...lines].join('\r\n')), 'personen.csv').expect(201);
  expect(Object.keys(upload.body.suggestions['masterdata.persons'])).toEqual(expect.arrayContaining(['iban', 'accountHolder', 'businessPartner', 'contractAccount']));
  const result = await test.http.post(`/api/core/imports/${upload.body.id}/${step}`).set('Cookie', cookie).set(UI).send({ profile: 'masterdata.persons', mapping: upload.body.suggestions['masterdata.persons'], mappings: {} }).expect(200);
  return result.body.rows as Row[];
}
const bankOf = async (lastName: string) => {
  const list = (await get('/masterdata/persons?includeLeft=true').expect(200)).body as { id: string; lastName: string }[];
  return (await get(`/masterdata/persons/${list.find((p) => p.lastName === lastName)!.id}`).expect(200)).body.bank;
};
const codes = (row: Row) => row.messages.map((m) => m.code);

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await (post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201));
});

afterAll(() => test?.close());

describe('person import: payout account', () => {
  it('shows the preview without the numbers and sets the account of a new person on apply', async () => {
    const line = `Anna;Neu;Abteilung Musterstadt;DE02 1203 0000 0000 2020 51;Anna Neu;;`;
    const preview = await importCsv('preview', [line]);
    expect(preview[0]!.action).toBe('create');
    expect(codes(preview[0]!)).toContain('masterdata.import.bankSetIban');
    expect(JSON.stringify(preview)).not.toContain(IBAN);

    const rows = await importCsv('apply', [line]);
    expect(rows[0]!.action).toBe('create');
    expect(await bankOf('Neu')).toEqual({ iban: IBAN, accountHolder: 'Anna Neu', businessPartner: '', contractAccount: '' });
    // The same file again changes nothing.
    expect((await importCsv('apply', [line]))[0]!.action).toBe('unchanged');
  });

  it('replaces the kind of account of an existing person and keeps the holder', async () => {
    const rows = await importCsv('apply', ['Anna;Neu;Abteilung Musterstadt;;;1000000001;2000000001']);
    expect(rows[0]!.action).toBe('update');
    expect(codes(rows[0]!)).toContain('masterdata.import.bankSetPartner');
    expect(await bankOf('Neu')).toEqual({ iban: '', accountHolder: 'Anna Neu', businessPartner: '1000000001', contractAccount: '2000000001' });
    // A new IBAN takes the business partner account away.
    await importCsv('apply', [`Anna;Neu;Abteilung Musterstadt;${IBAN};;;`]);
    expect(await bankOf('Neu')).toMatchObject({ iban: IBAN, businessPartner: '', contractAccount: '' });
    // Rows without account values leave it as it is.
    expect((await importCsv('apply', ['Anna;Neu;Abteilung Musterstadt;;;;']))[0]!.action).toBe('unchanged');
    expect(await bankOf('Neu')).toMatchObject({ iban: IBAN });
  });

  it('refuses invalid values per row with a code', async () => {
    const rows = await importCsv('apply', [
      'Bad;Iban;Abteilung Musterstadt;DE02120300000000202052;;;',
      'Bad;Number;Abteilung Musterstadt;;;a b;',
      `Bad;Both;Abteilung Musterstadt;${IBAN};;1000000001;`,
      'Bad;Contract;Abteilung Musterstadt;;;;2000000001',
    ]);
    expect(rows.map((r) => r.action)).toEqual(['error', 'error', 'error', 'error']);
    expect(rows.map((r) => codes(r)[0])).toEqual([
      'masterdata.import.invalidIban',
      'masterdata.import.invalidAccountNumber',
      'masterdata.import.payoutAccountExclusive',
      'masterdata.import.contractAccountNeedsPartner',
    ]);
    const list = (await get('/masterdata/persons?includeLeft=true').expect(200)).body as { lastName: string }[];
    expect(list.some((p) => p.lastName === 'Iban')).toBe(false);
  });
});
