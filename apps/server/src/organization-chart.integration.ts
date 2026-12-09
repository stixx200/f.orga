import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { applySuggestions, ChartImportResult, confirmFreeText, layoutChart, starterChart, type ChartDefinition } from '@forga/masterdata-contracts';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

let test: TestApp;
let admin: string;
let reader: string;
let commander: string;
const ids: Record<string, string> = {};

const md = (method: 'get' | 'post' | 'put' | 'delete', path: string, cookie = admin, body?: unknown) => {
  const request = test.http[method](`/api/masterdata/${path}`).set('Cookie', cookie).set(UI);
  return body === undefined ? request : request.send(body as object);
};
const core = (path: string, body: unknown) => test.http.post(`/api/core/${path}`).set('Cookie', admin).set(UI).send(body as object);

async function person(lastName: string, departmentId: string, extra: object = {}) {
  return (await md('post', 'persons', admin, { firstName: 'Test', lastName, status: 'active', memberships: [{ departmentId, from: '2020-01-01', primary: true }], ...extra }).expect(201)).body.id as string;
}
const addOffice = (personId: string, body: object) => md('post', `persons/${personId}/offices`, admin, body).expect(201);

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await md('post', 'catalog/templates/bw', admin, {}).expect(201);
  ids.a = (await md('post', 'departments', admin, { name: 'Abteilung Alpha', shortName: 'Alpha', type: 'operational' }).expect(201)).body.id;
  ids.b = (await md('post', 'departments', admin, { name: 'Abteilung Beta', shortName: 'Beta', type: 'operational' }).expect(201)).body.id;
  const roles = (await test.http.get('/api/core/roles').set('Cookie', admin)).body as { id: string; templateKey: string | null }[];
  const role = (key: string) => roles.find((r) => r.templateKey === key)!.id;
  await core('users', { username: 'reader', displayName: 'Reader', password: 'auch-sehr-geheim', roles: [{ roleId: role('member'), departmentId: ids.a }] }).expect(201);
  await core('users', { username: 'kdt', displayName: 'Kdt', password: 'auch-sehr-geheim', roles: [{ roleId: role('department-commander'), departmentId: ids.a }] }).expect(201);
  reader = await test.login({ username: 'reader', password: 'auch-sehr-geheim' });
  commander = await test.login({ username: 'kdt', password: 'auch-sehr-geheim' });
});

afterAll(() => test?.close());

const put = (definition: unknown) => md('put', 'organization-chart', admin, { definition });
const scene = (node: object) => ({ version: 1, kind: 'imported', scene: { width: 10, height: 10, nodes: [node], edges: [], legend: [] } });
const offices = [{ key: 'commander', name: { de: 'Kommandant', en: 'Commander' } }, { key: 'department-commander', name: { de: 'Abteilungskommandant', en: 'Department commander' } }];

