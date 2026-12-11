import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { BW_TEMPLATE, CostRecoverySettings, DEFAULT_COST_EXPORT_PROFILES } from '@forga/cost-recovery-contracts';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

let test: TestApp;
let admin: string;
let treasurer: string;
const ids: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);

/**
 * Submits a report (acknowledging its warnings), releases it (compensation) and then the incident for billing, as the
 * workflow requires. All reports of the incident must be released by then.
 */
async function releaseForBilling(reportId: string): Promise<void> {
  const report = (await get(`/incidents/reports/${reportId}`).expect(200)).body as { findings: { rule: string; level: string; subject: string | null; acknowledged: boolean }[] };
  const acknowledgements = report.findings.filter((f) => f.level === 'warning' && !f.acknowledged).map((f) => ({ rule: f.rule, subject: f.subject, reason: 'Test' }));
  await post(`/incidents/reports/${reportId}/submit`, { acknowledgements }).expect(200);
  await post(`/incidents/reports/${reportId}/release`, {}).expect(200);
  const { incidentId } = (await get(`/incidents/reports/${reportId}`).expect(200)).body as { incidentId: string };
  await post(`/incidents/incidents/${incidentId}/billing-release`, {}).expect(200);
}
const T = (time: string) => `2026-10-21T${time}:00+02:00`;
/** False alarm of a fire alarm system: the statistics of the incident (not of a report). */
const falseAlarm = async (incidentId: string) => {
  const { version } = (await get(`/incidents/incidents/${incidentId}`).expect(200)).body;
  await put(`/incidents/incidents/${incidentId}/statistics`, { statistics: { mainType: 'false-alarm', falseAlarmType: 'fire-alarm-system' }, version }).expect(200);
};
const today = new Intl.DateTimeFormat('en-CA', { timeZone: 'Europe/Berlin' }).format(new Date());
const germanToday = today.split('-').toReversed().join('.');
const configure = async (changes: object) => {
  const settings = (await get('/core/settings/cost-recovery.general').expect(200)).body ?? {};
  await put('/core/settings/cost-recovery.general', { ...settings, ...changes }).expect(200);
};
type NoticeBody = { version: number; offenseKey: string; debtors: unknown[]; positions: unknown[]; reasoning: string; remedy: string; cashReference: string };
const body = (n: NoticeBody, changes: Partial<NoticeBody> = {}) => ({ version: n.version, offenseKey: n.offenseKey, debtors: n.debtors, positions: n.positions, reasoning: n.reasoning, remedy: n.remedy, cashReference: n.cashReference, ...changes });
type ImportResult = { counts: Record<string, number>; rows: { action: string; messages: { code: string }[] }[] };
const importPayments = async (csv: string, step: 'apply' | 'preview' = 'apply') => {
  const upload = (await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(csv, 'utf8'), 'zahlungen.csv').expect(201)).body;
  const mapping = upload.suggestions['cost-recovery.payments'];
  return (await post(`/core/imports/${upload.id}/${step}`, { profile: 'cost-recovery.payments', mapping }).expect(200)).body as ImportResult;
};

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  // Without the duty officer module, as a brigade without EvD (its report in the notice: duty-officer.integration.ts).
  await put('/core/modules/duty-officer', { active: false }).expect(200);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  await post('/incidents/keywords/templates/bw', {}).expect(201);
  ids.musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.lf = (await post('/masterdata/vehicles', { designation: 'LF 20', radioCallSign: 'Florian Musterstadt 1/44', vehicleType: 'lf-20', departmentId: ids.musterstadt }).expect(201)).body.id;
  ids.mtw = (await post('/masterdata/vehicles', { designation: 'MTW', radioCallSign: 'Florian Musterstadt 1/19', vehicleType: 'mtw', departmentId: ids.musterstadt }).expect(201)).body.id;
  const person = async (firstName: string) =>
    (await post('/masterdata/persons', { firstName, lastName: 'Test', status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2020-01-01', primary: true }] }).expect(201)).body.id as string;
  ids.jonas = await person('Jonas');
  ids.max = await person('Max');

  // A second person who may issue notices (four-eyes principle).
  const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
  await post('/core/users', { username: 'kasse', displayName: 'Kasse', password: 'auch-sehr-geheim', roles: [{ roleId: roles.find((r) => r.templateKey === 'administration')!.id, departmentId: null }] }).expect(201);
  treasurer = await test.login({ username: 'kasse', password: 'auch-sehr-geheim' });

  // A false alarm of a fire alarm system: chargeable, operator as party, a guest of a neighbouring brigade.
  const incident = (await post('/incidents/incidents', {
    dispatchNumber: '2026-777', alarmKeyword: 'B-BMA', alarmedAt: T('10:00'),
    location: { street: 'Industriestraße', houseNumber: '4', postalCode: '12345', city: 'Musterstadt', district: 'Musterstadt', object: 'Muster GmbH' }, departmentIds: [ids.musterstadt],
  }).expect(201)).body;
  ids.incident = incident.id;
  ids.report = incident.reports[0].id;
  await put(`/incidents/reports/${ids.report}`, {
    version: 1,
    times: { alarmedAt: T('10:00'), departedAt: T('10:04'), returnedAt: T('11:10') },
    situation: 'BMA ausgelöst, Täuschungsalarm',
    actions: 'Erkundung, Rückstellung der BMA',
    incidentCommander: 'Jonas Test',
    // The crew rides the MTW, which follows the times of the report; the LF returned earlier.
    personnel: [{ personId: ids.jonas, vehicleId: ids.mtw }, { personId: ids.max, vehicleId: ids.mtw }, { guestName: 'Gast Nachbarwehr', vehicleId: ids.mtw }],
    vehicles: [{ vehicleId: ids.lf, departedAt: T('10:04'), returnedAt: T('10:50') }, { vehicleId: ids.mtw }],
    involvedParties: [{ role: 'owner', name: 'Muster GmbH', street: 'Industriestraße 4', postalCode: '12345', city: 'Musterstadt' }],
  }).expect(200);
  await falseAlarm(ids.incident);
});

/** Whoever prepares the notice assesses the whole incident (not a report) as chargeable. */
const assess = (incidentId: string, reason: string, extra: Record<string, unknown> = {}) =>
  put(`/cost-recovery/incidents/${incidentId}/assessment`, { chargeable: true, chargeableReason: reason, ...extra });

afterAll(() => test?.close());

describe('cost recovery', () => {
  it('lists only incidents released for billing or assessed, with the assessment and the suggested legal ground', async () => {
    // Neither released nor assessed: not on the worklist.
    expect((await get('/cost-recovery/candidates?from=2026-01-01&to=2026-12-31').expect(200)).body).toEqual([]);
    expect((await get(`/cost-recovery/incidents/${ids.incident}/assessment`).expect(200)).body).toMatchObject({ chargeable: null, reason: '', locked: false });
    // Chargeable needs a reason; the assessment needs the right to edit notices.
    expect((await assess(ids.incident, '  ').expect(400)).body).toBeTruthy();
    await put(`/cost-recovery/incidents/${ids.incident}/assessment`, { chargeableReason: 'x' }).expect(400);
    await put(`/cost-recovery/incidents/${ids.incident}/assessment`, { chargeable: true, chargeableReason: 'Täuschungsalarm BMA' }, treasurer).expect(200);
    expect((await put(`/cost-recovery/incidents/01a16846-0000-7000-8000-0000000000aa/assessment`, { chargeable: false }).expect(404)).body.code).toBe('cost-recovery.unknownIncident');
    expect((await get(`/cost-recovery/incidents/${ids.incident}/assessment`).expect(200)).body).toMatchObject({ chargeable: true, reason: 'Täuschungsalarm BMA', setBy: 'Kasse', locked: false });
    const candidates = (await get('/cost-recovery/candidates?from=2026-01-01&to=2026-12-31').expect(200)).body;
    expect(candidates).toEqual([expect.objectContaining({ incidentId: ids.incident, object: 'Muster GmbH', assessment: 'chargeable', chargeableReason: 'Täuschungsalarm BMA', released: false, noticeId: null })]);
    // The assessment is historized.
    const history = (await get(`/core/history/cost_recovery.incident_assessment/${ids.incident}`).expect(200)).body;
    expect(JSON.stringify(history)).toContain('Täuschungsalarm BMA');
  });

  it('starts without state-specific values and refuses notices until they are configured', async () => {
    const empty = (await get('/core/settings/cost-recovery.general').expect(200)).body;
    expect(empty?.offenses ?? []).toEqual([]);
    expect((await post('/cost-recovery/notices', { incidentId: ids.incident }).expect(409)).body).toMatchObject({ code: 'cost-recovery.notConfigured', missing: ['offenses', 'defaultLegalBasis', 'regulation', 'remedy'] });
    // The template Baden-Württemberg is taken over explicitly; personnel rates come from the local statute.
    await configure({ ...BW_TEMPLATE, personnelRates: [{ kind: 'volunteer', validFrom: '2026-01-01', amount: 21.3 }, { kind: 'fire-watch', validFrom: '2026-01-01', amount: 15 }] });
    // Whoever creates the notice gives the reason (the assessment); without a stored or given reason there is none.
    const other = (await post('/incidents/incidents', { dispatchNumber: '2026-776', alarmKeyword: 'B-BMA', alarmedAt: T('08:00'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    await post('/cost-recovery/notices', { incidentId: other.id }).expect(400);
    await post('/cost-recovery/notices', { incidentId: other.id, chargeableReason: '   ' }).expect(400);
    await post('/cost-recovery/notices', { incidentId: other.id, chargeableReason: 'Verursacher bekannt', offenseKey: 'gibt-es-nicht' }).expect(400);
    const created = (await post('/cost-recovery/notices', { incidentId: other.id, chargeableReason: 'Verursacher bekannt', offenseKey: 'intent' }).expect(201)).body;
    expect(created).toMatchObject({ offenseKey: 'intent', status: 'draft' });
    expect((await get(`/cost-recovery/incidents/${other.id}/assessment`).expect(200)).body).toMatchObject({ chargeable: true, reason: 'Verursacher bekannt', offenseKey: 'intent' });
    // Declining needs the draft to be deleted first; the reason stays changeable while the notice is a draft.
    expect((await put(`/cost-recovery/incidents/${other.id}/assessment`, { chargeable: false }).expect(409)).body.code).toBe('cost-recovery.noticeExists');
    await assess(other.id, 'Fahrzeugbrand durch Verschulden des Halters').expect(200);
    await test.http.delete(`/api/cost-recovery/notices/${created.id}`).set('Cookie', admin).set(UI).expect(204);
    await put(`/cost-recovery/incidents/${other.id}/assessment`, { chargeable: false }).expect(200);
    const declined = ((await get('/cost-recovery/candidates?from=2026-01-01&to=2026-12-31').expect(200)).body as { incidentId: string; assessment: string }[]).find((c) => c.incidentId === other.id);
    expect(declined?.assessment).toBe('declined');
    // Not chargeable: a notice needs a new assessment with a reason.
    await post('/cost-recovery/notices', { incidentId: other.id }).expect(400);
  });

  it('calculates a notice from the incident with the template and statute rates', async () => {
    const notice = (await post('/cost-recovery/notices', { incidentId: ids.incident }).expect(201)).body;
    ids.notice = notice.id;
    expect(notice).toMatchObject({ number: 'KE-2026-001', status: 'draft', offenseKey: 'fire-alarm-system', debtors: [{ name: 'Muster GmbH', role: 'owner' }], guestsNotCharged: 1 });
    // District equal to the city is not repeated.
    expect(notice.location).toBe('Industriestraße 4, 12345 Musterstadt');
    // Personnel 10:00–11:10 = 70 min → 2 h each (half an hour up to 30 min, beyond started hours) × 21,30 €; the guest is not charged.
    expect(notice.positions[0]).toMatchObject({ kind: 'personnel', quantity: 4, rate: 21.3, amount: 85.2, persons: 2, hoursEach: 2, label: 'Personal Musterstadt (2 Personen)' });
    // LF 20 10:04–10:50 = 46 min → 1 h × 205 €; MTW without own times from the report's departure: 10:04–11:10 → 2 h × 34 €.
    expect(notice.positions[1]).toMatchObject({ kind: 'vehicle', category: 'lf-20', quantity: 1, rate: 205, amount: 205 });
    expect(notice.positions[2]).toMatchObject({ kind: 'vehicle', category: 'mtw', quantity: 2, rate: 34, amount: 68 });
    expect(notice.total).toBe(358.2);
    expect(notice.reasoning).toContain('§ 34 Abs. 1 Satz 2 Nr. 6 FwG');
    await post('/cost-recovery/notices', { incidentId: ids.incident }).expect(409);
  });

  it('saves drafts without debtor, checks amounts and reasons, and issues only after the release for billing', async () => {
    const notice = (await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body;
    // A draft can be saved without debtor; submitting needs one.
    const withoutDebtor = (await put(`/cost-recovery/notices/${ids.notice}`, body(notice, { debtors: [{ name: '', street: '', postalCode: '', city: '', role: '' }] })).expect(200)).body;
    expect((await post(`/cost-recovery/notices/${ids.notice}/submit`, {}).expect(400)).body.code).toBe('cost-recovery.debtorIncomplete');
    const restored = (await put(`/cost-recovery/notices/${ids.notice}`, body(withoutDebtor, { debtors: notice.debtors })).expect(200)).body;

    // Amounts are never negative; a different amount needs a reason, also for positions added by hand (quantity × rate).
    const positions = restored.positions as { amount: number; reason: string }[];
    await put(`/cost-recovery/notices/${ids.notice}`, body(restored, { positions: positions.map((p, i) => (i === 2 ? { ...p, amount: -34 } : p)) })).expect(400);
    expect((await put(`/cost-recovery/notices/${ids.notice}`, body(restored, { positions: positions.map((p, i) => (i === 2 ? { ...p, amount: 34 } : p)) })).expect(400)).body.code).toBe('cost-recovery.reasonMissing');
    const material = { kind: 'material', label: 'Ölbindemittel', quantity: 2, unit: 'Sack', rate: 18.5, amount: 50, computedAmount: null, reason: '', category: null, vehicleId: null };
    expect((await put(`/cost-recovery/notices/${ids.notice}`, body(restored, { positions: [...positions, material] })).expect(400)).body.code).toBe('cost-recovery.reasonMissing');
    const changed = positions.map((p, i) => (i === 2 ? { ...p, amount: 34, reason: 'Nur Mannschaftstransport, eine Stunde' } : p));
    const saved = (await put(`/cost-recovery/notices/${ids.notice}`, body(restored, { positions: changed, cashReference: 'KZ-4711' })).expect(200)).body;
    expect(saved.total).toBe(324.2);

    await post(`/cost-recovery/notices/${ids.notice}/issue`, {}).expect(409);
    expect((await post(`/cost-recovery/notices/${ids.notice}/submit`, {}).expect(200)).body).toMatchObject({ status: 'review', submittedBy: 'Admin' });
    // The report is not released for billing yet.
    expect((await post(`/cost-recovery/notices/${ids.notice}/issue`, {}).expect(409)).body.code).toBe('cost-recovery.notReleased');
    await releaseForBilling(ids.report);
    // Four-eyes principle: the submitter cannot issue.
    await configure({ fourEyes: true });
    expect((await post(`/cost-recovery/notices/${ids.notice}/issue`, {}).expect(403)).body.code).toBe('cost-recovery.fourEyes');
    const issued = (await post(`/cost-recovery/notices/${ids.notice}/issue`, {}, treasurer).expect(200)).body;
    await configure({ fourEyes: false });
    expect(issued).toMatchObject({ status: 'issued', hasPdf: true, issuedBy: 'Kasse', submittedBy: 'Admin', balance: 324.2, overdue: false });
    expect(issued.dueOn).toMatch(/^\d{4}-\d{2}-\d{2}$/);
    const pdf = await get(`/cost-recovery/notices/${ids.notice}/pdf`).buffer(true).expect(200);
    expect(pdf.headers['content-type']).toBe('application/pdf');
    expect(pdf.body.subarray(0, 4).toString()).toBe('%PDF');
    // The issued notice rests on the release of the incident: it cannot be taken back, and the statistics stay.
    const unrelease = await post(`/incidents/incidents/${ids.incident}/billing-unrelease`, { reason: 'Korrektur' }).expect(409);
    expect(unrelease.body).toMatchObject({ code: 'incidents.billingNoticeIssued', number: issued.number });
    const { version: incidentVersion } = (await get(`/incidents/incidents/${ids.incident}`).expect(200)).body;
    expect((await put(`/incidents/incidents/${ids.incident}/statistics`, { statistics: null, version: incidentVersion }).expect(409)).body).toMatchObject({ code: 'incidents.billingNoticeExists', number: issued.number });
    // The assessment rests on the notice in effect: it stays as it is.
    expect((await get(`/cost-recovery/incidents/${ids.incident}/assessment`).expect(200)).body.locked).toBe(true);
    expect((await assess(ids.incident, 'Anderer Grund').expect(409)).body.code).toBe('cost-recovery.assessmentLocked');
    expect((await put(`/cost-recovery/incidents/${ids.incident}/assessment`, { chargeable: false }).expect(409)).body.code).toBe('cost-recovery.assessmentLocked');
    // Issued notices cannot be edited any more, nor discarded.
    await put(`/cost-recovery/notices/${ids.notice}`, body(issued)).expect(409);
    await post(`/cost-recovery/notices/${ids.notice}/discard`, {}).expect(409);
  });

  it('turns the former handover setting into a profile and keeps profiles valid', async () => {
    const settings = (await get('/core/settings/cost-recovery.general').expect(200)).body;
    const { exportProfiles: _profiles, ...rest } = settings;
    await put('/core/settings/cost-recovery.general', { ...rest, handover: { format: 'csv', columns: ['number', 'amount', 'dueOn'] } }).expect(200);
    const converted = (await get('/core/settings/cost-recovery.general').expect(200)).body;
    expect(converted.handover).toBeUndefined();
    expect(converted.exportProfiles).toHaveLength(1);
    expect(converted.exportProfiles[0]).toMatchObject({ key: 'treasury', format: { kind: 'csv', delimiter: ';', dateFormat: 'YYYY-MM-DD' } });
    expect(converted.exportProfiles[0].columns.map((c: { source: string }) => c.source)).toEqual(['number', 'amount', 'dueDate', 'kind', 'reference', 'difference']);
    expect(CostRecoverySettings.parse(converted).exportProfiles).toEqual(converted.exportProfiles);
    await configure({ exportProfiles: DEFAULT_COST_EXPORT_PROFILES });
    expect(CostRecoverySettings.parse({}).exportProfiles).toEqual(DEFAULT_COST_EXPORT_PROFILES);
    const paths = async (profile: unknown) => ((await put('/core/settings/cost-recovery.general', { ...converted, exportProfiles: [profile] }).expect(400)).body.issues as { path: string }[]).map((i) => i.path);
    const base = DEFAULT_COST_EXPORT_PROFILES[0]!;
    expect(await paths({ ...base, options: { language: 'fr' } })).toContain('exportProfiles.0.options.language');
    expect(await paths({ ...base, columns: [{ header: 'x', source: 'positionText', value: '{debtors}', lookup: null }] })).toContain('exportProfiles.0.columns.0.value');
  });

  it('hands over to the treasury once with the filter, and restores the status after a rejected objection', async () => {
    const treasury = { ...DEFAULT_COST_EXPORT_PROFILES[0]!, format: { ...DEFAULT_COST_EXPORT_PROFILES[0]!.format, kind: 'csv' as const }, columns: ['cashReference', 'amount', 'number', 'kind', 'reference', 'difference'].map((source, i) => ({ header: ['Kassenzeichen', 'Betrag (€)', 'Aktenzeichen', 'Vorgang', 'Bezug', 'Differenz (€)'][i]!, source, value: '', lookup: null })) };
    await configure({ exportProfiles: [treasury] });
    const preview = await get('/cost-recovery/export?year=2026').expect(200);
    expect(preview.headers['content-type']).toContain('text/csv');
    expect(preview.text.split('\r\n')[0]).toBe('﻿Kassenzeichen;Betrag (€);Aktenzeichen;Vorgang;Bezug;Differenz (€)');
    expect(preview.text).toContain('KZ-4711;324,20;KE-2026-001;Sollstellung;;');
    // The filter applies: another year has nothing.
    expect((await get('/cost-recovery/export?year=2025').expect(200)).text.split('\r\n').filter(Boolean)).toHaveLength(1);
    // The plain export marks nothing and is logged (counts and numbers, no debtors).
    const downloads = (await get('/core/audit?action=cost-recovery.handover-downloaded').expect(200)).body as { details: { numbers: string[] } }[];
    expect(downloads.length).toBeGreaterThan(0);
    expect(JSON.stringify(downloads)).not.toContain('Debtor');
    // The profile menu, the preview with real rows and the preview of an unsaved profile (made-up rows).
    expect((await get('/cost-recovery/export-profiles').expect(200)).body).toEqual([{ key: 'treasury', name: 'Kämmerei', kind: 'csv' }]);
    expect((await get('/cost-recovery/export?profile=nope').expect(404)).body.code).toBe('cost-recovery.exportProfileUnknown');
    const real = (await get('/cost-recovery/export/preview?year=2026').expect(200)).body;
    expect(real).toMatchObject({ rowCount: 1, receivables: 1, changes: 0, cancellations: 0, sample: 'notices' });
    expect(real.rows[0]).toContain('KE-2026-001');
    const sample = (await post('/cost-recovery/export-profiles/preview', { profile: treasury }).expect(200)).body;
    expect(sample).toMatchObject({ rowCount: 3, sample: 'synthetic' });
    expect(JSON.stringify(sample)).not.toContain('KZ-4711');
    const broken = await post('/cost-recovery/export-profiles/preview', { profile: { ...treasury, columns: [{ header: 'x', source: 'nope', value: '', lookup: null }] } }).expect(400);
    expect(broken.body.issues.map((i: { path: string }) => i.path)).toContain('profile.0.columns.0.source');
    // The English profile names the kinds in English.
    await configure({ exportProfiles: [{ ...treasury, options: { language: 'en' } }] });
    expect((await get('/cost-recovery/export?year=2026').expect(200)).text).toContain('KZ-4711;324,20;KE-2026-001;Receivable;;');
    await configure({ exportProfiles: [treasury] });
    expect((await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body.status).toBe('issued');

    const handover = await post('/cost-recovery/export/hand-over?year=2026', {}).expect(200);
    expect(handover.headers['x-handed-over']).toBe('1');
    expect(handover.text).toContain('KE-2026-001;Sollstellung');
    expect((await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body).toMatchObject({ status: 'handed-over', handedOverAt: expect.any(String) });
    // A second handover repeats nothing.
    const again = await post('/cost-recovery/export/hand-over?year=2026', {}).expect(200);
    expect(again.headers['x-handed-over']).toBe('0');
    expect(again.text).not.toContain('KE-2026-001');

    await post(`/cost-recovery/notices/${ids.notice}/objection`, { date: today, result: 'pending', note: 'Betreiber widerspricht' }).expect(200);
    const rejected = (await post(`/cost-recovery/notices/${ids.notice}/objection`, { date: today, result: 'rejected', note: 'Wartung versäumt' }).expect(200)).body;
    expect(rejected.status).toBe('handed-over');
  });

  it('records partial payments, reverses them and flags overpayments; the import matches only open notices', async () => {
    const notice = (await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body;
    expect((await post(`/cost-recovery/notices/${ids.notice}/payments`, { date: '2026-01-02', amount: 10 }).expect(400)).body.code).toBe('cost-recovery.paymentBeforeIssue');
    expect((await post(`/cost-recovery/notices/${ids.notice}/payments`, { date: '2099-01-02', amount: 10 }).expect(400)).body.code).toBe('cost-recovery.paymentInFuture');

    // The treasury reports a partial payment by file number: recorded with the remaining balance.
    const partial = await importPayments(`Aktenzeichen;Datum;Betrag\n${notice.number};${germanToday};100,00\nKE-0000-000;${germanToday};5\n`);
    expect(partial.counts).toMatchObject({ update: 1, error: 1 });
    expect(partial.rows[0]!.messages.map((m) => m.code)).toEqual(['cost-recovery.import.partialPayment']);
    expect((await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body).toMatchObject({ status: 'handed-over', paid: 100, balance: 224.2, paidOn: null });
    // Imported again: not booked twice.
    expect((await importPayments(`Aktenzeichen;Datum;Betrag\n${notice.number};${germanToday};100,00\n`).then((r) => r.counts))).toMatchObject({ unchanged: 1, update: 0 });
    // By cash reference without amount: the rest.
    await importPayments(`Kassenzeichen;Datum\nKZ-4711;${germanToday}\n`);
    const paid = (await get(`/cost-recovery/notices/${ids.notice}`).expect(200)).body;
    expect(paid).toMatchObject({ status: 'paid', paid: 324.2, balance: 0, paidOn: today });

    // Reversal with reason: open again in the status before.
    const first = paid.payments[0];
    await post(`/cost-recovery/notices/${ids.notice}/payments/${first.id}/reverse`, { reason: 'x' }).expect(400);
    const reversed = (await post(`/cost-recovery/notices/${ids.notice}/payments/${first.id}/reverse`, { reason: 'Fehlbuchung der Kasse' }).expect(200)).body;
    expect(reversed).toMatchObject({ status: 'handed-over', paid: 224.2, balance: 100, paidOn: null });
    expect(reversed.payments[0].reversal).toMatchObject({ reason: 'Fehlbuchung der Kasse', by: 'Admin' });
    const overpaid = (await post(`/cost-recovery/notices/${ids.notice}/payments`, { date: today, amount: 110, note: 'Überweisung' }).expect(200)).body;
    expect(overpaid).toMatchObject({ status: 'paid', balance: -10 });

    expect((await get('/core/lists/cost-recovery.year?year=2026').expect(200)).body.rows).toEqual([expect.objectContaining({ count: 1, amount: 324.2, paid: 334.2 })]);
    expect((await get('/core/lists/cost-recovery.fire-alarms?from=2026-01-01&to=2026-12-31').expect(200)).body.rows).toEqual([expect.objectContaining({ object: 'Muster GmbH', count: 1 })]);
    await get('/core/lists/cost-recovery.open').expect(200);
    await get('/core/lists/cost-recovery.without-notice').expect(200);
  });

  it('bills career staff with the rate of their career group', async () => {
    const carla = (await post('/masterdata/persons', { firstName: 'Carla', lastName: 'Test', status: 'active', employment: 'career-intermediate', memberships: [{ departmentId: ids.musterstadt, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-778', alarmKeyword: 'B-BMA', alarmedAt: T('14:00'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    ids.careerReport = incident.reports[0].id;
    await put(`/incidents/reports/${ids.careerReport}`, {
      version: 1,
      times: { alarmedAt: T('14:00'), departedAt: T('14:04'), returnedAt: T('14:50') },
      situation: 'BMA', actions: 'Erkundung', incidentCommander: 'Jonas Test',
      personnel: [{ personId: ids.jonas, vehicleId: ids.lf }, { personId: carla, vehicleId: ids.lf }],
      vehicles: [{ vehicleId: ids.lf }],
      involvedParties: [{ role: 'owner', name: 'Muster GmbH', street: 'Industriestraße 4', postalCode: '12345', city: 'Musterstadt' }],
    }).expect(200);
    await falseAlarm(incident.id);
    const settings = (await get('/core/settings/cost-recovery.general').expect(200)).body ?? {};
    await configure({ personnelRates: [...(settings.personnelRates ?? []), { kind: 'career-intermediate', validFrom: '2026-01-01', amount: 70 }] });
    // The legal ground chosen with the assessment beats the suggestion from the statistics.
    await assess(incident.id, 'Verursacher bekannt', { offenseKey: 'gibt-es-nicht' }).expect(400);
    expect((await assess(incident.id, 'Verursacher bekannt', { offenseKey: 'intent' }).expect(200)).body).toMatchObject({ chargeable: true, reason: 'Verursacher bekannt' });
    const candidate = ((await get('/cost-recovery/candidates?from=2026-01-01&to=2026-12-31').expect(200)).body as { incidentId: string; suggestedOffense: string }[]).find((c) => c.incidentId === incident.id);
    expect(candidate?.suggestedOffense).toBe('intent');
    const notice = (await post('/cost-recovery/notices', { incidentId: incident.id }).expect(201)).body;
    expect(notice.offenseKey).toBe('intent');
    const personnel = notice.positions.filter((p: { kind: string }) => p.kind === 'personnel');
    expect(personnel).toEqual([
      expect.objectContaining({ category: 'volunteer', rate: 21.3, label: 'Personal Musterstadt (1 Person)' }),
      expect.objectContaining({ category: 'career-intermediate', rate: 70, label: 'Personal Musterstadt – Hauptamt mittlerer Dienst (1 Person)' }),
    ]);
  });

  it('needs a unique cash reference, carries payments over to an amendment and reports changes after the handover', async () => {
    const notices = (await get('/cost-recovery/notices?year=2026').expect(200)).body as { id: string; dispatchNumber: string }[];
    const id = notices.find((n) => n.dispatchNumber === '2026-778')!.id;
    await post(`/cost-recovery/notices/${id}/amend`, {}).expect(409);
    await releaseForBilling(ids.careerReport);
    await post(`/cost-recovery/notices/${id}/submit`, {}).expect(200);
    // The cash reference may be required, and belongs to one notice in effect only.
    await configure({ cashReferenceRequired: true });
    expect((await post(`/cost-recovery/notices/${id}/issue`, {}).expect(400)).body.code).toBe('cost-recovery.cashReferenceMissing');
    const review = (await get(`/cost-recovery/notices/${id}`).expect(200)).body;
    const used = (await put(`/cost-recovery/notices/${id}`, body(review, { cashReference: 'KZ-4711' })).expect(200)).body;
    expect((await post(`/cost-recovery/notices/${id}/issue`, {}).expect(409)).body.code).toBe('cost-recovery.cashReferenceUsed');
    await put(`/cost-recovery/notices/${id}`, body(used, { cashReference: 'KZ-4712' })).expect(200);
    const issued = (await post(`/cost-recovery/notices/${id}/issue`, {}).expect(200)).body;
    await configure({ cashReferenceRequired: false });

    // A rejected objection on a notice never handed over leaves it issued.
    await post(`/cost-recovery/notices/${id}/objection`, { date: today, result: 'pending', note: '' }).expect(200);
    expect((await post(`/cost-recovery/notices/${id}/objection`, { date: today, result: 'rejected', note: '' }).expect(200)).body.status).toBe('issued');

    await post('/cost-recovery/export/hand-over', {}).expect(200);
    await post(`/cost-recovery/notices/${id}/payments`, { date: today, amount: 50 }).expect(200);
    const amendment = (await post(`/cost-recovery/notices/${id}/amend`, {}).expect(201)).body;
    expect(amendment).toMatchObject({ number: `${issued.number}-Ä1`, status: 'draft', cashReference: 'KZ-4712', amends: { id, number: issued.number }, positions: issued.positions });
    await post(`/cost-recovery/notices/${id}/amend`, {}).expect(409);
    // Lower amount with reason, then issue: the original is replaced and no longer counts, its payment carries over.
    const positions = amendment.positions.map((p: { amount: number }, i: number) => (i === 0 ? { ...p, amount: p.amount - 10, reason: 'Fehler in der Personalzeit' } : p));
    await put(`/cost-recovery/notices/${amendment.id}`, body(amendment, { positions })).expect(200);
    await post(`/cost-recovery/notices/${amendment.id}/submit`, {}).expect(200);
    const replacing = (await post(`/cost-recovery/notices/${amendment.id}/issue`, {}).expect(200)).body;
    expect(replacing).toMatchObject({ paid: 50, balance: issued.total - 10 - 50 });
    expect(replacing.payments[0].note).toContain(`aus ${issued.number}`);
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body).toMatchObject({ status: 'amended', amendedBy: { id: amendment.id } });
    const pdf = await get(`/cost-recovery/notices/${amendment.id}/pdf`).buffer(true).expect(200);
    expect(pdf.body.subarray(0, 4).toString()).toBe('%PDF');

    // The treasury learns about the amendment with the difference, and later about the cancellation.
    const changes = await post('/cost-recovery/export/hand-over', {}).expect(200);
    expect(changes.text).toContain(`KZ-4712;${(issued.total - 10).toFixed(2).replace('.', ',')};${amendment.number};Änderung;${issued.number};-10,00`);
    await post(`/cost-recovery/notices/${amendment.id}/cancel`, { reason: 'Verzicht wegen unbilliger Härte' }).expect(200);
    const cancellation = await post('/cost-recovery/export/hand-over', {}).expect(200);
    expect(cancellation.text).toContain(`;${amendment.number};Aufhebung;;-${(issued.total - 10).toFixed(2).replace('.', ',')}`);
    expect((await post('/cost-recovery/export/hand-over', {}).expect(200)).text).not.toContain('Aufhebung');
  });

  it('marks overdue notices, finds them, creates a task and a payment reminder', async () => {
    const id = ((await get('/cost-recovery/notices?q=KE-2026-001').expect(200)).body as { id: string }[])[0]!.id;
    // Open again (reverse the last payment) and past due.
    const notice = (await get(`/cost-recovery/notices/${id}`).expect(200)).body;
    await post(`/cost-recovery/notices/${id}/payments/${notice.payments.at(-1).id}/reverse`, { reason: 'Rücklastschrift' }).expect(200);
    await test.sql(`update cost_recovery.notice set due_on = '2026-01-31' where id = '${id}'`);
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body).toMatchObject({ overdue: true, balance: 100 });
    expect(((await get('/cost-recovery/notices?overdue=true').expect(200)).body as { id: string }[]).map((n) => n.id)).toEqual([id]);
    // Search by debtor, number or dispatch number, also in the global search.
    expect(((await get('/cost-recovery/notices?q=muster 777').expect(200)).body as { id: string }[]).map((n) => n.id)).toEqual([id]);
    expect(((await get('/core/search?q=KE-2026-001').expect(200)).body as { to: string }[]).some((h) => h.to === `/cost-recovery/notices/${id}`)).toBe(true);
    const tasks = (await get(`/core/tasks?asOf=${today}`).expect(200)).body as { kind: string; subject: { id: string } }[];
    expect(tasks.some((t) => t.kind === 'cost-recovery-overdue' && t.subject.id === id)).toBe(true);

    const reminded = (await post(`/cost-recovery/notices/${id}/reminders`, {}).expect(200)).body;
    expect(reminded.reminders).toEqual([expect.objectContaining({ date: today, by: 'Admin' })]);
    const letter = await get(`/cost-recovery/notices/${id}/reminders/0/pdf`).buffer(true).expect(200);
    expect(letter.body.subarray(0, 4).toString()).toBe('%PDF');
  });

  it('keeps an address book of frequent debtors', async () => {
    const entry = (await post('/cost-recovery/debtors', { name: 'Versicherung AG', street: 'Hauptstraße 1', postalCode: '89073', city: 'Kreisstadt' }).expect(201)).body;
    expect((await get('/cost-recovery/debtors').expect(200)).body).toEqual([expect.objectContaining({ id: entry.id, name: 'Versicherung AG' })]);
  });

  it('bills every vehicle with crew once, merges debtors of several reports and discards a draft', async () => {
    const ahornfeld = (await post('/masterdata/departments', { name: 'Abteilung Ahornfeld', shortName: 'Ahornfeld', type: 'operational' }).expect(201)).body.id;
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-779', alarmKeyword: 'B-BMA', alarmedAt: T('14:00'), departmentIds: [ids.musterstadt, ahornfeld] }).expect(201)).body;
    const [own, support] = incident.reports;
    const owner = { role: 'owner', name: 'Muster GmbH', street: 'Industriestraße 4', postalCode: '12345', city: 'Musterstadt' };
    // The crew sits on the LF, but the report lists no vehicles (as imports and the API used to leave it).
    const saved = await put(`/incidents/reports/${own.id}`, {
      version: 1,
      times: { alarmedAt: T('14:00'), departedAt: T('14:10'), returnedAt: T('14:40') },
      situation: 'BMA', actions: 'Erkundung',
      personnel: [{ personId: ids.jonas, vehicleId: ids.lf }, { personId: ids.max }],
      involvedParties: [owner],
    }).expect(200);
    await falseAlarm(incident.id);
    expect(saved.body.vehicles).toEqual([expect.objectContaining({ vehicleId: ids.lf, departedAt: null, returnedAt: null })]);
    // The other department's report lists the same LF with own, longer times, and the same owner.
    await put(`/incidents/reports/${support.id}`, {
      version: 1,
      times: { alarmedAt: T('14:00'), departedAt: T('14:05'), returnedAt: T('15:20') },
      situation: 'Unterstützung', actions: 'Bereitstellung',
      vehicles: [{ vehicleId: ids.lf, departedAt: T('14:05'), returnedAt: T('15:20') }],
      involvedParties: [{ ...owner, name: 'Muster  GmbH' }],
    }).expect(200);

    const notice = (await post('/cost-recovery/notices', { incidentId: incident.id, chargeableReason: 'Verursacher bekannt' }).expect(201)).body;
    expect(notice.debtors).toHaveLength(1);
    const vehicles = (notice.positions as { kind: string; vehicleId: string; quantity: number; amount: number }[]).filter((p) => p.kind === 'vehicle');
    // Once, 14:05–15:20 = 75 min → 2 h × 205 €.
    expect(vehicles).toEqual([expect.objectContaining({ vehicleId: ids.lf, quantity: 2, amount: 410 })]);

    // The incident beside the notice, with names and its state for billing.
    const view = (await get(`/cost-recovery/notices/${notice.id}/incident`).expect(200)).body;
    expect(view).toMatchObject({ dispatchNumber: '2026-779', chargeable: true, released: false });
    expect(view.reports[0]).toMatchObject({ department: 'Abteilung Musterstadt', departedAt: new Date(T('14:10')).toISOString(), vehicles: [expect.objectContaining({ name: 'Florian Musterstadt 1/44', crew: 1 })] });
    // A person without vehicle is listed too, and counted in the personnel position.
    expect(view.reports[0].personnel).toHaveLength(2);
    expect(view.reports[0].personnel).toEqual(expect.arrayContaining([expect.objectContaining({ vehicle: 'Florian Musterstadt 1/44', standby: false }), expect.objectContaining({ vehicle: '', standby: false })]));
    expect((notice.positions as { kind: string; persons: number }[]).find((p) => p.kind === 'personnel')).toMatchObject({ persons: 2 });

    // The same view for the worklist, without a notice.
    const summary = (await get(`/cost-recovery/incidents/${incident.id}/summary`).expect(200)).body;
    expect(summary).toMatchObject({ dispatchNumber: '2026-779' });
    expect(summary.reports[0]).toMatchObject({ department: 'Abteilung Musterstadt', unit: null });
    expect(summary.reports[0].personnel).toHaveLength(2);
    await get('/cost-recovery/incidents/not-an-id/summary').expect(404);

    // The incident page lists the notice; a discarded draft makes room for a new one.
    expect((await get(`/cost-recovery/incidents/${incident.id}/notices`).expect(200)).body).toEqual([expect.objectContaining({ id: notice.id, status: 'draft' })]);
    await post(`/cost-recovery/notices/${notice.id}/cancel`, { reason: 'Nicht erlassen' }).expect(409);
    expect((await post(`/cost-recovery/notices/${notice.id}/discard`, {}).expect(200)).body.status).toBe('discarded');
    const candidate = ((await get('/cost-recovery/candidates?from=2026-01-01&to=2026-12-31').expect(200)).body as { incidentId: string; noticeId: string | null }[]).find((c) => c.incidentId === incident.id);
    expect(candidate?.noticeId).toBeNull();
    const draft = (await post('/cost-recovery/notices', { incidentId: incident.id }).expect(201)).body as { id: string; number: string };

    // A draft can also be deleted: it disappears, and the next notice may take its number.
    await test.http.delete(`/api/cost-recovery/notices/${draft.id}`).set('Cookie', admin).set(UI).expect(204);
    await get(`/cost-recovery/notices/${draft.id}`).expect(404);
    expect((await get(`/cost-recovery/incidents/${incident.id}/notices`).expect(200)).body.map((n: { id: string }) => n.id)).not.toContain(draft.id);
    // Discarded, submitted or issued notices stay.
    expect((await test.http.delete(`/api/cost-recovery/notices/${notice.id}`).set('Cookie', admin).set(UI).expect(409)).body.code).toBe('cost-recovery.notDraft');
    expect((await post('/cost-recovery/notices', { incidentId: incident.id }).expect(201)).body.number).toBe(draft.number);
  });

  it('offers preset reasons in the cost-recovery settings and accepts preset and custom reasons', async () => {
    const stored = (await get('/core/settings/cost-recovery.general').expect(200)).body;
    expect(stored.chargeableReasons.length).toBeGreaterThanOrEqual(5);
    expect(stored.chargeableReasons[0]).toEqual({ de: expect.any(String), en: expect.any(String) });
    const settings = stored;
    const reasons = [{ de: 'Brandsicherheitswache', en: 'Fire watch' }, { de: 'Verursacher bekannt', en: 'Responsible party known' }];
    expect((await put('/core/settings/cost-recovery.general', { ...settings, chargeableReasons: reasons }).expect(200)).body.chargeableReasons).toEqual(reasons);
    expect((await get('/core/settings/cost-recovery.general').expect(200)).body.chargeableReasons).toEqual(reasons);
    const entry = { de: 'Grund', en: 'Reason' };
    await put('/core/settings/cost-recovery.general', { ...settings, chargeableReasons: Array.from({ length: 31 }, () => entry) }).expect(400);
    await put('/core/settings/cost-recovery.general', { ...settings, chargeableReasons: [{ de: 'x'.repeat(201), en: 'ok' }] }).expect(400);
    await put('/core/settings/cost-recovery.general', { ...settings, chargeableReasons: [{ de: '', en: 'ok' }] }).expect(400);
    expect((await get('/core/settings/cost-recovery.general').expect(200)).body.chargeableReasons).toEqual(reasons);

    // The stored reason is plain text: a preset text and an own text work alike, an empty one is refused.
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-782', alarmKeyword: 'B-BMA', alarmedAt: T('19:00'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    await assess(incident.id, reasons[0]!.de).expect(200);
    expect((await get(`/cost-recovery/incidents/${incident.id}/assessment`).expect(200)).body.reason).toBe('Brandsicherheitswache');
    await assess(incident.id, 'Eigene Begründung des Bescheid-Erstellers').expect(200);
    expect((await get(`/cost-recovery/incidents/${incident.id}/assessment`).expect(200)).body.reason).toBe('Eigene Begründung des Bescheid-Erstellers');
    await assess(incident.id, '  ').expect(400);
    await put('/core/settings/cost-recovery.general', { ...settings, chargeableReasons: stored.chargeableReasons }).expect(200);
  });

  it('sets the legal ground only together with a chargeable assessment of an existing incident', async () => {
    expect((await assess('01a16846-0000-7000-8000-0000000000aa', 'Verursacher bekannt', { offenseKey: 'intent' }).expect(404)).body.code).toBe('cost-recovery.unknownIncident');
    const plain = (await post('/incidents/incidents', { dispatchNumber: '2026-781', alarmKeyword: 'B-BMA', alarmedAt: T('18:00'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    expect((await put(`/cost-recovery/incidents/${plain.id}/assessment`, { chargeable: false, offenseKey: 'intent' }).expect(409)).body.code).toBe('cost-recovery.notChargeable');
    await assess(plain.id, 'Verursacher bekannt', { offenseKey: 'intent' }).expect(200);
    expect((await get(`/cost-recovery/incidents/${plain.id}/assessment`).expect(200)).body.offenseKey).toBe('intent');
    // Clearing the legal ground is possible; without `offenseKey` it stays as it is.
    await assess(plain.id, 'Verursacher bekannt').expect(200);
    expect((await get(`/cost-recovery/incidents/${plain.id}/assessment`).expect(200)).body.offenseKey).toBe('intent');
    await assess(plain.id, 'Verursacher bekannt', { offenseKey: null }).expect(200);
    expect((await get(`/cost-recovery/incidents/${plain.id}/assessment`).expect(200)).body.offenseKey).toBeNull();
  });

  it('keeps reasoned deviations when recalculating and enforces the four-eyes principle on edits in review', async () => {
    const incident = (await post('/incidents/incidents', { dispatchNumber: '2026-780', alarmKeyword: 'B-BMA', alarmedAt: T('16:00'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    ids.fourEyesReport = incident.reports[0].id;
    await put(`/incidents/reports/${ids.fourEyesReport}`, {
      version: (await get(`/incidents/reports/${ids.fourEyesReport}`).expect(200)).body.version,
      times: { alarmedAt: T('16:00'), departedAt: T('16:04'), returnedAt: T('16:50') },
      situation: 'BMA', actions: 'Erkundung', incidentCommander: 'Jonas Test',
      personnel: [{ guestName: 'Gast Nachbarwehr', vehicleId: ids.lf }],
      vehicles: [{ vehicleId: ids.lf }],
      involvedParties: [{ role: 'owner', name: 'Muster GmbH', street: 'Industriestraße 4', postalCode: '12345', city: 'Musterstadt' }],
    }).expect(200);
    await falseAlarm(incident.id);
    const notice = (await post('/cost-recovery/notices', { incidentId: incident.id, chargeableReason: 'Täuschungsalarm' }).expect(201)).body;
    ids.fourEyes = notice.id;
    // A report with only guests: no personnel position, but the guests are counted for the notice.
    expect(notice.guestsNotCharged).toBe(1);
    expect(notice.positions.filter((p: { kind: string }) => p.kind === 'personnel')).toEqual([]);

    // "als MTW" with a reason stays when the calculation of the vehicle is unchanged.
    const positions = notice.positions.map((p: { kind: string; quantity: number }) => (p.kind === 'vehicle' ? { ...p, category: 'mtw', rate: 34, amount: p.quantity * 34, reason: 'Nur Mannschaftstransport' } : p));
    await put(`/cost-recovery/notices/${notice.id}`, body(notice, { positions })).expect(200);
    const recalculated = (await post(`/cost-recovery/notices/${notice.id}/recalculate`, {}).expect(200)).body;
    expect(recalculated.positions.find((p: { kind: string }) => p.kind === 'vehicle')).toMatchObject({ category: 'mtw', rate: 34, reason: 'Nur Mannschaftstransport' });

    await releaseForBilling(ids.fourEyesReport);
    await post(`/cost-recovery/notices/${notice.id}/submit`, {}).expect(200);
    await configure({ fourEyes: true });
    // The treasury adds its cash reference: no change of the content.
    const review = (await get(`/cost-recovery/notices/${notice.id}`).expect(200)).body;
    const withReference = (await put(`/cost-recovery/notices/${notice.id}`, body(review, { cashReference: 'KZ-4780' }), treasurer).expect(200)).body;
    expect(withReference.lastEditedById).toBeNull();
    // A change of the content in review: whoever made it cannot issue, the submitter neither.
    const edited = (await put(`/cost-recovery/notices/${notice.id}`, body(withReference, { reasoning: `${withReference.reasoning} Ergänzt.` }), treasurer).expect(200)).body;
    expect(edited.lastEditedBy).toBe('Kasse');
    expect((await post(`/cost-recovery/notices/${notice.id}/issue`, {}, treasurer).expect(403)).body.code).toBe('cost-recovery.fourEyes');
    await post(`/cost-recovery/notices/${notice.id}/issue`, {}).expect(403);
    // Back to the draft and submitted again by the editor: the other person issues.
    await post(`/cost-recovery/notices/${notice.id}/return`, {}).expect(200);
    await post(`/cost-recovery/notices/${notice.id}/submit`, {}, treasurer).expect(200);
    const issued = (await post(`/cost-recovery/notices/${notice.id}/issue`, {}).expect(200)).body;
    await configure({ fourEyes: false });
    expect(issued).toMatchObject({ status: 'issued', issuedBy: 'Admin', lastEditedById: null });
  });

  it('reminds with a new term, counts duplicate payments consistently and hands over paid notices', async () => {
    const id = ids.fourEyes;
    await test.sql(`update cost_recovery.notice set due_on = '2026-01-31' where id = '${id}'`);
    await post(`/cost-recovery/notices/${id}/reminders`, {}).expect(200);
    // After the reminder the new term applies: not overdue, no second reminder, no task.
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body.overdue).toBe(false);
    expect((await post(`/cost-recovery/notices/${id}/reminders`, {}).expect(409)).body.code).toBe('cost-recovery.notOverdue');
    const tasks = async () => ((await get(`/core/tasks?asOf=${today}`).expect(200)).body as { kind: string; title: { de: string }; subject: { id: string } }[]).filter((t) => t.subject.id === id);
    expect(await tasks()).toEqual([]);
    await test.sql(`update cost_recovery.notice set reminders = jsonb_set(reminders, '{0,dueOn}', '"2026-02-15"') where id = '${id}'`);
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body.overdue).toBe(true);
    expect(await tasks()).toEqual([expect.objectContaining({ kind: 'cost-recovery-overdue', title: expect.objectContaining({ de: 'Kostenbescheid trotz Zahlungserinnerung offen' }) })]);

    // Two instalments of the same amount on one day: booked both, in the preview as in the import.
    const notice = (await get(`/cost-recovery/notices/${id}`).expect(200)).body;
    const file = `Aktenzeichen;Datum;Betrag\n${notice.number};${germanToday};10\n${notice.number};${germanToday};10,00\n`;
    const preview = await importPayments(file, 'preview');
    expect(preview.counts).toMatchObject({ update: 2, unchanged: 0 });
    expect(preview.rows[1]!.messages.map((m) => m.code)).toContain('cost-recovery.import.repeated');
    expect((await importPayments(file)).counts).toMatchObject({ update: 2, unchanged: 0 });
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body.paid).toBe(20);
    // Imported again: nothing is booked twice, and the rows say why.
    const again = await importPayments(file);
    expect(again.counts).toMatchObject({ update: 0, unchanged: 2 });
    expect(again.rows.map((r) => r.messages.map((m) => m.code))).toEqual([['cost-recovery.import.alreadyRecorded'], ['cost-recovery.import.alreadyRecorded']]);
    await importPayments(`Aktenzeichen;Datum\n${notice.number};${germanToday}\n`);
    const paid = (await get(`/cost-recovery/notices/${id}`).expect(200)).body;
    expect(paid).toMatchObject({ status: 'paid', balance: 0 });

    // Paid before the handover: the treasury still gets the claim, once.
    const handover = await post('/cost-recovery/export/hand-over', {}).expect(200);
    expect(handover.text).toContain(`;${notice.number};Sollstellung`);
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body).toMatchObject({ status: 'paid', handedOverAt: expect.any(String) });
    expect((await post('/cost-recovery/export/hand-over', {}).expect(200)).text).not.toContain(notice.number);
  });

  it('allows objection, amendment and cancellation of paid notices and asks the treasury to refund overpayments', async () => {
    const id = ids.fourEyes;
    const original = (await get(`/cost-recovery/notices/${id}`).expect(200)).body;
    // An objection against a paid notice; rejected, it is paid again.
    expect((await post(`/cost-recovery/notices/${id}/objection`, { date: today, result: 'pending', note: '' }).expect(200)).body.status).toBe('objection');
    expect((await post(`/cost-recovery/notices/${id}/objection`, { date: today, result: 'rejected', note: '' }).expect(200)).body.status).toBe('paid');

    // A lower amendment of a paid notice: the payments carry over, 10 € are overpaid.
    const amendment = (await post(`/cost-recovery/notices/${id}/amend`, {}).expect(201)).body;
    const positions = amendment.positions.map((p: { amount: number }, i: number) => (i === 0 ? { ...p, amount: p.amount - 10, reason: 'Kürzere Einsatzzeit' } : p));
    await put(`/cost-recovery/notices/${amendment.id}`, body(amendment, { positions })).expect(200);
    await post(`/cost-recovery/notices/${amendment.id}/submit`, {}).expect(200);
    const issued = (await post(`/cost-recovery/notices/${amendment.id}/issue`, {}).expect(200)).body;
    expect(issued).toMatchObject({ status: 'paid', balance: -10, refundDue: 10 });
    expect((await get(`/cost-recovery/notices/${amendment.id}/pdf`).buffer(true).expect(200)).body.subarray(0, 4).toString()).toBe('%PDF');
    expect((await get(`/cost-recovery/notices/${id}`).expect(200)).body).toMatchObject({ status: 'amended', balance: 0, refundDue: 0 });
    // Also the amendment cancelled earlier with a payment of 50 € has something to refund.
    const refunds = (await get('/cost-recovery/notices?refund=true').expect(200)).body as { id: string; refundDue: number }[];
    expect(refunds.map((n) => n.id)).toContain(amendment.id);
    expect(refunds.every((n) => n.refundDue > 0)).toBe(true);
    const refundTask = async () => ((await get(`/core/tasks?asOf=${today}`).expect(200)).body as { kind: string; subject: { id: string } }[]).filter((t) => t.kind === 'cost-recovery-refund' && t.subject.id === amendment.id);
    expect(await refundTask()).toHaveLength(1);
    expect((await post(`/cost-recovery/notices/${amendment.id}/refunds`, { date: today, amount: 20 }).expect(400)).body.code).toBe('cost-recovery.refundTooHigh');
    const refunded = (await post(`/cost-recovery/notices/${amendment.id}/refunds`, { date: today, amount: 10 }).expect(200)).body;
    expect(refunded).toMatchObject({ status: 'paid', balance: 0, refundDue: 0 });
    expect(await refundTask()).toEqual([]);

    // Cancelled before it was handed over: the treasury knows the original, so the cancellation refers to it.
    const cancelled = (await post(`/cost-recovery/notices/${amendment.id}/cancel`, { reason: 'Verzicht' }).expect(200)).body;
    expect(cancelled).toMatchObject({ status: 'cancelled', refundDue: issued.total, balance: -issued.total });
    const report = await post('/cost-recovery/export/hand-over', {}).expect(200);
    expect(report.text).toContain(`;${amendment.number};Aufhebung;${original.number};-${original.total.toFixed(2).replace('.', ',')}`);

    const audit = (await get('/core/audit?action=cost-recovery.').expect(200)).body as { action: string; details: { noticeId?: string; number?: string }; references: Record<string, { label: unknown; to?: string }> }[];
    const actions = new Set(audit.map((e) => e.action));
    // The audit log names the notice by its number and links it.
    const issuedEntry = audit.find((e) => e.action === 'cost-recovery.notice-issued')!;
    expect(issuedEntry.references[issuedEntry.details.noticeId!]).toEqual({ kind: 'cost-recovery.notice', label: issuedEntry.details.number, to: `/cost-recovery/notices/${issuedEntry.details.noticeId}` });
    for (const action of ['cost-recovery.notice-submitted', 'cost-recovery.notice-issued', 'cost-recovery.notice-cancelled', 'cost-recovery.notice-discarded', 'cost-recovery.amendment-created', 'cost-recovery.payment-recorded', 'cost-recovery.payment-reversed', 'cost-recovery.refund-recorded', 'cost-recovery.handover-exported', 'cost-recovery.payments-imported']) {
      expect(actions).toContain(action);
    }
  });
});
