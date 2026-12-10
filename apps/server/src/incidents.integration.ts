import ExcelJS from 'exceljs';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { SAMPLE_STATUTE } from '@forga/compensation-contracts';
import { INCIDENTS_EVENTS, type ReportReleasedEvent, type ReportUnlockedEvent } from '@forga/incidents-contracts';
import { setUp, startTestApp, type TestApp, UI, TOKEN_FIELDS } from './testing/test-app';

let test: TestApp;
let admin: string;
let writer: string;
let ahornfeldWriter: string;
const ids: Record<string, string> = {};
const T = (time: string) => `2026-10-21T${time}:00+02:00`;

const post = (path: string, body: unknown, cookie = admin) =>
  test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) =>
  test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const del = (path: string, cookie = admin) => test.http.delete(`/api${path}`).set('Cookie', cookie).set(UI);
/** Saves a report with the version currently stored, as the editor does with the version it loaded. */
const save = (reportId: string, body: object, cookie = admin) => ({
  expect: async (status: number) => {
    const current = await get(`/incidents/reports/${reportId}`, cookie);
    return put(`/incidents/reports/${reportId}`, { version: current.body?.version ?? 0, ...body }, cookie).expect(status);
  },
});

const rules = (report: { findings: { rule: string; level: string; subject: string | null }[] }) =>
  report.findings.map((f) => `${f.level}:${f.rule}`);

const content = (personnel: object[], extra: object = {}) => ({
  times: { alarmedAt: T('13:05'), returnedAt: T('15:50') },
  situation: 'Rauch aus Kellerfenster',
  actions: 'Innenangriff mit 1 C-Rohr',
  personnel,
  ...extra,
});

const statistics = { mainType: 'fire', fireSize: 'small-b' };

/** Sets the statistics of an incident with the version currently stored, as the incident page does. */
const setStatistics = async (incidentId: string, value: object | null = statistics, cookie = admin) => {
  const current = await get(`/incidents/incidents/${incidentId}`, cookie);
  return put(`/incidents/incidents/${incidentId}/statistics`, { statistics: value, version: current.body?.version ?? 0 }, cookie);
};

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  await post('/incidents/keywords/templates/bw', {}).expect(201);
  await put('/core/settings/incidents.general', { homeMunicipalities: ['Musterstadt'] }).expect(200);
  // The EvD reports of the duty officer module are covered in duty-officer.integration.ts.
  await put('/core/settings/duty-officer.general', { reportRequired: false }).expect(200);
  // The statute rates are no defaults any more: adopt the sample statute like a brigade would.
  await put('/core/settings/compensation.general', SAMPLE_STATUTE).expect(200);

  ids.musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.ahornfeld = (await post('/masterdata/departments', { name: 'Abteilung Ahornfeld', shortName: 'Ahornfeld', type: 'operational' }).expect(201)).body.id;
  ids.lf = (await post('/masterdata/vehicles', { designation: 'LF 20/16', vehicleType: 'lf-20-16', departmentId: ids.musterstadt }).expect(201)).body.id;
  ids.tsf = (await post('/masterdata/vehicles', { designation: 'TSF', vehicleType: 'tsf', departmentId: ids.ahornfeld, seats: 1 }).expect(201)).body.id;
  ids.station = (await post('/masterdata/stations', { name: 'Feuerwehrhaus Ahornfeld', departmentId: ids.ahornfeld }).expect(201)).body.id;

  const person = async (firstName: string, departmentId: string) =>
    (
      await post('/masterdata/persons', {
        firstName,
        lastName: 'Test',
        status: 'active',
        memberships: [{ departmentId, from: '2020-01-01', primary: true }],
      }).expect(201)
    ).body.id as string;
  ids.jonas = await person('Jonas', ids.musterstadt);
  ids.max = await person('Max', ids.musterstadt);
  ids.lena = await person('Lena', ids.ahornfeld);
  await post(`/masterdata/persons/${ids.jonas}/qualifications`, { qualification: 'breathing-apparatus', acquiredOn: '2020-01-01' }).expect(201);
  // Jonas is a fit breathing apparatus wearer (respiratory protection module), so only Max gets a warning.
  for (const kind of ['examination', 'briefing', 'stress-exercise', 'exercise']) {
    await post('/respiratory-protection/evidence', { personId: ids.jonas, kind, date: '2026-01-15', kilojoules: kind === 'stress-exercise' ? 90 : null, passed: kind === 'stress-exercise' ? true : null, result: kind === 'examination' ? 'no-concerns' : null }).expect(201);
  }

  // A group leader of Musterstadt who may write reports of his department only.
  const role = await post('/core/roles', { name: 'GF Test', permissions: ['incidents.reports.read', 'incidents.reports.write'] }).expect(201);
  await post('/core/users', {
    username: 'gf.musterstadt',
    displayName: 'GF Musterstadt',
    password: 'auch-sehr-geheim',
    roles: [{ roleId: role.body.id, departmentId: ids.musterstadt }],
  }).expect(201);
  writer = await test.login({ username: 'gf.musterstadt', password: 'auch-sehr-geheim' });
  await post('/core/users', { username: 'gf.ahornfeld', displayName: 'GF Ahornfeld', password: 'auch-sehr-geheim', roles: [{ roleId: role.body.id, departmentId: ids.ahornfeld }] }).expect(201);
  ahornfeldWriter = await test.login({ username: 'gf.ahornfeld', password: 'auch-sehr-geheim' });
});

afterAll(() => test?.close());

