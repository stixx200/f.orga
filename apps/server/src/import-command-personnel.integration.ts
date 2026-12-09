import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Incident personnel import: the personnel of a department of the type `command` (e.g. the command group) joins the
 * report of the operational department it belongs to; the function stays on the person.
 */
let test: TestApp;
let admin: string;
const ids: Record<string, string> = {};

const post = (path: string, body: unknown) =>
  test.http
    .post(`/api${path}`)
    .set('Cookie', admin)
    .set(UI)
    .send(body as object);
const get = (path: string) => test.http.get(`/api${path}`).set('Cookie', admin);

type Row = {
  row: number;
  action: string;
  messages: { code: string; params?: Record<string, string> }[];
};

async function importCsv(lines: string[], apply: boolean) {
  const upload = await test.http
    .post('/api/core/imports')
    .set('Cookie', admin)
    .set(UI)
    .attach('file', Buffer.from(lines.join('\r\n')), 'tabelle.csv')
    .expect(201);
  const result = await post(
    `/core/imports/${upload.body.id}/${apply ? 'apply' : 'preview'}`,
    {
      profile: 'incidents.personnel',
      mapping: upload.body.suggestions['incidents.personnel'],
      mappings: {},
    },
  ).expect(200);
  return result.body.rows as Row[];
}

const header =
  'Leitstellennummer;Einsatznummer;Beginn;Alarmstichwort;Abteilung;Name;Funktion';
const codes = (row: Row) => row.messages.map((m) => m.code);

/** Personnel of the report of a department in the incident with the dispatch number. */
async function personnelOf(dispatchNumber: string, department: string) {
  const incidents = (
    await get('/incidents/incidents?from=2025-05-01&to=2025-05-31').expect(200)
  ).body as {
    dispatchNumber: string;
    reports: { id: string; departmentId: string }[];
  }[];
  const reports =
    incidents.find((i) => i.dispatchNumber === dispatchNumber)?.reports ?? [];
  const report = reports.find((r) => r.departmentId === department);
  if (!report) return { reports: reports.length, personnel: null };
  const body = (await get(`/incidents/reports/${report.id}`).expect(200))
    .body as { personnel: { personId: string; function: string | null }[] };
  return { reports: reports.length, personnel: body.personnel };
}

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  ids.musterstadt = (
    await post('/masterdata/departments', {
      name: 'Abteilung Musterstadt',
      shortName: 'Musterstadt',
      type: 'operational',
    }).expect(201)
  ).body.id;
  ids.ahornfeld = (
    await post('/masterdata/departments', {
      name: 'Abteilung Ahornfeld',
      shortName: 'Ahornfeld',
      type: 'operational',
    }).expect(201)
  ).body.id;
  ids.loose = (
    await post('/masterdata/departments', {
      name: 'Führung Lose',
      shortName: 'FLose',
      type: 'command',
    }).expect(201)
  ).body.id;
  ids.command = (
    await post('/masterdata/departments', {
      name: 'Führungsgruppe',
      shortName: 'FüGr',
      type: 'command',
      parentId: ids.musterstadt,
    }).expect(201)
  ).body.id;
  ids.veterans = (
    await post('/masterdata/departments', {
      name: 'Altersabteilung',
      shortName: 'Alters',
      type: 'veterans',
    }).expect(201)
  ).body.id;
  for (const [firstName, lastName, department] of [
    ['Anna', 'Probe', 'musterstadt'],
    ['Bert', 'Fuehrer', 'command'],
    ['Carla', 'Lenkerin', 'command'],
    ['Dora', 'Alt', 'veterans'],
  ]) {
    const created = await post('/masterdata/persons', {
      firstName,
      lastName,
      status: department === 'veterans' ? 'veterans' : 'active',
      memberships: [
        { departmentId: ids[department], from: '2010-01-01', primary: true },
      ],
    });
    expect(created.body, JSON.stringify(created.body)).toMatchObject({
      id: expect.any(String),
    });
    ids[lastName] = created.body.id;
  }
});

afterAll(() => test?.close());

