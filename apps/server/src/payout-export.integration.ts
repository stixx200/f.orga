import { randomBytes } from 'node:crypto';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { CompensationSettings, DEFAULT_PAYOUT_EXPORT_PROFILES, PAYOUT_EXPORT_SOURCES, type PayoutExportPreview, type PayoutExportProfile } from '@forga/compensation-contracts';
import { INCIDENTS_EVENTS, type ReportReleasedEvent } from '@forga/incidents-contracts';
import { strFromU8, unzipSync } from 'fflate';
import { findAnywhere, leaveLongAgo } from './testing/erasure/seed';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Payout accounts (bank account or business partner account) and the configurable payout export of a run.
 * All names, numbers and accounts are made up.
 */
let test: TestApp;
let admin: string;
let member: string;
const ids: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const binary = async (path: string) => {
  const response = await get(path).buffer(true).parse((res, done) => {
    const chunks: Buffer[] = [];
    res.on('data', (c: Buffer) => chunks.push(c));
    res.on('end', () => done(null, Buffer.concat(chunks)));
  });
  return response;
};

const released = (personnel: { personId: string; amount: number }[]): ReportReleasedEvent => ({
  reportId: '01a16846-0000-7000-8000-00000000d001', incidentId: '01a16846-0000-7000-8000-00000000d002', departmentId: ids.north, unit: null, level: 'compensation',
  alarmedAt: '2026-03-10T13:00:00Z', dispatchNumber: '2026-777', reportNumber: '2026-001', alarmKeyword: 'B2', compensationKind: 'incident',
  personnel: personnel.map((p) => ({
    personId: p.personId, vehicleId: null, breathingApparatus: false, breathingMinutes: null, chemicalSuit: false, breathingDevice: null, from: '2026-03-10T13:00:00Z', to: '2026-03-10T15:30:00Z',
    hours: 3, rate: 15, amount: p.amount, duringWorkingHours: false, lossOfEarnings: false,
  })),
  vehicleIds: [],
});

const customRow = (name: string, iban: string, amount: string, cents: string, cost: string) => `${name};${iban};${amount};${cents};2026-07-14;"Entsch\u00e4digung ""Eins\u00e4tze""; 1. Halbjahr 2026";44312000;${cost}`;

/** The tests of a run build on each other: fail with a clear message when an earlier step did not happen. */
const need = (...keys: string[]) => {
  for (const key of keys) if (!ids[key]) throw new Error(`Earlier test did not run or failed: "${key}" is missing (the tests of this file depend on each other)`);
};

const HEADER = 'Vorname\tName\tVertrag\tGeschäftspartner\tBeschreibung\tBetrag\tNettofälligkeit\tHV\tTV\tPositionstext\tZ\tSteuer\tSteuerbetrag\tSK-BK\tSachkonto\tKostenstelle\tAuftrag';

beforeAll(async () => {
  process.env['FORGA_SECRET_KEY'] = randomBytes(32).toString('base64');
  test = await startTestApp();
  admin = await setUp(test);
  ids.north = (await post('/masterdata/departments', { name: 'Abteilung Nord', shortName: 'Nord', type: 'operational' }).expect(201)).body.id;
  ids.south = (await post('/masterdata/departments', { name: 'Abteilung Süd', shortName: 'Süd', type: 'operational' }).expect(201)).body.id;
  const person = async (firstName: string, departmentId: string, bank: object | undefined) =>
    (await post('/masterdata/persons', { firstName, lastName: 'Muster', status: 'active', ...(bank ? { bank } : {}), memberships: [{ departmentId, from: '2020-01-01', primary: true }] }).expect(201)).body.id as string;
  ids.anna = await person('Anna', ids.north, { iban: '', accountHolder: '', businessPartner: '1000000001', contractAccount: '2000000001' });
  ids.bernd = await person('Bernd', ids.north, { iban: 'DE02120300000000202051', accountHolder: '' });
  ids.carla = await person('Carla', ids.south, undefined);
  ids.dora = await person('Dora', ids.south, { iban: '', accountHolder: '', businessPartner: '1000000004', contractAccount: '' });
  // The fixture itself is checked first: a wrong setup should not show up as a failure of a later test.
  for (const id of [ids.anna, ids.bernd, ids.carla, ids.dora]) expect(id).toMatch(/^[0-9a-f-]{36}$/);
  expect((await get(`/masterdata/persons/${ids.anna}`).expect(200)).body.bank).toMatchObject({ businessPartner: '1000000001' });

  const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
  await post('/core/users', { username: 'mitglied', displayName: 'Mitglied', password: 'auch-sehr-geheim', roles: [{ roleId: roles.find((r) => r.templateKey === 'member')!.id, departmentId: ids.north }] }).expect(201);
  member = await test.login({ username: 'mitglied', password: 'auch-sehr-geheim' });
});