describe('incidents and reports', () => {
  it('creates an incident with one draft per department; the first becomes the primary report', async () => {
    const incident = await post('/incidents/incidents', {
      dispatchNumber: '2026-104711',
      alarmKeyword: 'B2',
      alarmedAt: T('13:05'),
      location: { street: 'Hauptstraße', houseNumber: '12', city: 'Musterstadt' },
      departmentIds: [ids.musterstadt, ids.ahornfeld],
    }).expect(201);
    ids.incident = incident.body.id;
    const [primary, secondary] = incident.body.reports;
    expect(primary).toMatchObject({ departmentId: ids.musterstadt, primary: true, number: '2026-001', status: 'draft' });
    expect(secondary).toMatchObject({ departmentId: ids.ahornfeld, primary: false });
    ids.musterstadtReport = primary.id;
    ids.ahornfeldReport = secondary.id;

    await post('/incidents/incidents', { dispatchNumber: '2026-104711', alarmKeyword: 'B2', alarmedAt: T('13:05') }).expect(409);
    await post('/incidents/incidents', { alarmKeyword: 'Unbekannt', alarmedAt: T('13:05') }).expect(400);
    const internal = await post('/incidents/incidents', { alarmKeyword: 'BSW', alarmedAt: T('19:00') }).expect(201);
    expect(internal.body).toMatchObject({ dispatchNumber: 'INT-2026-0001', internalNumber: true });
    // The real number arrives later; new internal numbers must not collide with numbers still in use.
    const second = await post('/incidents/incidents', { alarmKeyword: 'BSW', alarmedAt: T('20:00') }).expect(201);
    expect(second.body.dispatchNumber).toBe('INT-2026-0002');
    await test.sql(`update "incidents"."incident" set "dispatch_number" = '2026-104799', "internal_number" = false where "id" = ?`, [internal.body.id]);
    expect((await post('/incidents/incidents', { alarmKeyword: 'BSW', alarmedAt: T('21:00') }).expect(201)).body.dispatchNumber).toBe('INT-2026-0003');

    const report = await get(`/incidents/reports/${ids.musterstadtReport}`).expect(200);
    // The default end (alarm + 1 h) keeps the times step open until the author confirms it.
    expect(rules(report.body)).toEqual(['error:report-empty', 'error:no-personnel', 'error:end-unconfirmed']);
    expect(report.body.endConfirmed).toBe(false);
    // Only writers of the primary report change the incident data, with the version they loaded.
    const data = { dispatchNumber: '2026-104711', alarmKeyword: 'B3', alarmedAt: T('13:05'), version: incident.body.version };
    expect((await put(`/incidents/incidents/${ids.incident}`, data, ahornfeldWriter).expect(403)).body.code).toBe('incidents.notPrimaryWriter');
    await put(`/incidents/incidents/${ids.incident}`, { ...data, version: undefined }, writer).expect(400);
    await put(`/incidents/incidents/${ids.incident}`, { ...data, alarmKeyword: 'B2' }, writer).expect(200);
    await put(`/incidents/incidents/${ids.incident}`, { ...data, alarmKeyword: 'B2' }, writer).expect(409);
    // The statistics belong to the incident, pre-filled from keyword and location; reports carry none.
    expect(incident.body).toMatchObject({ statistics: null, statisticsCounted: true, statisticsMissing: true, statisticsEditable: true });
    expect(incident.body.statisticsSuggestion).toEqual({ ownMunicipality: true, mainType: 'fire', technicalCategory: null, falseAlarmType: null });
    expect(report.body).not.toHaveProperty('statistics');
  });

  it('keeps the notes on the costs once for the whole incident, entered by the commander; chargeability is assessed in cost recovery', async () => {
    const incident = (await get(`/incidents/incidents/${ids.incident}`).expect(200)).body;
    expect(incident).toMatchObject({ notes: '' });
    expect(incident).not.toHaveProperty('chargeable');
    expect(incident).not.toHaveProperty('chargeableReason');
    // Group leaders write reports, but the notes on the costs are the commander's.
    await put(`/incidents/incidents/${ids.incident}/costs`, { notes: 'x' }, writer).expect(403);
    const saved = await put(`/incidents/incidents/${ids.incident}/costs`, { notes: 'Rechnung an Halter', version: incident.version }).expect(200);
    expect(saved.body).toMatchObject({ notes: 'Rechnung an Halter' });
    await put(`/incidents/incidents/${ids.incident}/costs`, { notes: 'alt', version: incident.version }).expect(409);
    // The reports carry no costs of their own.
    const report = (await get(`/incidents/reports/${ids.ahornfeldReport}`, ahornfeldWriter).expect(200)).body;
    expect(report).not.toHaveProperty('chargeable');
    expect(report).not.toHaveProperty('notes');
    await put(`/incidents/incidents/${ids.incident}/costs`, { notes: '', version: saved.body.version }).expect(200);
  });

  it('computes compensation and checks personnel against the other report of the incident', async () => {
    // The writer of the primary report enters the statistics of the incident.
    await setStatistics(ids.incident, statistics, writer).then((r) => expect(r.status).toBe(200));
    const musterstadt = await save(ids.musterstadtReport, content(
      [
        { personId: ids.jonas, vehicleId: ids.lf, function: 'attack-team', breathingApparatus: true, breathingMinutes: 28 },
        { personId: ids.max, vehicleId: ids.lf, breathingApparatus: true },
        { guestName: 'Kamerad Nachbarwehr', vehicleId: ids.lf },
      ],
    ), writer).expect(200);
    expect(musterstadt.body.personnel[0].compensation).toEqual({ hours: 3, rate: 15, allowances: 0, amount: 45, overridden: false });
    expect(musterstadt.body.personnel[2].compensation.amount).toBe(0);
    expect(musterstadt.body.compensationTotal).toBe(90);
    expect(rules(musterstadt.body)).toEqual(['warning:breathing-without-qualification']);
    // Under breathing apparatus counts at once, before the release: it shows in the record of the person (FwDV 7).
    const record = (await get(`/respiratory-protection/persons/${ids.jonas}`)).body;
    expect(record.evidence).toContainEqual(expect.objectContaining({ kind: 'incident', source: 'incidents', sourceId: ids.musterstadtReport, minutes: 28 }));

    // The group leader of Musterstadt cannot even see the report of Ahornfeld.
    await save(ids.ahornfeldReport, content([{ personId: ids.lena, standbyStationId: ids.station }]), writer).expect(404);

    const ahornfeld = await save(ids.ahornfeldReport, content([
      { personId: ids.lena, standbyStationId: ids.station },
      { personId: ids.jonas, vehicleId: ids.tsf, from: T('15:00'), to: T('16:30') },
    ])).expect(200);
    expect(ahornfeld.body.personnel[0].compensation).toMatchObject({ hours: 1, amount: 15 });
    // Jonas belongs to Musterstadt and stays beyond the end of the report.
    expect(rules(ahornfeld.body)).toEqual(['warning:personnel-times-outside', 'warning:person-not-member', 'error:personnel-overlap-incident']);
    await save(ids.ahornfeldReport, content([{ personId: ids.lena, standbyStationId: ids.station }])).expect(200);
  });

  it('computes with the incident rates of the compensation statute', async () => {
    const before = (await get('/core/settings/compensation.general').expect(200)).body ?? {};
    await put('/core/settings/compensation.general', { ...before, incidentRates: [{ kind: 'incident', validFrom: '2026-01-01', amount: 20 }], incidentRounding: 'exact-minutes' }).expect(200);
    const report = await save(ids.ahornfeldReport, content([{ personId: ids.jonas, vehicleId: ids.tsf, from: T('15:00'), to: T('16:30') }])).expect(200);
    expect(report.body.personnel[0].compensation).toMatchObject({ hours: 1.5, rate: 20, amount: 30 });
    await put('/core/settings/compensation.general', before).expect(200);
    await save(ids.ahornfeldReport, content([{ personId: ids.lena, standbyStationId: ids.station }])).expect(200);
  });

  it('previews an incident with unsaved compensation settings', async () => {
    const incidentId = (await get(`/incidents/reports/${ids.musterstadtReport}`).expect(200)).body.incidentId as string;
    const reports = (await get('/compensation/preview/reports?from=2026-01-01&to=2026-12-31').expect(200)).body as { incidentId: string }[];
    expect(reports.map((r) => r.incidentId)).toContain(incidentId);
    const settings = { incidentRates: [{ kind: 'incident', validFrom: '2026-01-01', amount: 20 }], incidentMinimumHours: 4, maxPerService: 70 };
    const preview = (await post('/compensation/preview', { incidentId, settings }).expect(200)).body;
    const musterstadt = preview.reports.find((r: { reportId: string }) => r.reportId === ids.musterstadtReport);
    expect(musterstadt.personnel[0]).toMatchObject({ personId: ids.jonas, hours: 4, rate: 20, computed: 80, amount: 70, hints: ['capped'] });
    expect(musterstadt.personnel[2]).toMatchObject({ personId: null, amount: 0, hints: [] });
    // Nothing is saved: the report still computes with the current rates.
    expect((await get(`/incidents/reports/${ids.musterstadtReport}`).expect(200)).body.personnel[0].compensation).toMatchObject({ hours: 3, rate: 15 });
  });

  it('lets the author submit only without errors and with acknowledged warnings', async () => {
    const blocked = await post(`/incidents/reports/${ids.musterstadtReport}/submit`, {}, writer).expect(400);
    expect(blocked.body.code).toBe('incidents.warningsNotAcknowledged');
    const submitted = await post(`/incidents/reports/${ids.musterstadtReport}/submit`, {
      acknowledgements: [{ rule: 'breathing-without-qualification', subject: ids.max, reason: 'Lehrgang im Nachgang erfasst' }],
    }, writer).expect(200);
    expect(submitted.body).toMatchObject({ status: 'review', locked: false });
    expect(submitted.body.findings[0]).toMatchObject({ rule: 'breathing-without-qualification', acknowledged: true, reason: 'Lehrgang im Nachgang erfasst' });

    // Once submitted, the author can neither submit again nor change the report until it is returned.
    const again = await post(`/incidents/reports/${ids.musterstadtReport}/submit`, {}, writer).expect(403);
    expect(again.body.code).toBe('incidents.notDraft');
    await save(ids.musterstadtReport, content([{ personId: ids.jonas, vehicleId: ids.lf }]), writer).expect(403);
  });

  it('returns a report to the author and accepts it again', async () => {
    const rita = (await post('/masterdata/persons', { firstName: 'Rita', lastName: 'Test', email: 'rita@example.org', status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2010-01-01', to: '2015-12-31', primary: true }] }).expect(201)).body.id;
    const before = (await post(`/incidents/reports/${ids.musterstadtReport}/author`, { authorPersonId: rita }).expect(200)).body.authorPersonId;
    const returned = await post(`/incidents/reports/${ids.musterstadtReport}/return`, { comment: 'Bitte Einsatzleiter eintragen' }).expect(200);
    expect(returned.body).toMatchObject({ status: 'draft', returnComment: 'Bitte Einsatzleiter eintragen' });
    // The author is told by e-mail.
    const mail = test.mail.sent.at(-1)!;
    expect(mail).toMatchObject({ to: 'rita@example.org' });
    expect(mail.subject).toContain('Einsatzbericht zurückgegeben');
    expect(mail.text).toContain('Bitte Einsatzleiter eintragen');
    expect(before).toBe(rita);
    await post(`/incidents/reports/${ids.musterstadtReport}/return`, { comment: 'x' }, writer).expect(403);
    await post(`/incidents/reports/${ids.musterstadtReport}/submit`, {}, writer).expect(200);
  });

  it('releases for compensation, locks the report and publishes the release', async () => {
    const events: ReportReleasedEvent[] = [];
    test.events.subscribe<ReportReleasedEvent>(INCIDENTS_EVENTS.reportReleased, (e) => {
      events.push(e);
    });

    // A report is released for compensation only; the release for billing belongs to the incident.
    expect((await post(`/incidents/reports/${ids.musterstadtReport}/release`, { level: 'billing' }).expect(400)).body.code).toBe('validation.failed');
    const released = await post(`/incidents/reports/${ids.musterstadtReport}/release`, {}).expect(200);
    expect(released.body).toMatchObject({ status: 'released-compensation', locked: true, lockedBy: 'Admin' });
    expect(events).toEqual([
      expect.objectContaining({
        reportId: ids.musterstadtReport,
        level: 'compensation',
        dispatchNumber: '2026-104711',
        alarmKeyword: 'B2',
        compensationKind: 'incident',
        personnel: [
          expect.objectContaining({ personId: ids.jonas, vehicleId: ids.lf, breathingApparatus: true, breathingMinutes: 28, hours: 3, rate: 15, amount: 45, lossOfEarnings: false }),
          expect.objectContaining({ personId: ids.max, vehicleId: ids.lf, breathingApparatus: true, breathingMinutes: null, amount: 45 }),
        ],
      }),
    ]);

    // A released report is changed by nobody, not even by releasers: they unlock it first, so the receivers learn of it.
    const locked = await save(ids.musterstadtReport, content([]), writer).expect(403);
    expect(locked.body.code).toBe('incidents.reportReleased');
    expect((await save(ids.musterstadtReport, content([])).expect(403)).body.code).toBe('incidents.reportReleased');
    const revisions = (await get(`/incidents/reports/${ids.musterstadtReport}/revisions`).expect(200)).body as { id: string }[];
    expect((await post(`/incidents/reports/${ids.musterstadtReport}/revisions/${revisions.at(-1)!.id}/restore`, {}).expect(403)).body.code).toBe('incidents.reportReleased');
    // A released primary report keeps its role until it is unlocked.
    expect((await post(`/incidents/reports/${ids.ahornfeldReport}/primary`, {}).expect(403)).body.code).toBe('incidents.reportReleased');
    expect((await post(`/incidents/reports/${ids.musterstadtReport}/primary`, {}).expect(403)).body.code).toBe('incidents.reportReleased');
    expect((await post(`/incidents/reports/${ids.musterstadtReport}/author`, { authorPersonId: null }).expect(403)).body.code).toBe('incidents.reportReleased');
    await post(`/incidents/reports/${ids.musterstadtReport}/release`, { level: 'compensation' }).expect(409);

    const unlocked = await post(`/incidents/reports/${ids.musterstadtReport}/unlock`, { reason: 'Personal korrigieren' }).expect(200);
    expect(unlocked.body).toMatchObject({ status: 'review', locked: false });
    const audit = (await get('/core/audit')).body as { action: string; details: { reason?: string; reportNumber?: string }; references: Record<string, { label: unknown; to?: string }> }[];
    const unlockedEntry = audit.find((e) => e.action === 'incidents.report-unlocked')!;
    expect(unlockedEntry.details.reason).toBe('Personal korrigieren');
    // The audit log names the report by its number and department and links it.
    expect(unlockedEntry.references[ids.musterstadtReport]).toEqual({
      kind: 'incidents.report',
      label: `${unlockedEntry.details.reportNumber} · Abteilung Musterstadt`,
      to: `/incidents/reports/${ids.musterstadtReport}`,
    });
  });

  it('switches the primary report and keeps the statistics with the incident', async () => {
    const ahornfeld = await post(`/incidents/reports/${ids.ahornfeldReport}/primary`, {}).expect(200);
    expect(ahornfeld.body.primary).toBe(true);
    expect((await get(`/incidents/reports/${ids.musterstadtReport}`).expect(200)).body.primary).toBe(false);
    expect((await get(`/incidents/incidents/${ids.incident}`).expect(200)).body.statistics).toMatchObject({ mainType: 'fire', fireSize: 'small-b' });
    // The releaser locked the draft by editing it, so it is not deleted (and it is the primary report besides).
    expect((await del(`/incidents/reports/${ids.ahornfeldReport}`).expect(403)).body.code).toBe('incidents.reportLocked');
  });

  it('shows changes of personnel in the history of the report and limits reading to the department', async () => {
    const history = await get(`/core/history/incidents.report/${ids.musterstadtReport}`).expect(200);
    expect(history.body.map((e: { entity: string }) => e.entity)).toEqual(expect.arrayContaining(['incidents.report', 'incidents.report_personnel']));
    await get(`/incidents/reports/${ids.ahornfeldReport}`, writer).expect(404);
    await get(`/core/history/incidents.report/${ids.ahornfeldReport}`, writer).expect(404);

    const incidents = (await get('/incidents/incidents', writer).expect(200)).body as { dispatchNumber: string }[];
    expect(incidents.map((i) => i.dispatchNumber)).toEqual(['2026-104711']);
  });

  it('lists open reports as tasks of the releasers', async () => {
    const tasks = (await get('/core/tasks?asOf=2026-10-25')).body as { kind: string }[];
    // The draft of Ahornfeld was edited (and so locked) by the releaser: the task is the releaser's, not the author's.
    expect(tasks.map((t) => t.kind)).toEqual(expect.arrayContaining(['report-review', 'report-locked']));
  });
});

describe('API for external systems', () => {
  it('creates and completes incidents idempotently by dispatch number', async () => {
    await put(`/masterdata/persons/${ids.max}`, { firstName: 'Max', lastName: 'Test', personnelNumber: '9001' }).expect(200);
    const token = await post('/core/tokens', { ...TOKEN_FIELDS, name: 'Alarmfax', scopes: ['incidents.api.create'] }).expect(201);
    const bearer = { Authorization: `Bearer ${token.body.token}` };
    const payload = {
      dispatchNumber: '2026-200001',
      alarmKeyword: 'TH-VU',
      alarmedAt: T('20:15'),
      location: { street: 'B 311', city: 'Ehingen' },
      departments: ['Musterstadt', 'Abt. Unbekannt'],
      personnel: [
        { personnelNumber: '9001', vehicle: 'LF 20/16', function: 'group-leader' },
        { personnelNumber: '0000' },
      ],
    };

    const first = await test.http.post('/api/incidents/v1/incidents').set(bearer).send(payload).expect(200);
    expect(first.body).toMatchObject({ created: true, reports: [{ departmentId: ids.musterstadt, created: true }] });
    expect(first.body.warnings).toEqual([
      { code: 'incidents.api.unknownDepartment', value: 'Abt. Unbekannt' },
      { code: 'incidents.api.unknownPerson', value: '0000' },
    ]);
    const report = await get(`/incidents/reports/${first.body.reports[0].id}`).expect(200);
    expect(report.body).toMatchObject({ authorPersonId: ids.max, personnel: [{ personId: ids.max, vehicleId: ids.lf, function: 'group-leader' }] });
    // Overlandhilfe: Ehingen is not a home municipality.
    const incident = (await get(`/incidents/incidents/${report.body.incidentId}`).expect(200)).body;
    expect(incident.statisticsSuggestion).toMatchObject({ ownMunicipality: false, mainType: 'technical-assistance', technicalCategory: 'rescue-persons' });

    const second = await test.http.post('/api/incidents/v1/incidents').set(bearer).send(payload).expect(200);
    expect(second.body).toMatchObject({ created: false, reports: [{ created: false, updated: false }] });

    // Once a person edited the report, the API leaves it alone.
    await save(first.body.reports[0].id, content([])).expect(200);
    await test.http.post('/api/incidents/v1/incidents').set(bearer).send(payload).expect(200);
    expect((await get(`/incidents/reports/${first.body.reports[0].id}`)).body.personnel).toEqual([]);

    // Tokens without the scope and normal writers are rejected.
    await test.http.post('/api/incidents/v1/incidents').set('Cookie', writer).set(UI).send(payload).expect(403);
  });
});

describe('evaluations', () => {
  it('lists open reports and hours per person', async () => {
    const open = await get('/core/lists/incidents.open-reports?lang=de').expect(200);
    expect(open.body.rows.length).toBeGreaterThan(0);
    expect(open.body.rows[0]).toHaveProperty('errors');

    const hours = await get('/core/lists/incidents.hours-per-person?from=2026-10-01&to=2026-10-31').expect(200);
    const jonas = hours.body.rows.find((r: { name: string }) => r.name === 'Test, Jonas');
    expect(jonas).toMatchObject({ incidents: 1, hours: 2.8, breathing: 28 });
  });

  it('exports the compensation workbook like the former auswertung.py', async () => {
    const response = await get('/incidents/compensation/export?from=2026-10-01&to=2026-10-31&includeUnreleased=true&lang=de')
      .buffer(true)
      .parse(((res: NodeJS.ReadableStream, callback: (e: Error | null, b: Buffer) => void) => {
        const chunks: Buffer[] = [];
        res.on('data', (c: Buffer) => chunks.push(c));
        res.on('end', () => callback(null, Buffer.concat(chunks)));
      }) as never)
      .expect(200);
    const workbook = new ExcelJS.Workbook();
    await workbook.xlsx.load(response.body as ArrayBuffer);
    expect(workbook.worksheets.map((w) => w.name)).toEqual(['Betrag pro Person', 'Summe je Abteilung', 'Einsätze', 'EvD-Dienste', 'Hinweise', 'Überschneidungen']);
    const perPerson = workbook.getWorksheet('Betrag pro Person')!;
    const total = perPerson.getRow(perPerson.rowCount);
    expect(total.getCell(2).value).toBe('GESAMT');
    expect(total.getCell(6).value).toBe(105);
    const notes = workbook.getWorksheet('Hinweise')!;
    expect(notes.getRow(4).getCell(1).value).toBe('Bericht nicht freigegeben (fehlt in der Auszahlung)');

    await get('/incidents/compensation/export?from=2026-10-01&to=2026-10-31', writer).expect(403);
  });
});

describe('deleting organization objects', () => {
  it('deletes only departments, stations and vehicles nothing refers to', async () => {
    // Used by reports or members: refused with the reason.
    expect((await del(`/masterdata/departments/${ids.musterstadt}`).expect(409)).body.code).toBe('masterdata.departmentHasMembers');
    expect((await del(`/masterdata/vehicles/${ids.lf}`).expect(409)).body).toMatchObject({ code: 'masterdata.inUse', kind: 'vehicle', modules: ['incidents'] });
    expect((await del(`/masterdata/stations/${ids.station}`).expect(409)).body).toMatchObject({ code: 'masterdata.inUse', modules: ['incidents'] });

    // A new department with a role assignment is referenced by the core.
    const unit = (await post('/masterdata/departments', { name: 'Gesamtfeuerwehr', shortName: 'Gesamt', type: 'command' }).expect(201)).body.id;
    const role = (await post('/core/roles', { name: 'EvD', permissions: ['incidents.reports.write'] }).expect(201)).body.id;
    const user = await post('/core/users', { username: 'evd', displayName: 'EvD', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: unit }] }).expect(201);
    expect((await del(`/masterdata/departments/${unit}`).expect(409)).body).toMatchObject({ code: 'masterdata.inUse', modules: ['core'] });
    await put(`/core/users/${user.body.id}`, { username: 'evd', displayName: 'EvD', roles: [] }).expect(200);

    // Station with a vehicle blocks; once the vehicle is gone, both can be deleted, then the department.
    const station = (await post('/masterdata/stations', { name: 'Leitstelle Gesamt', departmentId: unit }).expect(201)).body.id;
    const kdow = (await post('/masterdata/vehicles', { designation: 'KdoW', vehicleType: 'kdow', departmentId: unit, stationId: station }).expect(201)).body.id;
    expect((await del(`/masterdata/stations/${station}`).expect(409)).body.code).toBe('masterdata.stationHasVehicles');
    expect((await del(`/masterdata/departments/${unit}`).expect(409)).body.code).toBe('masterdata.departmentHasStations');
    await del(`/masterdata/vehicles/${kdow}`).expect(204);
    await del(`/masterdata/stations/${station}`).expect(204);
    await del(`/masterdata/departments/${unit}`).expect(204);
    expect((await get('/masterdata/departments')).body.map((d: { id: string }) => d.id)).not.toContain(unit);
  });
});

const reportOf = async (dispatch: string) => {
  const list = (await get('/incidents/incidents?from=2025-10-22&to=2025-10-22')).body as { dispatchNumber: string; reports: { id: string }[] }[];
  const id = list.find((i) => i.dispatchNumber === dispatch)!.reports[0].id;
  return (await get(`/incidents/reports/${id}`)).body as { id: string; status: string; locked: boolean; lockedBy: string | null; lockedAt: string | null; managedBy: string | null };
};

const messagesOf = (body: { rows: { messages: { code: string }[] }[] }) => body.rows.flatMap((r) => r.messages.map((m) => m.code));

const incidentOf = async (dispatch: string) => {
  const list = (await get('/incidents/incidents?from=2025-10-22&to=2025-10-22')).body as { dispatchNumber: string; id: string; billingReleasedAt: string | null; billingReleasedBy: string | null }[];
  return list.find((i) => i.dispatchNumber === dispatch)!;
};

describe('Import of incident personnel (table)', () => {
  const header = 'Personalnummer;Name;Person von;Person bis;Bereitschaft;Atemschutz;Verdienstausfall;Fahrzeug;Einsatznummer;Beginn;Ende;Alarmstichwort;Leitstellennummer;Lage;Verlauf;Bericht;Hauptbericht;Freigabestatus;Abteilung;Funktion;Statistik: Einsatzhauptart;Statistik: Brandgröße;Statistik: gerettete Personen';
  const rows = [
    ';Test Jonas;21.10.2025 13:05;21.10.2025 15:50;Nein;Ja;Nein;LF 20/16;17;21.10.2025 13:05;21.10.2025 15:50;B3-MP;2025-555;Rauch aus Dach;Löschmaßnahmen;Brand im Dachstuhl gelöscht;Ja;released-billing;Abt. Musterstadt;Fahrer;Brand;Mittelbrand;1',
    '9001;Test Max;21.10.2025 13:05;21.10.2025 15:50;Nein;Nein;Ja;LF 20/16;17;21.10.2025 13:05;21.10.2025 15:50;B3-MP;2025-555;Rauch aus Dach;Löschmaßnahmen;Brand im Dachstuhl gelöscht;Ja;released-billing;Abt. Musterstadt;Maschinist;Brand;Mittelbrand;1',
    ';Test Lena;21.10.2025 13:30;21.10.2025 15:00;Ja;Nein;Nein;;4;21.10.2025 13:30;21.10.2025 15:00;B3-MP;2025-555;;;Nachgefordert;Nein;Entwurf;Abt. Ahornfeld;;;;',
    ';Person Unbekannt;21.10.2025 13:30;21.10.2025 15:00;Nein;Nein;Nein;;4;21.10.2025 13:30;21.10.2025 15:00;B3-MP;2025-555;;;Nachgefordert;Nein;Entwurf;Abt. Ahornfeld;;;;',
  ];
  const csv = [header, ...rows].join('\r\n');

  const run = async (apply: boolean) => {
    const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(csv), 'Einsatzpersonal.csv').expect(201);
    const mapping = upload.body.suggestions['incidents.personnel'];
    return post(`/core/imports/${upload.body.id}/${apply ? 'apply' : 'preview'}`, { profile: 'incidents.personnel', mapping }).expect(200);
  };

  it('suggests the columns by their names, statistics included', async () => {
    const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(csv), 'Einsatzpersonal.csv').expect(201);
    expect(upload.body.suggestions['incidents.personnel']).toMatchObject({
      vehicle: 'Fahrzeug',
      department: 'Abteilung',
      personName: 'Name',
      status: 'Freigabestatus',
      primary: 'Hauptbericht',
      mainType: 'Statistik: Einsatzhauptart',
      fireSize: 'Statistik: Brandgröße',
      rescued: 'Statistik: gerettete Personen',
    });
  });

  it('creates incident, reports and personnel and is repeatable', async () => {
    // The preview creates nothing, not even incidents or keywords that the run would flush in between.
    const preview = await run(false);
    expect(preview.body.counts).toEqual({ create: 3, update: 0, unchanged: 0, error: 1 });
    expect((await get('/incidents/incidents?from=2025-10-21&to=2025-10-21')).body).toHaveLength(0);

    const result = await run(true);
    expect(result.body.counts).toEqual({ create: 3, update: 0, unchanged: 0, error: 1 });
    expect(result.body.rows[3].messages[0]).toMatchObject({ code: 'incidents.import.unknownPerson', params: { name: 'Person Unbekannt' } });
    // The keyword is new: created and offered for assignment to an existing one.
    expect(result.body.rows[0].messages).toEqual([
      { code: 'incidents.import.keywordCreated', params: { kind: 'alarm-keyword', value: 'B3-MP' } },
      { code: 'incidents.import.unknownFunction', params: { kind: 'function', value: 'Fahrer' } },
    ]);
    expect(result.body.unmatched).toEqual([
      { kind: 'alarm-keyword', value: 'B3-MP', count: 2 },
      { kind: 'function', value: 'Fahrer', count: 1 },
    ]);

    const incidents = (await get('/incidents/incidents?from=2025-10-21&to=2025-10-21')).body as { id: string; dispatchNumber: string; createdVia: string; reports: { id: string; departmentId: string; primary: boolean; status: string; locked: boolean }[] }[];
    expect(incidents).toHaveLength(1);
    const [incident] = incidents;
    expect(incident).toMatchObject({ dispatchNumber: '2025-555', createdVia: 'import' });
    const musterstadt = incident.reports.find((r) => r.departmentId === ids.musterstadt)!;
    const ahornfeld = incident.reports.find((r) => r.departmentId === ids.ahornfeld)!;
    expect(musterstadt).toMatchObject({ primary: true, status: 'released-compensation', locked: true });
    // A table import keeps its reports replaceable, but they are not read-only like those of MP-Feuer.
    expect((await get(`/incidents/reports/${musterstadt.id}`)).body).toMatchObject({ managedBy: 'import', lockedBy: 'Import' });
    expect(ahornfeld).toMatchObject({ primary: false, status: 'draft', locked: false });

    const report = (await get(`/incidents/reports/${musterstadt.id}`)).body;
    expect(report.times).toMatchObject({ alarmedAt: '2025-10-21T11:05:00.000Z', returnedAt: '2025-10-21T13:50:00.000Z' });
    // "Verlauf" and "Bericht" together; the statistics from their columns (names of the state template).
    expect(report).toMatchObject({ situation: 'Rauch aus Dach', actions: 'Löschmaßnahmen\n\nBrand im Dachstuhl gelöscht' });
    expect((await get(`/incidents/incidents/${incident.id}`)).body.statistics).toMatchObject({ mainType: 'fire', fireSize: 'medium', rescued: 1, ownMunicipality: true });
    expect(report.personnel.map((p: { function: string | null }) => p.function)).toEqual([null, 'machinist']);
    expect(report.personnel.map((p: { personId: string; vehicleId: string; breathingApparatus: boolean; lossOfEarnings: boolean }) => [p.personId, p.vehicleId, p.breathingApparatus, p.lossOfEarnings])).toEqual([
      [ids.jonas, ids.lf, true, false],
      [ids.max, ids.lf, false, true],
    ]);
    const ahornfeldReport = (await get(`/incidents/reports/${ahornfeld.id}`)).body;
    expect(ahornfeldReport.personnel[0]).toMatchObject({ personId: ids.lena, standbyStationId: ids.station, compensation: { hours: 1 } });

    // Again: the imported reports are replaced, not duplicated.
    const again = await run(true);
    expect(again.body.counts).toMatchObject({ create: 0, update: 3, error: 1 });

    // Once a person edited a report, the import leaves it alone.
    await save(ahornfeld.id, content([{ personId: ids.lena, standbyStationId: ids.station }])).expect(200);
    const third = await run(false);
    expect(third.body.rows.filter((r: { action: string }) => r.action === 'unchanged')).toHaveLength(2);
  });

  it('locks every released imported report, releases the incident from a source billing release and follows the source on a re-import', async () => {
    const cases = [
      ['2025-661', 'Entwurf', 'draft', false],
      ['2025-662', 'Freigabe Entschädigung', 'released-compensation', true],
      ['2025-663', 'zur Abrechnung freigegeben', 'released-compensation', true],
      ['2025-664', 'irgendwas Unbekanntes', 'draft', false],
    ] as const;
    const build = (statusOf: (dispatch: string, text: string) => string) =>
      [header, ...cases.map(([dispatch, text], i) => `;Test Jonas;22.10.2025 1${i}:05;22.10.2025 1${i}:50;Nein;Nein;Nein;LF 20/16;17;22.10.2025 1${i}:05;22.10.2025 1${i}:50;B3-MP;${dispatch};Lage;;Text;Ja;${statusOf(dispatch, text)};Abt. Musterstadt;;;;`)].join('\r\n');
    const runCsv = async (text: string) => {
      const upload = await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(text), 'Einsatzpersonal.csv').expect(201);
      return post(`/core/imports/${upload.body.id}/apply`, { profile: 'incidents.personnel', mapping: upload.body.suggestions['incidents.personnel'] }).expect(200);
    };

    await runCsv(build((_d, text) => text));
    for (const [dispatch, , status, locked] of cases) {
      const report = await reportOf(dispatch);
      expect(report).toMatchObject({ status, locked, managedBy: 'import' });
      expect(report.lockedBy).toBe(locked ? 'Import' : null);
      expect(report.lockedAt === null).toBe(!locked);
    }
    // Only a source billing release releases the incident (every report released for compensation here).
    expect(await incidentOf('2025-663')).toMatchObject({ billingReleasedBy: 'Import' });
    expect((await incidentOf('2025-663')).billingReleasedAt).not.toBeNull();
    for (const dispatch of ['2025-661', '2025-662', '2025-664']) expect((await incidentOf(dispatch)).billingReleasedAt).toBeNull();

    // The source changes: the draft is released for billing (locked now, incident released), the billing release is
    // taken back (unlocked now, incident not released any more).
    await runCsv(build((dispatch, text) => (dispatch === '2025-661' ? 'Freigabe Abrechnung' : dispatch === '2025-663' ? 'Entwurf' : text)));
    expect(await reportOf('2025-661')).toMatchObject({ status: 'released-compensation', locked: true, lockedBy: 'Import' });
    expect(await reportOf('2025-663')).toMatchObject({ status: 'draft', locked: false, lockedBy: null, lockedAt: null });
    expect(await reportOf('2025-662')).toMatchObject({ status: 'released-compensation', locked: true });
    expect((await incidentOf('2025-661')).billingReleasedAt).not.toBeNull();
    expect((await incidentOf('2025-663')).billingReleasedAt).toBeNull();
    // Importing again changes nothing (idempotent).
    const releasedAt = (await incidentOf('2025-661')).billingReleasedAt;
    await runCsv(build((dispatch, text) => (dispatch === '2025-661' ? 'Freigabe Abrechnung' : dispatch === '2025-663' ? 'Entwurf' : text)));
    expect((await incidentOf('2025-661')).billingReleasedAt).toBe(releasedAt);

    // Imported reports are written by everyone who may write the department's reports, not only by their author.
    const draft = await reportOf('2025-664');
    await save(draft.id, content([{ personId: ids.jonas, vehicleId: ids.lf }], { times: { alarmedAt: '2025-10-22T13:05:00+02:00', returnedAt: '2025-10-22T13:50:00+02:00' } }), writer).expect(200);
    await save(draft.id, content([]), ahornfeldWriter).expect(404);
    // An imported report that is released is locked and cannot be written; unlocking (with a reason) opens it again.
    const released = await reportOf('2025-662');
    expect((await save(released.id, content([]), writer).expect(403)).body.code).toBe('incidents.reportReleased');
    // The release of the incident rests on its reports: unlock the incident first.
    const billing = await incidentOf('2025-661');
    const billingReport = await reportOf('2025-661');
    expect((await post(`/incidents/reports/${billingReport.id}/unlock`, { reason: 'Nachbearbeitung' }).expect(409)).body.code).toBe('incidents.incidentBillingReleased');
    await post(`/incidents/incidents/${billing.id}/billing-unrelease`, { reason: 'Nachbearbeitung' }).expect(200);
    expect((await post(`/incidents/reports/${billingReport.id}/unlock`, { reason: 'Nachbearbeitung', toStatus: 'review' }).expect(200)).body).toMatchObject({ status: 'review', locked: false, managedBy: null });

    // Once a person took the report over, a re-import changes neither status nor lock.
    await runCsv(build((dispatch, text) => (dispatch === '2025-661' ? 'Freigabe Abrechnung' : dispatch === '2025-663' ? 'Entwurf' : text)));
    expect(await reportOf('2025-661')).toMatchObject({ status: 'review', locked: false });

    // An incident a person released is not touched by a re-import: nothing changes, the rows say so.
    const humanReleased = await incidentOf('2025-662');
    await post(`/incidents/incidents/${humanReleased.id}/billing-release`, {}).expect(200);
    expect((await reportOf('2025-662')).managedBy).toBeNull();
    const untouched = await runCsv(build((dispatch, text) => (dispatch === '2025-662' ? 'Entwurf' : text)));
    expect(messagesOf(untouched.body)).toContain('incidents.import.incidentReleased');
    expect(await reportOf('2025-662')).toMatchObject({ status: 'released-compensation', locked: true });
    expect((await incidentOf('2025-662')).billingReleasedBy).toBe('Admin');
    // It adds no report for another department to it either.
    const extra = `;Test Lena;22.10.2025 11:05;22.10.2025 11:50;Nein;Nein;Nein;;17;22.10.2025 11:05;22.10.2025 11:50;B3-MP;2025-662;Lage;;Text;Ja;Entwurf;Abt. Ahornfeld;;;;`;
    await runCsv(`${build((_d, text) => text)}\r\n${extra}`);
    expect(((await get(`/incidents/incidents/${humanReleased.id}`)).body as { reports: unknown[] }).reports).toHaveLength(1);

    // A person took the release back: the next import does not release the incident again.
    await post(`/incidents/incidents/${humanReleased.id}/billing-unrelease`, { reason: 'Korrektur' }).expect(200);
    await runCsv(build((dispatch, text) => (dispatch === '2025-662' ? 'Freigabe Abrechnung' : text)));
    expect((await incidentOf('2025-662')).billingReleasedAt).toBeNull();
    expect(await reportOf('2025-662')).toMatchObject({ status: 'released-compensation' });
  });
});

