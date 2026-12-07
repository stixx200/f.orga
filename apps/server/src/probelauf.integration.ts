import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { VWV_2022_RULES } from '@forga/promotions-contracts';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { EntityManager } from '@mikro-orm/core';
import { ADMIN, setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Cases found by comparing the Rust server with the Nest server on a copy of production data. They run against both
 * servers (`FORGA_TEST_BACKEND=rust` for Rust).
 */
let test: TestApp;
let admin: string;

const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const day = (offset: number) => new Intl.DateTimeFormat('en-CA', { timeZone: 'Europe/Berlin' }).format(new Date(Date.now() + offset * 86_400_000));
const ids: Record<string, string> = {};
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);

beforeAll(async () => {
  process.env.FORGA_PUBLIC_URL = 'https://forga.example.org';
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  await post('/incidents/keywords/templates/bw', {}).expect(201);
  await post('/training/types/templates/bw', {}).expect(201);
  ids.musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.ahornfeld = (await post('/masterdata/departments', { name: 'Abteilung Ahornfeld', shortName: 'Ahornfeld', type: 'operational' }).expect(201)).body.id;
});

afterAll(async () => {
  delete process.env.FORGA_PUBLIC_URL;
  await test?.app.close();
});

describe('role templates', () => {
  it('equals the templates of the module manifests (the Rust copy is a snapshot)', async () => {
    const templates = (await get('/core/roles/templates').expect(200)).body as { key: string; permissions: string[]; permissionsAllDepartments: string[] }[];
    const snapshot = JSON.parse(readFileSync(resolve(__dirname, '../../../rust/crates/forga-core/src/role_templates.json'), 'utf8')) as typeof templates;
    const shape = (list: typeof templates) => list.map((t) => ({ key: t.key, permissions: t.permissions.toSorted(), all: t.permissionsAllDepartments.toSorted() })).toSorted((a, b) => a.key.localeCompare(b.key));
    expect(shape(snapshot)).toEqual(shape(templates));
  });
});

describe('cookie policy', () => {
  it('takes the address from the setting brigade.publicUrl before FORGA_PUBLIC_URL', async () => {
    // Environment says https, the setting says http: Nest uses the setting, so cookies are not Secure.
    await put('/core/settings/brigade', { name: 'FF Test', publicUrl: 'http://localhost:3000' }).expect(200);
    expect((await get('/core/security/status').expect(200)).body).toMatchObject({ publicUrlHttps: false, secureCookies: false });
    const login = await test.http.post('/api/core/login').set(UI).send(ADMIN);
    expect(String(login.headers['set-cookie'])).not.toMatch(/;\s*Secure/i);
    await put('/core/settings/brigade', { name: 'FF Test', publicUrl: 'https://forga.intern' }).expect(200);
    expect((await get('/core/security/status').expect(200)).body).toMatchObject({ publicUrlHttps: true, secureCookies: true });
    const secure = await test.http.post('/api/core/login').set(UI).send(ADMIN);
    expect(String(secure.headers['set-cookie'])).toMatch(/;\s*Secure/i);
  });
});

const make = async (designation: string, departmentId: string) => (await post('/masterdata/vehicles', { designation, vehicleType: 'lf-20', departmentId }).expect(201)).body as { id: string };
const vehicleNames = async (query: string) => ((await get(`/masterdata/vehicles${query}`).expect(200)).body as { designation: string }[]).map((v) => v.designation);
const person = async (firstName: string, memberships: object[]) =>
  (await post('/masterdata/persons', { firstName, lastName: 'Probe', status: 'active', joinedOn: '2015-01-01', memberships }).expect(201)).body.id as string;
const paulPerson = async (lastName: string) =>
  (await post('/masterdata/persons', { firstName: 'Paul', lastName, status: 'active', memberships: [{ departmentId: ids.musterstadt, from: '2015-01-01', primary: true }] }).expect(201)).body.id as string;

describe('vehicles', () => {
  it('hides retired vehicles unless asked and filters by department', async () => {
    const lf = await make('LF 20', ids.musterstadt);
    const old = await make('LF 16 alt', ids.musterstadt);
    const other = await make('MTW', ids.ahornfeld);
    await put(`/masterdata/vehicles/${old.id}`, { designation: 'LF 16 alt', vehicleType: 'lf-20', departmentId: ids.musterstadt, status: 'retired', version: 1 }).expect(200);
    expect(await vehicleNames('')).toEqual(['LF 20', 'MTW']);
    expect(await vehicleNames('?includeRetired=true')).toEqual(['LF 16 alt', 'LF 20', 'MTW']);
    expect(await vehicleNames(`?departmentId=${ids.ahornfeld}`)).toEqual(['MTW']);
    expect(await vehicleNames(`?departmentId=${ids.musterstadt}&includeRetired=true`)).toEqual(['LF 16 alt', 'LF 20']);
    ids.lf = lf.id;
    expect(other.id).toBeTruthy();
  });
});

