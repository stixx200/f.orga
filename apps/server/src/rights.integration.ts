import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest';
import { ADMIN, setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Rights that must hold for every backend (Nest and Rust): injured persons stay hidden when reading and printing a
 * report, the test system refuses real person imports, permissions of a deactivated module are not granted, and the
 * reader of a report may not edit the statistics.
 */
let test: TestApp;
let admin: string;
let reader: string;
const ids: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const inDays = (days: number, time = '19:00') => `${new Date(Date.now() + days * 86_400_000).toISOString().slice(0, 10)}T${time}:00+01:00`;

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  await post('/incidents/keywords/templates/bw', {}).expect(201);
  ids.musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.lf = (await post('/masterdata/vehicles', { designation: 'LF 20', vehicleType: 'lf-20', departmentId: ids.musterstadt }).expect(201)).body.id;
  ids.jonas = (await post('/masterdata/persons', { firstName: 'Jonas', lastName: 'Test', status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2020-01-01', primary: true }] }).expect(201)).body.id;
  const role = (await post('/core/roles', { name: 'Leser', permissions: ['incidents.reports.read'] }).expect(201)).body.id as string;
  await post('/core/users', { username: 'leser', displayName: 'Leser', password: 'auch-sehr-geheim', roles: [{ roleId: role, departmentId: ids.musterstadt }] }).expect(201);
  reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
});

afterEach(() => {
  delete process.env.FORGA_STAGE;
});

afterAll(() => test?.app.close());

describe('injured persons', () => {
  it('stay hidden for readers when the report is read, printed or exported', async () => {
    const incident = (await post('/incidents/incidents', { alarmKeyword: 'B1', alarmedAt: inDays(-1, '13:05'), departmentIds: [ids.musterstadt] }).expect(201)).body;
    ids.report = incident.reports[0].id;
    ids.incident = incident.id;
    const current = (await get(`/incidents/reports/${ids.report}`).expect(200)).body;
    await put(
      `/incidents/reports/${ids.report}`,
      { version: current.version, times: { alarmedAt: inDays(-1, '13:05'), returnedAt: inDays(-1, '15:50') }, personnel: [{ personId: ids.jonas, vehicleId: ids.lf, injured: true }] },
      admin,
    ).expect(200);

    const own = (await get(`/incidents/reports/${ids.report}`).expect(200)).body;
    expect(own.injuries).toEqual({ hidden: false, injured: 1, killed: 0, stepUpAvailable: false });
    const seen = (await get(`/incidents/reports/${ids.report}`, reader).expect(200)).body;
    expect(seen.injuries).toMatchObject({ hidden: true, injured: 1 });
    expect(seen.personnel.every((p: { injured: boolean }) => !p.injured)).toBe(true);
    await get(`/incidents/reports/${ids.report}/pdf`, reader).expect(200);
    // The full export names the injuries, so it is refused; the data protection friendly variants are not.
    await get(`/incidents/incidents/${ids.incident}/export?variant=full`, reader).expect(403);
    await get(`/incidents/incidents/${ids.incident}/export?variant=redacted`, reader).expect(200);
    // The statistics of the incident are read-only for a reader.
    expect((await get(`/incidents/incidents/${ids.incident}`, reader).expect(200)).body.statisticsEditable).toBe(false);
  });
});

describe('the test system', () => {
  it('refuses imports of real person data, but not demo data', async () => {
    const csv = 'Personalnummer;Vorname;Nachname;Abteilung\n9001;Paula;Demo;Abteilung Musterstadt\n';
    process.env.FORGA_STAGE = 'test';
    const upload = (await test.http.post('/api/core/imports').set('Cookie', admin).set(UI).attach('file', Buffer.from(csv, 'utf8'), 'personen.csv').expect(201)).body;
    const request = { profile: 'masterdata.persons', mapping: upload.suggestions['masterdata.persons'] };
    expect((await post(`/core/imports/${upload.id}/preview`, request).expect(403)).body.code).toBe('imports.lockedInTestStage');
    expect((await post(`/core/imports/${upload.id}/apply`, request).expect(403)).body.code).toBe('imports.lockedInTestStage');
  });
});

describe('deactivated modules', () => {
  it('grant none of their permissions while they are off', async () => {
    expect(Object.keys((await get('/core/session').expect(200)).body.permissions)).toContain('privacy.manage');
    await put('/core/modules/privacy', { active: false }).expect(200);
    try {
      expect(Object.keys((await get('/core/session').expect(200)).body.permissions)).not.toContain('privacy.manage');
    } finally {
      await put('/core/modules/privacy', { active: true }).expect(200);
    }
  });
});

describe('API tokens and the own consent', () => {
  it('cannot change the own consent', async () => {
    const created = await post('/core/tokens', { name: 'Datenschutz', scopes: ['privacy.consents'], recipient: 'Test', purpose: 'Test', expiresOn: new Date(Date.now() + 86_400_000 * 30).toISOString().slice(0, 10) });
    expect(created.status, JSON.stringify(created.body)).toBe(201);
    const response = await test.http.put('/api/privacy/me/consents/birthday-posting').set({ Authorization: `Bearer ${created.body.token}` }).send({ given: true });
    expect(response.status).toBe(403);
    expect(response.body.code).toBe('privacy.ownConsentOnly');
  });
});

void ADMIN;