afterAll(async () => {
  await test?.close();
  delete process.env['FORGA_SECRET_KEY'];
});

const personBody = async (bank: object) => {
  const person = (await get(`/masterdata/persons/${ids.bernd}`).expect(200)).body;
  const { id: _i, version, sensitiveHidden: _h, anonymizedAt: _a, memberships: _m, qualifications: _q, ranks: _r, honors: _o, offices: _f, restPeriods: _p, status: _s, ...fields } = person;
  return { ...fields, version, bank };
};

describe('payout accounts of a person', () => {
  it('stores a business partner account next to the bank account fields', async () => {
    const anna = (await get(`/masterdata/persons/${ids.anna}`).expect(200)).body;
    expect(anna.bank).toMatchObject({ iban: '', businessPartner: '1000000001', contractAccount: '2000000001' });
    // Persons created without a payout account read with empty fields.
    expect((await get(`/masterdata/persons/${ids.carla}`).expect(200)).body.bank).toMatchObject({ iban: '', businessPartner: '', contractAccount: '' });
  });

  it('refuses both kinds at once and malformed numbers', async () => {
    const both = await put(`/masterdata/persons/${ids.bernd}`, await personBody({ iban: 'DE02120300000000202051', accountHolder: '', businessPartner: '1000000009' })).expect(400);
    expect(both.body).toMatchObject({ code: 'validation.failed', issues: [expect.objectContaining({ path: 'bank.businessPartner' })] });
    const bad = await put(`/masterdata/persons/${ids.bernd}`, await personBody({ iban: '', accountHolder: '', contractAccount: 'no spaces!' })).expect(400);
    expect((bad.body.issues as { path: string }[]).map((i) => i.path)).toContain('bank.contractAccount');
    const sign = await put(`/masterdata/persons/${ids.bernd}`, await personBody({ iban: '', accountHolder: '', businessPartner: '-1234' })).expect(400);
    expect(sign.body.issues).toEqual([expect.objectContaining({ path: 'bank.businessPartner' })]);
    const contractOnly = await put(`/masterdata/persons/${ids.bernd}`, await personBody({ iban: '', accountHolder: '', contractAccount: '2000000009' })).expect(400);
    expect(contractOnly.body.issues).toEqual([expect.objectContaining({ path: 'bank.businessPartner' })]);
    const long = await put(`/masterdata/persons/${ids.bernd}`, await personBody({ iban: '', accountHolder: '', businessPartner: '1'.repeat(21) })).expect(400);
    expect(long.body.issues).toEqual([expect.objectContaining({ path: 'bank.businessPartner' })]);
  });

  it('keeps the account numbers as sensitive as the IBAN', async () => {
    const role = await post('/core/roles', { name: 'Leser Test', permissions: ['masterdata.persons.read'] }).expect(201);
    await post('/core/users', { username: 'leser', displayName: 'Leser', password: 'auch-sehr-geheim', roles: [{ roleId: role.body.id, departmentId: ids.north }] }).expect(201);
    const reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
    const asReader = await get(`/masterdata/persons/${ids.anna}`, reader).expect(200);
    expect(asReader.body.sensitiveHidden).toBe(true);
    expect(asReader.body).not.toHaveProperty('bank');
    expect(JSON.stringify(asReader.body)).not.toContain('1000000001');
    const history = await test.http.get(`/api/core/history/masterdata.person/${ids.anna}`).set('Cookie', admin).expect(200);
    expect(JSON.stringify(history.body)).toContain('1000000001');
    const masked = await test.http.get(`/api/core/history/masterdata.person/${ids.anna}`).set('Cookie', reader).expect(200);
    expect(JSON.stringify(masked.body)).not.toContain('1000000001');
  });

  it('keeps the business partner account when a member saves the own contact data', async () => {
    const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
    await post('/core/users', { username: 'anna', displayName: 'Anna Muster', password: 'auch-sehr-geheim', personId: ids.anna, roles: [{ roleId: roles.find((r) => r.templateKey === 'member')!.id, departmentId: ids.north }] }).expect(201);
    const cookie = await test.login({ username: 'anna', password: 'auch-sehr-geheim' });
    const me = (await get('/masterdata/me', cookie).expect(200)).body;
    await put('/masterdata/me', { version: me.version, street: 'Hauptstraße 1', postalCode: '12345', city: 'Musterstadt', phonePrivate: '', phoneMobile: '', phoneWork: '', email: '', bank: { iban: '', accountHolder: '' } }, cookie).expect(200);
    expect((await get(`/masterdata/persons/${ids.anna}`).expect(200)).body.bank).toMatchObject({ businessPartner: '1000000001', contractAccount: '2000000001' });
    // An own IBAN does not replace the account the administration keeps: refused, nothing changes.
    const again = (await get('/masterdata/me', cookie).expect(200)).body;
    const refused = await put('/masterdata/me', { version: again.version, street: 'Hauptstraße 1', postalCode: '12345', city: 'Musterstadt', phonePrivate: '', phoneMobile: '', phoneWork: '', email: '', bank: { iban: 'DE02500105170137075030', accountHolder: '' } }, cookie).expect(409);
    expect(refused.body.code).toBe('masterdata.payoutAccountManaged');
    expect((await get(`/masterdata/persons/${ids.anna}`).expect(200)).body.bank).toMatchObject({ iban: '', businessPartner: '1000000001', contractAccount: '2000000001' });
  });
});