describe('annual statistics', () => {
  it('computes the values, takes corrections and fills the state template', async () => {
    const preview = await get('/incidents/statistics/2026').expect(200);
    const value = (key: string) => preview.body.values.find((v: { question: string; column: string }) => `${v.question}:${v.column}` === key)?.value;
    expect(value('F2:D')).toBe(2);
    expect(value('F13:D')).toBe(3);
    expect(value('F20:D')).toBe(1);
    expect(value('F70:D')).toBe(1);
    expect(value('F63:D')).toBe(1);
    // Incidents: B2 (fire small B, once although with two reports); the BSW incidents do not count; the TH-VU incident of
    // the API has no statistics yet.
    expect(value('F28:D')).toBe(1);
    expect(value('F30:D')).toBe(1);
    const check = (code: string) => preview.body.checks.find((c: { code: string }) => c.code === code);
    expect(check('statistics.fireSizes').ok).toBe(true);
    expect(check('statistics.unreleasedPrimaryReports')).toMatchObject({ ok: false });
    expect(check('statistics.incidentsWithoutStatistics')).toMatchObject({ ok: false, params: { count: 1 } });

    const corrected = await put('/incidents/statistics/2026/corrections', { corrections: { 'F129:D': 238, 'F13:D': 5 } }).expect(200);
    expect(corrected.body.values.find((v: { question: string }) => v.question === 'F129')).toMatchObject({ source: 'manual', computed: 0, value: 238 });
    expect(corrected.body.values.find((v: { question: string; column: string }) => v.question === 'F13')).toMatchObject({ computed: 3, corrected: 5, value: 5 });

    const response = await get('/incidents/statistics/2026/export').buffer(true).parse(binary()).expect(200);
    const workbook = new ExcelJS.Workbook();
    await workbook.xlsx.load(response.body as ArrayBuffer);
    const sheet = workbook.worksheets[0];
    const row = (id: string) => {
      let found = 0;
      sheet.eachRow((r, i) => {
        if (r.getCell(1).value === id) found = i;
      });
      return sheet.getRow(found);
    };
    expect(row('F13').getCell('D').value).toBe(5);
    expect(row('F129').getCell('D').value).toBe(238);
    expect(workbook.creator).toBe('f.orga');

    // Open checks: closing needs a confirmation.
    expect((await post('/incidents/statistics/2026/close', {}).expect(409)).body.code).toBe('incidents.statisticsChecksOpen');
    const closed = await post('/incidents/statistics/2026/close', { force: true }).expect(200);
    expect(closed.body).toMatchObject({ changedSinceClose: false });
    await put('/incidents/statistics/2026/corrections', { corrections: { 'F1:D': 1 } }).expect(409);
    await get('/incidents/statistics/2026', writer).expect(403);
    // The statistics of the incidents of a closed year are fixed, for releasers as well.
    expect((await setStatistics(ids.incident, { mainType: 'fire', fireSize: 'medium' })).body.code).toBe('incidents.statisticsClosed');
    expect((await get(`/incidents/incidents/${ids.incident}`).expect(200)).body).toMatchObject({ statisticsEditable: false, statistics: expect.objectContaining({ fireSize: 'small-b' }) });
    await post('/incidents/statistics/2026/reopen', {}).expect(200);
    expect((await get(`/incidents/incidents/${ids.incident}`).expect(200)).body.statisticsEditable).toBe(true);
  });
});