describe('organization chart', () => {
  it('starts empty and is stored by a brigade-wide organization manager only', async () => {
    const empty = (await md('get', 'organization-chart').expect(200)).body;
    expect(empty).toMatchObject({ definition: null, assignments: [], canManage: true });

    const chart = starterChart(offices, [{ id: ids.a!, name: 'Abteilung Alpha', type: 'operational', parentId: null }, { id: ids.b!, name: 'Abteilung Beta', type: 'operational', parentId: null }]);
    await md('put', 'organization-chart', reader, { definition: chart }).expect(403);
    await md('put', 'organization-chart', commander, { definition: chart }).expect(403);
    const saved = await md('put', 'organization-chart', admin, { definition: chart }).expect(200);
    expect(saved.body.definition.kind).toBe('structured');
    expect((await md('get', 'organization-chart', reader).expect(200)).body).toMatchObject({ canManage: false, definition: { kind: 'structured' } });
    // The layout is computed from what the server stored.
    const stored = (await md('get', 'organization-chart').expect(200)).body.definition as ChartDefinition;
    expect(stored.kind === 'structured' && layoutChart(stored).nodes.length).toBeGreaterThan(4);
    // Not reachable through the generic settings API.
    await test.http.get('/api/core/settings/masterdata.organization-chart').set('Cookie', admin).expect(404);
  });

  it('refuses bad definitions', async () => {
    const base = starterChart(offices, []);
    expect((await put({ version: 1, kind: 'structured', groups: [], columns: [], rows: [], boxes: [{ id: 'b1', title: { de: 'X' }, group: '', parent: null, binding: { office: 'gibt-es-nicht', departmentId: null } }] }).expect(400)).body.code).toBe('orgchart.unknownOffice');
    await put({ ...base, boxes: [{ id: 'b1', title: { de: 'X' }, group: '', parent: null, binding: { office: 'commander', departmentId: '00000000-0000-0000-0000-000000000000' } }] }).expect(400);
    expect((await put({ version: 1, kind: 'imported', scene: { width: 1, height: 1, nodes: [{ id: 'n', kind: 'band', x: 0, y: 0, w: 1, h: 1, fill: 'url(x)', stroke: 'none', color: '#000' }], edges: [] } }).expect(400)).body.code).toBe('orgchart.invalidColor');
    await put({ version: 2, kind: 'structured' }).expect(400);
    // Shape and limits of the zod schema are enforced on the server too.
    await put({ version: 1, kind: 'structured' }).expect(400);
    await put({ ...base, rows: [{ id: 'r1', office: 'commander', group: 'x', scope: 'everywhere' }] }).expect(400);
    await put({ ...base, groups: [{ id: 'g', title: { de: 'x' }, color: 'crimson' }] }).expect(400);
    const ok = { id: 'n', kind: 'title', x: 0, y: 0, w: 10, h: 10, fill: '#ffffff', stroke: 'none', color: '#000000' };
    await put(scene(ok)).expect(200);
    await put(scene({ ...ok, w: -1 })).expect(400);
    await put(scene({ ...ok, fontSize: 999 })).expect(400);
    await put(scene({ ...ok, kind: 'script' })).expect(400);
    await put({ version: 1, kind: 'imported' }).expect(400);
    await put('nope').expect(400);
  });

  it('refuses a save based on an outdated version', async () => {
    const read = (await md('get', 'organization-chart').expect(200)).body as { version: number };
    const chart = starterChart(offices, []);
    await md('put', 'organization-chart', admin, { definition: chart, version: read.version + 5 }).expect(409);
    await md('put', 'organization-chart', admin, { definition: chart, version: read.version }).expect(200);
    expect(((await md('get', 'organization-chart').expect(200)).body as { version: number }).version).toBeGreaterThan(read.version);
  });

  it('resolves the current holders: period, department scope, brigade-wide and several holders', async () => {
    const anna = await person('Anna', ids.a!);
    const ben = await person('Ben', ids.a!);
    const cora = await person('Cora', ids.b!);
    const old = await person('Old', ids.a!);
    const left = await person('Gone', ids.a!);
    await addOffice(anna, { office: 'department-commander', departmentId: ids.a, from: '2020-01-01' });
    await addOffice(ben, { office: 'department-commander', departmentId: ids.a, from: '2021-01-01' });
    await addOffice(cora, { office: 'department-commander', departmentId: ids.b, from: '2020-01-01' });
    await addOffice(cora, { office: 'commander', from: '2020-01-01' });
    await addOffice(old, { office: 'department-commander', departmentId: ids.a, from: '2010-01-01', to: '2015-12-31' });
    await addOffice(left, { office: 'commander', from: '2020-01-01' });
    // A person who left (data fix: leaving normally ends the offices first) is not shown.
    await test.sql("update masterdata.person set status = 'left' where id = ?", [left]);

    const holders = async (cookie = admin, query = '') => (await md('get', `organization-chart${query}`, cookie).expect(200)).body as { assignments: { office: string; departmentId: string | null; persons: { lastName: string }[] }[]; namesVisible: boolean };
    const find = (body: Awaited<ReturnType<typeof holders>>, office: string, dept: string | null) => body.assignments.find((a) => a.office === office && a.departmentId === dept)?.persons.map((p) => p.lastName);
    const now = await holders();
    expect(now.namesVisible).toBe(true);
    expect(find(now, 'department-commander', ids.a!)).toEqual(['Anna', 'Ben']);
    expect(find(now, 'department-commander', ids.b!)).toEqual(['Cora']);
    expect(find(now, 'commander', null)).toEqual(['Cora']);
    // A historical view.
    const past = await holders(admin, '?on=2012-06-01');
    expect(find(past, 'department-commander', ids.a!)).toEqual(['Old']);
    await md('get', 'organization-chart?on=morgen').expect(400);
  });

  it('shows names only with access to the person directory', async () => {
    const hidden = (await md('get', 'organization-chart', reader).expect(200)).body;
    expect(hidden).toMatchObject({ namesVisible: false, assignments: [] });
    expect(hidden.definition).not.toBeNull();
    // A department commander sees the directory of the whole brigade.
    const visible = (await md('get', 'organization-chart', commander).expect(200)).body;
    expect(visible.namesVisible).toBe(true);
    expect(visible.assignments.length).toBeGreaterThan(0);
  });

  it('is removed by the manager and recorded in the history', async () => {
    await md('delete', 'organization-chart', reader).expect(403);
    await md('delete', 'organization-chart').expect(200);
    expect((await md('get', 'organization-chart').expect(200)).body.definition).toBeNull();
    const audit = await test.sql<{ action: string }>(`select action from core.audit where action like 'masterdata.organization-chart-%' order by "timestamp"`);
    const actions = audit.map((r) => r.action);
    expect(actions).toContain('masterdata.organization-chart-saved');
    expect(actions.at(-1)).toBe('masterdata.organization-chart-deleted');
  });
});

