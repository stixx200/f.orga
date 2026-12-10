import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { CompensationSettings, DEFAULT_FUNCTION_ALLOWANCES, SAMPLE_STATUTE } from '@forga/compensation-contracts';
import { DUTY_KIND_TEMPLATE } from '@forga/duty-officer-contracts';
import { MASTERDATA_EVENTS } from '@forga/masterdata-contracts';
import { INCIDENTS_EVENTS, type ReportReleasedEvent } from '@forga/incidents-contracts';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

let test: TestApp;
let admin: string;
let reader: string;
let commander: string;
const ids: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const openItems = async (label: string) => ((await get('/compensation/items?open=true').expect(200)).body as { label: string }[]).filter((i) => i.label === label);
const amounts = (items: { amount: number | null }[]) => items.map((i) => i.amount);

const released = (personnel: { personId: string; amount: number; hours?: number; lossOfEarnings?: boolean; duringWorkingHours?: boolean; from?: string; to?: string }[]): ReportReleasedEvent => ({
  reportId: '01a16846-0000-7000-8000-00000000c001', incidentId: '01a16846-0000-7000-8000-00000000c002', departmentId: ids.musterstadt, unit: null, level: 'compensation',
  alarmedAt: '2026-03-10T13:00:00Z', dispatchNumber: '2026-555', reportNumber: '2026-001', alarmKeyword: 'B2', compensationKind: 'incident',
  personnel: personnel.map((p) => ({
    personId: p.personId, vehicleId: null, breathingApparatus: false, breathingMinutes: null, chemicalSuit: false, breathingDevice: null, from: p.from ?? '2026-03-10T13:00:00Z', to: p.to ?? '2026-03-10T15:30:00Z',
    hours: p.hours ?? 3, rate: 15, amount: p.amount, duringWorkingHours: p.duringWorkingHours ?? false, lossOfEarnings: p.lossOfEarnings ?? false,
  })),
  vehicleIds: [],
});

/** Gives the person an account and assigns the loss of earnings to the employer (with its own account). */
async function assignToEmployer(personId: string, employer: string): Promise<void> {
  const person = (await get(`/masterdata/persons/${personId}`).expect(200)).body;
  const { id: _id, version, sensitiveHidden: _h, anonymizedAt: _a, memberships: _m, qualifications: _q, ranks: _r, honors: _o, offices: _f, restPeriods: _p, status: _s, ...fields } = person;
  await put(`/masterdata/persons/${personId}`, { ...fields, version, bank: { iban: 'DE02120300000000202051', accountHolder: '' }, employer: { ...person.employer, name: employer, iban: 'DE02500105170137075030', lossOfEarningsAssignedFrom: '2026-01-01' } }).expect(200);
}

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/training/types/templates/bw', {}).expect(201);
  // The duty roster pays the duty officer per day; the EvD reports are covered in duty-officer.integration.ts.
  await put('/core/settings/duty-officer.general', { reportRequired: false, dutyKinds: DUTY_KIND_TEMPLATE }).expect(200);
  ids.musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.ahornfeld = (await post('/masterdata/departments', { name: 'Abteilung Ahornfeld', shortName: 'Ahornfeld', type: 'operational' }).expect(201)).body.id;
  const person = async (firstName: string, departmentId: string, iban: string) =>
    (await post('/masterdata/persons', { firstName, lastName: 'Test', status: 'active', bank: { iban, accountHolder: '' }, employer: { name: `Firma ${firstName}` }, memberships: [{ departmentId, from: '2020-01-01', primary: true }] }).expect(201)).body.id as string;
  ids.jonas = await person('Jonas', ids.musterstadt, 'DE02120300000000202051');
  ids.max = await person('Max', ids.musterstadt, '');
  ids.lena = await person('Lena', ids.ahornfeld, 'DE02500105170137075030');

  const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
  const role = roles.find((r) => r.templateKey === 'department-commander')!.id;
  await post('/core/users', { username: 'abtkdt', displayName: 'Abt.-Kdt. Ahornfeld', password: 'auch-sehr-geheim', personId: ids.lena, roles: [{ roleId: role, departmentId: ids.ahornfeld }] }).expect(201);
  reader = await test.login({ username: 'abtkdt', password: 'auch-sehr-geheim' });
  await post('/core/users', { username: 'kdt', displayName: 'Kommandant', password: 'auch-sehr-geheim', roles: [{ roleId: roles.find((r) => r.templateKey === 'commander')!.id, departmentId: null }] }).expect(201);
  commander = await test.login({ username: 'kdt', password: 'auch-sehr-geheim' });

  // No statute values out of the box; the sample statute is taken over explicitly.
  const empty = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
  expect(empty).toMatchObject({ trainingRates: [], incidentRates: [], householdRates: [], courseAllowances: [], functionAllowances: [] });
  await put('/core/settings/compensation.general', { ...empty, ...SAMPLE_STATUTE }).expect(200);
});

afterAll(() => test?.close());