function binary() {
  return ((res: NodeJS.ReadableStream, callback: (e: Error | null, b: Buffer) => void) => {
    const chunks: Buffer[] = [];
    res.on('data', (c: Buffer) => chunks.push(c));
    res.on('end', () => callback(null, Buffer.concat(chunks)));
  }) as never;
}

describe('undo and payout check', () => {
  it('keeps revisions of a report and restores an earlier state', async () => {
    const incident = await post('/incidents/incidents', { alarmKeyword: 'TH1', alarmedAt: T('09:00'), departmentIds: [ids.musterstadt] }).expect(201);
    const reportId = incident.body.reports[0].id;
    await save(reportId, content([{ personId: ids.jonas, vehicleId: ids.lf }], { times: { alarmedAt: T('09:00'), returnedAt: T('10:00') } }), writer).expect(200);
    // Auto-save of the same user within minutes updates the latest revision.
    await save(reportId, content([{ personId: ids.jonas, vehicleId: ids.lf }, { personId: ids.max, vehicleId: ids.lf }], { times: { alarmedAt: T('09:00'), returnedAt: T('10:00') } }), writer).expect(200);

    const revisions = (await get(`/incidents/reports/${reportId}/revisions`, writer).expect(200)).body as { id: string; personnelCount: number; userName: string }[];
    expect(revisions.map((r) => [r.userName, r.personnelCount])).toEqual([
      ['GF Musterstadt', 2],
      ['', 0],
    ]);
    const restored = await post(`/incidents/reports/${reportId}/revisions/${revisions[1].id}/restore`, {}, writer).expect(200);
    expect(restored.body.personnel).toEqual([]);
    expect(restored.body.situation).toBe('');
  });

  it('lists personnel problems and unreleased reports before the payout', async () => {
    const check = await get('/incidents/compensation/check?from=2026-10-01&to=2026-10-31').expect(200);
    const codes = new Set((check.body.problems as { code: string }[]).map((p) => p.code));
    expect(codes).toEqual(new Set(['not-released', 'no-personnel', 'personnel-overlap-other']));
    expect(check.body.reportsChecked).toBeGreaterThan(check.body.reportsReleased);

    // Before the first rate is valid (2026-01-01) a member gets nothing: reported as "zero-amount".
    const old = await post('/incidents/incidents', { alarmKeyword: 'B1', alarmedAt: '2025-12-31T10:00:00+01:00', departmentIds: [ids.musterstadt] }).expect(201);
    await save(old.body.reports[0].id, content([{ personId: ids.max, vehicleId: ids.lf }], {
      times: { alarmedAt: '2025-12-31T10:00:00+01:00', returnedAt: '2025-12-31T11:00:00+01:00' },
    })).expect(200);
    const december = await get('/incidents/compensation/check?from=2025-12-01&to=2025-12-31').expect(200);
    expect(december.body.problems).toEqual(
      expect.arrayContaining([expect.objectContaining({ code: 'zero-amount', person: 'Test, Max' })]),
    );
    await get('/incidents/compensation/check?from=2026-10-01&to=2026-10-31', writer).expect(403);
  });

  it('releases only submitted reports', async () => {
    const incident = await post('/incidents/incidents', { alarmKeyword: 'B1', alarmedAt: T('22:00'), departmentIds: [ids.musterstadt] }).expect(201);
    const reportId = incident.body.reports[0].id;
    await setStatistics(incident.body.id);
    await save(reportId, content([{ personId: ids.max, vehicleId: ids.lf }], { times: { alarmedAt: T('22:00'), returnedAt: T('23:00') } })).expect(200);
    // A draft is submitted before it is released.
    expect((await post(`/incidents/reports/${reportId}/release`, {}).expect(409)).body.code).toBe('incidents.invalidTransition');
    await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
    await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
  });
});