/** Synthetic draw.io file: a department column (3-tier header), a known and an unknown function, an external role. */
const cell = (id: string, parent: string, value: string, style: string, x: number, y: number, w: number, h: number) =>
  `<mxCell id="${id}" parent="${parent}" value="${value}" style="${style}" vertex="1"><mxGeometry x="${x}" y="${y}" width="${w}" height="${h}" as="geometry"/></mxCell>`;

function drawio(): string {
  const blue = 'fillColor=#1ba1e2;strokeColor=default;fontColor=#ffffff';
  const grey = 'fillColor=#f5f5f5;strokeColor=default';
  const body = [
    cell('h1', '1', 'Abteilung Alpha', blue, 100, 100, 200, 20),
    cell('h2', '1', 'Abteilungskommandant', 'fillColor=#dae8fc', 100, 120, 200, 20),
    cell('h3', '1', 'Placeholder Name', grey, 100, 140, 200, 20),
    cell('f1', '1', 'Abt. FB Logistik', blue, 110, 200, 180, 20),
    cell('f2', '1', '', grey, 110, 220, 180, 20),
    cell('x1', '1', 'Frau Zufall', blue, 600, 100, 120, 20),
  ].join('');
  const roles = cell('r1', '1', 'FB Logistik', 'fillColor=#60a917', 0, 0, 250, 20) + cell('r2', '1', 'Transport&lt;div&gt;Lager&lt;/div&gt;', grey, 0, 20, 250, 40);
  return `<mxfile><diagram name="Chart"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>${body}</root></mxGraphModel></diagram><diagram name="Roles"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>${roles}</root></mxGraphModel></diagram></mxfile>`;
}

describe('draw.io import', () => {
  it('only the manager imports; hostile and foreign files are refused with codes', async () => {
    await md('post', 'organization-chart/import', reader, { xml: drawio() }).expect(403);
    const doctype = '<?xml version="1.0"?><!DOCTYPE mxfile [<!ENTITY x SYSTEM "file:///etc/passwd">]><mxfile><diagram>&x;</diagram></mxfile>';
    expect((await md('post', 'organization-chart/import', admin, { xml: doctype }).expect(400)).body.code).toBe('orgchart.forbiddenDtd');
    expect((await md('post', 'organization-chart/import', admin, { xml: '<svg xmlns="http://www.w3.org/2000/svg"/>' }).expect(400)).body.code).toBe('orgchart.notMxGraph');
    await md('post', 'organization-chart/import', admin, {}).expect(400);
  });

  it('binds by name and column, proposes missing functions, creates them and stores the chart', async () => {
    const result = ChartImportResult.parse((await md('post', 'organization-chart/import', admin, { xml: drawio(), fileName: 'synthetic.drawio' }).expect(200)).body);
    expect(result.summary).toMatchObject({ bound: 1, unbound: 1, roles: 1 });
    // Free text must be confirmed by the admin; it is flagged on the box.
    expect(result.summary.freeText.map((f) => f.text)).toEqual(['Frau Zufall']);
    expect(JSON.stringify(result.definition)).toContain('"review":true');
    expect(result.summary.missing).toEqual([{ key: 'fb-logistik', title: 'FB Logistik', nodeIds: expect.any(Array) }]);
    expect(JSON.stringify(result)).not.toContain('Placeholder Name');
    await md('post', 'catalog', admin, { kind: 'office', key: 'fb-logistik', name: { de: 'FB Logistik', en: 'Logistics' } }).expect(201);
    // The admin did not keep the free text: it is gone from the stored chart.
    const definition = confirmFreeText(applySuggestions(result.definition, new Set(['fb-logistik'])), new Set());
    await md('put', 'organization-chart', admin, { definition }).expect(200);

    const stored = (await md('get', 'organization-chart').expect(200)).body.definition as ChartDefinition;
    expect(stored.kind).toBe('imported');
    const bindings = stored.kind === 'imported' ? stored.scene.nodes.filter((n) => n.binding).map((n) => n.binding) : [];
    expect(JSON.stringify(stored)).not.toContain('Frau Zufall');
    expect(bindings).toEqual(expect.arrayContaining([{ office: 'department-commander', departmentId: ids.a }, { office: 'fb-logistik', departmentId: ids.a }]));
  });
});
