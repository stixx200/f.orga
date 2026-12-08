import { randomBytes } from 'node:crypto';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { DUTY_KIND_TEMPLATE, DUTY_OFFICER_ROSTER } from '@forga/duty-officer-contracts';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

const PROFILE = 'duty-officer.roster';
let test: TestApp;
let admin: string;
let server: Server;
/** Address of the local calendar server, with a secret token in path and query. */
let calendar: string;
/** What the local calendar server answers (the calendar of the day). */
let body = '';

const event = (uid: string, title: string, from: string, to: string) => ['BEGIN:VEVENT', `UID:${uid}`, `SUMMARY:${title}`, `DTSTART;VALUE=DATE:${from}`, `DTEND;VALUE=DATE:${to}`, 'END:VEVENT'];
const calendarOf = (...events: string[][]) => ['BEGIN:VCALENDAR', ...events.flat(), 'END:VCALENDAR'].join('\r\n');

const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const put = (path: string, payload: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(payload as object);
const post = (path: string, payload: unknown = {}, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(payload as object);
const schedule = (url?: string, extra: object = {}) => ({ url, enabled: true, rhythm: 'weekly', weekday: 1, hour: 6, ...extra });

beforeAll(async () => {
  server = createServer((req, res) => {
    if (req.url?.startsWith('/private-s3cr3t/evd.ics')) {
      res.writeHead(200, { 'content-type': 'text/calendar' });
      res.end(body);
    } else {
      res.writeHead(200, { 'content-type': 'text/html' });
      res.end('<html>no calendar</html>');
    }
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = (server.address() as AddressInfo).port;
  calendar = `webcal://127.0.0.1:${port}/private-s3cr3t/evd.ics?token=geheim`;
  process.env['FORGA_SECRET_KEY'] = randomBytes(32).toString('base64');
  process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'] = 'true';
  test = await startTestApp();
  admin = await setUp(test);
  await put('/core/settings/duty-officer.general', { reportRequired: true, dutyKinds: DUTY_KIND_TEMPLATE }).expect(200);
  const department = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  await post('/masterdata/persons', { firstName: 'Jonas', lastName: 'Test', status: 'active', memberships: [{ departmentId: department, from: '2020-01-01', primary: true }] }).expect(201);
});

afterAll(async () => {
  delete process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'];
  delete process.env['FORGA_SECRET_KEY'];
  await test?.app.close();
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

describe('scheduled calendar import', () => {
  it('lists the calendar capable profile without a schedule', async () => {
    const list = (await get('/core/imports/schedules').expect(200)).body;
    expect(list.canStore).toBe(true);
    expect(list.items).toEqual([expect.objectContaining({ profile: PROFILE, schedule: null, lastRun: null })]);
  });

  it('needs an address for a new schedule and validates the rhythm', async () => {
    expect((await put(`/core/imports/schedules/${PROFILE}`, schedule()).expect(400)).body.code).toBe('imports.schedule.addressRequired');
    expect((await put(`/core/imports/schedules/${PROFILE}`, schedule(calendar, { rhythm: 'monthly' })).expect(400)).body.code).toBe('imports.schedule.invalid');
    expect((await put(`/core/imports/schedules/${PROFILE}`, schedule(calendar, { hour: 24 })).expect(400)).body.code).toBe('imports.schedule.invalid');
    expect((await put(`/core/imports/schedules/${PROFILE}`, schedule('ftp://example.org/evd.ics')).expect(400)).body.code).toBe('imports.urlInvalid');
    await put('/core/imports/schedules/masterdata.persons', schedule(calendar)).expect(404);
  });

  it('saves the schedule and never sends the address back', async () => {
    const saved = (await put(`/core/imports/schedules/${PROFILE}`, schedule(calendar)).expect(200)).body;
    expect(saved.schedule).toMatchObject({ enabled: true, rhythm: 'weekly', weekday: 1, hour: 6, display: expect.stringMatching(/^http:\/\/127\.0\.0\.1:\d+\/…$/), nextRunAt: expect.any(String) });
    const list = JSON.stringify((await get('/core/imports/schedules').expect(200)).body);
    expect(list).not.toMatch(/s3cr3t|geheim/);
    // Without a new address the stored one stays.
    const changed = (await put(`/core/imports/schedules/${PROFILE}`, schedule(undefined, { rhythm: 'daily', hour: 5 })).expect(200)).body;
    expect(changed.schedule).toMatchObject({ rhythm: 'daily', hour: 5, display: saved.schedule.display });
  });

  it('runs the import now, reports unknown persons without stopping the other rows and leaves no address in the audit log', async () => {
    body = calendarOf(event('evd-1@kalender', 'EvD Jonas Test', '20261019', '20261026'), event('evd-2@kalender', 'EvD Unbekannt Fremder', '20261026', '20261102'));
    const run = (await post(`/core/imports/schedules/${PROFILE}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ trigger: 'manual', status: 'partial', counts: { create: 1, error: 1 } });
    expect(run.lastRun.errors).toEqual([expect.objectContaining({ code: 'duty-officer.unknownPerson', row: 3 })]);
    expect((await get('/duty-officer/roster?from=2026-10-01&to=2026-11-30').expect(200)).body).toHaveLength(1);

    body = calendarOf(event('evd-1@kalender', 'EvD Jonas Test', '20261019', '20261026'));
    const again = (await post(`/core/imports/schedules/${PROFILE}/run`).expect(200)).body;
    expect(again.lastRun).toMatchObject({ status: 'ok', counts: { create: 0, unchanged: 1, error: 0 }, errors: [] });

    const audit = JSON.stringify((await get('/core/audit').expect(200)).body);
    expect(audit).toContain('imports.schedule-saved');
    expect(audit).toContain('imports.applied');
    expect(audit).not.toMatch(/s3cr3t|geheim/);
    expect(JSON.stringify(again)).not.toMatch(/s3cr3t|geheim/);
  });

  it('records a failure when the address does not deliver a calendar', async () => {
    const other = calendar.replace('private-s3cr3t/evd.ics', 'other-s3cr3t/page.html');
    await put(`/core/imports/schedules/${PROFILE}`, schedule(other)).expect(200);
    const run = (await post(`/core/imports/schedules/${PROFILE}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'failed', errors: [{ code: 'imports.urlNotCalendar' }] });
    expect(JSON.stringify(run)).not.toMatch(/s3cr3t|geheim/);
  });

  it('is open only to holders of the profile right', async () => {
    const role = (await post('/core/roles', { name: 'Ohne Recht', permissions: ['duty-officer.read'] }).expect(201)).body;
    await post('/core/users', { username: 'leser', displayName: 'Leser', password: 'auch-sehr-geheim', roles: [{ roleId: role.id, departmentId: null }] }).expect(201);
    const reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
    await get('/core/imports/schedules', reader).expect(404);
    await put(`/core/imports/schedules/${PROFILE}`, schedule(calendar), reader).expect(404);
    await post(`/core/imports/schedules/${PROFILE}/run`, {}, reader).expect(404);
    const planner = (await post('/core/roles', { name: 'Dienstplan', permissions: [DUTY_OFFICER_ROSTER] }).expect(201)).body;
    await post('/core/users', { username: 'planer', displayName: 'Planer', password: 'auch-sehr-geheim', roles: [{ roleId: planner.id, departmentId: null }] }).expect(201);
    const manager = await test.login({ username: 'planer', password: 'auch-sehr-geheim' });
    expect((await get('/core/imports/schedules', manager).expect(200)).body.items).toHaveLength(1);
  });

  it('removes the schedule', async () => {
    await test.http.delete(`/api/core/imports/schedules/${PROFILE}`).set('Cookie', admin).set(UI).expect(204);
    expect((await get('/core/imports/schedules').expect(200)).body.items[0].schedule).toBeNull();
    expect((await post(`/core/imports/schedules/${PROFILE}/run`).expect(404)).body.code).toBe('imports.schedule.notFound');
  });
});