describe('open reports', () => {
  it('assigns authors without locking and reminds them by e-mail', async () => {
    const paula = (await post('/masterdata/persons', { firstName: 'Paula', lastName: 'Test', email: 'paula@example.org', status: 'active', memberships: [{ departmentId: ids.ahornfeld, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
    const incident = await post('/incidents/incidents', { dispatchNumber: '2026-777', alarmKeyword: 'B1', alarmedAt: T('09:00'), departmentIds: [ids.ahornfeld, ids.musterstadt] }).expect(201);
    const [ahornfeld, musterstadt] = incident.body.reports;

    const assigned = await post(`/incidents/reports/${ahornfeld.id}/author`, { authorPersonId: paula }).expect(200);
    expect(assigned.body).toMatchObject({ authorPersonId: paula, locked: false });
    await post(`/incidents/reports/${musterstadt.id}/author`, { authorPersonId: ids.max }).expect(200);
    // The group leader of Musterstadt may assign in Musterstadt only; Ahornfeld is not even visible to him.
    await post(`/incidents/reports/${musterstadt.id}/author`, { authorPersonId: ids.max }, writer).expect(200);
    await post(`/incidents/reports/${ahornfeld.id}/author`, { authorPersonId: ids.max }, writer).expect(404);

    const result = await post('/incidents/open-reports/remind', { personIds: [paula, ids.max], message: 'Bitte bis Freitag.' }).expect(200);
    expect(result.body).toEqual({ sent: ['Paula Test'], missingEmail: ['Max Test'] });
    const mail = test.mail.sent.at(-1)!;
    expect(mail).toMatchObject({ to: 'paula@example.org', subject: 'Offene Einsatzberichte (1)' });
    expect(mail.text).toContain('2026-777');
    expect(mail.text).toContain('Bitte bis Freitag.');
    await post('/incidents/open-reports/remind', { personIds: [paula] }, writer).expect(403);

  });
});

const day = (time: string) => `2026-09-15T${time}:00+02:00`;
const valueOf = (body: { values: { question: string; column: string; value: number }[] }, key: string) => body.values.find((v) => `${v.question}:${v.column}` === key)?.value;

const draft = async (dispatchNumber: string, departmentIds: string[], cookie = admin) =>
  (await post('/incidents/incidents', { dispatchNumber, alarmKeyword: 'B1', alarmedAt: day('10:00'), location: { street: 'Lindenweg', city: 'Musterstadt', object: 'Sägewerk Kurz' }, departmentIds }, cookie).expect(201)).body;
const ready = (extra: object = {}) =>
  content([{ personId: ids.max, vehicleId: ids.lf }], { times: { alarmedAt: day('10:00'), returnedAt: day('11:30') }, ...extra });

describe('review fixes', () => {
  it('lists the incidents of a period with their departments', async () => {
    const list = await get('/core/lists/incidents.incidents?from=2026-10-01&to=2026-10-31&lang=de').expect(200);
    // One row per report; both reports of the incident start at the same time.
    const rows = (list.body.rows as { dispatchNumber: string; department: string }[]).filter((r) => r.dispatchNumber === '2026-104711');
    expect(rows.map((r) => r.department).toSorted()).toEqual(['Abteilung Ahornfeld', 'Abteilung Musterstadt']);
  });

  it('needs a department of writers and deletes the incident with its last report', async () => {
    expect((await post('/incidents/incidents', { alarmKeyword: 'B1', alarmedAt: day('09:00') }, writer).expect(400)).body.code).toBe('incidents.departmentRequired');
    const incident = await draft('2026-900001', [ids.musterstadt], writer);
    // Writing a report does not include deleting it.
    expect((await del(`/incidents/reports/${incident.reports[0].id}`, writer).expect(403)).body.code).toBe('auth.forbidden');
    await del(`/incidents/reports/${incident.reports[0].id}`).expect(204);
    await get(`/incidents/incidents/${incident.id}`).expect(404);
  });

  it('offers existing incidents of other departments and lets writers join them', async () => {
    const incident = await draft('2026-900002', [ids.musterstadt], writer);
    // Ahornfeld cannot read the incident yet, but finds it by number or by keyword and time.
    await get(`/incidents/incidents/${incident.id}`, ahornfeldWriter).expect(404);
    const byNumber = (await get(`/incidents/incidents/matches?dispatchNumber=2026-900002&alarmedAt=${encodeURIComponent(day('12:00'))}`, ahornfeldWriter).expect(200)).body;
    expect(byNumber).toEqual([expect.objectContaining({ id: incident.id, sameDispatchNumber: true, departmentIds: [ids.musterstadt], city: 'Musterstadt' })]);
    expect(byNumber[0]).not.toHaveProperty('reports');
    const byTime = (await get(`/incidents/incidents/matches?alarmKeyword=B1&alarmedAt=${encodeURIComponent(day('11:30'))}`, ahornfeldWriter).expect(200)).body;
    expect(byTime.map((m: { id: string }) => m.id)).toContain(incident.id);
    const report = await post(`/incidents/incidents/${incident.id}/reports`, { departmentId: ids.ahornfeld }, ahornfeldWriter).expect(201);
    expect(report.body).toMatchObject({ primary: false, departmentId: ids.ahornfeld });
    await get(`/incidents/incidents/${incident.id}`, ahornfeldWriter).expect(200);
  });

  it('moves the reports with the alarm time and refuses changes of released incidents', async () => {
    const incident = await draft('2026-900003', [ids.musterstadt]);
    const reportId = incident.reports[0].id;
    await put(`/incidents/incidents/${incident.id}`, { dispatchNumber: '2026-900003', alarmKeyword: 'B1', alarmedAt: day('09:45'), version: incident.version }).expect(200);
    // The unconfirmed default end moves along.
    expect((await get(`/incidents/reports/${reportId}`).expect(200)).body.times).toMatchObject({ alarmedAt: '2026-09-15T07:45:00.000Z', returnedAt: '2026-09-15T08:45:00.000Z' });
    await setStatistics(incident.id);
    const saved = (await save(reportId, ready()).expect(200)).body;
    // A primary report starting later than the incident is flagged.
    expect(rules(saved)).toEqual(['warning:incident-time-differs']);
    await save(reportId, ready({ times: { alarmedAt: day('09:45'), returnedAt: day('11:30') } })).expect(200);
    await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
    await post(`/incidents/reports/${reportId}/release`, { level: 'compensation' }).expect(200);
    const { version } = (await get(`/incidents/incidents/${incident.id}`).expect(200)).body;
    const refused = await put(`/incidents/incidents/${incident.id}`, { dispatchNumber: '2026-900003', alarmKeyword: 'B2', alarmedAt: day('09:45'), version }).expect(409);
    expect(refused.body.code).toBe('incidents.incidentReleased');
  });

  it('releases only submitted reports and unlocks drafts only back to draft', async () => {
    const incident = await draft('2026-900004', [ids.musterstadt]);
    const reportId = incident.reports[0].id;
    await save(reportId, ready()).expect(200);
    expect((await post(`/incidents/reports/${reportId}/release`, { level: 'compensation' }).expect(409)).body.code).toBe('incidents.invalidTransition');
    // Saved by the releaser, the draft is locked; unlocking it never skips the submit.
    expect((await post(`/incidents/reports/${reportId}/unlock`, { reason: 'x', toStatus: 'review' }).expect(409)).body.code).toBe('incidents.invalidTransition');
    expect((await post(`/incidents/reports/${reportId}/unlock`, { reason: 'Verfasser schreibt weiter', toStatus: 'draft' }).expect(200)).body).toMatchObject({ status: 'draft', locked: false });
  });

  it('releases several reports at once and reminds of the release of the incident', async () => {
    const incident = await draft('2026-900005', [ids.musterstadt, ids.ahornfeld]);
    const [musterstadt, ahornfeld] = incident.reports;
    await setStatistics(incident.id);
    await save(musterstadt.id, ready()).expect(200);
    // Max is in the other incidents of the day as well.
    await post(`/incidents/reports/${musterstadt.id}/submit`, { acknowledgements: [{ rule: 'personnel-overlap-other', subject: ids.max, reason: 'Übung' }] }).expect(200);
    const result = await post('/incidents/reports/release', { reportIds: [musterstadt.id, ahornfeld.id], level: 'compensation' }).expect(200);
    expect(result.body).toEqual({ released: [musterstadt.id], failed: [{ reportId: ahornfeld.id, code: 'incidents.invalidTransition' }] });

    // Cost recovery only counts incidents released for billing.
    await put(`/cost-recovery/incidents/${incident.id}/assessment`, { chargeable: true, chargeableReason: '' }).expect(400);
    await put(`/cost-recovery/incidents/${incident.id}/assessment`, { chargeable: true, chargeableReason: 'Brandmeldeanlage' }).expect(200);
    await del(`/incidents/reports/${ahornfeld.id}`).expect(204);
    const find = async () => ((await get('/cost-recovery/candidates?from=2026-09-15&to=2026-09-15')).body as { incidentId: string }[]).find((c) => c.incidentId === incident.id);
    expect(await find()).toMatchObject({ released: false, releaseLevel: 'compensation' });
    // All reports are released now: the incident waits for its release (a task for releasers).
    const tasks = (await get('/core/tasks?asOf=2026-10-25')).body as { kind: string; subject: { id: string } }[];
    expect(tasks.find((t) => t.subject.id === incident.id)?.kind).toBe('incident-billing');
    await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    expect(await find()).toMatchObject({ released: true, releaseLevel: 'billing' });

    // Releasers change the statistics of the incident after the release of the reports and of the incident without
    // releasing again.
    const before = (await get(`/incidents/incidents/${incident.id}`).expect(200)).body;
    const events: unknown[] = [];
    test.events.subscribe(INCIDENTS_EVENTS.reportReleased, (e) => {
      events.push(e);
    });
    const changed = await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: { mainType: 'fire', fireSize: 'medium', rescued: 2 }, version: before.version }).expect(200);
    expect(changed.body.statistics).toMatchObject({ fireSize: 'medium', rescued: 2 });
    expect((await get(`/incidents/reports/${musterstadt.id}`).expect(200)).body).toMatchObject({ status: 'released-compensation', locked: true });
    expect(events).toEqual([]);
    await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: { mainType: 'fire', fireSize: 'small-a' }, version: before.version }).expect(409);
    await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: { mainType: 'fire' }, version: changed.body.version }).expect(400);
    // The writer's only report is released: the statistics are the releasers' now.
    const refused = await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: { mainType: 'fire', fireSize: 'medium' }, version: changed.body.version }, writer).expect(403);
    expect(refused.body.code).toBe('incidents.statisticsSubmitted');
  });

  it('finds incidents by location and lists those without statistics', async () => {
    const incident = await draft('2026-900006', [ids.musterstadt]);
    const hits = (await get('/core/search?q=Sägewerk').expect(200)).body as { to: string }[];
    expect(hits.map((h) => h.to)).toContain(`/incidents/incidents/${incident.id}`);
    expect((await get('/core/search?q=Lindenweg Musterstadt').expect(200)).body.length).toBeGreaterThan(0);
    const without = (await get('/incidents/incidents?from=2026-09-15&to=2026-09-15&withoutStatistics=true').expect(200)).body as { id: string }[];
    expect(without.map((i) => i.id)).toContain(incident.id);
    await setStatistics(incident.id).then((r) => expect(r.status).toBe(200));
    const after = (await get('/incidents/incidents?from=2026-09-15&to=2026-09-15&withoutStatistics=true').expect(200)).body as { id: string }[];
    expect(after.map((i) => i.id)).not.toContain(incident.id);
  });

  it('prints the report as PDF', async () => {
    const response = await get(`/incidents/reports/${ids.musterstadtReport}/pdf?lang=de`).buffer(true).parse(binary()).expect(200);
    expect(response.headers['content-type']).toBe('application/pdf');
    expect((response.body as Buffer).subarray(0, 4).toString()).toBe('%PDF');
    await get(`/incidents/reports/${ids.ahornfeldReport}/pdf`, writer).expect(404);
  });

  it('lets department commanders return reports of their department and tells the author in his language', async () => {
    const role = (await post('/core/roles', { name: 'Abteilungskommandant Test', permissions: ['incidents.reports.read', 'incidents.reports.write', 'incidents.reports.review'] }).expect(201)).body.id;
    await post('/core/users', { username: 'ak.musterstadt', displayName: 'AK Musterstadt', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: ids.musterstadt }] }).expect(201);
    const commander = await test.login({ username: 'ak.musterstadt', password: 'auch-sehr-geheim' });
    const tom = (await post('/masterdata/persons', { firstName: 'Tom', lastName: 'Test', email: 'tom@example.org', status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
    const self = (await post('/core/roles', { name: 'Mitglied Test', permissions: ['incidents.self'] }).expect(201)).body.id;
    await post('/core/users', { username: 'tom', displayName: 'Tom Test', password: 'auch-sehr-geheim', personId: tom, language: 'en', roles: [{ roleId: self, departmentId: ids.musterstadt }] }).expect(201);

    const incident = await draft('2026-900007', [ids.musterstadt, ids.ahornfeld]);
    const [musterstadt, ahornfeld] = incident.reports;
    await post(`/incidents/reports/${musterstadt.id}/author`, { authorPersonId: tom }).expect(200);
    await setStatistics(incident.id, statistics, writer);
    await save(musterstadt.id, ready({ authorPersonId: tom, personnel: [{ personId: tom, vehicleId: ids.lf }] }), writer).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/submit`, {}, writer).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/return`, { comment: 'Please add the commander' }, commander).expect(200);
    const mail = test.mail.sent.at(-1)!;
    expect(mail).toMatchObject({ to: 'tom@example.org', subject: expect.stringContaining('Incident report returned') });
    // Not for other departments, and group leaders cannot return at all.
    await post(`/incidents/reports/${ahornfeld.id}/return`, { comment: 'x' }, commander).expect(404);
    await post(`/incidents/reports/${musterstadt.id}/submit`, {}, writer).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/return`, { comment: 'x' }, writer).expect(403);
    await post(`/incidents/reports/${musterstadt.id}/return`, { comment: 'Noch einmal' }, commander).expect(200);
    const reminded = await post('/incidents/open-reports/remind', { personIds: [tom] }, commander).expect(200);
    expect(reminded.body.sent).toEqual(['Tom Test']);
    expect(test.mail.sent.at(-1)!.subject).toBe('Open incident reports (1)');
    await post('/incidents/open-reports/remind', { personIds: [tom] }, writer).expect(403);

    // "My area": the own assignments of the year, only of the linked person.
    const me = await test.login({ username: 'tom', password: 'auch-sehr-geheim' });
    const mine = (await get('/incidents/me?year=2026', me).expect(200)).body;
    expect(mine).toMatchObject({ year: 2026, incidents: 1, hours: 1.5, assignments: [expect.objectContaining({ reportId: musterstadt.id, dispatchNumber: '2026-900007' })] });
    await get('/incidents/me', writer).expect(403);
  });

  it('keeps the values of closed annual statistics and tells when the data changed since', async () => {
    await post('/incidents/statistics/2026/close', { force: true }).expect(200);
    const fires = valueOf((await get('/incidents/statistics/2026').expect(200)).body, 'F28:D');
    // A vehicle put into service after closing is not counted in the closed statistics.
    const mtw = (await post('/masterdata/vehicles', { designation: 'TSF 2', vehicleType: 'tsf', departmentId: ids.ahornfeld }).expect(201)).body.id;
    const closed = (await get('/incidents/statistics/2026').expect(200)).body;
    expect(closed).toMatchObject({ changedSinceClose: true });
    expect(valueOf(closed, 'F28:D')).toBe(fires);
    await post('/incidents/statistics/2026/reopen', {}).expect(200);
    const reopened = (await get('/incidents/statistics/2026').expect(200)).body;
    expect(reopened.changedSinceClose).toBe(false);
    // The fires of the incidents with statistics, each once.
    expect(valueOf(reopened, 'F28:D')).toBeGreaterThan(1);
    await del(`/masterdata/vehicles/${mtw}`).expect(204);
  });

  it('offers the crew of the vehicle from the last incident of the department', async () => {
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-900008', alarmKeyword: 'B1', alarmedAt: '2026-09-16T08:00:00+02:00', departmentIds: [ids.musterstadt] }).expect(201)).body;
    const crew = (await get(`/incidents/reports/${incident.reports[0].id}/previous-crew?vehicleId=${ids.lf}`, writer).expect(200)).body;
    expect(crew).toMatchObject({ alarmedAt: expect.stringContaining('2026-09-15'), personnel: expect.arrayContaining([{ personId: ids.max, function: null }]) });
    expect((await get(`/incidents/reports/${incident.reports[0].id}/previous-crew?vehicleId=${ids.tsf}`, writer).expect(200)).body.personnel).toEqual([]);
  });

  it('starts without compensation rates; the example rates are a template', async () => {
    const settings = (await get('/core/settings/incidents.general').expect(200)).body;
    expect(settings.rates).toEqual([]);
    // Settings stored before `statisticsRequired` existed keep the default.
    expect(settings.statisticsRequired).toBe(true);
  });
});

const aug = (time: string) => `2026-08-10T${time}:00+02:00`;
/** Ready to submit; every incident of these tests at its own hour, so the crew does not overlap. */
const augReady = (hour: number, extra: object = {}) =>
  content([{ personId: ids.max, vehicleId: ids.lf }], { times: { alarmedAt: aug(`${hour}:00`), returnedAt: aug(`${hour}:45`) }, ...extra });
/** A new incident; with a counted keyword it gets its statistics, so its reports can be submitted. */
const augIncident = async (dispatchNumber: string, hour: number, departmentIds: string[], cookie = admin, extra: { alarmKeyword?: string } = {}) => {
  const created = (await post('/incidents/incidents', { dispatchNumber, alarmKeyword: 'B1', alarmedAt: aug(`${hour}:00`), location: { street: 'Mühlweg', city: 'Ahornfeld' }, departmentIds, ...extra }, cookie).expect(201)).body;
  if (created.statisticsCounted) await setStatistics(created.id).then((r) => expect(r.status).toBe(200));
  return (await get(`/incidents/incidents/${created.id}`).expect(200)).body;
};
const tasksOf = async (cookie: string, asOf = '2026-08-12') => (await get(`/core/tasks?asOf=${asOf}`, cookie).expect(200)).body as { kind: string; subject: { id: string } }[];
const auditOf = async () => (await get('/core/audit').expect(200)).body as { action: string; details: Record<string, unknown> }[];

describe('review round 2', () => {
  it('refuses saving a report without the version the client loaded', async () => {
    const incident = await augIncident('2026-950000', 10, [ids.musterstadt], writer);
    await put(`/incidents/reports/${incident.reports[0].id}`, augReady(10), writer).expect(400);
    await save(incident.reports[0].id, augReady(10), writer).expect(200);
  });

  it('keeps incident data and returns of submitted reports with the reviewers', async () => {
    const commander = await test.login({ username: 'ak.musterstadt', password: 'auch-sehr-geheim' });
    const incident = await augIncident('2026-950001', 11, [ids.musterstadt], writer);
    const reportId = incident.reports[0].id as string;
    await save(reportId, augReady(11), writer).expect(200);
    await post(`/incidents/reports/${reportId}/submit`, {}, writer).expect(200);

    // Submitted: the writer no longer changes the incident data, the releaser does.
    const current = (await get(`/incidents/incidents/${incident.id}`).expect(200)).body;
    const data = { dispatchNumber: '2026-950001', alarmKeyword: 'B1', alarmedAt: aug('11:00'), location: { street: 'Mühlweg 2', city: 'Ahornfeld' }, version: current.version };
    expect((await put(`/incidents/incidents/${incident.id}`, data, writer).expect(403)).body.code).toBe('incidents.incidentSubmitted');
    await put(`/incidents/incidents/${incident.id}`, data).expect(200);

    // Pre-reviewers get the review as their task, for their department only; group leaders do not.
    expect((await tasksOf(commander)).find((t) => t.subject.id === reportId)?.kind).toBe('report-review');
    expect((await tasksOf(writer)).some((t) => t.subject.id === reportId)).toBe(false);
    expect((await tasksOf(ahornfeldWriter)).some((t) => t.subject.id === reportId)).toBe(false);

    // Locked by a releaser: only releasers return it; with the permission to unlock the lock is lifted.
    await save(reportId, augReady(11, { cause: 'Defekt' })).expect(200);
    expect((await post(`/incidents/reports/${reportId}/return`, { comment: 'x' }, commander).expect(403)).body.code).toBe('incidents.reportLocked');
    expect((await post(`/incidents/reports/${reportId}/return`, { comment: 'Bitte Ursache prüfen' }).expect(200)).body).toMatchObject({ status: 'draft', locked: false });

    // A releaser without the permission to unlock returns the report, but his lock stays.
    const role = (await post('/core/roles', { name: 'Freigeber ohne Entsperren', permissions: [], permissionsAllDepartments: ['incidents.reports.read', 'incidents.reports.write', 'incidents.reports.release'] }).expect(201)).body.id;
    await post('/core/users', { username: 'freigeber', displayName: 'Freigeber Test', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: null }] }).expect(201);
    const releaser = await test.login({ username: 'freigeber', password: 'auch-sehr-geheim' });
    await post(`/incidents/reports/${reportId}/submit`, {}, writer).expect(200);
    await save(reportId, augReady(11, { cause: 'Defekt am Herd' }), releaser).expect(200);
    expect((await post(`/incidents/reports/${reportId}/return`, { comment: 'Bitte ergänzen' }, releaser).expect(200)).body).toMatchObject({ status: 'draft', locked: true });

    const audit = await auditOf();
    expect(audit.find((e) => e.action === 'incidents.report-returned')?.details).toMatchObject({ reportId, reportNumber: incident.reports[0].number, comment: 'Bitte ergänzen' });
  });

  it('stores acknowledgements only with a successful submit', async () => {
    const incident = await augIncident('2026-950002', 12, [ids.musterstadt], writer);
    const reportId = incident.reports[0].id as string;
    // No narrative (error) and Max with breathing apparatus without qualification (warning).
    await save(reportId, augReady(12, { situation: '', actions: '', personnel: [{ personId: ids.max, vehicleId: ids.lf, breathingApparatus: true }] }), writer).expect(200);
    const acknowledgements = [{ rule: 'breathing-without-qualification', subject: ids.max, reason: 'Nachweis folgt' }];
    expect((await post(`/incidents/reports/${reportId}/submit`, { acknowledgements }, writer).expect(400)).body.code).toBe('incidents.findingsOpen');
    const report = (await get(`/incidents/reports/${reportId}`, writer).expect(200)).body;
    expect(report.findings.find((f: { rule: string }) => f.rule === 'breathing-without-qualification')).toMatchObject({ acknowledged: false, reason: null });
    await save(reportId, augReady(12, { personnel: [{ personId: ids.max, vehicleId: ids.lf, breathingApparatus: true }] }), writer).expect(200);
    const submitted = (await post(`/incidents/reports/${reportId}/submit`, { acknowledgements }, writer).expect(200)).body;
    expect(submitted.findings.find((f: { rule: string }) => f.rule === 'breathing-without-qualification')).toMatchObject({ acknowledged: true, reason: 'Nachweis folgt' });
  });

  it('finds existing incidents by number regardless of case and by place regardless of keyword', async () => {
    const incident = await augIncident('2026-ABC-1', 13, [ids.musterstadt], writer);
    const at = encodeURIComponent(aug('13:30'));
    const byNumber = (await get(`/incidents/incidents/matches?dispatchNumber=2026-abc-1&alarmedAt=${at}`, ahornfeldWriter).expect(200)).body as { id: string; sameDispatchNumber: boolean; ownReports: unknown[] }[];
    expect(byNumber.find((m) => m.id === incident.id)).toMatchObject({ sameDispatchNumber: true, ownReports: [] });
    // Another keyword, but the same street within two hours.
    const byPlace = (await get(`/incidents/incidents/matches?alarmKeyword=TH1&street=m%C3%BChlweg&city=Ahornfeld&alarmedAt=${at}`, writer).expect(200)).body as { id: string; ownReports: { reportId: string }[] }[];
    // The writer of Musterstadt already has a report there: he opens it instead of joining.
    expect(byPlace.find((m) => m.id === incident.id)?.ownReports).toEqual([{ reportId: incident.reports[0].id, departmentId: ids.musterstadt }]);
    const elsewhere = (await get(`/incidents/incidents/matches?alarmKeyword=TH1&street=Kirchweg&city=Ahornfeld&alarmedAt=${at}`, writer).expect(200)).body as { id: string }[];
    expect(elsewhere.map((m) => m.id)).not.toContain(incident.id);
    // Taken numbers are recognized regardless of case as well.
    const other = await augIncident('2026-950003', 13, [ids.musterstadt], writer);
    const version = (await get(`/incidents/incidents/${other.id}`, writer).expect(200)).body.version;
    expect((await put(`/incidents/incidents/${other.id}`, { dispatchNumber: '2026-abc-1', alarmKeyword: 'B1', alarmedAt: aug('13:00'), version }, writer).expect(409)).body.code).toBe('incidents.dispatchNumberTaken');
  });

  it('makes the creator author of his own department only and offers only authors who can write', async () => {
    const erik = (await post('/masterdata/persons', { firstName: 'Erik', lastName: 'Test', status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
    const role = (await post('/core/roles', { name: 'GF beide Test', permissions: ['incidents.reports.read', 'incidents.reports.write'] }).expect(201)).body.id;
    await post('/core/users', { username: 'erik', displayName: 'Erik Test', password: 'auch-sehr-geheim', personId: erik, roles: [{ roleId: role, departmentId: ids.musterstadt }, { roleId: role, departmentId: ids.ahornfeld }] }).expect(201);
    const cookie = await test.login({ username: 'erik', password: 'auch-sehr-geheim' });
    const incident = await augIncident('2026-950004', 14, [ids.ahornfeld, ids.musterstadt], cookie);
    const byDepartment = new Map((incident.reports as { departmentId: string; authorPersonId: string | null; id: string }[]).map((r) => [r.departmentId, r]));
    expect(byDepartment.get(ids.musterstadt)?.authorPersonId).toBe(erik);
    expect(byDepartment.get(ids.ahornfeld)?.authorPersonId).toBeNull();

    // Only persons with an account that may write the department's reports are offered as authors.
    const authors = (await get(`/incidents/authors?departmentId=${ids.musterstadt}`, writer).expect(200)).body as string[];
    expect(authors).toContain(erik);
    expect(authors).not.toContain(ids.max);
    await get(`/incidents/authors?departmentId=${ids.ahornfeld}`, writer).expect(403);

    // An author without an account would never see the report: the writers of the department are asked.
    const musterstadt = byDepartment.get(ids.musterstadt)!.id;
    await post(`/incidents/reports/${musterstadt}/author`, { authorPersonId: ids.max }).expect(200);
    expect((await tasksOf(writer)).find((t) => t.subject.id === musterstadt)?.kind).toBe('report-no-author');
    // With a proper author the draft is his task; once overdue the writers of the department are asked as well.
    await post(`/incidents/reports/${musterstadt}/author`, { authorPersonId: erik }).expect(200);
    expect((await tasksOf(cookie)).find((t) => t.subject.id === musterstadt)?.kind).toBe('report-open');
    expect((await tasksOf(writer)).some((t) => t.subject.id === musterstadt)).toBe(false);
    expect((await tasksOf(writer, '2026-10-25')).find((t) => t.subject.id === musterstadt)?.kind).toBe('report-overdue');
  });

  it('removes statistics and accepts them only for keywords that count', async () => {
    const incident = await augIncident('2026-950005', 15, [ids.musterstadt]);
    expect(incident.statistics).toMatchObject({ mainType: 'fire' });
    const removed = (await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, version: incident.version }).expect(200)).body;
    expect(removed).toMatchObject({ statistics: null, statisticsSuggestion: expect.objectContaining({ mainType: 'fire' }) });
    const watch = await augIncident('2026-950006', 16, [ids.musterstadt], admin, { alarmKeyword: 'BSW' });
    expect(watch).toMatchObject({ statisticsCounted: false, statisticsSuggestion: null });
    const refused = await put(`/incidents/incidents/${watch.id}/statistics`, { statistics, version: watch.version }).expect(400);
    expect(refused.body.code).toBe('incidents.statisticsNotCounted');
  });

  it('deletes only an unlocked draft, and not through the module wildcard', async () => {
    const incident = await draft('2026-900020', [ids.musterstadt, ids.ahornfeld]);
    const reports = incident.reports as { id: string; primary: boolean }[];
    const primary = reports.find((report) => report.primary)!;
    const other = reports.find((report) => !report.primary)!;
    expect((await del(`/incidents/reports/${primary.id}`).expect(409)).body.code).toBe('incidents.primaryHasSiblings');
    await del(`/incidents/reports/${other.id}`).expect(204);
    const reportId = primary.id;
    const role = (await post('/core/roles', { name: 'Kommandant Muster', permissions: ['incidents.*'] }).expect(201)).body.id;
    await post('/core/users', { username: 'kdt.muster', displayName: 'Kommandant Muster', password: 'auch-sehr-geheim', roles: [{ roleId: role }] }).expect(201);
    const commander = await test.login({ username: 'kdt.muster', password: 'auch-sehr-geheim' });
    expect((await del(`/incidents/reports/${reportId}`, commander).expect(403)).body.code).toBe('auth.forbidden');

    await setStatistics(incident.id);
    await save(reportId, ready()).expect(200);
    expect((await del(`/incidents/reports/${reportId}`).expect(403)).body.code).toBe('incidents.reportLocked');
    await post(`/incidents/reports/${reportId}/unlock`, { reason: 'doch löschen', toStatus: 'draft' }).expect(200);
    const saved = (await get(`/incidents/reports/${reportId}`).expect(200)).body as { findings: { rule: string; level: string; subject: string | null }[] };
    const acknowledgements = saved.findings.filter((f) => f.level === 'warning').map((f) => ({ rule: f.rule, subject: f.subject, reason: 'Test' }));
    await post(`/incidents/reports/${reportId}/submit`, { acknowledgements }).expect(200);
    expect((await del(`/incidents/reports/${reportId}`).expect(403)).body.code).toBe('incidents.notDraft');
    await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
    expect((await del(`/incidents/reports/${reportId}`).expect(403)).body.code).toBe('incidents.reportReleased');
  });

  it('deletes a whole incident, including one that only has an EvD report', async () => {
    const onlyEvd = (
      await post('/incidents/incidents', {
        dispatchNumber: '2026-900021',
        alarmKeyword: 'B1',
        alarmedAt: day('12:00'),
        location: { street: 'Lindenweg', city: 'Musterstadt', object: '' },
        departmentIds: [],
        units: ['duty-officer'],
      }).expect(201)
    ).body;
    expect(onlyEvd.reports).toEqual([expect.objectContaining({ unit: 'duty-officer', status: 'draft' })]);
    await del(`/incidents/reports/${onlyEvd.reports[0].id}`).expect(409);
    await del(`/incidents/incidents/${onlyEvd.id}`).expect(204);
    await get(`/incidents/incidents/${onlyEvd.id}`).expect(404);
    await get(`/duty-officer/incidents/${onlyEvd.id}`).expect(404);

    const incident = await draft('2026-900022', [ids.musterstadt]);
    const reportId = (incident.reports as { id: string; departmentId: string }[]).find((r) => r.departmentId === ids.musterstadt)!.id;
    await save(reportId, ready()).expect(200);
    expect((await del(`/incidents/incidents/${incident.id}`).expect(409)).body.code).toBe('incidents.incidentNotDeletable');
    await get(`/incidents/incidents/${incident.id}`).expect(200);
  });

  it('logs releases with the report number and tells the receivers about deleted reports', async () => {
    const incident = await augIncident('2026-950007', 17, [ids.musterstadt, ids.ahornfeld]);
    const [musterstadt, ahornfeld] = incident.reports as { id: string; number: string }[];
    await save(musterstadt.id, augReady(17)).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/submit`, {}).expect(200);
    await post('/incidents/reports/release', { reportIds: [musterstadt.id, ahornfeld.id], level: 'compensation' }).expect(200);
    const audit = await auditOf();
    expect(audit.find((e) => e.action === 'incidents.report-released' && e.details['reportId'] === musterstadt.id)?.details).toMatchObject({ reportNumber: musterstadt.number, level: 'compensation' });
    expect(audit.find((e) => e.action === 'incidents.reports-released')?.details).toMatchObject({ released: 1, failed: [{ reportId: ahornfeld.id, code: 'incidents.invalidTransition' }] });

    const events: ReportUnlockedEvent[] = [];
    test.events.subscribe<ReportUnlockedEvent>(INCIDENTS_EVENTS.reportUnlocked, (e) => {
      events.push(e);
    });
    await post(`/incidents/reports/${musterstadt.id}/unlock`, { reason: 'Korrektur', toStatus: 'draft' }).expect(200);
    await del(`/incidents/reports/${ahornfeld.id}`).expect(204);
    expect(events).toEqual([
      { reportId: musterstadt.id, incidentId: incident.id, reason: 'Korrektur' },
      { reportId: ahornfeld.id, incidentId: incident.id, reason: 'deleted' },
    ]);
    expect((await auditOf()).find((e) => e.action === 'incidents.report-deleted')?.details).toMatchObject({ reportId: ahornfeld.id, reportNumber: ahornfeld.number });
  });
});

