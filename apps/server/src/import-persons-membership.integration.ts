import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Person import: a row that matches an existing person (unique name, no conflicting birth date) but names a department the
 * person has no membership in adds a non-primary membership with the dates of the row; the person data stay as they are.
 */
let test: TestApp;
let admin: string;
let home: string;
let other: string;

const post = (path: string, body: unknown) => test.http.post(`/api${path}`).set('Cookie', admin).set(UI).send(body as object);
const get = (path: string) => test.http.get(`/api${path}`).set('Cookie', admin);

type Row = { row: number; action: string; messages: { code: string }[] };
const HEADER = 'Vorname;Nachname;Geburtsdatum;Eintritt;Austritt;Abteilung';

/** Uploads a CSV and runs the persons profile ('apply' or the dry run 'preview'). */
async function importCsv(step: 'apply' | 'preview', lines: string[]) {
  const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from([HEADER, ...lines].join('\r\n')), 'personen.csv').expect(201);
  const result = await post(`/core/imports/${upload.body.id}/${step}`, { profile: 'masterdata.persons', mapping: upload.body.suggestions['masterdata.persons'], mappings: {} }).expect(200);
  return result.body.rows as Row[];
}

const createPerson = (firstName: string, lastName: string, birthDate?: string) =>
  post('/masterdata/persons', { firstName, lastName, status: 'active', birthDate, memberships: [{ departmentId: home, from: '2000-01-01', primary: true }] }).expect(201);
const memberships = async (lastName: string) => {
  const list = (await get('/masterdata/persons?includeLeft=true').expect(200)).body as { id: string; lastName: string }[];
  const person = (await get(`/masterdata/persons/${list.find((p) => p.lastName === lastName)!.id}`).expect(200)).body;
  return person.memberships as { departmentId: string; from: string; to?: string | null; primary: boolean }[];
};
const codes = (row: Row) => row.messages.map((m) => m.code);

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  home = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  other = (await post('/masterdata/departments', { name: 'Abteilung Beispieldorf', shortName: 'Beispieldorf', type: 'operational' }).expect(201)).body.id;
  await createPerson('Anna', 'Eins');
  await createPerson('Berta', 'Zwei', '1980-01-01');
  await createPerson('Carla', 'Drei', '1980-01-01');
  await createPerson('Max', 'Doppel');
  await createPerson('Max', 'Doppel');
  await createPerson('Dora', 'Vier');
});

afterAll(() => test?.close());

describe('person import: department of a matched person differs', () => {
  it('adds a membership with the dates of the row for a unique name and is idempotent', async () => {
    const line = 'Anna;Eins;;01.01.2010;31.12.2015;Abteilung Beispieldorf';
    const preview = await importCsv('preview', [line]);
    expect(preview[0].action).toBe('update');
    expect(await memberships('Eins')).toHaveLength(1);

    const rows = await importCsv('apply', [line]);
    expect(rows[0].action).toBe('update');
    expect(codes(rows[0])).toContain('masterdata.import.membershipAdded');
    expect(codes(rows[0])).not.toContain('masterdata.import.leftIgnored');
    expect(codes(rows[0])).not.toContain('masterdata.import.departmentDiffers');
    const list = await memberships('Eins');
    expect(list).toHaveLength(2);
    expect(list.find((m) => m.departmentId === other)).toMatchObject({ from: '2010-01-01', to: '2015-12-31', primary: false });

    const again = await importCsv('apply', [line]);
    expect(again[0].action).toBe('unchanged');
    expect(await memberships('Eins')).toHaveLength(2);
  });

  it('adds a membership when only one side has a birth date', async () => {
    const rows = await importCsv('apply', ['Carla;Drei;;01.06.2012;;Abteilung Beispieldorf']);
    expect(codes(rows[0])).toContain('masterdata.import.membershipAdded');
    expect((await memberships('Drei')).find((m) => m.departmentId === other)).toMatchObject({ from: '2012-06-01', primary: false });
  });

  it('does not take a person with a different birth date for the same person', async () => {
    const rows = await importCsv('apply', ['Berta;Zwei;02.02.1990;01.01.2010;;Abteilung Beispieldorf']);
    expect(rows[0].action).toBe('create');
    expect(await memberships('Zwei')).toHaveLength(1);
  });

  it('keeps an ambiguous name an error', async () => {
    const rows = await importCsv('apply', ['Max;Doppel;;01.01.2010;;Abteilung Beispieldorf']);
    expect(rows[0].action).toBe('error');
    expect(codes(rows[0])).toContain('masterdata.import.ambiguous');
  });

  it('adds no membership without a start date', async () => {
    const rows = await importCsv('apply', ['Dora;Vier;;;;Abteilung Beispieldorf']);
    expect(rows[0].action).toBe('unchanged');
    expect(codes(rows[0])).toContain('masterdata.import.membershipNoStart');
    expect(await memberships('Vier')).toHaveLength(1);
  });

  it('keeps a row of the own department as it was', async () => {
    const rows = await importCsv('apply', ['Dora;Vier;;;;Abteilung Musterstadt']);
    expect(codes(rows[0])).not.toContain('masterdata.import.membershipNoStart');
    expect(await memberships('Vier')).toHaveLength(1);
  });
});