describe('persons', () => {
  it('lists each valid qualification once and ignores future ranks, qualifications and memberships', async () => {
    const a = await person('Anna', [{ departmentId: ids.musterstadt, from: '2015-01-01', primary: true }, { departmentId: ids.ahornfeld, from: day(30) }]);
    await post(`/masterdata/persons/${a}/qualifications`, { qualification: 'breathing-apparatus', acquiredOn: '2020-01-01' }).expect(201);
    await post(`/masterdata/persons/${a}/qualifications`, { qualification: 'breathing-apparatus', acquiredOn: '2022-01-01' }).expect(201);
    await post(`/masterdata/persons/${a}/qualifications`, { qualification: 'machinist', acquiredOn: day(10) }).expect(201);
    await post(`/masterdata/persons/${a}/qualifications`, { qualification: 'radio-operator', acquiredOn: '2018-01-01', validUntil: '2019-01-01' }).expect(201);
    await post(`/masterdata/persons/${a}/ranks`, { rank: 'fm', since: '2016-01-01', notes: '' }).expect(201);
    await post(`/masterdata/persons/${a}/ranks`, { rank: 'ofm', since: day(20), notes: '' }).expect(201);
    // A person who has left keeps the departments of the former memberships.
    const gone = await person('Gustav', [{ departmentId: ids.ahornfeld, from: '2015-01-01', primary: true }]);
    await post(`/masterdata/persons/${gone}/leave`, { leftOn: day(-1), exitReason: 'relocation' }).expect(201);
    const list = (await get('/masterdata/persons?includeLeft=true').expect(200)).body as { id: string; qualifications: string[]; rank: string | null; departmentIds: string[]; primaryDepartmentId: string | null }[];
    const anna = list.find((p) => p.id === a)!;
    expect(anna).toMatchObject({ qualifications: ['breathing-apparatus'], rank: 'fm', departmentIds: [ids.musterstadt], primaryDepartmentId: ids.musterstadt });
    expect(list.find((p) => p.id === gone)).toMatchObject({ departmentIds: [ids.ahornfeld], primaryDepartmentId: null });
    ids.anna = a;
  });
});

describe('lists', () => {
  it('prints these lists in landscape', async () => {
    const lists = (await get('/core/lists').expect(200)).body as { id: string; orientation: string }[];
    for (const key of ['masterdata.complete', 'respiratory-protection.fitness', 'respiratory-protection.missing-this-year', 'training.schedule']) {
      expect(lists.find((l) => l.id === key)?.orientation, key).toBe('landscape');
    }
  });
});

describe('privacy', () => {
  it('shows only the known fields of the controller and the access areas of the modules', async () => {
    // Old keys in the stored setting (e.g. from an earlier version) are dropped when the register is built.
    await test.app.get(EntityManager).fork().getConnection().execute(
      `insert into "core"."setting" ("section", "value") values ('privacy.contacts', '{"controller":{"name":"Stadt Musterstadt","address":"Markt 1","representedBy":"OB","email":"info@example.org","phone":"123","website":"https://example.org"}}'::jsonb)
       on conflict ("section") do update set "value" = excluded."value"`,
    );
    const register = (await get('/privacy/register').expect(200)).body;
    expect(register.controller).toEqual({ name: 'Stadt Musterstadt', address: 'Markt 1', representedBy: 'OB' });
    expect(register.dpo).toEqual({ name: '', address: '', email: '', phone: '' });
    const areas = ((await get('/privacy/access-log/filters').expect(200)).body.areas as { key: string }[]).map((a) => a.key);
    expect(areas).toEqual(expect.arrayContaining(['incidents.export', 'masterdata.lists', 'core.export']));
  });
});