describe('reports of operational departments only', () => {
  it('refuses reports of other departments when creating an incident, adding a report and through the API', async () => {
    const veterans = (await post('/masterdata/departments', { name: 'Altersabteilung Musterstadt', shortName: 'Alters Musterstadt', type: 'veterans', parentId: ids.musterstadt }).expect(201)).body.id;
    const incident = { dispatchNumber: '2026-400001', alarmKeyword: 'B2', alarmedAt: T('09:00') };
    expect((await post('/incidents/incidents', { ...incident, departmentIds: [veterans] }).expect(400)).body).toMatchObject({ code: 'incidents.departmentNotOperational', name: 'Altersabteilung Musterstadt' });
    const created = (await post('/incidents/incidents', { ...incident, departmentIds: [ids.musterstadt] }).expect(201)).body;
    expect((await post(`/incidents/incidents/${created.id}/reports`, { departmentId: veterans }).expect(400)).body.code).toBe('incidents.departmentNotOperational');

    const token = await post('/core/tokens', { ...TOKEN_FIELDS, name: 'Alarmfax 2', scopes: ['incidents.api.create'] }).expect(201);
    const result = await test.http
      .post('/api/incidents/v1/incidents')
      .set({ Authorization: `Bearer ${token.body.token}` })
      .send({ dispatchNumber: '2026-400002', alarmKeyword: 'B2', alarmedAt: T('09:30'), departments: ['Musterstadt', 'Alters Musterstadt'], personnel: [] })
      .expect(200);
    expect(result.body.warnings).toEqual([{ code: 'incidents.departmentNotOperational', value: 'Alters Musterstadt' }]);
    expect(result.body.reports).toEqual([expect.objectContaining({ departmentId: ids.musterstadt })]);
  });
});

