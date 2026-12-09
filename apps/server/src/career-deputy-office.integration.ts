import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/** Career import of offices: "Stellv." names the deputy entries of the catalog and never the head office. */
let test: TestApp;
let admin: string;
let person: string;

const post = (path: string, body: unknown) => test.http.post(`/api${path}`).set('Cookie', admin).set(UI).send(body as object);
const get = (path: string) => test.http.get(`/api${path}`).set('Cookie', admin);
const offices = async () => ((await get(`/masterdata/persons/${person}`).expect(200)).body as { offices: { office: string }[] }).offices.map((o) => o.office);

async function importOffices(rows: [string, string][]) {
  const lines = ['Name;Art;Bezeichnung;Datum', ...rows.map(([name, date]) => `Keller Jonas;Amt;${name};${date}`)];
  const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(lines.join('\r\n')), 'tabelle.csv').expect(201);
  return (await post(`/core/imports/${upload.body.id}/apply`, { profile: 'masterdata.career', mapping: upload.body.suggestions['masterdata.career'], mappings: {} }).expect(200)).body as {
    counts: Record<string, number>;
    unmatched: { kind: string; value: string }[];
    rows: { action: string; messages: { code: string }[] }[];
  };
}

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  const department = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  person = (await post('/masterdata/persons', { firstName: 'Jonas', lastName: 'Keller', status: 'active', memberships: [{ departmentId: department, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
});

afterAll(() => test?.close());

describe('career import of deputy offices', () => {
  it('maps "2. Stellv. Abteilungskommandant" to the deputy, not to the head office', async () => {
    const result = await importOffices([['2. Stellv. Abteilungskommandant', '01.01.2022']]);
    expect(result.counts).toMatchObject({ create: 1 });
    expect(await offices()).toEqual(['deputy-department-commander']);
  });

  it('leaves a deputy without catalog entry unmatched instead of recording the head office', async () => {
    const result = await importOffices([['Stellv. Atemschutzgerätewart', '01.01.2023']]);
    expect(result.counts).toMatchObject({ error: 1 });
    expect(result.rows[0].messages).toEqual([expect.objectContaining({ code: 'masterdata.import.unknownCatalogEntry' })]);
    expect(await offices()).toEqual(['deputy-department-commander']);
  });
});
