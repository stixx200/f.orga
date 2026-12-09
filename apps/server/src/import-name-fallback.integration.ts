import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Person lookup of the table imports: personnel number, else the name among the members on the event date, else a name that
 * is unique among all persons (the membership may start after the event). An ambiguous name stays an error.
 */
let test: TestApp;
let admin: string;
let department: string;

const post = (path: string, body: unknown) => test.http.post(`/api${path}`).set('Cookie', admin).set(UI).send(body as object);

type Row = { row: number; action: string; messages: { code: string }[] };

/** Uploads a CSV and runs the profile (dry run) with the suggested columns. */
async function importCsv(profile: string, lines: string[]) {
  const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(lines.join('\r\n')), 'tabelle.csv').expect(201);
  const result = await post(`/core/imports/${upload.body.id}/preview`, { profile, mapping: upload.body.suggestions[profile], mappings: {} }).expect(200);
  return result.body.rows as Row[];
}

const createPerson = (firstName: string, lastName: string, from: string) =>
  post('/masterdata/persons', { firstName, lastName, status: 'active', memberships: [{ departmentId: department, from, primary: true }] }).expect(201);

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  await post('/training/types/templates/bw', {}).expect(201);
  department = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  await createPerson('Anna', 'Spaeter', '2099-01-01');
  await createPerson('Max', 'Doppel', '2099-01-01');
  await createPerson('Max', 'Doppel', '2098-01-01');
});

afterAll(() => test?.close());

const codes = (row: Row) => row.messages.map((m) => m.code);

describe('person lookup by name in imports', () => {
  it('matches a person by unique name when the membership starts after the session date', async () => {
    const rows = await importCsv('training.sessions', ['Datum;Beginn;Art;Thema;Abteilung;Name', '01.03.2023;19:00;exercise;Atemschutz;Abteilung Musterstadt;Spaeter Anna', '01.03.2023;19:00;exercise;Atemschutz;Abteilung Musterstadt;Doppel Max', '01.03.2023;19:00;exercise;Atemschutz;Abteilung Musterstadt;Niemand Nora']);
    expect(rows.map((r) => r.action === 'error')).toEqual([false, true, true]);
    expect(codes(rows[0])).not.toContain('training.import.unknownPerson');
    expect(codes(rows[1])).toContain('training.import.unknownPerson');
    expect(codes(rows[2])).toContain('training.import.unknownPerson');
  });

  it('matches a person by unique name in the incident personnel import', async () => {
    const header = 'Leitstellennummer;Einsatznummer;Beginn;Alarmstichwort;Abteilung;Name';
    const rows = await importCsv('incidents.personnel', [
      header,
      '1;1;01.05.2023 10:00;B1;Abteilung Musterstadt;Spaeter Anna',
      '2;2;01.05.2023 10:00;B1;Abteilung Musterstadt;Doppel Max',
      '3;3;01.05.2023 10:00;B1;Abteilung Musterstadt;Niemand Nora',
    ]);
    expect(codes(rows[0])).not.toContain('incidents.import.unknownPerson');
    expect(codes(rows[1])).toContain('incidents.import.unknownPerson');
    expect(codes(rows[2])).toContain('incidents.import.unknownPerson');
  });

  it('matches a person by unique name in the examination import', async () => {
    const rows = await importCsv('respiratory-protection.examinations', ['Name;Datum;gültig bis', 'Spaeter Anna;01.02.2023;31.01.2024', 'Doppel Max;01.02.2023;31.01.2024', 'Niemand Nora;01.02.2023;31.01.2024']);
    expect(codes(rows[0])).not.toContain('respiratory-protection.import.unknownPerson');
    expect(codes(rows[1])).toContain('respiratory-protection.import.unknownPerson');
    expect(codes(rows[2])).toContain('respiratory-protection.import.unknownPerson');
  });
});