describe('statistics of the incident', () => {
  it('lets the writers of its reports and the releasers enter them, not readers', async () => {
    const role = (await post('/core/roles', { name: 'Leser Test', permissions: ['incidents.reports.read'] }).expect(201)).body.id;
    await post('/core/users', { username: 'leser', displayName: 'Leser Test', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: ids.musterstadt }] }).expect(201);
    const reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-960001', alarmKeyword: 'B1', alarmedAt: '2026-07-01T10:00:00+02:00', location: { city: 'Musterstadt' }, departmentIds: [ids.musterstadt, ids.ahornfeld] }).expect(201)).body;
    const [primary, secondary] = incident.reports as { id: string }[];

    // Missing statistics are no finding of any report: they belong to the incident.
    expect((await get(`/incidents/reports/${primary.id}`).expect(200)).body.findings.map((f: { rule: string }) => f.rule)).not.toContain('statistics-missing');
    expect((await get(`/incidents/reports/${secondary.id}`).expect(200)).body.findings.map((f: { rule: string }) => f.rule)).not.toContain('statistics-missing');
    expect((await get(`/incidents/incidents/${incident.id}`, reader).expect(200)).body).toMatchObject({ statistics: null, statisticsMissing: true });

    // Readers see them, but do not change them.
    expect((await get(`/incidents/incidents/${incident.id}`, reader).expect(200)).body.statisticsEditable).toBe(false);
    expect((await setStatistics(incident.id, statistics, reader)).status).toBe(403);
    // The writer of the secondary report, the writer of the primary report and the releaser do.
    expect((await get(`/incidents/incidents/${incident.id}`, ahornfeldWriter).expect(200)).body.statisticsEditable).toBe(true);
    expect((await setStatistics(incident.id, { mainType: 'fire', fireSize: 'small-a' }, ahornfeldWriter)).status).toBe(200);
    expect((await setStatistics(incident.id, statistics, writer)).status).toBe(200);
    const saved = await setStatistics(incident.id, { mainType: 'fire', fireSize: 'medium', rescued: 1 });
    expect(saved.status).toBe(200);
    expect((await get(`/incidents/incidents/${incident.id}`).expect(200)).body).toMatchObject({ statisticsMissing: false });

    // Optimistic version: a stale version is refused.
    expect((await put(`/incidents/incidents/${incident.id}/statistics`, { statistics, version: saved.body.version - 1 }, writer).expect(409)).body.code).toBe('conflict.stale');
    // Audit and history of the incident.
    expect((await auditOf()).find((e) => e.action === 'incidents.statistics-changed' && e.details['incidentId'] === incident.id)?.details).toMatchObject({ dispatchNumber: '2026-960001', removed: false });
    const history = (await get(`/core/history/incidents.incident/${incident.id}`).expect(200)).body as { entity: string }[];
    expect(history.length).toBeGreaterThan(1);
  });

  it('lets the author of the primary report finish it without statistics; the release of the incident waits for them', async () => {
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-960010', alarmKeyword: 'B1', alarmedAt: aug('18:00'), location: { city: 'Ahornfeld' }, departmentIds: [ids.musterstadt] }, writer).expect(201)).body;
    const reportId = incident.reports[0].id as string;
    expect(incident).toMatchObject({ statistics: null, statisticsCounted: true, statisticsMissing: true });
    await save(reportId, augReady(18), writer).expect(200);
    // The writer holds no right to the statistics of a finished report and may still report it finished.
    const report = (await get(`/incidents/reports/${reportId}`, writer).expect(200)).body;
    expect(report.findings.map((f: { rule: string }) => f.rule)).not.toContain('statistics-missing');
    await post(`/incidents/reports/${reportId}/submit`, {}, writer).expect(200);
    // The report is released; the release of the incident is refused with a dedicated code, not with a finding.
    await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
    const refused = await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(400);
    expect(refused.body.code).toBe('incidents.statisticsMissing');
    expect((await get(`/incidents/incidents/${incident.id}`).expect(200)).body.statisticsMissing).toBe(true);
    await setStatistics(incident.id).then((r) => expect(r.status).toBe(200));
    expect((await get(`/incidents/incidents/${incident.id}`).expect(200)).body.statisticsMissing).toBe(false);
    await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
  });

  it('releases an incident whose keyword does not count without statistics', async () => {
    const incident = await augIncident('2026-960011', 19, [ids.musterstadt], admin, { alarmKeyword: 'BSW' });
    expect(incident).toMatchObject({ statisticsCounted: false, statisticsMissing: false });
    const reportId = incident.reports[0].id as string;
    await save(reportId, augReady(19)).expect(200);
    await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
    await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
    await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
  });

  it('releases without statistics while the setting `statisticsRequired` is off', async () => {
    await put('/core/settings/incidents.general', { homeMunicipalities: ['Musterstadt'], statisticsRequired: false }).expect(200);
    try {
      const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-960012', alarmKeyword: 'B1', alarmedAt: aug('20:00'), location: { city: 'Ahornfeld' }, departmentIds: [ids.musterstadt] }).expect(201)).body;
      expect(incident).toMatchObject({ statistics: null, statisticsCounted: true, statisticsMissing: false });
      const reportId = incident.reports[0].id as string;
      await save(reportId, augReady(20)).expect(200);
      await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
      await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
      await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    } finally {
      await put('/core/settings/incidents.general', { homeMunicipalities: ['Musterstadt'] }).expect(200);
    }
    expect((await get('/core/settings/incidents.general').expect(200)).body.statisticsRequired).toBe(true);
  });

  it('leaves an incident excluded from the statistics out of the guard and the annual statistics', async () => {
    const year = 2026;
    const withoutCount = async () => {
      const checks = (await get(`/incidents/statistics/${year}`).expect(200)).body.checks as { code: string; params: { count: number } }[];
      return checks.find((c) => c.code === 'statistics.incidentsWithoutStatistics')!.params.count;
    };
    const before = await withoutCount();
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-960013', alarmKeyword: 'B1', alarmedAt: aug('21:00'), location: { city: 'Ahornfeld' }, departmentIds: [ids.musterstadt] }).expect(201)).body;
    expect(await withoutCount()).toBe(before + 1);
    const reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
    expect((await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, statisticsExcluded: true, statisticsExcludedReason: 'Übung', version: incident.version }, reader).expect(403)).body.code).toBeDefined();
    // The author of a secondary draft sets statistics values, but not the exclusion; a plain reader sees no switch.
    const own = (await post('/incidents/incidents', { dispatchNumber: '2026-960014', alarmKeyword: 'B1', alarmedAt: aug('21:30'), location: { city: 'Ahornfeld' }, departmentIds: [ids.musterstadt, ids.ahornfeld] }).expect(201)).body;
    await setStatistics(own.id).then((r) => expect(r.status).toBe(200));
    const ownView = (await get(`/incidents/incidents/${own.id}`, ahornfeldWriter).expect(200)).body;
    expect(ownView).toMatchObject({ statisticsEditable: true, statisticsExcludable: false });
    expect((await get(`/incidents/incidents/${own.id}`, reader).expect(200)).body).toMatchObject({ statisticsEditable: false, statisticsExcludable: false });
    const listed = ((await get('/incidents/incidents?from=2026-08-10&to=2026-08-10', reader).expect(200)).body as { id: string; statisticsEditable: boolean }[]).find((i) => i.id === own.id);
    expect(listed?.statisticsEditable).toBe(false);
    expect((await put(`/incidents/incidents/${own.id}/statistics`, { statistics: null, statisticsExcluded: true, statisticsExcludedReason: 'Übung', version: own.version + 1 }, ahornfeldWriter).expect(403)).body.code).toBe('auth.forbidden');
    expect((await get(`/incidents/incidents/${own.id}`).expect(200)).body).toMatchObject({ statisticsExcluded: false, statisticsExcludable: true });
    // A reason is required, and the keyword must count.
    expect((await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, statisticsExcluded: true, statisticsExcludedReason: '  ', version: incident.version }).expect(400)).body.code).toBe('incidents.statisticsExcludedReasonRequired');
    expect((await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, statisticsExcluded: true, version: incident.version }).expect(400)).body.code).toBe('incidents.statisticsExcludedReasonRequired');
    const watch = await augIncident('2026-960015', 22, [ids.musterstadt], admin, { alarmKeyword: 'BSW' });
    expect((await put(`/incidents/incidents/${watch.id}/statistics`, { statistics: null, statisticsExcluded: true, statisticsExcludedReason: 'x', version: watch.version }).expect(400)).body.code).toBe('incidents.statisticsNotCounted');
    const excluded = (await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, statisticsExcluded: true, statisticsExcludedReason: 'Übung', version: incident.version }).expect(200)).body;
    expect(excluded).toMatchObject({ statistics: null, statisticsExcluded: true, statisticsExcludedReason: 'Übung', statisticsMissing: false, statisticsSuggestion: null });
    // Not counted any more, and the release needs no statistics.
    expect(await withoutCount()).toBe(before);
    const reportId = incident.reports[0].id as string;
    await save(reportId, augReady(21)).expect(200);
    await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
    await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
    await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    // Taking the exclusion back brings the missing statistics back and clears the reason.
    // The release of the incident changed the version.
    const { version: current } = (await get(`/incidents/incidents/${incident.id}`).expect(200)).body;
    const back = (await put(`/incidents/incidents/${incident.id}/statistics`, { statistics: null, statisticsExcluded: false, version: current }).expect(200)).body;
    expect(back).toMatchObject({ statisticsExcluded: false, statisticsExcludedReason: '', statisticsMissing: true });
    expect(await withoutCount()).toBe(before + 1);
    const changed = (await auditOf()).filter((e) => e.action === 'incidents.statistics-changed' && e.details['incidentId'] === incident.id);
    // The audit records the previous and the new state, not the requested value.
    expect(changed.map((e) => [e.details['excludedFrom'], e.details['excludedTo']])).toEqual(expect.arrayContaining([[false, true], [true, false]]));
  });

  it('releases without statistics once the annual statistics of the year are closed', async () => {
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-960016', alarmKeyword: 'B1', alarmedAt: aug('23:00'), location: { city: 'Ahornfeld' }, departmentIds: [ids.musterstadt] }).expect(201)).body;
    const reportId = incident.reports[0].id as string;
    await save(reportId, augReady(23)).expect(200);
    await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
    await post('/incidents/statistics/2026/close', { force: true }).expect(200);
    try {
      // Nobody can set the statistics any more, so there is no warning and the release does not wait for them.
      expect((await setStatistics(incident.id)).body.code).toBe('incidents.statisticsClosed');
      expect((await get(`/incidents/incidents/${incident.id}`).expect(200)).body).toMatchObject({ statisticsMissing: false, statisticsEditable: false });
      await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
      // The release of the incident does not wait for them either.
      await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    } finally {
      await post('/incidents/statistics/2026/reopen', {}).expect(200);
    }
  });

  it('counts each incident once with its statistics in the annual statistics', async () => {
    const at = '2027-03-01T10:00:00+01:00';
    const joint = (await post('/incidents/incidents', { dispatchNumber: '2027-000001', alarmKeyword: 'B1', alarmedAt: at, location: { city: 'Musterstadt' }, departmentIds: [ids.musterstadt, ids.ahornfeld] }).expect(201)).body;
    await setStatistics(joint.id, { mainType: 'fire', fireSize: 'small-a', rescued: 2 });
    const overland = (await post('/incidents/incidents', { dispatchNumber: '2027-000002', alarmKeyword: 'TH1', alarmedAt: at, location: { city: 'Ehingen' }, departmentIds: [ids.musterstadt] }).expect(201)).body;
    await setStatistics(overland.id, { mainType: 'technical-assistance', technicalCategory: 'other', ownMunicipality: false });
    await post('/incidents/incidents', { dispatchNumber: '2027-000003', alarmKeyword: 'B1', alarmedAt: at, departmentIds: [ids.musterstadt] }).expect(201);

    const year = (await get('/incidents/statistics/2027').expect(200)).body;
    expect(valueOf(year, 'F28:D')).toBe(1);
    expect(valueOf(year, 'F29:D')).toBe(1);
    expect(valueOf(year, 'F55:D')).toBe(2);
    expect(valueOf(year, 'F34:D')).toBe(1);
    expect(year.checks.find((c: { code: string }) => c.code === 'statistics.incidentsWithoutStatistics')).toMatchObject({ ok: false, params: { count: 1 } });
    const without = (await get('/incidents/incidents?from=2027-03-01&to=2027-03-01&withoutStatistics=true').expect(200)).body as { dispatchNumber: string }[];
    expect(without.map((i) => i.dispatchNumber)).toEqual(['2027-000003']);
  });
});

const exported = (variant: string, cookie = admin, extra = '') => get(`/incidents/incidents/${ids.incident}/export?variant=${variant}${extra}`, cookie).buffer(true).parse(binary());
const entriesOf = async (action: string) => (await auditOf()).filter((e) => e.action === action);