describe('payout accounts of a person (administration)', () => {
  it('can switch a person to another kind of account', async () => {
    const person = (await get(`/masterdata/persons/${ids.anna}`).expect(200)).body;
    const { id: _i, version, sensitiveHidden: _h, anonymizedAt: _a, memberships: _m, qualifications: _q, ranks: _r, honors: _o, offices: _f, restPeriods: _p, status: _s, ...fields } = person;
    await put(`/masterdata/persons/${ids.anna}`, { ...fields, version, bank: { iban: 'DE02500105170137075030', accountHolder: '', businessPartner: '', contractAccount: '' } }).expect(200);
    expect((await get(`/masterdata/persons/${ids.anna}`).expect(200)).body.bank).toMatchObject({ iban: 'DE02500105170137075030', businessPartner: '' });
    // Back to the business partner account for the export tests.
    const back = (await get(`/masterdata/persons/${ids.anna}`).expect(200)).body;
    await put(`/masterdata/persons/${ids.anna}`, { ...fields, version: back.version, bank: { iban: '', accountHolder: '', businessPartner: '1000000001', contractAccount: '2000000001' } }).expect(200);
  });
});

describe('export profiles in the settings', () => {
  it('loads old settings without profiles with the built-in profile (TypeScript and Rust agree)', async () => {
    const stored = (await get('/core/settings/compensation.general').expect(200)).body ?? {};
    expect(stored.exportProfiles).toEqual(DEFAULT_PAYOUT_EXPORT_PROFILES);
    expect(CompensationSettings.parse(stored).exportProfiles).toEqual(DEFAULT_PAYOUT_EXPORT_PROFILES);
    expect(DEFAULT_PAYOUT_EXPORT_PROFILES[0]!.columns).toHaveLength(17);
  });

  it('validates profiles on save', async () => {
    const settings = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    const base = DEFAULT_PAYOUT_EXPORT_PROFILES[0]!;
    const paths = async (profile: unknown) => ((await put('/core/settings/compensation.general', { ...settings, exportProfiles: [profile] }).expect(400)).body.issues as { path: string }[]).map((i) => i.path);
    expect(await paths({ ...base, columns: [{ header: 'x', source: 'nope', value: '', lookup: null }] })).toContain('exportProfiles.0.columns.0.source');
    expect(await paths({ ...base, format: { ...base.format, delimiter: '|' } })).toContain('exportProfiles.0.format.delimiter');
    expect(await paths({ ...base, options: { ...base.options, grouping: 'weekly' } })).toContain('exportProfiles.0.options.grouping');
    expect(await paths({ ...base, columns: [{ header: 'x', source: 'glAccount', value: '', lookup: { by: 'color', entries: [] } }] })).toContain('exportProfiles.0.columns.0.lookup.by');
    expect(await paths({ ...base, columns: [{ header: 'x', source: 'positionText', value: 'Aufwand {kindd}', lookup: null }] })).toContain('exportProfiles.0.columns.0.value');
  });
});