describe('compensation', () => {
  it('collects items from released reports and closed training sessions', async () => {
    await test.events.publish(INCIDENTS_EVENTS.reportReleased, released([
      { personId: ids.jonas, amount: 45 },
      { personId: ids.max, amount: 45, lossOfEarnings: true },
      { personId: ids.lena, amount: 0, duringWorkingHours: true },
    ]));
    // Released again at the second level: nothing doubles.
    await test.events.publish(INCIDENTS_EVENTS.reportReleased, { ...released([
      { personId: ids.jonas, amount: 45 },
      { personId: ids.max, amount: 45, lossOfEarnings: true },
      { personId: ids.lena, amount: 0, duringWorkingHours: true },
    ]), level: 'compensation' });

    const session = (await post('/training/sessions', { type: 'exercise', title: 'Übungsabend', startsAt: '2026-03-12T18:00:00Z', endsAt: '2026-03-12T20:10:00Z', departmentIds: [ids.musterstadt] }).expect(201)).body.id;
    await put(`/training/sessions/${session}/attendance`, [{ personId: ids.jonas, status: 'present' }]).expect(200);
    await post(`/training/sessions/${session}/close`, {}).expect(200);

    // Taking over existing sessions and reports again does not duplicate items.
    expect((await post('/training/sessions/republish', { from: '2026-01-01', to: '2026-12-31' }).expect(200)).body).toEqual({ sessions: 1 });
    await post('/incidents/reports/republish', { from: '2026-01-01', to: '2026-12-31' }).expect(200);

    const items = (await get('/compensation/items?open=true').expect(200)).body as { personId: string; source: string; kind: string; amount: number | null; hours: number; workingHours: boolean; label: string }[];
    expect(items).toHaveLength(5);
    expect(items.find((i) => i.source === 'training')).toMatchObject({ personId: ids.jonas, hours: 3, amount: 45, label: 'Übungsabend' });
    expect(items.find((i) => i.kind === 'loss-of-earnings')).toMatchObject({ personId: ids.max, amount: null });
    expect(items.find((i) => i.personId === ids.lena)).toMatchObject({ workingHours: true, amount: 0, label: '2026-555 · B2' });

    // The department commander of Ahornfeld sees only Lena.
    const own = (await get('/compensation/items?open=true', reader).expect(200)).body as { personId: string }[];
    expect(own.map((i) => i.personId)).toEqual([ids.lena]);
    await get(`/compensation/persons/${ids.jonas}/items`, reader).expect(403);
  });

  it('checks a run, needs the loss of earnings and closes it', async () => {
    // A report of the period that is still a draft is missing from the run: a warning, not blocking.
    await post('/incidents/keywords/templates/bw', {}).expect(201);
    await post('/incidents/incidents', { dispatchNumber: '2026-321', alarmKeyword: 'B2', alarmedAt: '2026-03-20T10:00:00Z', departmentIds: [ids.musterstadt] }).expect(201);
    const run = (await post('/compensation/runs', { from: '2026-03-01', to: '2026-03-31' }).expect(201)).body;
    ids.run = run.id;
    expect(run).toMatchObject({ number: '2026-01', status: 'draft', itemCount: 5, total: 135 });
    await post('/compensation/runs', { from: '2026-04-01', to: '2026-04-30' }).expect(409);
    const codes = (run.problems as { code: string; blocking: boolean }[]).map((p) => p.code).toSorted();
    expect(codes).toEqual(['amount-missing', 'no-iban', 'report-not-released']);
    expect(run.problems.find((p: { code: string }) => p.code === 'report-not-released')).toMatchObject({ blocking: false, name: '2026-03-20 B2 2026-321' });

    await post(`/compensation/runs/${run.id}/close`, {}).expect(409);
    const loss = run.items.find((i: { kind: string }) => i.kind === 'loss-of-earnings');
    await put(`/compensation/items/${loss.id}/amount`, { amount: 80, reason: 'Bescheinigung Arbeitgeber' }).expect(200);

    // Max has no IBAN: closing needs an explicit confirmation; the transfer files are only for closed runs.
    await get(`/compensation/runs/${run.id}/transfer.csv`).expect(409);
    expect((await post(`/compensation/runs/${run.id}/close`, {}).expect(409)).body).toMatchObject({ code: 'compensation.ibanMissing', names: ['Max Test'] });
    const closed = (await post(`/compensation/runs/${run.id}/close`, { acceptMissingIban: true }).expect(200)).body;
    expect(closed).toMatchObject({ status: 'closed', total: 215, withoutIban: ['Max Test'], manualPayouts: [{ key: ids.max, name: 'Max Test', personIds: [ids.max], amount: 125, paidAt: null }] });
    // After closing, Max shows as paid another way, not as missing bank account; the treasury gets a task.
    const maxProblems = (closed.problems as { code: string; personId: string }[]).filter((p) => p.personId === ids.max).map((p) => p.code);
    expect(maxProblems).toContain('other-payment');
    expect(maxProblems).not.toContain('no-iban');
    const payoutTasks = async () => ((await get(`/core/tasks?asOf=2099-01-01`).expect(200)).body as { kind: string; subject: { id: string } }[]).filter((t) => t.kind === 'compensation-manual-payout' && t.subject.id === run.id);
    expect(await payoutTasks()).toHaveLength(1);
    // Max sees his items as settled ("abgerechnet"), not paid out.
    const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
    await post('/core/users', { username: 'max', displayName: 'Max Test', password: 'auch-sehr-geheim', personId: ids.max, roles: [{ roleId: roles.find((r) => r.templateKey === 'member')!.id, departmentId: ids.musterstadt }] }).expect(201);
    const maxUser = await test.login({ username: 'max', password: 'auch-sehr-geheim' });
    const maxState = async () => ((await get('/compensation/me?year=2026', maxUser).expect(200)).body as { items: { runId: string | null; state: string }[] }).items.filter((i) => i.runId === run.id).map((i) => i.state);
    expect(await maxState()).toEqual(['settled', 'settled']);
    expect(closed.persons.find((p: { personId: string }) => p.personId === ids.jonas)).toMatchObject({ incidents: 1, sessions: 1, amount: 90 });
    await put(`/compensation/items/${loss.id}/amount`, { amount: 90 }).expect(409);
    await post(`/compensation/runs/${run.id}/paid`, {}).expect(409);
    // Statements as PDF, one page per person; per primary department.
    const all = await get(`/compensation/runs/${run.id}/statements.pdf`).buffer(true).expect(200);
    expect(all.body.subarray(0, 4).toString()).toBe('%PDF');
    await get(`/compensation/runs/${run.id}/statements.pdf?departmentId=${ids.ahornfeld}`).buffer(true).expect(200);
    // SEPA file: needs the payer account, then one transfer per person with a valid IBAN (Max has none).
    expect((await get(`/compensation/runs/${run.id}/transfer.xml`).expect(400)).body.code).toBe('compensation.payerMissing');
    const config = (await get('/core/settings/compensation.general').expect(200)).body ?? {};
    await put('/core/settings/compensation.general', { ...config, payer: { name: 'Stadt Musterstadt', iban: 'DE02500105170137075030', bic: '' } }).expect(200);
    // Max was confirmed without IBAN: he is left out of the files.
    expect((await get(`/compensation/runs/${run.id}/transfer.xml`).expect(200)).text).not.toContain('Max');
    expect((await get(`/compensation/runs/${run.id}/transfer.csv`).expect(200)).text).not.toContain('Max');
    // Max gets an account and assigns his loss of earnings to the employer: confirmed without IBAN at closing, he is
    // paid another way and stays out of the files (no double payout).
    await assignToEmployer(ids.max, 'Firma Max');
    const xml = (await get(`/compensation/runs/${run.id}/transfer.xml?executionDate=2026-04-15`).expect(200)).text;
    expect(xml).not.toContain('Max');
    await post(`/compensation/runs/${run.id}/hand-over`, {}).expect(200);
    await post(`/compensation/runs/${run.id}/paid`, {}).expect(200);
    // The run is paid, but Max's payout another way is still open.
    expect(await maxState()).toEqual(['settled', 'settled']);
    await post(`/compensation/runs/${run.id}/payouts/unknown/paid`, {}).expect(404);
    const marked = (await post(`/compensation/runs/${run.id}/payouts/${ids.max}/paid`, {}).expect(200)).body;
    expect(marked.manualPayouts[0]).toMatchObject({ paidBy: 'Admin', paidAt: expect.any(String) });
    expect(await maxState()).toEqual(['paid-out', 'paid-out']);
    expect(await payoutTasks()).toEqual([]);
  });

  it('exports the run for the treasury', async () => {
    const xlsx = await get(`/compensation/runs/${ids.run}/export.xlsx`).buffer(true).expect(200);
    expect(xlsx.headers['content-type']).toContain('spreadsheetml');
    const csv = (await get(`/compensation/runs/${ids.run}/transfer.csv`).expect(200)).text;
    expect(csv).toContain('Name;IBAN;Betrag;Verwendungszweck');
    expect(csv).toContain('Jonas Test;DE02120300000000202051;90,00;Entschädigung Feuerwehr 01.03.2026–31.03.2026');
  });

  it('corrects amounts already paid out with the difference in the next run', async () => {
    // The report is unlocked, Jonas gets more hours, Max is removed.
    await test.events.publish(INCIDENTS_EVENTS.reportReleased, released([
      { personId: ids.jonas, amount: 60, hours: 4 },
      { personId: ids.lena, amount: 0, duringWorkingHours: true },
    ]));
    const open = (await get('/compensation/items?open=true').expect(200)).body as { personId: string; kind: string; amount: number; correction: boolean }[];
    expect(open.every((i) => i.correction)).toBe(true);
    expect(open.filter((i) => i.personId === ids.jonas).map((i) => i.amount)).toEqual([15]);
    expect(amounts(open.filter((i) => i.personId === ids.max)).toSorted((a, b) => (a ?? 0) - (b ?? 0))).toEqual([-80, -45]);

    // The next run cannot pay out a negative total: Max's corrections stay open for later runs.
    const run = (await post('/compensation/runs', { from: '2026-04-01', to: '2026-04-30' }).expect(201)).body;
    expect(run.problems.some((p: { code: string; personId: string }) => p.code === 'negative-total' && p.personId === ids.max)).toBe(true);
    const closed = (await post(`/compensation/runs/${run.id}/close`, {}).expect(200)).body;
    expect(closed.persons.map((p: { personId: string }) => p.personId)).not.toContain(ids.max);
    const stillOpen = (await get('/compensation/items?open=true').expect(200)).body as { personId: string; runId: string | null }[];
    expect(stillOpen.filter((i) => i.personId === ids.max)).toHaveLength(2);
    expect(stillOpen.filter((i) => i.personId === ids.max).every((i) => i.runId === null)).toBe(true);
  });

  it('records manual items and function allowances', async () => {
    await post('/compensation/items', { personId: ids.lena, kind: 'expenses', date: '2026-04-02', label: 'Fahrtkosten Lehrgang', amount: 23.4, reason: 'Beleg liegt vor' }).expect(201);
    await post('/compensation/items', { personId: ids.lena, kind: 'expenses', date: '2026-04-02', label: 'Ohne Grund', amount: 5 }).expect(400);

    // Linked to the office, the commander comes from the person files; holders are not kept here for it.
    await post('/masterdata/catalog/templates/bw', {}).expect(201);
    const settings = (await get('/core/settings/compensation.general').expect(200)).body ?? {};
    const allowances = (settings.functionAllowances ?? DEFAULT_FUNCTION_ALLOWANCES).map((f: { key: string }) => (f.key === 'commander' ? { ...f, office: 'commander' } : f));
    await put('/core/settings/compensation.general', { ...settings, functionAllowances: allowances }).expect(200);
    await post(`/masterdata/persons/${ids.jonas}/offices`, { office: 'commander', from: '2020-01-01' }).expect(201);
    await post(`/masterdata/persons/${ids.lena}/offices`, { office: 'commander', from: '2026-07-01' }).expect(201);
    expect((await post('/compensation/functions', { personId: ids.max, functionKey: 'commander', from: '2026-01-01' }).expect(400)).body.code).toBe('compensation.functionFromOffices');
    // Functions without an office keep their holders here.
    await post('/compensation/functions', { personId: ids.max, functionKey: 'command-group-leader', from: '2026-01-01' }).expect(201);
    await post('/compensation/functions', { personId: ids.max, functionKey: 'gibt-es-nicht', from: '2026-01-01' }).expect(400);
    const holders = (await get('/compensation/functions').expect(200)).body as { personId: string; functionKey: string; source: string }[];
    expect(holders.filter((h) => h.functionKey === 'commander').map((h) => h.source)).toEqual(['masterdata', 'masterdata']);
    const generated = (await post('/compensation/functions/generate', { year: 2026 }).expect(200)).body;
    expect(generated).toMatchObject({ items: 3, exceeded: [{ functionKey: 'commander', holders: 2, maxHolders: 1 }] });
    const lena = (await get(`/compensation/persons/${ids.lena}/items?year=2026`).expect(200)).body as { kind: string; amount: number }[];
    expect(lena.find((i) => i.kind === 'flat-rate')).toMatchObject({ amount: 750 });
    // Generating again changes nothing.
    await post('/compensation/functions/generate', { year: 2026 }).expect(200);
    expect((await get(`/compensation/persons/${ids.lena}/items?year=2026`).expect(200)).body).toHaveLength(lena.length);
  });

  it('takes over the special services of the duty roster per full day', async () => {
    const duty = (await post('/duty-officer/roster', { personId: ids.jonas, kind: 'duty-officer', from: '2026-11-02T07:00:00+01:00', to: '2026-11-04T07:00:00+01:00' }).expect(201)).body;
    const item = () => get(`/compensation/persons/${ids.jonas}/items?year=2026`).expect(200).then((r) => (r.body as { label: string; amount: number }[]).find((i) => i.label.startsWith('Einsatzleiter vom Dienst')));
    expect(await item()).toMatchObject({ label: 'Einsatzleiter vom Dienst (EvD) (2 Tage)', amount: 20 });
    await put(`/duty-officer/roster/${duty.id}`, { personId: ids.jonas, kind: 'duty-officer', from: '2026-11-02T07:00:00+01:00', to: '2026-11-05T07:00:00+01:00' }).expect(200);
    expect(await item()).toMatchObject({ label: 'Einsatzleiter vom Dienst (EvD) (3 Tage)', amount: 30 });
    await test.http.delete(`/api/duty-officer/roster/${duty.id}`).set('Cookie', admin).set(UI).expect(204);
    expect(await item()).toBeUndefined();
  });

  it('pays special services with the special-service rate of the statute', async () => {
    expect(SAMPLE_STATUTE.trainingRates).toContainEqual({ kind: 'special-service', validFrom: '2026-01-01', amount: 12 });
    const youth = (await post('/masterdata/departments', { name: 'Jugendfeuerwehr Ahornfeld', shortName: 'JF Ahornfeld', type: 'youth' }).expect(201)).body.id as string;
    const kim = (await post('/masterdata/persons', { firstName: 'Kim', lastName: 'Test', status: 'youth', birthDate: '2012-01-01', memberships: [{ departmentId: youth, from: '2024-01-01', primary: true }] }).expect(201)).body.id as string;
    const session = (await post('/training/sessions', { type: 'equipment-support', title: 'Schlauchpflege', startsAt: '2026-04-11T07:00:00Z', endsAt: '2026-04-11T09:10:00Z', departmentIds: [ids.ahornfeld, youth] }).expect(201)).body.id;
    await put(`/training/sessions/${session}/attendance`, [{ personId: ids.lena, status: 'present' }, { personId: kim, status: 'present' }]).expect(200);
    await post(`/training/sessions/${session}/close`, {}).expect(200);
    // Started hours like training (2 h 10 min → 3 h) × 12 €; youth members only when the statute pays their status.
    const items = await openItems('Sonderdienst · Schlauchpflege');
    expect(items).toEqual([expect.objectContaining({ personId: ids.lena, source: 'training', kind: 'compensation', hours: 3, rate: 12, amount: 36, departmentId: ids.ahornfeld })]);
    await post(`/training/sessions/${session}/reopen`, {}).expect(200);
    expect(await openItems('Sonderdienst · Schlauchpflege')).toHaveLength(0);
  });

  it('leaves the amount open when no rate is configured for the date', async () => {
    const session = (await post('/training/sessions', { type: 'exercise', title: 'Ohne Satz', startsAt: '2019-05-05T18:00:00Z', endsAt: '2019-05-05T20:00:00Z', departmentIds: [ids.ahornfeld] }).expect(201)).body.id;
    await put(`/training/sessions/${session}/attendance`, [{ personId: ids.lena, status: 'present' }]).expect(200);
    await post(`/training/sessions/${session}/close`, {}).expect(200);
    const item = ((await get('/compensation/items?open=true').expect(200)).body as { id: string; label: string; amount: number | null; rate: number | null }[]).find((i) => i.label === 'Ohne Satz')!;
    expect(item).toMatchObject({ rate: null, amount: null });
    await put(`/compensation/items/${item.id}/amount`, { amount: 30, reason: 'Satz 2019' }).expect(200);
  });

  it('withdraws the items of a reopened training session', async () => {
    const session = (await post('/training/sessions', { type: 'exercise', title: 'Wieder geöffnet', startsAt: '2026-05-05T18:00:00Z', endsAt: '2026-05-05T20:00:00Z', departmentIds: [ids.ahornfeld] }).expect(201)).body.id;
    await put(`/training/sessions/${session}/attendance`, [{ personId: ids.lena, status: 'present' }]).expect(200);
    await post(`/training/sessions/${session}/close`, {}).expect(200);
    expect(await openItems('Wieder geöffnet')).toHaveLength(1);
    await post(`/training/sessions/${session}/reopen`, {}).expect(200);
    expect(await openItems('Wieder geöffnet')).toHaveLength(0);
    await test.http.delete(`/api/training/sessions/${session}`).set('Cookie', admin).set(UI).expect(204);
    expect(await openItems('Wieder geöffnet')).toHaveLength(0);
  });

  it('shows annual totals with the tax hint, lists and deadlines', async () => {
    const totals = (await get('/compensation/year-totals?year=2026').expect(200)).body as { personId: string; total: number; aboveYear: boolean; monthsAbove: number[] }[];
    const jonas = totals.find((t) => t.personId === ids.jonas)!;
    expect(jonas).toMatchObject({ total: 1605, aboveYear: false, monthsAbove: [12] });
    const statement = (await get(`/core/lists/compensation.statement?runId=${ids.run}`).expect(200)).body;
    expect(statement.rows.some((r: { label: string }) => r.label.includes('(AZ)'))).toBe(true);
    await get('/core/lists/compensation.year-totals?year=2026').expect(200);
  });

  it('applies the statute: maximum amounts, refreshment allowance and multi-day hints', async () => {
    const paul = (await post('/masterdata/persons', { firstName: 'Paul', lastName: 'Test', status: 'active', bank: { iban: 'DE02120300000000202051', accountHolder: '' }, memberships: [{ departmentId: ids.ahornfeld, from: '2020-01-01', primary: true }] }).expect(201)).body.id as string;
    const before = (await get('/core/settings/compensation.general').expect(200)).body ?? {};
    const configure = (changes: object) => put('/core/settings/compensation.general', { ...before, ...changes }).expect(200);
    const report = (n: number, from: string, to: string, amount: number): ReportReleasedEvent => ({
      ...released([{ personId: paul, amount, from, to }]),
      reportId: `01a16846-0000-7000-8000-00000000d00${n}`,
      dispatchNumber: `2026-90${n}`,
    });
    const publish = (e: ReportReleasedEvent) => test.events.publish(INCIDENTS_EVENTS.reportReleased, e);
    const items = async () => ((await get(`/compensation/persons/${paul}/items?year=2026`).expect(200)).body as { label: string; kind: string; amount: number }[]).toSorted((a, b) => a.label.localeCompare(b.label));

    await configure({ maxPerService: 60, maxPerDay: 100, refreshment: { afterHours: 4, amount: 10 } });
    await publish(report(1, '2026-11-02T08:00:00Z', '2026-11-02T13:30:00Z', 90));
    await publish(report(2, '2026-11-02T15:00:00Z', '2026-11-02T19:00:00Z', 60));
    await publish(report(3, '2026-11-20T08:00:00Z', '2026-11-22T20:00:00Z', 900));
    expect((await items()).map((i) => [i.label, i.kind, i.amount])).toEqual([
      ['2026-901 · B2', 'compensation', 60],
      ['2026-901 · B2 · Erfrischungszuschuss', 'flat-rate', 10],
      ['2026-902 · B2', 'compensation', 60],
      ['2026-903 · B2', 'compensation', 60],
      ['2026-903 · B2 · Erfrischungszuschuss', 'flat-rate', 10],
    ]);

    // Without an amount in the statute the run shows a hint instead of the item.
    await configure({ maxPerService: 60, maxPerDay: 100 });
    await publish(report(1, '2026-11-02T08:00:00Z', '2026-11-02T13:30:00Z', 90));
    expect((await items()).filter((i) => i.label.endsWith('Erfrischungszuschuss'))).toHaveLength(1);
    const run = (await post('/compensation/runs', { from: '2026-11-01', to: '2026-11-30' }).expect(201)).body;
    const problems = (run.problems as { code: string; personId: string; detail: string; blocking: boolean }[]).filter((p) => p.personId === paul);
    expect(problems.map((p) => p.code).toSorted()).toEqual(['above-day-maximum', 'multi-day', 'refreshment']);
    expect(problems.every((p) => !p.blocking)).toBe(true);
    expect(problems.find((p) => p.code === 'multi-day')!.detail.replace(/\s/g, ' ')).toBe('2026-903 · B2 (3 Tage); Haushaltsführende 15,00 € je Stunde');
    expect(problems.find((p) => p.code === 'above-day-maximum')!.detail.replace(/\s/g, ' ')).toBe('02.11.2026: 120,00 € > 100,00 €');
    await test.http.delete(`/api/compensation/runs/${run.id}`).set('Cookie', admin).set(UI).expect(204);
    await configure({});
    for (const n of [1, 2, 3]) await publish({ ...report(n, '2026-11-02T08:00:00Z', '2026-11-02T09:00:00Z', 0), personnel: [] });
  });

  it('pays the course allowance of the statute for a passed course', async () => {
    await post('/masterdata/catalog/templates/bw', {}).expect(201);
    await post('/masterdata/courses/templates/bw', {}).expect(201);
    await post(`/masterdata/persons/${ids.lena}/course-attendances`, { course: 'squad-leader', startsOn: '2026-09-01', endsOn: '2026-09-20', result: 'passed' }).expect(201);
    await post(`/masterdata/persons/${ids.lena}/course-attendances`, { course: 'truppmann-2', startsOn: '2026-09-01', result: 'passed' }).expect(201);
    const items = (await get(`/compensation/persons/${ids.lena}/items?year=2026`).expect(200)).body as { label: string; source: string; date: string; amount: number }[];
    expect(items.filter((i) => i.source === 'course')).toEqual([expect.objectContaining({ label: 'Lehrgangspauschale Truppführer', date: '2026-09-20', amount: 70 })]);
  });

  it('withdraws the course allowance when the attendance is deleted', async () => {
    const courseItems = async () => ((await get(`/compensation/persons/${ids.lena}/items?year=2026`).expect(200)).body as { source: string; amount: number; correction: boolean }[]).filter((i) => i.source === 'course');
    const attendances = (await get(`/masterdata/persons/${ids.lena}/course-attendances`).expect(200)).body as { id: string; course: string }[];
    const squadLeader = attendances.find((a) => a.course === 'squad-leader')!;
    await test.http.delete(`/api/masterdata/persons/${ids.lena}/course-attendances/${squadLeader.id}`).set('Cookie', admin).set(UI).expect(204);
    // Not paid out yet: the item disappears.
    expect(await courseItems()).toEqual([]);

    // Already paid out: a correction item reverses the amount in the next run.
    const bus = test.events;
    await bus.publish(MASTERDATA_EVENTS.coursePassed, { personId: ids.lena, course: 'squad-leader', courseName: 'Truppführer', passedOn: '2026-09-20', attendanceId: squadLeader.id });
    const [item] = (await courseItems()) as unknown as { id: string }[];
    const runId = '01a16846-0000-7000-8000-0000000c0099';
    await test.sql(`insert into compensation.run (id, number, "from", "to", status, created_at, version) values ('${runId}', '2026-99', '2026-09-01', '2026-09-30', 'paid', now(), 1)`);
    await test.sql(`update compensation.item set run_id = '${runId}' where id = '${item.id}'`);
    await bus.publish(MASTERDATA_EVENTS.courseRevoked, { personId: ids.lena, course: 'squad-leader', attendanceId: squadLeader.id });
    expect((await courseItems()).map((i) => [i.amount, i.correction])).toEqual(expect.arrayContaining([[70, false], [-70, true]]));
  });

  it('defers open amounts to the next run, enters several amounts at once, and lets the commander approve the run', async () => {
    await test.events.publish(INCIDENTS_EVENTS.reportReleased, {
      ...released([{ personId: ids.jonas, amount: 30, lossOfEarnings: true, from: '2026-12-05T08:00:00Z', to: '2026-12-05T10:00:00Z' }, { personId: ids.lena, amount: 30, lossOfEarnings: true, from: '2026-12-05T08:00:00Z', to: '2026-12-05T10:00:00Z' }]),
      reportId: '01a16846-0000-7000-8000-00000000f001', dispatchNumber: '2026-999',
    });
    // The commander reads runs, but does not prepare them.
    await post('/compensation/runs', { from: '2026-12-01', to: '2026-12-31' }, commander).expect(403);
    const run = (await post('/compensation/runs', { from: '2026-12-01', to: '2026-12-31' }).expect(201)).body;
    expect((await get('/compensation/runs', commander).expect(200)).body.map((r: { id: string }) => r.id)).toContain(run.id);
    const missing = (run.items as { id: string; personId: string; amount: number | null }[]).filter((i) => i.amount === null);
    const jonas = missing.find((i) => i.personId === ids.jonas)!;
    const others = missing.filter((i) => i.id !== jonas.id).map((i) => i.id);
    // Several amounts at once; the rest goes to the next run and no longer blocks this one.
    await put('/compensation/items/amounts', [{ id: jonas.id, amount: 55 }]).expect(200);
    const deferred = (await post(`/compensation/runs/${run.id}/defer`, { itemIds: others }).expect(200)).body;
    expect(deferred.problems.filter((p: { blocking: boolean }) => p.blocking)).toEqual([]);
    expect(deferred.deferred.map((i: { id: string }) => i.id).toSorted()).toEqual(others.toSorted());
    // Taking over new items does not bring them back; taking them back does.
    expect((await post(`/compensation/runs/${run.id}/refresh`, {}).expect(200)).body.deferred).toHaveLength(others.length);
    expect((await post(`/compensation/runs/${run.id}/undefer`, { itemIds: others }).expect(200)).body.deferred).toHaveLength(0);
    await post(`/compensation/runs/${run.id}/defer`, { itemIds: others }).expect(200);
    // Jonas assigned his loss of earnings to the employer: it gets its own transfer.
    await assignToEmployer(ids.jonas, 'Firma Jonas');
    await post(`/compensation/runs/${run.id}/close`, { acceptMissingIban: true }).expect(200);

    // Factual approval by the commander before the handover.
    const config = (await get('/core/settings/compensation.general').expect(200)).body;
    await put('/core/settings/compensation.general', { ...config, factualApproval: true }).expect(200);
    expect((await post(`/compensation/runs/${run.id}/hand-over`, {}).expect(409)).body.code).toBe('compensation.approvalMissing');
    // No transfer files before the approval, and who closed the run cannot approve it.
    expect((await get(`/compensation/runs/${run.id}/transfer.csv`).expect(409)).body.code).toBe('compensation.approvalMissing');
    expect((await get(`/compensation/runs/${run.id}/transfer.xml`).expect(409)).body.code).toBe('compensation.approvalMissing');
    expect((await post(`/compensation/runs/${run.id}/approve`, {}).expect(403)).body.code).toBe('compensation.approverIsCloser');
    await post(`/compensation/runs/${run.id}/approve`, {}, reader).expect(403);
    expect((await post(`/compensation/runs/${run.id}/approve`, {}, commander).expect(200)).body).toMatchObject({ approvedBy: 'Kommandant' });
    const xml = (await get(`/compensation/runs/${run.id}/transfer.xml?executionDate=2026-12-20`).expect(200)).text;
    expect(xml).toContain('<Nm>Firma Jonas</Nm>');
    expect(xml).toContain('<InstdAmt Ccy="EUR">55.00</InstdAmt>');
    expect(xml).toContain('Verdienstausfall');
    await post(`/compensation/runs/${run.id}/hand-over`, {}).expect(200);
    await put('/core/settings/compensation.general', { ...config, factualApproval: false }).expect(200);
    // The role template of the administration prepares runs, but does not approve them.
    const administration = ((await get('/core/roles').expect(200)).body as { templateKey: string; permissions: string[] }[]).find((r) => r.templateKey === 'administration')!;
    expect(administration.permissions).toContain('compensation.runs');
    expect(administration.permissions).not.toContain('compensation.approve');

    // The deferred items wait for the next run.
    const open = (await get('/compensation/items?open=true').expect(200)).body as { id: string; runId: string | null }[];
    expect(others.every((id) => open.some((i) => i.id === id && i.runId === null))).toBe(true);
  });

  it('shows the own compensation in "My area"', async () => {
    const mine = (await get('/compensation/me?year=2026', reader).expect(200)).body as { items: { personId: string; state: string; runId: string | null }[]; open: number; settled: number; paid: number };
    expect(mine.items.length).toBeGreaterThan(0);
    expect(mine.items.every((i) => i.personId === ids.lena)).toBe(true);
    // The paid run with Lena's IBAN: paid out; the run only handed over: settled; no run: open.
    expect(mine.items.filter((i) => i.runId === ids.run).every((i) => i.state === 'paid-out')).toBe(true);
    expect(mine.items.some((i) => i.state === 'paid-out')).toBe(true);
    expect(mine.items.some((i) => i.state === 'settled')).toBe(true);
    expect(mine.items.filter((i) => !i.runId).every((i) => i.state === 'open')).toBe(true);
    // Without a linked person there is nothing to show.
    await get('/compensation/me', commander).expect(404);
  });

  it('keeps open items in their draft run when a report is released again, and withdraws them when it is unlocked', async () => {
    const bus = test.events;
    const event: ReportReleasedEvent = {
      ...released([{ personId: ids.lena, amount: 30, lossOfEarnings: true, from: '2027-02-05T08:00:00Z', to: '2027-02-05T10:00:00Z' }, { personId: ids.jonas, amount: 30, from: '2027-02-05T08:00:00Z', to: '2027-02-05T10:00:00Z' }]),
      reportId: '01a16846-0000-7000-8000-00000000e001', dispatchNumber: '2027-001',
    };
    await bus.publish(INCIDENTS_EVENTS.reportReleased, event);
    const run = (await post('/compensation/runs', { from: '2027-02-01', to: '2027-02-28' }).expect(201)).body;
    const own = (run.items as { id: string; personId: string; kind: string; label: string }[]).filter((i) => i.label.startsWith('2027-001'));
    const loss = own.find((i) => i.kind === 'loss-of-earnings')!;
    const jonas = own.find((i) => i.personId === ids.jonas)!;
    // The loss of earnings has its own label, not the one of the compensation.
    expect(loss.label).toBe('2027-001 · B2 · Verdienstausfall');
    await put(`/compensation/items/${loss.id}/amount`, { amount: 70, reason: 'Bescheinigung' }).expect(200);
    await post(`/compensation/runs/${run.id}/defer`, { itemIds: [jonas.id] }).expect(200);

    // Released again with other amounts: the items stay in the draft (resp. deferred), the entered amount stays.
    await bus.publish(INCIDENTS_EVENTS.reportReleased, { ...event, personnel: event.personnel.map((p) => ({ ...p, amount: 35 })) });
    const detail = (await get(`/compensation/runs/${run.id}`).expect(200)).body;
    const items = (detail.items as { id: string; kind: string; amount: number; reason: string; label: string }[]).filter((i) => i.label.startsWith('2027-001'));
    expect(items.find((i) => i.id === loss.id)).toMatchObject({ amount: 70, reason: expect.stringContaining('Bescheinigung') });
    expect(items.find((i) => i.kind === 'compensation')).toMatchObject({ amount: 35 });
    expect(detail.deferred).toEqual([expect.objectContaining({ id: jonas.id, amount: 35 })]);

    // Unlocked for correction: the open items are withdrawn; an amount already paid out is reversed.
    await test.sql(`update compensation.item set run_id = '${ids.run}', deferred_from = null where id = '${jonas.id}'`);
    await bus.publish(INCIDENTS_EVENTS.reportUnlocked, { reportId: event.reportId, incidentId: event.incidentId, reason: 'Korrektur' });
    const after = ((await get('/compensation/items?open=true').expect(200)).body as { label: string; personId: string; amount: number; correction: boolean }[]).filter((i) => i.label.startsWith('2027-001'));
    expect(after).toEqual([expect.objectContaining({ personId: ids.jonas, amount: -35, correction: true })]);
    await test.http.delete(`/api/compensation/runs/${run.id}`).set('Cookie', admin).set(UI).expect(204);
  });

  it('pays training only for the statuses of the statute, a guest for the primary department', async () => {
    const person = async (firstName: string, status: string, departmentId: string) =>
      (await post('/masterdata/persons', { firstName, lastName: 'Test', status, birthDate: status === 'youth' ? '2012-01-01' : '1990-01-01', memberships: [{ departmentId, from: '2024-01-01', primary: true }] }).expect(201)).body.id as string;
    const youth = (await post('/masterdata/departments', { name: 'Jugendfeuerwehr Musterstadt', shortName: 'JF', type: 'youth' }).expect(201)).body.id as string;
    const tim = await person('Tim', 'youth', youth);
    const gina = await person('Gina', 'active', ids.ahornfeld);
    const session = (await post('/training/sessions', { type: 'exercise', title: 'Übung mit Gästen', startsAt: '2026-03-03T18:00:00Z', endsAt: '2026-03-03T20:00:00Z', departmentIds: [ids.musterstadt, youth] }).expect(201)).body.id;
    await put(`/training/sessions/${session}/attendance`, [{ personId: tim, status: 'present' }, { personId: gina, status: 'present' }, { personId: ids.jonas, status: 'present' }]).expect(200);
    await post(`/training/sessions/${session}/close`, {}).expect(200);
    const items = await openItems('Übung mit Gästen') as unknown as { personId: string; departmentId: string }[];
    expect(items.map((i) => i.personId).toSorted()).toEqual([gina, ids.jonas].toSorted());
    expect(items.find((i) => i.personId === gina)!.departmentId).toBe(ids.ahornfeld);
    expect(items.find((i) => i.personId === ids.jonas)!.departmentId).toBe(ids.musterstadt);
  });

  it('lists the function holders of a year with the amounts the generation pays', async () => {
    type Row = { functionKey: string; personId: string; personName: string; from: string; to: string; months: number; amount: number; generated: boolean; paid: boolean; source: string; holderIds: string[]; generatedAmount: number | null };
    const year = async (y: number, keys = ['secretary', 'department-commander']) => ((await get(`/compensation/functions/year?year=${y}`).expect(200)).body as Row[]).filter((r) => keys.includes(r.functionKey));
    const before = (await get('/core/settings/compensation.general').expect(200)).body;
    const allowances = (before.functionAllowances as { key: string }[]).map((f) => (f.key === 'department-commander' ? { ...f, office: 'deputy-commander', departmentIds: [ids.ahornfeld] } : f));
    await put('/core/settings/compensation.general', { ...before, functionAllowances: allowances, functionSplit: 'by-months' }).expect(200);

    // Module holders: left before the year, left in the year, started in the year.
    const gone = (await post('/compensation/functions', { personId: ids.max, functionKey: 'secretary', from: '2019-01-01', to: '2025-12-31' }).expect(201)).body.id as string;
    const left = (await post('/compensation/functions', { personId: ids.jonas, functionKey: 'secretary', from: '2020-01-01', to: '2026-03-31' }).expect(201)).body.id as string;
    const started = (await post('/compensation/functions', { personId: ids.lena, functionKey: 'secretary', from: '2026-04-01' }).expect(201)).body.id as string;
    // Holders from the person files: only the department of the mapping counts, and only while the office is held.
    await post(`/masterdata/persons/${ids.lena}/offices`, { office: 'deputy-commander', departmentId: ids.ahornfeld, from: '2026-04-01', to: '2026-09-30' }).expect(201);
    await post(`/masterdata/persons/${ids.max}/offices`, { office: 'deputy-commander', departmentId: ids.musterstadt, from: '2026-01-01' }).expect(201);
    await post(`/masterdata/persons/${ids.jonas}/offices`, { office: 'deputy-commander', departmentId: ids.ahornfeld, from: '2020-01-01', to: '2025-12-31' }).expect(201);

    const byMonths = await year(2026);
    // In the order of the settings, then by name.
    expect(byMonths.map((r) => [r.functionKey, r.personName, r.source])).toEqual([
      ['department-commander', 'Test, Lena', 'masterdata'],
      ['secretary', 'Test, Jonas', 'module'],
      ['secretary', 'Test, Lena', 'module'],
    ]);
    expect(byMonths[0]).toMatchObject({ from: '2026-04-01', to: '2026-09-30', months: 6, amount: 150, holderIds: [] });
    expect(byMonths[1]).toMatchObject({ from: '2026-01-01', to: '2026-03-31', months: 3, amount: 37.5, holderIds: [left], generated: false, generatedAmount: null, paid: false });
    expect(byMonths[2]).toMatchObject({ from: '2026-04-01', to: '2026-12-31', months: 9, amount: 112.5, holderIds: [started] });
    // A holder of the previous year only shows there.
    expect((await year(2025)).map((r) => [r.personName, r.amount])).toEqual([['Test, Jonas', 300], ['Test, Jonas', 150], ['Test, Max', 150]]);

    // Holder on 31 December: only who still holds the function then.
    await put('/core/settings/compensation.general', { ...before, functionAllowances: allowances, functionSplit: 'holder-at-year-end' }).expect(200);
    expect((await year(2026)).map((r) => [r.personName, r.functionKey, r.amount])).toEqual([['Test, Lena', 'department-commander', 0], ['Test, Jonas', 'secretary', 0], ['Test, Lena', 'secretary', 150]]);
    await put('/core/settings/compensation.general', { ...before, functionAllowances: allowances, functionSplit: 'by-months' }).expect(200);

    // The preview equals what the generation pays.
    const generated = (await post('/compensation/functions/generate', { year: 2025 }).expect(200)).body;
    const rows = await year(2025);
    expect(rows.map((r) => r.generated)).toEqual([true, true, true]);
    expect(rows.every((r) => !r.paid)).toBe(true);
    const jonas = (await get(`/compensation/persons/${ids.jonas}/items?year=2025`).expect(200)).body as { label: string; kind: string; amount: number }[];
    expect(jonas.filter((i) => i.kind === 'flat-rate' && ['Schriftführer 2025', 'Abteilungskommandant Teilort 2025'].includes(i.label)).map((i) => i.amount).toSorted()).toEqual([150, 300]);
    expect(generated.items).toBeGreaterThanOrEqual(3);
    expect((await year(2026)).every((r) => !r.generated)).toBe(true);
    expect(rows.map((r) => r.generatedAmount)).toEqual([300, 150, 150]);

    // A holding starting on 31 December counts one month; two holdings of one person and function merge into one row.
    const lastDay = (await post('/compensation/functions', { personId: ids.lena, functionKey: 'secretary', from: '2025-12-31', to: '2025-12-31' }).expect(201)).body.id as string;
    const second = (await post('/compensation/functions', { personId: ids.lena, functionKey: 'secretary', from: '2025-12-31', to: '2026-01-31' }).expect(201)).body.id as string;
    let lena = (await year(2025)).filter((r) => r.personId === ids.lena);
    expect(lena).toHaveLength(1);
    expect(lena[0]).toMatchObject({ from: '2025-12-31', to: '2025-12-31', months: 2, amount: 25, generated: false });
    expect([...lena[0]!.holderIds].toSorted()).toEqual([lastDay, second].toSorted());
    await post('/compensation/functions/generate', { year: 2025 }).expect(200);
    lena = (await year(2025)).filter((r) => r.personId === ids.lena);
    expect(lena[0]).toMatchObject({ amount: 25, generated: true, generatedAmount: 25 });
    // The items no longer match the holders: the row shows the preview and the amount generated before.
    await test.http.delete(`/api/compensation/functions/${second}`).set('Cookie', admin).set(UI).expect(204);
    lena = (await year(2025)).filter((r) => r.personId === ids.lena);
    expect(lena[0]).toMatchObject({ amount: 12.5, generated: true, generatedAmount: 25, holderIds: [lastDay] });
    await post('/compensation/functions/generate', { year: 2025 }).expect(200);
    expect((await year(2025)).find((r) => r.personId === ids.lena)).toMatchObject({ amount: 12.5, generatedAmount: 12.5 });
    await test.http.delete(`/api/compensation/functions/${lastDay}`).set('Cookie', admin).set(UI).expect(204);

    // Not allowed without the right to prepare runs.
    await get('/compensation/functions/year?year=2026', reader).expect(403);
    await get('/compensation/functions/year?year=1999').expect(400);

    for (const id of [gone, left, started]) await test.http.delete(`/api/compensation/functions/${id}`).set('Cookie', admin).set(UI).expect(204);
    await put('/core/settings/compensation.general', before).expect(200);
  });
  it('removes generated function allowances that are not settled yet', async () => {
    type Row = { functionKey: string; personId: string; generated: boolean; paid: boolean };
    const rows = async () => ((await get('/compensation/functions/year?year=2024').expect(200)).body as Row[]).filter((r) => r.functionKey === 'secretary');
    const remove = (body: object, cookie = admin) => post('/compensation/functions/remove-generated', body, cookie);
    const before = (await get('/core/settings/compensation.general').expect(200)).body;
    await put('/core/settings/compensation.general', { ...before, functionSplit: 'by-months' }).expect(200);
    const a = (await post('/compensation/functions', { personId: ids.max, functionKey: 'secretary', from: '2024-01-01', to: '2024-12-31' }).expect(201)).body.id as string;
    const b = (await post('/compensation/functions', { personId: ids.jonas, functionKey: 'secretary', from: '2024-01-01', to: '2024-12-31' }).expect(201)).body.id as string;
    const c = (await post('/compensation/functions', { personId: ids.lena, functionKey: 'secretary', from: '2024-01-01', to: '2024-12-31' }).expect(201)).body.id as string;
    const functionItems = () => test.sql<{ id: string; person_id: string }>(`select id, person_id from compensation.item where source = 'function' and source_id = '2024:secretary'`);
    const runTotal = async (id: string) => ((await get('/compensation/runs').expect(200)).body as { id: string; total: number; itemCount: number }[]).find((r) => r.id === id);

    await post('/compensation/functions/generate', { year: 2024 }).expect(200);
    expect(await rows()).toHaveLength(3);
    expect((await rows()).every((r) => r.generated && !r.paid)).toBe(true);
    const items = await functionItems();
    const itemOf = (person: string) => items.find((i) => i.person_id === person)!.id;

    // One item in a draft run, one in a closed run, one without a run.
    const draft = '01a16846-0000-7000-8000-0000000c0e01';
    const closed = '01a16846-0000-7000-8000-0000000c0e02';
    await test.sql(`insert into compensation.run (id, number, "from", "to", status, created_at, version) values ('${draft}', '2024-98', '2024-12-01', '2024-12-31', 'draft', now(), 1), ('${closed}', '2024-97', '2024-12-01', '2024-12-31', 'closed', now(), 1)`);
    await test.sql(`update compensation.item set run_id = '${draft}' where id = '${itemOf(ids.jonas)}'`);
    await test.sql(`update compensation.item set run_id = '${closed}' where id = '${itemOf(ids.lena)}'`);
    expect(await runTotal(draft)).toMatchObject({ total: 150, itemCount: 1 });
    expect((await rows()).filter((r) => r.paid).map((r) => r.personId)).toEqual([ids.lena]);

    // Not allowed without the right to prepare runs; invalid year.
    await remove({ year: 2024 }, reader).expect(403);
    await remove({ year: 1999 }).expect(400);

    // One function only; manual items and other sources stay.
    expect((await remove({ year: 2024, functionKey: 'unknown' }).expect(200)).body).toEqual({ removed: 0, kept: 0 });
    // Other functions of the year (from the person files) are removed with it, never the one in the closed run.
    const others = Number((await test.sql<{ n: string }>(`select count(*) as n from compensation.item where source = 'function' and source_id like '2024:%' and source_id <> '2024:secretary'`))[0]!.n);
    expect((await remove({ year: 2024 }).expect(200)).body).toEqual({ removed: 2 + others, kept: 1 });
    expect((await functionItems()).map((i) => i.person_id)).toEqual([ids.lena]);
    expect(await runTotal(draft)).toMatchObject({ total: 0, itemCount: 0 });
    expect((await rows()).map((r) => [r.personId, r.generated, r.paid]).toSorted()).toEqual([[ids.jonas, false, false], [ids.lena, true, true], [ids.max, false, false]].toSorted());

    // One row: function and person.
    expect((await remove({ year: 2024, functionKey: 'secretary', personId: ids.max }).expect(200)).body).toEqual({ removed: 0, kept: 0 });

    // Generating again creates the removed items; the closed one is not touched.
    await post('/compensation/functions/generate', { year: 2024 }).expect(200);
    expect(await functionItems()).toHaveLength(3);
    expect((await rows()).every((r) => r.generated)).toBe(true);
    expect((await remove({ year: 2024, functionKey: 'secretary' }).expect(200)).body).toEqual({ removed: 2, kept: 1 });

    // The audit entry names no person.
    const audits = (await test.sql<{ details: Record<string, unknown> }>(`select details from core.audit where action = 'compensation.functions-removed' order by "timestamp" asc`)).map((x) => x.details);
    expect(audits.at(-1)).toEqual(expect.objectContaining({ year: 2024, functionKey: 'secretary', removed: 2, kept: 1 }));
    expect(JSON.stringify(audits)).not.toMatch(/Max|Jonas|Lena|Test/);

    await test.sql(`delete from compensation.item where source = 'function' and source_id = '2024:secretary'`);
    await test.sql(`delete from compensation.run where id in ('${draft}', '${closed}')`);
    for (const id of [a, b, c]) await test.http.delete(`/api/compensation/functions/${id}`).set('Cookie', admin).set(UI).expect(204);
    await put('/core/settings/compensation.general', before).expect(200);
  });
});
