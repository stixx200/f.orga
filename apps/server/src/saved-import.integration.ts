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

const event = (uid: string, title: string, from: string, to: string, description = '') => ['BEGIN:VEVENT', `UID:${uid}`, `SUMMARY:${title}`, `DTSTART;VALUE=DATE:${from}`, `DTEND;VALUE=DATE:${to}`, ...(description ? [`DESCRIPTION:${description}`] : []), 'END:VEVENT'];
/** Day `offset` days from today as `YYYYMMDD` (UTC; the roster counts entries that begin in the future). */
const day = (offset: number) => new Date(Date.now() + offset * 86_400_000).toISOString().slice(0, 10).replaceAll('-', '');
const evd = (uid: string, offset: number) => event(uid, 'EvD Jonas Test', day(offset), day(offset + 1));
const calendarOf = (...events: string[][]) => ['BEGIN:VCALENDAR', ...events.flat(), 'END:VCALENDAR'].join('\r\n');

const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const post = (path: string, payload: unknown = {}, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(payload as object);
const put = (path: string, payload: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(payload as object);
const MAPPING = { uid: 'UID', title: 'SUMMARY', from: 'DTSTART', to: 'DTEND', notes: 'DESCRIPTION' };
const definition = (name: string, extra: object = {}) => ({ name, profile: PROFILE, mapping: MAPPING, url: calendar, deleteMissing: false, ...extra });
const create = async (name: string, extra: object = {}) => (await post('/core/imports/saved', definition(name, extra)).expect(201)).body;
const uidsInRoster = async (prefix: string) =>
  (await test.sql<{ external_uid: string }>('select external_uid from duty_officer.duty_assignment where external_uid like ? order by external_uid', [`${prefix}%`])).map((r) => r.external_uid);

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
  await test?.close();
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

describe('saved calendar imports', () => {
  it('lists the calendar columns and the capable profile, without saved imports', async () => {
    const list = (await get('/core/imports/saved').expect(200)).body;
    expect(list).toMatchObject({ canStore: true, items: [], calendarColumns: ['UID', 'SUMMARY', 'DTSTART', 'DTEND', 'DESCRIPTION', 'LOCATION'] });
    expect(list.profiles).toEqual([expect.objectContaining({ profile: PROFILE, supportsDeletion: true, defaultMapping: expect.objectContaining({ title: 'SUMMARY' }) })]);
  });

  it('validates name, mapping, address and profile', async () => {
    expect((await post('/core/imports/saved', definition('  ')).expect(400)).body.code).toBe('imports.saved.invalidName');
    expect((await post('/core/imports/saved', definition('A', { mapping: { ...MAPPING, title: null } })).expect(400)).body.code).toBe('imports.requiredFieldUnmapped');
    expect((await post('/core/imports/saved', definition('A', { mapping: { ...MAPPING, title: 'NAME' } })).expect(400)).body.code).toBe('imports.unknownColumn');
    expect((await post('/core/imports/saved', definition('A', { url: undefined })).expect(400)).body.code).toBe('imports.schedule.addressRequired');
    expect((await post('/core/imports/saved', definition('A', { url: 'ftp://example.org/evd.ics' })).expect(400)).body.code).toBe('imports.urlInvalid');
    expect((await post('/core/imports/saved', definition('A', { schedule: { enabled: true, rhythm: 'monthly', weekday: 1, hour: 6 } })).expect(400)).body.code).toBe('imports.schedule.invalid');
    expect((await post('/core/imports/saved', definition('A', { schedule: { enabled: true, rhythm: 'daily', weekday: 1, hour: 24 } })).expect(400)).body.code).toBe('imports.schedule.invalid');
    await post('/core/imports/saved', definition('A', { profile: 'masterdata.persons' })).expect(404);
  });

  it('saves the import with mapping and schedule and never sends the address back', async () => {
    const saved = await create('Kalender EvD', { schedule: { enabled: true, rhythm: 'weekly', weekday: 1, hour: 6 } });
    expect(saved).toMatchObject({
      name: 'Kalender EvD', profile: PROFILE, mapping: MAPPING, deleteMissing: false, trackedEntries: 0,
      display: expect.stringMatching(/^http:\/\/127\.0\.0\.1:\d+\/…$/),
      schedule: { enabled: true, rhythm: 'weekly', weekday: 1, hour: 6, nextRunAt: expect.any(String) },
    });
    expect(JSON.stringify((await get('/core/imports/saved').expect(200)).body)).not.toMatch(/s3cr3t|geheim/);
    expect((await post('/core/imports/saved', definition('kalender evd')).expect(409)).body.code).toBe('imports.saved.nameTaken');
    // Without a new address the stored one stays; the schedule changes.
    const changed = (await put(`/core/imports/saved/${saved.id}`, { name: 'Kalender EvD', mapping: MAPPING, schedule: { enabled: false, rhythm: 'daily', weekday: 1, hour: 5 } }).expect(200)).body;
    expect(changed).toMatchObject({ display: saved.display, schedule: { enabled: false, rhythm: 'daily', hour: 5, nextRunAt: null } });
    await test.http.delete(`/api/core/imports/saved/${saved.id}`).set('Cookie', admin).set(UI).expect(204);
  });

  it('previews without writing, uses the saved mapping and shows what the calendar delivers', async () => {
    const saved = await create('Vorschau', { mapping: { ...MAPPING, title: 'DESCRIPTION' } });
    body = calendarOf(event('pv-1@kalender', 'Dienst', day(3), day(4), 'EvD Jonas Test'), event('pv-2@kalender', 'Dienst', day(4), day(5), 'EvD Unbekannt Fremder'));
    const preview = (await post(`/core/imports/saved/${saved.id}/preview`).expect(200)).body;
    expect(preview).toMatchObject({ dryRun: true, counts: { create: 1, error: 1 }, eventCount: 2, sync: { supported: true, enabled: false, refused: null } });
    expect(preview.sample[0]).toMatchObject({ UID: 'pv-1@kalender', SUMMARY: 'Dienst', DESCRIPTION: 'EvD Jonas Test' });
    expect(await uidsInRoster('pv-')).toEqual([]);
    expect((await get('/core/imports/saved').expect(200)).body.items.find((i: { id: string }) => i.id === saved.id).lastRun).toBeNull();
    const run = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ trigger: 'manual', status: 'partial', counts: { create: 1, error: 1 }, errors: [expect.objectContaining({ code: 'duty-officer.unknownPerson', row: 3 })] });
    expect(run.trackedEntries).toBe(1);
    expect(await uidsInRoster('pv-')).toEqual(['pv-1@kalender']);
  });

  it('keeps removed events by default and leaves no address in audit log or results', async () => {
    const saved = await create('Behalten');
    body = calendarOf(evd('keep-1@kalender', 3), evd('keep-2@kalender', 4), evd('keep-3@kalender', 5));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    body = calendarOf(evd('keep-1@kalender', 3), evd('keep-2@kalender', 4));
    const run = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'ok', counts: { unchanged: 2 } });
    expect(await uidsInRoster('keep-')).toHaveLength(3);
    const audit = JSON.stringify((await get('/core/audit').expect(200)).body);
    expect(audit).toContain('imports.saved-import-created');
    expect(audit).toContain('imports.applied');
    expect(audit).not.toMatch(/s3cr3t|geheim/);
    expect(JSON.stringify(run)).not.toMatch(/s3cr3t|geheim/);
  });

  it('deletes only what this import delivered and the calendar no longer lists, never entries made by hand', async () => {
    const saved = await create('Löschen', { deleteMissing: true });
    // An entry of another source (own UID) and one made by hand (no UID): neither is tracked by this import.
    const [{ id: person }] = await test.sql<{ id: string }>('select id::text from masterdata.person limit 1');
    for (const uid of ['del-foreign@kalender', null]) {
      await test.sql(`insert into duty_officer.duty_assignment (id, person_id, kind, "from", "to", notes, external_uid, version)
        values (gen_random_uuid(), ?, ?, now() + interval '6 days', now() + interval '7 days', '', ?, 1)`, [person, DUTY_KIND_TEMPLATE[0].key, uid]);
    }
    body = calendarOf(evd('del-1@kalender', 3), evd('del-2@kalender', 4), evd('del-3@kalender', 5));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    expect((await get('/core/imports/saved').expect(200)).body.items.find((i: { id: string }) => i.id === saved.id).trackedEntries).toBe(3);
    body = calendarOf(evd('del-1@kalender', 3), evd('del-2@kalender', 4));
    const preview = (await post(`/core/imports/saved/${saved.id}/preview`).expect(200)).body;
    expect(preview).toMatchObject({ counts: { unchanged: 2, delete: 1 }, sync: { enabled: true, refused: null, candidates: [expect.objectContaining({ uid: 'del-3@kalender' })] } });
    expect(preview.rows.filter((r: { action: string }) => r.action === 'delete')).toHaveLength(1);
    expect(await uidsInRoster('del-')).toHaveLength(4);
    const run = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'ok', counts: { delete: 1, unchanged: 2 } });
    expect(await uidsInRoster('del-')).toEqual(['del-1@kalender', 'del-2@kalender', 'del-foreign@kalender']);
    expect((await test.sql('select 1 from duty_officer.duty_assignment where external_uid is null')).length).toBe(1);
    const audit = (await get('/core/audit').expect(200)).body;
    expect(JSON.stringify(audit)).toContain('del-3@kalender');
    expect(JSON.stringify(audit)).not.toContain('Jonas');
  });

  it('refuses to delete from an empty or broken calendar', async () => {
    const saved = await create('Leer', { deleteMissing: true });
    body = calendarOf(evd('emp-1@kalender', 3), evd('emp-2@kalender', 4));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    body = calendarOf();
    const run = (await post(`/core/imports/saved/${saved.id}/run`, { confirmDeletions: true }).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'partial', errors: [expect.objectContaining({ code: 'imports.sync.emptyFeed' })] });
    expect(await uidsInRoster('emp-')).toHaveLength(2);
  });

  it('keeps entries before the first event of the calendar', async () => {
    const saved = await create('Fenster', { deleteMissing: true });
    body = calendarOf(evd('win-1@kalender', 3), evd('win-2@kalender', 10), evd('win-3@kalender', 20));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    // The calendar now starts on day 20: the earlier entries are outside what it covers.
    body = calendarOf(evd('win-3@kalender', 20));
    const run = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'ok' });
    expect(await uidsInRoster('win-')).toHaveLength(3);
  });

  it('refuses a large deletion unless a manual run confirms it', async () => {
    const saved = await create('Viele', { deleteMissing: true });
    const all = Array.from({ length: 10 }, (_, i) => evd(`many-${i}@kalender`, 3 + i));
    body = calendarOf(...all);
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    body = calendarOf(all[0]);
    const scheduledLike = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(scheduledLike.lastRun).toMatchObject({ status: 'partial', errors: [expect.objectContaining({ code: 'imports.sync.tooManyDeletions', params: { count: 9, limit: 5 } })] });
    expect(await uidsInRoster('many-')).toHaveLength(10);
    const preview = (await post(`/core/imports/saved/${saved.id}/preview`).expect(200)).body;
    expect(preview.sync).toMatchObject({ refused: { code: 'imports.sync.tooManyDeletions' } });
    expect(preview.sync.candidates).toHaveLength(9);
    const confirmed = (await post(`/core/imports/saved/${saved.id}/run`, { confirmDeletions: true }).expect(200)).body;
    expect(confirmed.lastRun).toMatchObject({ status: 'ok', counts: { delete: 9 } });
    expect(await uidsInRoster('many-')).toEqual(['many-0@kalender']);
  });

  it('keeps an entry that was changed in f.orga after the import', async () => {
    const saved = await create('Geändert', { deleteMissing: true });
    body = calendarOf(evd('edit-1@kalender', 3), evd('edit-2@kalender', 4), evd('edit-3@kalender', 5));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    await test.sql(`update duty_officer.duty_assignment set version = version + 1 where external_uid = 'edit-3@kalender'`);
    body = calendarOf(evd('edit-1@kalender', 3), evd('edit-2@kalender', 4));
    await post(`/core/imports/saved/${saved.id}/run`).expect(200);
    expect(await uidsInRoster('edit-')).toHaveLength(3);
  });

  it('records a failure when the address does not deliver a calendar', async () => {
    const other = calendar.replace('private-s3cr3t/evd.ics', 'other-s3cr3t/page.html');
    const saved = await create('Falsche Adresse', { url: other });
    const run = (await post(`/core/imports/saved/${saved.id}/run`).expect(200)).body;
    expect(run.lastRun).toMatchObject({ status: 'failed', errors: [{ code: 'imports.urlNotCalendar' }] });
    expect(JSON.stringify(run)).not.toMatch(/s3cr3t|geheim/);
    expect((await post(`/core/imports/saved/${saved.id}/preview`).expect(400)).body.code).toBe('imports.urlNotCalendar');
  });

  it('is open only to holders of the profile right', async () => {
    const saved = await create('Rechte');
    const role = (await post('/core/roles', { name: 'Ohne Recht', permissions: ['duty-officer.read'] }).expect(201)).body;
    await post('/core/users', { username: 'leser', displayName: 'Leser', password: 'auch-sehr-geheim', roles: [{ roleId: role.id, departmentId: null }] }).expect(201);
    const reader = await test.login({ username: 'leser', password: 'auch-sehr-geheim' });
    await get('/core/imports/saved', reader).expect(404);
    await post('/core/imports/saved', definition('Fremd'), reader).expect(404);
    await put(`/core/imports/saved/${saved.id}`, { name: 'x', mapping: MAPPING }, reader).expect(404);
    await post(`/core/imports/saved/${saved.id}/preview`, {}, reader).expect(404);
    await post(`/core/imports/saved/${saved.id}/run`, {}, reader).expect(404);
    const planner = (await post('/core/roles', { name: 'Dienstplan', permissions: [DUTY_OFFICER_ROSTER] }).expect(201)).body;
    await post('/core/users', { username: 'planer', displayName: 'Planer', password: 'auch-sehr-geheim', roles: [{ roleId: planner.id, departmentId: null }] }).expect(201);
    const manager = await test.login({ username: 'planer', password: 'auch-sehr-geheim' });
    expect((await get('/core/imports/saved', manager).expect(200)).body.items.length).toBeGreaterThan(0);
  });

  it('removes a saved import with its followed entries and keeps the delivered duties', async () => {
    const [{ id }] = (await get('/core/imports/saved').expect(200)).body.items.filter((i: { name: string }) => i.name === 'Behalten');
    await test.http.delete(`/api/core/imports/saved/${id}`).set('Cookie', admin).set(UI).expect(204);
    expect((await test.sql('select 1 from core.saved_import_entry where saved_import_id = ?', [id])).length).toBe(0);
    expect(await uidsInRoster('keep-')).toHaveLength(3);
    expect((await post(`/core/imports/saved/${id}/run`).expect(404)).body.code).toBe('imports.saved.notFound');
  });
});