describe('payout export of a run', () => {
  it('lists a person without any account and the export needs a closed run', async () => {
    await test.events.publish(INCIDENTS_EVENTS.reportReleased, released([
      { personId: ids.anna, amount: 45 },
      { personId: ids.bernd, amount: 45 },
      { personId: ids.carla, amount: 45 },
      { personId: ids.dora, amount: 30 },
    ]));
    const run = (await post('/compensation/runs', { from: '2026-01-01', to: '2026-06-30' }).expect(201)).body;
    ids.run = run.id;
    // Only Carla has no account at all; the business partner accounts are accounts.
    const noAccount = (run.problems as { code: string; personId: string }[]).filter((p) => p.code === 'no-iban').map((p) => p.personId);
    expect(noAccount).toEqual([ids.carla]);
    expect(run.partnerPayees.toSorted()).toEqual(['Anna Muster', 'Dora Muster']);
    await get(`/compensation/runs/${run.id}/export?profile=business-partner`).expect(409);
    expect((await post(`/compensation/runs/${run.id}/close`, {}).expect(409)).body).toMatchObject({ code: 'compensation.ibanMissing', names: ['Carla Muster'] });
    const closed = (await post(`/compensation/runs/${run.id}/close`, { acceptMissingIban: true }).expect(200)).body;
    expect(closed.withoutIban).toEqual(['Carla Muster']);
  });

  it('previews the default profile and names the persons left out', async () => {
    need('run');
    const profiles = (await get('/compensation/export-profiles').expect(200)).body;
    expect(profiles).toEqual([{ key: 'business-partner', name: 'SAP Geschäftspartner', kind: 'csv', accountKind: 'business-partner' }]);
    const preview = (await get(`/compensation/runs/${ids.run}/export/preview?profile=business-partner`).expect(200)).body as PayoutExportPreview;
    expect(preview.columns.join('\t')).toBe(HEADER);
    expect(preview).toMatchObject({ rowCount: 2, persons: 2, sample: 'run' });
    expect(preview.leftOut.map((l) => [l.name, l.reason]).toSorted()).toEqual([['Muster, Bernd', 'bank-account'], ['Muster, Carla', 'other-payment']]);
    await get('/compensation/runs/' + ids.run + '/export/preview?profile=unknown').expect(404);
  });

  it('exports the default profile: exact header and one row per person and kind', async () => {
    need('run');
    const response = await get(`/compensation/runs/${ids.run}/export?profile=business-partner`).buffer(true).expect(200);
    expect(response.headers['content-type']).toContain('text/csv');
    expect(response.headers['content-disposition']).toBe('attachment; filename="Auszahlung_2026-01_business-partner.txt"');
    expect(response.headers['x-forga-left-out']).toBe('2');
    const lines = (response.text as string).split('\r\n');
    expect(lines[0]).toBe(HEADER);
    expect(lines.slice(1)).toEqual([
      'Anna\tMuster\t2000000001\t1000000001\t\t45,00\t\t\t\tAufwandsentsch. Einsätze 1. Halbjahr 2026\t\t\t\t\t\t\t',
      'Dora\tMuster\t\t1000000004\t\t30,00\t\t\t\tAufwandsentsch. Einsätze 1. Halbjahr 2026\t\t\t\t\t\t\t',
      '',
    ]);
    // No BOM, no personal data of the persons left out.
    expect((response.text as string).charCodeAt(0)).not.toBe(0xfeff);
    expect(response.text).not.toContain('Bernd');
    expect(response.text).not.toContain('Carla');
    expect(lines[1]!.split('\t')).toHaveLength(17);
  });

  it('writes audit entries without personal data', async () => {
    need('run');
    const entries = ((await get('/core/audit?action=compensation.run-exported').expect(200)).body as { details: Record<string, unknown> }[]).filter((e) => e.details['runId'] === ids.run && e.details['profile'] === 'business-partner');
    expect(entries).toHaveLength(1);
    expect(entries[0]!.details).toEqual({ runId: ids.run, number: '2026-01', profile: 'business-partner', rows: 2, persons: 2, leftOut: 2 });
    // The preview of real data is logged too.
    const previews = ((await get('/core/audit?action=compensation.run-export-previewed').expect(200)).body as { details: Record<string, unknown> }[]).filter((e) => e.details['runId'] === ids.run);
    expect(previews.length).toBeGreaterThan(0);
    for (const entry of [...entries, ...previews]) {
      expect(JSON.stringify(entry)).not.toContain('Anna');
      expect(JSON.stringify(entry)).not.toContain('1000000001');
    }
  });

  it('leaves the persons with a business partner account out of the SEPA files', async () => {
    need('run');
    const config = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    await put('/core/settings/compensation.general', { ...config, payer: { name: 'Stadt Musterstadt', iban: 'DE02500105170137075030', bic: '' } }).expect(200);
    const csv = await get(`/compensation/runs/${ids.run}/transfer.csv`).expect(200);
    expect(csv.text).toContain('Bernd Muster;DE02120300000000202051;45,00');
    expect(csv.text).not.toContain('Anna');
    expect(csv.text).not.toContain('Dora');
    expect(csv.headers['x-forga-left-out']).toBe('2');
    const xml = (await get(`/compensation/runs/${ids.run}/transfer.xml`).expect(200)).text;
    expect(xml).toContain('Bernd Muster');
    expect(xml).not.toContain('Anna');
  });

  it('needs the permission of the payout files', async () => {
    need('run');
    await get('/compensation/export-profiles', member).expect(403);
    await get(`/compensation/runs/${ids.run}/export?profile=business-partner`, member).expect(403);
    await get(`/compensation/runs/${ids.run}/export/preview?profile=business-partner`, member).expect(403);
    await post('/compensation/export-profiles/preview', { profile: DEFAULT_PAYOUT_EXPORT_PROFILES[0] }, member).expect(403);
  });

  it('renders an own profile: delimiter, encoding, due date, mapping tables and one row per item', async () => {
    need('run');
    const config = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    const custom: PayoutExportProfile = {
      key: 'accounting',
      name: 'Buchhaltung',
      format: { kind: 'csv', delimiter: ';', decimalSeparator: '.', dateFormat: 'YYYY-MM-DD', encoding: 'windows-1252', bom: false, header: true, lineEnding: 'lf' },
      options: { grouping: 'per-item', accountKind: 'any', dueDays: 14, language: 'de' },
      columns: [
        { header: 'Name', source: 'fullName', value: '', lookup: null },
        { header: 'Konto', source: 'iban', value: '', lookup: null },
        { header: 'Betrag', source: 'amount', value: '', lookup: null },
        { header: 'Cent', source: 'amountCents', value: '', lookup: null },
        { header: 'Fällig', source: 'dueDate', value: '', lookup: null },
        { header: 'Text', source: 'positionText', value: 'Entschädigung "{kind}"; {halfYear}', lookup: null },
        { header: 'Sachkonto', source: 'glAccount', value: '4000', lookup: { by: 'kind', entries: [{ key: 'incidents', value: '44312000' }] } },
        { header: 'Kostenstelle', source: 'costCenter', value: '', lookup: { by: 'department', entries: [{ key: ids.north, value: 'KST-N' }, { key: ids.south, value: 'KST-S' }] } },
      ],
    };
    expect(custom.columns.every((c) => c.source === 'empty' || PAYOUT_EXPORT_SOURCES.some((s) => s.key === c.source))).toBe(true);
    await put('/core/settings/compensation.general', { ...config, exportProfiles: [...config.exportProfiles, custom] }).expect(200);
    const response = await binary(`/compensation/runs/${ids.run}/export?profile=accounting`);
    expect(response.status).toBe(200);
    expect(response.headers['content-type']).toContain('windows-1252');
    expect(response.headers['content-disposition']).toContain('Auszahlung_2026-01_accounting.csv');
    // Windows-1252: every character is one byte (decoded as Latin-1 here); Carla has no account and is left out.
    const lines = Buffer.from(response.body as Buffer).toString('latin1').split('\n');
    expect(lines[0]).toBe('Name;Konto;Betrag;Cent;F\u00e4llig;Text;Sachkonto;Kostenstelle');
    expect(lines.slice(1)).toEqual([
      customRow('Anna Muster', '', '45.00', '4500', 'KST-N'),
      customRow('Bernd Muster', 'DE02120300000000202051', '45.00', '4500', 'KST-N'),
      // The department of a row is that of the item (here the department of the report), not the main department of the person.
      customRow('Dora Muster', '', '30.00', '3000', 'KST-N'),
      '',
    ]);
    expect(response.headers['x-forga-left-out']).toBe('1');
  });

  it('previews an unsaved profile with made-up rows only, without step-up and for the settings permission', async () => {
    const profile = { ...DEFAULT_PAYOUT_EXPORT_PROFILES[0], columns: [...DEFAULT_PAYOUT_EXPORT_PROFILES[0]!.columns, { header: 'IBAN', source: 'iban', value: '', lookup: null }] };
    const preview = (await post('/compensation/export-profiles/preview', { profile }).expect(200)).body as PayoutExportPreview;
    expect(preview.columns).toHaveLength(18);
    expect(preview.sample).toBe('synthetic');
    // Never a real person or account number, also in a run that is closed and approved.
    for (const name of ['Anna', 'Bernd', 'Carla', 'Dora', '1000000001', '2000000001', 'DE02120300000000202051']) expect(JSON.stringify(preview)).not.toContain(name);
    expect(preview.rows[0]!.join('\t')).toContain('Aufwandsentsch. Einsätze 1. Halbjahr 2026');
    const broken = await post('/compensation/export-profiles/preview', { profile: { ...profile, columns: [{ header: 'x', source: 'nope', value: '', lookup: null }] } }).expect(400);
    expect(broken.body.code).toBe('validation.failed');
    const typo = await post('/compensation/export-profiles/preview', { profile: { ...profile, columns: [{ header: 'x', source: 'positionText', value: '{kindd}', lookup: null }] } }).expect(400);
    expect(typo.body.issues).toEqual([expect.objectContaining({ code: 'unknown_placeholder' })]);
    // A session that is not confirmed with the second factor may use it too: only the settings permission counts.
    const unconfirmed = await test.login({ username: 'admin', password: 'sehr-geheim-123' }, { elevated: false });
    await test.http.post('/api/compensation/export-profiles/preview').set('Cookie', unconfirmed).set(UI).send({ profile }).expect(200);
  });

  it('refuses characters the character set cannot represent and warns in the preview', async () => {
    need('run');
    const config = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    const ansi: PayoutExportProfile = {
      key: 'ansi', name: 'ANSI', format: { kind: 'csv', delimiter: ';', decimalSeparator: ',', dateFormat: 'DD.MM.YYYY', encoding: 'windows-1252', bom: false, header: true, lineEnding: 'crlf' },
      options: { grouping: 'per-person', accountKind: 'business-partner', dueDays: null, language: 'de' },
      columns: [{ header: 'Ort', source: 'constant', value: 'Łódź', lookup: null }],
    };
    await put('/core/settings/compensation.general', { ...config, exportProfiles: [...config.exportProfiles, ansi] }).expect(200);
    const refused = await get(`/compensation/runs/${ids.run}/export?profile=ansi`).expect(422);
    expect(refused.body).toMatchObject({ code: 'compensation.exportCharacterUnsupported', character: 'Ł', column: 'Ort', row: 1 });
    const preview = (await get(`/compensation/runs/${ids.run}/export/preview?profile=ansi`).expect(200)).body as PayoutExportPreview;
    expect(preview.unsupportedCharacters).toEqual([{ character: 'Ł', column: 'Ort' }, { character: 'ź', column: 'Ort' }]);
    const unsupportedPreview = (await post('/compensation/export-profiles/preview', { profile: ansi }).expect(200)).body as PayoutExportPreview;
    expect(unsupportedPreview.unsupportedCharacters?.length).toBe(2);
    await put('/core/settings/compensation.general', { ...config, exportProfiles: config.exportProfiles }).expect(200);
  });

  it('exports XLSX with amounts as numbers with a number format and dates as date cells', async () => {
    need('run');
    const config = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    const base = DEFAULT_PAYOUT_EXPORT_PROFILES[0]!;
    const sheet: PayoutExportProfile = { ...base, key: 'sheet', name: 'Excel', format: { ...base.format, kind: 'xlsx' }, options: { ...base.options, dueDays: 14 } };
    await put('/core/settings/compensation.general', { ...config, exportProfiles: [...config.exportProfiles, sheet] }).expect(200);
    const response = await binary(`/compensation/runs/${ids.run}/export?profile=sheet`);
    expect(response.status).toBe(200);
    expect(response.headers['content-type']).toContain('spreadsheetml');
    const files = unzipSync(new Uint8Array(response.body as Buffer));
    const sheetXml = strFromU8(files['xl/worksheets/sheet1.xml']!);
    const styles = strFromU8(files['xl/styles.xml']!);
    expect(styles).toContain('#,##0.00');
    expect(styles).toContain('dd.mm.yyyy');
    // Account numbers stay text (leading zeros and long numbers survive), the amount is a number cell.
    expect(strFromU8(files['xl/sharedStrings.xml']!)).toContain('1000000001');
    expect(sheetXml).toContain('<v>45</v>');
    await put('/core/settings/compensation.general', { ...config, exportProfiles: config.exportProfiles }).expect(200);
  });

  it('keeps a person confirmed as paid another way out of the files, also with a business partner account entered later', async () => {
    need('run');
    // Carla had no account at closing and was confirmed as paid another way; now the administration enters one.
    const person = (await get(`/masterdata/persons/${ids.carla}`).expect(200)).body;
    const { id: _i, version, sensitiveHidden: _h, anonymizedAt: _a, memberships: _m, qualifications: _q, ranks: _r, honors: _o, offices: _f, restPeriods: _p, status: _s, ...fields } = person;
    await put(`/masterdata/persons/${ids.carla}`, { ...fields, version, bank: { iban: '', accountHolder: '', businessPartner: '1000000003', contractAccount: '' } }).expect(200);
    const preview = (await get(`/compensation/runs/${ids.run}/export/preview?profile=business-partner`).expect(200)).body as PayoutExportPreview;
    expect(preview.rowCount).toBe(2);
    expect(preview.leftOut).toContainEqual(expect.objectContaining({ name: 'Muster, Carla', reason: 'other-payment' }));
    const file = await get(`/compensation/runs/${ids.run}/export?profile=business-partner`).expect(200);
    expect(file.text).not.toContain('Carla');
    expect(file.text).not.toContain('1000000003');
    expect(file.headers['x-forga-left-out']).toBe('2');
    const sepa = await get(`/compensation/runs/${ids.run}/transfer.csv`).expect(200);
    expect(sepa.text).not.toContain('Carla');
    // Only Anna and Dora are paid by business partner account; Carla stays with the payout another way.
    expect(sepa.headers['x-forga-left-out']).toBe('2');
    expect((await get(`/compensation/runs/${ids.run}`).expect(200)).body.partnerPayees.toSorted()).toEqual(['Anna Muster', 'Dora Muster']);
  });

  it('needs the factual approval first when the settings require it', async () => {
    need('run');
    const config = CompensationSettings.parse((await get('/core/settings/compensation.general').expect(200)).body ?? {});
    await put('/core/settings/compensation.general', { ...config, factualApproval: true }).expect(200);
    expect((await get(`/compensation/runs/${ids.run}/export?profile=business-partner`).expect(409)).body.code).toBe('compensation.approvalMissing');
    expect((await get(`/compensation/runs/${ids.run}/export/preview?profile=business-partner`).expect(409)).body.code).toBe('compensation.approvalMissing');
  });
});

describe('payout accounts in the privacy tools', () => {
  it('describes the business partner account of the person and removes it on anonymisation', async () => {
    const report = await post('/privacy/access-reports', { personId: ids.dora, language: 'de', includeJson: true });
    expect([200, 201, 202]).toContain(report.status);
    const preview = JSON.stringify((await get(`/privacy/access-reports/preview?personId=${ids.dora}`).expect(200)).body);
    expect(preview).toContain('"key":"masterdata"');
    expect(await findAnywhere(test, ['1000000004'])).not.toEqual([]);
    await leaveLongAgo(test, ids.dora);
    await put('/core/settings/retention', { retention: { 'masterdata.person-file': { years: 10, action: 'anonymize' }, 'masterdata.person-core': { years: 10, action: 'anonymize' } } }).expect(200);
    await post('/core/retention/run', { dryRun: false }).expect(200);
    expect(await findAnywhere(test, ['1000000004'])).toEqual([]);
    const [row] = await test.sql<{ bank: unknown }>('select bank from masterdata.person where id = ?', [ids.dora]);
    expect(row!.bank).toBeNull();
  });
});