describe('cost recovery', () => {
  it('does not suggest a legal ground for a fire watch in the list of candidates', async () => {
    const incident = (await post('/incidents/incidents', {
      dispatchNumber: '2026-901', alarmKeyword: 'BSW', alarmedAt: `${day(-3)}T10:00:00.000Z`,
      location: { street: 'Stadthalle', houseNumber: '1', postalCode: '12345', city: 'Musterstadt', district: 'Musterstadt', object: 'Stadthalle' }, departmentIds: [ids.musterstadt],
    }).expect(201)).body;
    await put(`/incidents/incidents/${incident.id}/costs`, { chargeable: true, chargeableReason: 'Brandsicherheitswache' }).expect(200);
    const candidates = (await get(`/cost-recovery/candidates?from=${day(-30)}&to=${day(1)}`).expect(200)).body as { incidentId: string; suggestedOffense: string | null }[];
    expect(candidates.find((c) => c.incidentId === incident.id)).toMatchObject({ suggestedOffense: null });
  });
});

describe('promotions', () => {
  it('gives a person without rank the date of joining as "rankSince"', async () => {
    await put('/core/settings/promotions.general', { rules: VWV_2022_RULES, previewMonths: 3, certificatePlace: 'Musterstadt', certificateSigner: 'Der Kommandant' }).expect(200);
    const id = (await post('/masterdata/persons', { firstName: 'Rang', lastName: 'Los', status: 'active', joinedOn: '2019-05-01', memberships: [{ departmentId: ids.musterstadt, from: '2019-05-01', primary: true }] }).expect(201)).body.id as string;
    const candidates = (await get('/promotions/candidates').expect(200)).body as { personId: string; rank: string | null; rankSince: string | null }[];
    const mine = candidates.find((c) => c.personId === id);
    // Whether such a person is a candidate at all is the rule set's decision; if listed, the date is the joining date.
    if (mine) expect(mine).toMatchObject({ rankSince: '2019-05-01' });
  });
});

describe('compensation', () => {
  it('sorts the annual totals by name like the Nest server (umlauts with their base letter)', async () => {
    for (const lastName of ['Zander', 'Ärmel', 'Adler']) {
      const personId = await paulPerson(lastName);
      await post('/compensation/items', { personId, kind: 'expenses', date: `${new Date().getFullYear()}-02-01`, label: 'Fahrt', amount: 10, reason: 'Probe' }).expect(201);
    }
    const names = ((await get('/compensation/year-totals').expect(200)).body as { name: string }[]).map((t) => t.name);
    expect(names).toEqual(['Adler, Paul', 'Ärmel, Paul', 'Zander, Paul']);
  });
});

describe('training sessions', () => {
  it('cuts the list at 1000 sessions in the same order on both servers (ties on the start broken by id)', async () => {
    const em = test.app.get(EntityManager).fork();
    const start = new Date(Date.UTC(2031, 0, 1, 8, 0, 0)).toISOString();
    const first = (await post('/training/sessions', { type: 'exercise', title: 'Übung', startsAt: start, endsAt: new Date(Date.parse(start) + 7_200_000).toISOString(), departmentIds: [ids.musterstadt] }).expect(201)).body as { id: string };
    const columns = (await em.getConnection().execute(`select column_name from information_schema.columns where table_schema = 'training' and table_name = 'session'`)) as { column_name: string }[];
    const names = columns.map((c) => c.column_name);
    const list = names.map((n) => `"${n}"`).join(', ');
    const values = names.map((n) => (n === 'id' ? 'gen_random_uuid()' : n === 'starts_at' ? `s."starts_at" + (g / 3) * interval '1 hour'` : n === 'ends_at' ? `s."ends_at" + (g / 3) * interval '1 hour'` : `s."${n}"`)).join(', ');
    // 1100 more sessions, three on each start: the cut at 1000 falls inside a group of equal starts.
    await em.getConnection().execute(`insert into "training"."session" (${list}) select ${values} from "training"."session" s, generate_series(1, 1100) g where s."id" = '${first.id}'`);
    const expected = ((await em.getConnection().execute(`select "id" from "training"."session" order by "starts_at" asc, "id" asc limit 1000`)) as { id: string }[]).map((r) => r.id);
    const listed = ((await get('/training/sessions').expect(200)).body as { id: string }[]).map((s) => s.id);
    expect(listed).toHaveLength(1000);
    expect(listed).toEqual(expected);
  });
});

type Explained = { condition: { type: string; keys?: string[] }; met: boolean; metOn: string | null; children?: Explained[] };
const leavesOf = (e: Explained): Explained[] => (e.children ? e.children.flatMap(leavesOf) : [e]);