describe('personnel of a command department in the incident import', () => {
  it('stays an error when the target is ambiguous (no parent, several operational departments without reports)', async () => {
    const rows = await importCsv(
      [
        header,
        '1;1;01.05.2025 10:00;B1;Führung Lose;Fuehrer Bert;Gruppenführer',
      ],
      true,
    );
    expect(rows[0].action).toBe('error');
    expect(codes(rows[0])).toEqual(['incidents.departmentNotOperational']);
  });

  it('creates the report of the operational department when there is none', async () => {
    const rows = await importCsv(
      [
        header,
        '10;10;01.05.2025 10:00;B1;Führungsgruppe;Fuehrer Bert;Gruppenführer',
      ],
      true,
    );
    expect(rows[0].action).toBe('create');
    expect(rows[0].messages).toContainEqual({
      code: 'incidents.import.commandMovedToDepartment',
      params: { name: 'Abteilung Musterstadt', department: 'Führungsgruppe' },
    });
    expect(await personnelOf('10', ids.musterstadt)).toMatchObject({
      reports: 1,
      personnel: [{ personId: ids.Fuehrer, function: 'group-leader' }],
    });
    expect((await personnelOf('10', ids.command)).personnel).toBeNull();
  });

  it('joins the report of the incident in the same run, whatever the order of the rows', async () => {
    const rows = await importCsv(
      [
        header,
        '11;11;01.05.2025 10:00;B1;Führungsgruppe;Fuehrer Bert;Gruppenführer',
        '11;11;01.05.2025 10:00;B1;Abteilung Musterstadt;Probe Anna;',
        '11;11;01.05.2025 10:00;B1;Führungsgruppe;Lenkerin Carla;',
        '11;11;01.05.2025 10:00;B1;Führungsgruppe;Niemand Nora;',
      ],
      true,
    );
    // The command rows come after the rows of the operational department, which created the report.
    expect(rows.map((r) => r.action)).toEqual([
      'update',
      'create',
      'update',
      'error',
    ]);
    expect(codes(rows[3])).toContain('incidents.import.unknownPerson');
    const result = await personnelOf('11', ids.musterstadt);
    expect(result.reports).toBe(1);
    expect(result.personnel!.map((p) => p.personId).toSorted()).toEqual(
      [ids.Probe, ids.Fuehrer, ids.Lenkerin].toSorted(),
    );
    expect(
      result.personnel!.find((p) => p.personId === ids.Fuehrer)!.function,
    ).toBe('group-leader');
  });

  it('adds the persons to a report of an earlier run without rewriting it, and is repeatable', async () => {
    await importCsv(
      [header, '12;12;01.05.2025 10:00;B1;Abteilung Musterstadt;Probe Anna;'],
      true,
    );
    const command = [
      header,
      '12;12;01.05.2025 10:00;B1;Führungsgruppe;Fuehrer Bert;Gruppenführer',
    ];
    const first = await importCsv(command, true);
    expect(first[0].action).toBe('update');
    expect(codes(first[0])).toEqual([
      'incidents.import.commandMovedToDepartment',
    ]);
    expect((await personnelOf('12', ids.musterstadt)).personnel).toHaveLength(
      2,
    );

    const again = await importCsv(command, true);
    expect(again[0].action).toBe('unchanged');
    expect(codes(again[0])).toContain('incidents.personTwiceInReport');
    expect(await personnelOf('12', ids.musterstadt)).toMatchObject({
      reports: 1,
      personnel: [
        { personId: ids.Probe },
        { personId: ids.Fuehrer, function: 'group-leader' },
      ],
    });
  });

  it('is repeatable when both rows come again in one run', async () => {
    const lines = [
      header,
      '13;13;01.05.2025 10:00;B1;Abteilung Musterstadt;Probe Anna;',
      '13;13;01.05.2025 10:00;B1;Führungsgruppe;Fuehrer Bert;Gruppenführer',
    ];
    await importCsv(lines, true);
    await importCsv(lines, true);
    expect((await personnelOf('13', ids.musterstadt)).personnel).toHaveLength(
      2,
    );
  });

  it('keeps the error for other departments that write no reports', async () => {
    const rows = await importCsv(
      [header, '14;14;01.05.2025 10:00;B1;Altersabteilung;Alt Dora;'],
      false,
    );
    expect(rows[0].action).toBe('error');
    expect(codes(rows[0])).toEqual(['incidents.departmentNotOperational']);
  });
});