describe('export of incidents in variants', () => {

  it('creates the PDF of each variant for a reader who sees everything', async () => {
    for (const variant of ['full', 'redacted', 'insurance', 'summary']) {
      const response = await exported(variant).expect(200);
      expect(response.headers['content-type']).toBe('application/pdf');
      expect(response.headers['content-disposition']).toContain(`_${variant}.pdf`);
      expect((response.body as Buffer).subarray(0, 4).toString()).toBe('%PDF');
    }
    await exported('redacted', admin, '&narrative=true&lang=en').expect(200);
    await exported('insurance', admin, '&recipient=Muster%20Versicherung&note=Schadensmeldung').expect(200);
  });

  it('gives the full export as JSON with all reports and without persons whose processing is restricted', async () => {
    const response = await get(`/incidents/incidents/${ids.incident}/export?variant=full&format=json`).expect(200);
    expect(response.headers['content-type']).toContain('application/json');
    const body = JSON.parse(response.text);
    expect(body.incident).toMatchObject({ dispatchNumber: '2026-104711' });
    expect(body.incident.alarmKeyword).toBeTruthy();
    expect(body.reports).toHaveLength(2);
    expect(body.reports.every((r: { restrictedPersonnel: number }) => r.restrictedPersonnel === 0)).toBe(true);
    expect(body.reports.some((r: { personnel: unknown[] }) => r.personnel.length > 0)).toBe(true);
  });

  it('refuses the full export to readers without the injury details, but not the other variants', async () => {
    expect((await exported('full', writer).expect(403)).body.toString()).toContain('incidents.exportFullRestricted');
    for (const variant of ['redacted', 'insurance', 'summary']) await exported(variant, writer).expect(200);
    // The writer of the other department reads only its own report.
    await exported('full', ahornfeldWriter).expect(403);
    await exported('summary', ahornfeldWriter).expect(200);
  });

  it('answers wrong requests with 400, 401 and 404', async () => {
    await exported('everything').expect(400);
    await exported('full', admin, '&format=xml').expect(400);
    await test.http.get(`/api/incidents/incidents/${ids.incident}/export?variant=summary`).expect(401);
    await get('/incidents/incidents/01a16846-0000-7000-8000-0000000000ff/export?variant=summary').expect(404);
  });

  it('logs every export with variant and remark, the full one also for the persons it names', async () => {
    const logged = await entriesOf('incidents.exported');
    expect(logged.map((e) => e.details['variant'])).toEqual(expect.arrayContaining(['full', 'redacted', 'insurance', 'summary']));
    expect(logged.find((e) => e.details['note'] === 'Schadensmeldung')?.details).toMatchObject({ variant: 'insurance', recipient: 'Muster Versicherung', dispatchNumber: '2026-104711' });
    const full = logged.filter((e) => e.details['variant'] === 'full');
    expect(full.length).toBeGreaterThan(0);
    expect(full.some((e) => Array.isArray(e.details['personIds']) && (e.details['personIds'] as string[]).includes(ids.jonas))).toBe(true);
    // The refused exports are not logged.
    expect(logged.filter((e) => e.details['variant'] === 'full').length).toBe(2);
  });
});

describe('release of the incident', () => {
  it('needs all reports released and the permission, locks the reports and can be taken back', async () => {
    const incident = await draft('2026-900031', [ids.musterstadt, ids.ahornfeld]);
    const [musterstadt, ahornfeld] = incident.reports;
    await setStatistics(incident.id);
    await save(musterstadt.id, ready()).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/submit`, { acknowledgements: [{ rule: 'personnel-overlap-other', subject: ids.max, reason: 'Übung' }] }).expect(200);
    await post(`/incidents/reports/${musterstadt.id}/release`, {}).expect(200);

    // One report is still a draft: the incident cannot be released, the answer names the missing report.
    const refused = await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(409);
    expect(refused.body).toMatchObject({ code: 'incidents.reportsNotReleased', reports: [expect.objectContaining({ reportId: ahornfeld.id, status: 'draft' })] });
    await del(`/incidents/reports/${ahornfeld.id}`).expect(204);
    // Without the permission (a group leader writes reports only) nothing happens.
    await post(`/incidents/incidents/${incident.id}/billing-release`, {}, writer).expect(403);

    const events: { incidentId: string; dispatchNumber: string; reason?: string }[] = [];
    test.events.subscribe(INCIDENTS_EVENTS.incidentBillingReleased, (e) => {
      events.push(e as (typeof events)[number]);
    });
    test.events.subscribe(INCIDENTS_EVENTS.incidentBillingUnreleased, (e) => {
      events.push(e as (typeof events)[number]);
    });
    const released = await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    expect(released.body).toMatchObject({ billingReleasedBy: 'Admin' });
    expect(released.body.billingReleasedAt).not.toBeNull();
    expect(events).toEqual([{ incidentId: incident.id, dispatchNumber: '2026-900031' }]);
    // Repeating the release changes nothing: the answer is the current state, no second event.
    const again = await post(`/incidents/incidents/${incident.id}/billing-release`, {}).expect(200);
    expect(again.body.billingReleasedAt).toBe(released.body.billingReleasedAt);
    expect(events).toHaveLength(1);
    expect((await get(`/incidents/reports/${musterstadt.id}`).expect(200)).body).toMatchObject({ status: 'released-compensation', locked: true });

    // No report changes: it cannot be unlocked and none is added. Costs and notes stay open to those who may take the release back (here: the administrator), see the test below.
    const { version } = (await get(`/incidents/incidents/${incident.id}`).expect(200)).body;
    await put(`/incidents/incidents/${incident.id}/costs`, { notes: 'Notiz zu den Kosten', version }).expect(200);
    expect((await post(`/incidents/reports/${musterstadt.id}/unlock`, { reason: 'x' }).expect(409)).body.code).toBe('incidents.incidentBillingReleased');
    expect((await post(`/incidents/incidents/${incident.id}/reports`, { departmentId: ids.ahornfeld }).expect(409)).body.code).toBe('incidents.incidentBillingReleased');
    const audit = (await get('/core/audit')).body as { action: string; details: { dispatchNumber?: string; reason?: string } }[];
    expect(audit.find((e) => e.action === 'incidents.incident-billing-released')?.details.dispatchNumber).toBe('2026-900031');

    // Taking it back needs a reason and the unlock permission; everything is open again, the reports stay released.
    await post(`/incidents/incidents/${incident.id}/billing-unrelease`, {}).expect(400);
    await post(`/incidents/incidents/${incident.id}/billing-unrelease`, { reason: 'Kosten ergänzen' }, writer).expect(403);
    const reopened = await post(`/incidents/incidents/${incident.id}/billing-unrelease`, { reason: 'Kosten ergänzen' }).expect(200);
    expect(reopened.body).toMatchObject({ billingReleasedAt: null, billingReleasedBy: null });
    expect(events.at(-1)).toEqual({ incidentId: incident.id, dispatchNumber: '2026-900031', reason: 'Kosten ergänzen' });
    expect((await post(`/incidents/incidents/${incident.id}/billing-unrelease`, { reason: 'nochmal' }).expect(200)).body.billingReleasedAt).toBeNull();
    expect(events).toHaveLength(2);
    expect((await get(`/incidents/reports/${musterstadt.id}`).expect(200)).body).toMatchObject({ status: 'released-compensation', locked: true });
    await post(`/incidents/reports/${musterstadt.id}/unlock`, { reason: 'Personal korrigieren' }).expect(200);
  });
});

const costs = (version: number) => ({ chargeable: true, chargeableReason: 'Brandmeldeanlage', notes: 'Rechnung an Halter', version });

/** An incident of its own hour with one released report. */
const releasedIncident = async (dispatchNumber: string, hour: string) => {
  const incident = (await post('/incidents/incidents', { dispatchNumber, alarmKeyword: 'B1', alarmedAt: aug(`${hour}:00`), location: { street: 'Mühlweg', city: 'Ahornfeld' }, departmentIds: [ids.musterstadt] }).expect(201)).body;
  await setStatistics(incident.id).then((r) => expect(r.status).toBe(200));
  const reportId = incident.reports[0].id as string;
  await save(reportId, content([{ personId: ids.max, vehicleId: ids.lf }], { times: { alarmedAt: aug(`${hour}:00`), returnedAt: aug(`${hour}:45`) } })).expect(200);
  await post(`/incidents/reports/${reportId}/submit`, {}).expect(200);
  await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
  return { id: incident.id as string, reportId };
};

describe('who releases and unlocks, and concurrent actions', () => {
  it('lets a releaser release, unlock and take back; a holder of the unlock permission only unlocks and takes back', async () => {
    const role = (await post('/core/roles', { name: 'Nur Entsperren', permissions: [], permissionsAllDepartments: ['incidents.reports.read', 'incidents.reports.unlock'] }).expect(201)).body.id;
    await post('/core/users', { username: 'entsperrer', displayName: 'Entsperrer Test', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: null }] }).expect(201);
    const unlocker = await test.login({ username: 'entsperrer', password: 'auch-sehr-geheim' });
    const releaser = await test.login({ username: 'freigeber', password: 'auch-sehr-geheim' });
    const { id, reportId } = await releasedIncident('2026-970001', '04');

    // Release: only with the release permission.
    expect((await post(`/incidents/incidents/${id}/billing-release`, {}, unlocker).expect(403)).body.code).toBe('auth.forbidden');
    await post(`/incidents/incidents/${id}/billing-release`, {}, releaser).expect(200);
    // The holder of the unlock permission takes the release back, then unlocks the report.
    expect((await post(`/incidents/reports/${reportId}/unlock`, { reason: 'x' }, unlocker).expect(409)).body.code).toBe('incidents.incidentBillingReleased');
    expect((await post(`/incidents/incidents/${id}/billing-unrelease`, { reason: 'Korrektur' }, unlocker).expect(200)).body.billingReleasedAt).toBeNull();
    await post(`/incidents/reports/${reportId}/unlock`, { reason: 'Korrektur' }, unlocker).expect(200);
    // A pure releaser (no unlock permission) unlocks a released report as well, and writers cannot.
    await post(`/incidents/reports/${reportId}/release`, {}, releaser).expect(200);
    await post(`/incidents/reports/${reportId}/unlock`, { reason: 'Nochmal' }, writer).expect(403);
    expect((await post(`/incidents/reports/${reportId}/unlock`, { reason: 'Nochmal' }, releaser).expect(200)).body).toMatchObject({ status: 'review', locked: false });
  });

  it('fixes costs, notes and the retention mark after the release for everyone who may not take the release back', async () => {
    const role = (await post('/core/roles', { name: 'Nur Kosten', permissions: [], permissionsAllDepartments: ['incidents.reports.read', 'incidents.costs'] }).expect(201)).body.id;
    await post('/core/users', { username: 'kostenschreiber', displayName: 'Kostenschreiber Test', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: null }] }).expect(201);
    const commander = await test.login({ username: 'kostenschreiber', password: 'auch-sehr-geheim' });
    const { id } = await releasedIncident('2026-970010', '08');

    // Before the release of the incident the holder of the costs permission enters costs and the retention mark.
    let incident = (await get(`/incidents/incidents/${id}`, commander).expect(200)).body;
    expect(incident).toMatchObject({ costsEditable: true, retentionSpecialEditable: true });
    incident = (await put(`/incidents/incidents/${id}/costs`, costs(incident.version), commander).expect(200)).body;
    incident = (await put(`/incidents/incidents/${id}/retention`, { retentionSpecial: true, version: incident.version }, commander).expect(200)).body;

    await post(`/incidents/incidents/${id}/billing-release`, {}).expect(200);
    incident = (await get(`/incidents/incidents/${id}`, commander).expect(200)).body;
    expect(incident).toMatchObject({ costsEditable: false, retentionSpecialEditable: false, chargeable: true, notes: 'Rechnung an Halter', retentionSpecial: true });
    expect((await put(`/incidents/incidents/${id}/costs`, { ...costs(incident.version), notes: 'Geändert' }, commander).expect(403)).body.code).toBe('incidents.billingReleasedReadOnly');
    expect((await put(`/incidents/incidents/${id}/retention`, { retentionSpecial: false, version: incident.version }, commander).expect(403)).body.code).toBe('incidents.billingReleasedReadOnly');
    expect((await get(`/incidents/incidents/${id}`, commander).expect(200)).body).toMatchObject({ notes: 'Rechnung an Halter', retentionSpecial: true });

    // Whoever may take the release back still changes them (the administrator), and everyone again after it is taken back.
    const adminView = (await get(`/incidents/incidents/${id}`).expect(200)).body;
    expect(adminView).toMatchObject({ costsEditable: true, retentionSpecialEditable: true });
    await put(`/incidents/incidents/${id}/costs`, { ...costs(adminView.version), notes: 'Vom Kommandanten' }).expect(200);
    await post(`/incidents/incidents/${id}/billing-unrelease`, { reason: 'Korrektur' }).expect(200);
    incident = (await get(`/incidents/incidents/${id}`, commander).expect(200)).body;
    expect(incident).toMatchObject({ costsEditable: true, notes: 'Vom Kommandanten' });
    await put(`/incidents/incidents/${id}/costs`, { ...costs(incident.version), notes: 'Wieder offen' }, commander).expect(200);
  });

  it('keeps unlocking and releasing apart when they happen at the same time', async () => {
    const { id, reportId } = await releasedIncident('2026-970002', '05');
    const [unlock, release] = await Promise.all([
      post(`/incidents/reports/${reportId}/unlock`, { reason: 'Gleichzeitig' }),
      post(`/incidents/incidents/${id}/billing-release`, {}),
    ]);
    // Exactly one of them wins; the other one is refused for the state the first one left.
    expect([unlock.status, release.status].toSorted()).toEqual([200, 409]);
    const incident = (await get(`/incidents/incidents/${id}`).expect(200)).body;
    const report = (await get(`/incidents/reports/${reportId}`).expect(200)).body;
    if (release.status === 200) {
      expect(unlock.body.code).toBe('incidents.incidentBillingReleased');
      expect(incident.billingReleasedAt).not.toBeNull();
      expect(report.status).toBe('released-compensation');
    } else {
      expect(release.body.code).toBe('incidents.reportsNotReleased');
      expect(incident.billingReleasedAt).toBeNull();
      expect(report.status).toBe('review');
    }
  });

  it('adds no report to a released incident', async () => {
    const { id } = await releasedIncident('2026-970003', '06');
    await post(`/incidents/incidents/${id}/billing-release`, {}).expect(200);
    expect((await post(`/incidents/incidents/${id}/reports`, { departmentId: ids.ahornfeld }).expect(409)).body.code).toBe('incidents.incidentBillingReleased');
  });
});