describe('promotions: facts of the career', () => {
  it('counts every qualification entry, also expired ones, from its earliest date', async () => {
    await put('/core/settings/promotions.general', { rules: VWV_2022_RULES, previewMonths: 3, certificatePlace: 'Musterstadt', certificateSigner: 'Der Kommandant' }).expect(200);
    const id = await person('Lisa', [{ departmentId: ids.musterstadt, from: '2015-01-01', primary: true }]);
    await post(`/masterdata/persons/${id}/ranks`, { rank: 'fm', since: '2020-01-01', notes: '' }).expect(201);
    // The later entry comes first; the earlier one expired: the earliest date counts, expired or not.
    await post(`/masterdata/persons/${id}/qualifications`, { qualification: 'truppmann-2', acquiredOn: '2023-05-01' }).expect(201);
    await post(`/masterdata/persons/${id}/qualifications`, { qualification: 'truppmann-2', acquiredOn: '2021-01-01', validUntil: '2022-01-01' }).expect(201);
    const candidate = ((await get('/promotions/candidates?on=2026-10-24').expect(200)).body as { personId: string; explanation: Explained; missing: Explained[] }[]).find((c) => c.personId === id)!;
    const leaf = leavesOf(candidate.explanation).find((l) => l.condition.type === 'qualification' && l.condition.keys?.includes('truppmann-2'));
    expect(leaf).toMatchObject({ met: true, metOn: '2021-01-01' });
    for (const missing of candidate.missing) expect(missing.met).toBe(false);
  });
});

describe('training attendance', () => {
  it('lists the attendance of a session in the order of the entries (id), not by person', async () => {
    const em = test.app.get(EntityManager).fork();
    const start = new Date(Date.UTC(2025, 0, 7, 8, 0, 0)).toISOString();
    const session = (await post('/training/sessions', { type: 'exercise', title: 'Reihenfolge', startsAt: start, endsAt: new Date(Date.parse(start) + 7_200_000).toISOString(), departmentIds: [ids.musterstadt] }).expect(201)).body as { id: string };
    const people = [await paulPerson('Zeta'), await paulPerson('Alpha'), await paulPerson('Mitte')];
    await put(`/training/sessions/${session.id}/attendance`, people.map((personId) => ({ personId, status: 'present' }))).expect(200);
    const expected = ((await em.getConnection().execute(`select "person_id" from "training"."attendance" where "session_id" = '${session.id}' order by "id" asc`)) as { person_id: string }[]).map((r) => r.person_id);
    expect(expected).toHaveLength(3);
    const detail = (await get(`/training/sessions/${session.id}`).expect(200)).body as { attendance: { personId: string }[] };
    expect(detail.attendance.map((a) => a.personId)).toEqual(expected);
    const listed = ((await get(`/training/sessions?from=2025-01-07&to=2025-01-08`).expect(200)).body as { id: string; attendance: { personId: string }[] }[]).find((x) => x.id === session.id)!;
    expect(listed.attendance.map((a) => a.personId)).toEqual(expected);
  });
});

describe('ranks of a person', () => {
  it('takes the last of equal dates for the career and the first for the list; a future rank counts for the career only', async () => {
    const rank = (id: string, name: string, since: string) => post(`/masterdata/persons/${id}/ranks`, { rank: name, since, notes: '' }).expect(201);
    const tie = await person('Gleich', [{ departmentId: ids.musterstadt, from: '2015-01-01', primary: true }]);
    await rank(tie, 'fm', '2018-01-01');
    await rank(tie, 'ofm', '2020-01-01');
    await rank(tie, 'hfm', '2020-01-01');
    const later = await person('Spaeter', [{ departmentId: ids.musterstadt, from: '2015-01-01', primary: true }]);
    await rank(later, 'fm', '2018-01-01');
    await rank(later, 'ofm', day(5 * 365));
    const list = (await get('/masterdata/persons').expect(200)).body as { id: string; rank: string | null }[];
    expect(list.find((p) => p.id === tie)?.rank).toBe('ofm');
    expect(list.find((p) => p.id === later)?.rank).toBe('fm');
    const candidates = (await get('/promotions/candidates').expect(200)).body as { personId: string; rank: string | null }[];
    // Whether a person is a candidate is up to the rules; if listed, the career rank is the last entry.
    const tieCandidate = candidates.find((c) => c.personId === tie);
    if (tieCandidate) expect(tieCandidate.rank).toBe('hfm');
    const laterCandidate = candidates.find((c) => c.personId === later);
    if (laterCandidate) expect(laterCandidate.rank).toBe('ofm');
  });
});
