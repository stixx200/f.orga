import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/** Vehicles of the master data have an equipment item (inspections, defects, documents) that follows the vehicle. */

let test: TestApp;
let admin: string;
let orgOnly: string;
let officer: string;
let reader: string;
let reporter: string;
const ids: Record<string, string> = {};
const PASSWORD = 'auch-sehr-geheim';

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const del = (path: string, cookie = admin) => test.http.delete(`/api${path}`).set('Cookie', cookie).set(UI);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const today = new Intl.DateTimeFormat('en-CA', { timeZone: 'Europe/Berlin' }).format(new Date());

interface ItemBody { id: string; version: number; inventoryNumber: string; name: string; typeKey: string; categoryKey: string; departmentId: string; stationId: string | null; status: string; forVehicleId: string; inspections: { key: string; intervalMonths: number | null }[]; dues: { key: string; notRecorded: boolean }[] }
const itemOf = async (vehicleId: string, cookie = admin) => (await get(`/equipment/items?forVehicleId=${vehicleId}&includeRetired=true`, cookie).expect(200)).body as ItemBody[];
const vehicle = (over: Record<string, unknown> = {}) => ({ designation: 'LF 10', radioCallSign: 'Florian Musterstadt 1/44', vehicleType: 'lf-10', departmentId: ids.a, ...over });
const upload = (type: string, id: string, cookie: string) =>
  test.http.post(`/api/core/attachments?type=${type}&id=${id}`).set('Cookie', cookie).set(UI).attach('file', Buffer.from('%PDF-1.4'), { filename: 'zulassung.pdf', contentType: 'application/pdf' });

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  ids.a = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.b = (await post('/masterdata/departments', { name: 'Abteilung Ahornfeld', shortName: 'Ahornfeld', type: 'operational' }).expect(201)).body.id;
  ids.station = (await post('/masterdata/stations', { name: 'Feuerwehrhaus', departmentId: ids.a }).expect(201)).body.id;
  const role = async (name: string, permissions: string[]) => (await post('/core/roles', { name, permissions }).expect(201)).body.id as string;
  const user = async (username: string, roleId: string, departmentId: string) =>
    post('/core/users', { username, displayName: username, password: PASSWORD, roles: [{ roleId, departmentId }] }).expect(201);
  await user('verwalter', await role('Test Organisation', ['masterdata.organization.manage']), ids.a);
  await user('geraetewart', await role('Test Gerätepflege', ['equipment.read', 'equipment.write', 'equipment.inspect']), ids.a);
  await user('leser', await role('Test Leser', ['equipment.read']), ids.a);
  await user('melder', await role('Test Melder', ['equipment.defects.report']), ids.a);
  const login = (username: string) => test.login({ username, password: PASSWORD });
  orgOnly = await login('verwalter');
  officer = await login('geraetewart');
  reader = await login('leser');
  reporter = await login('melder');
});

afterAll(() => test?.app.close());

describe('vehicle equipment', () => {
  it('creates the vehicle category and types and an item when a vehicle is created', async () => {
    ids.lf = (await post('/masterdata/vehicles', vehicle()).expect(201)).body.id;
    const categories = (await get('/equipment/categories').expect(200)).body as { key: string }[];
    expect(categories.some((c) => c.key === 'vehicles')).toBe(true);
    const types = (await get('/equipment/types').expect(200)).body as { key: string; categoryKey: string; inspections: { key: string; intervalMonths: number | null; inspector: string }[] }[];
    for (const key of ['fire-vehicle', 'fire-vehicle-light', 'fire-vehicle-medium']) expect(types.find((t) => t.key === key)?.categoryKey).toBe('vehicles');
    expect(types.find((t) => t.key === 'fire-vehicle')?.inspections.map((i) => [i.key, i.intervalMonths])).toEqual([['vehicle-hu-12', 12], ['vehicle-uvv', 12], ['vehicle-check', 1]]);
    expect(types.find((t) => t.key === 'fire-vehicle-light')?.inspections[0]).toMatchObject({ key: 'vehicle-hu-24', intervalMonths: 24, inspector: 'expert' });

    const [item] = await itemOf(ids.lf);
    expect(item).toMatchObject({ inventoryNumber: 'FZ-Florian-Musterstadt-1/44', name: 'LF 10 · Florian Musterstadt 1/44', typeKey: 'fire-vehicle', categoryKey: 'vehicles', departmentId: ids.a, status: 'ready', forVehicleId: ids.lf });
    // Vehicle items start as "not recorded yet" until the last inspections are entered.
    expect(item.dues.map((d) => [d.key, d.notRecorded])).toEqual([['vehicle-hu-12', true], ['vehicle-uvv', true], ['vehicle-check', true]]);
    ids.item = item.id;
    expect(((await get(`/equipment/vehicles/${ids.lf}/item`).expect(200)).body as ItemBody).id).toBe(item.id);
  });

  it('uses the weight class of the vehicle type', async () => {
    const tsf = (await post('/masterdata/vehicles', vehicle({ designation: 'TSF', radioCallSign: 'Florian Musterstadt 1/47', vehicleType: 'tsf' })).expect(201)).body.id;
    const kdow = (await post('/masterdata/vehicles', vehicle({ designation: 'KdoW', radioCallSign: '', vehicleType: 'kdow' })).expect(201)).body.id;
    expect((await itemOf(tsf))[0].typeKey).toBe('fire-vehicle-medium');
    const [light] = await itemOf(kdow);
    expect(light.typeKey).toBe('fire-vehicle-light');
    expect(light.inspections.find((i) => i.key.startsWith('vehicle-hu'))).toMatchObject({ key: 'vehicle-hu-24', intervalMonths: 24 });
  });

  it('gives vehicles with the same designation different inventory numbers', async () => {
    const first = (await post('/masterdata/vehicles', vehicle({ designation: 'Anhänger', radioCallSign: '', vehicleType: 'trailer', licensePlate: 'XX-AB 1' })).expect(201)).body.id;
    const second = (await post('/masterdata/vehicles', vehicle({ designation: 'Anhänger', radioCallSign: '', vehicleType: 'trailer', licensePlate: 'XX-AB 2' })).expect(201)).body.id;
    expect((await itemOf(first))[0].inventoryNumber).toBe('FZ-Anhänger');
    expect((await itemOf(second))[0].inventoryNumber).toBe('FZ-Anhänger-XX-AB-2');
    ids.trailer1 = first;
    ids.trailer2 = second;
  });

  it('follows changes of name, department, station and type', async () => {
    const stored = (await get('/masterdata/vehicles').expect(200)).body as { id: string; version: number }[];
    const version = stored.find((v) => v.id === ids.lf)!.version;
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle({ designation: 'HLF 10', vehicleType: 'tsf', stationId: ids.station }), version }).expect(200);
    expect((await itemOf(ids.lf))[0]).toMatchObject({ name: 'HLF 10 · Florian Musterstadt 1/44', stationId: ids.station, typeKey: 'fire-vehicle-medium', categoryKey: 'vehicles' });
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle({ designation: 'HLF 10', vehicleType: 'lf-10', departmentId: ids.b }), version: version + 1 }).expect(200);
    expect((await itemOf(ids.lf))[0]).toMatchObject({ departmentId: ids.b, stationId: null, typeKey: 'fire-vehicle' });
    // Optimistic locking of the vehicle.
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle({ departmentId: ids.b }), version }).expect(409);
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle(), version: version + 2 }).expect(200);
    expect((await itemOf(ids.lf))[0].departmentId).toBe(ids.a);
  });

  it('checks permissions of the master data and of the equipment separately', async () => {
    // organization.manage creates and changes the vehicle, but reads no equipment.
    const created = (await post('/masterdata/vehicles', vehicle({ designation: 'MTW', radioCallSign: 'Florian Musterstadt 1/19', vehicleType: 'mtw' }), orgOnly).expect(201)).body.id as string;
    await get(`/equipment/vehicles/${created}/item`, orgOnly).expect(403);
    await get(`/equipment/items?forVehicleId=${created}`, orgOnly).expect(403);
    await post('/masterdata/vehicles', vehicle({ departmentId: ids.b }), orgOnly).expect(403);
    // Equipment readers read the item of their department only.
    await get(`/equipment/vehicles/${created}/item`, reader).expect(200);
    const other = (await post('/masterdata/vehicles', vehicle({ designation: 'GW', radioCallSign: '', vehicleType: 'gw-l1', departmentId: ids.b })).expect(201)).body.id as string;
    await get(`/equipment/vehicles/${other}/item`, reader).expect(404);
    expect(await itemOf(other, reader)).toEqual([]);
    // Members who only report defects read nothing of the equipment file.
    await get(`/equipment/vehicles/${created}/item`, reporter).expect(403);
    // Creating the missing item needs equipment.write in the department of the vehicle.
    await post(`/equipment/vehicles/${created}/item`, {}, reader).expect(403);
    await post(`/equipment/vehicles/${created}/item`, {}, officer).expect(200);
    await post(`/equipment/vehicles/${other}/item`, {}, officer).expect(403);
    // The reconcile of all vehicles needs the equipment settings.
    await post('/equipment/vehicles/sync', {}, officer).expect(403);
    ids.mtw = created;
    ids.gw = other;
  });

  it('records inspections of a vehicle item and blocks deleting the vehicle afterwards', async () => {
    await post(`/equipment/items/${ids.item}/inspections`, { inspectionKey: 'vehicle-hu-12', date: today, result: 'passed', inspectorCompany: 'TÜV', checklist: [] }, officer).expect(201);
    const [item] = await itemOf(ids.lf);
    expect(item.dues.find((d) => d.key === 'vehicle-hu-12')).toMatchObject({ notRecorded: false });
    const refused = await del(`/masterdata/vehicles/${ids.lf}`).expect(409);
    expect(refused.body).toMatchObject({ code: 'masterdata.inUse', kind: 'vehicle', modules: ['equipment'] });
    expect((await itemOf(ids.lf))).toHaveLength(1);
  });

  it('retires the item with the vehicle and reactivates it again', async () => {
    const stored = ((await get('/masterdata/vehicles?includeRetired=true').expect(200)).body as { id: string; version: number }[]).find((v) => v.id === ids.lf)!;
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle({ status: 'retired', decommissionedOn: today }), version: stored.version }).expect(200);
    expect((await itemOf(ids.lf))[0]).toMatchObject({ status: 'retired' });
    await put(`/masterdata/vehicles/${ids.lf}`, { ...vehicle(), version: stored.version + 1 }).expect(200);
    expect((await itemOf(ids.lf))[0]).toMatchObject({ status: 'ready' });
  });

  it('deletes a vehicle whose item is empty together with the item', async () => {
    const lonely = (await post('/masterdata/vehicles', vehicle({ designation: 'Versehentlich', radioCallSign: '', vehicleType: 'rw' })).expect(201)).body.id as string;
    const [item] = await itemOf(lonely);
    await del(`/masterdata/vehicles/${lonely}`).expect(204);
    expect(await itemOf(lonely)).toEqual([]);
    await get(`/equipment/items/${item.id}`).expect(404);
  });

  it('keeps documents per vehicle and blocks deleting a vehicle with documents', async () => {
    const [a] = await itemOf(ids.trailer1);
    const [b] = await itemOf(ids.trailer2);
    // Both items have the same category, type and name: group documents would be shared, vehicle documents are not.
    expect(a.name).toBe(b.name);
    const stored = (await upload('equipment.vehicle-document', a.id, officer).expect(201)).body as { id: string };
    const list = async (id: string, cookie = admin) => ((await get(`/core/attachments?type=equipment.vehicle-document&id=${id}`, cookie).expect(200)).body as { id: string }[]).map((x) => x.id);
    expect(await list(a.id)).toEqual([stored.id]);
    expect(await list(b.id)).toEqual([]);
    expect(await list(a.id, reader)).toEqual([stored.id]);
    // Readers do not upload, members without equipment rights do not even read.
    await upload('equipment.vehicle-document', a.id, reader).expect(403);
    // What a user may not read does not exist for them (404, like for every attachment type).
    await get(`/core/attachments?type=equipment.vehicle-document&id=${a.id}`, reporter).expect(404);
    expect((await del(`/masterdata/vehicles/${ids.trailer1}`).expect(409)).body).toMatchObject({ code: 'masterdata.inUse', modules: ['equipment'] });
    expect(await itemOf(ids.trailer2)).toHaveLength(1);
    await del(`/masterdata/vehicles/${ids.trailer2}`).expect(204);
    expect(await itemOf(ids.trailer2)).toEqual([]);
  });

  it('reconciles all vehicles idempotently', async () => {
    const [item] = await itemOf(ids.mtw);
    // A name changed by hand is repaired by the sync.
    await put(`/equipment/items/${item.id}`, { version: item.version, inventoryNumber: item.inventoryNumber, name: 'Umbenannt', typeKey: item.typeKey, categoryKey: item.categoryKey, departmentId: item.departmentId }).expect(200);
    expect((await itemOf(ids.mtw))[0].name).toBe('Umbenannt');
    const first = (await post('/equipment/vehicles/sync', {}).expect(200)).body;
    expect(first).toMatchObject({ created: 0, retired: 0, reactivated: 0, removed: 0 });
    expect((await itemOf(ids.mtw))[0].name).toBe('MTW · Florian Musterstadt 1/19');
    expect(await post('/equipment/vehicles/sync', {}).expect(200).then((r) => r.body)).toEqual({ created: 0, updated: 0, retired: 0, reactivated: 0, removed: 0 });
  });

  it('adds nothing when the DGUV template is applied after the vehicles exist', async () => {
    const template = (await post('/equipment/templates/dguv', {}).expect(201)).body as { categories: number; types: number };
    expect(template.categories).toBeGreaterThan(0);
    const again = (await post('/equipment/templates/dguv', {}).expect(201)).body;
    expect(again).toEqual({ categories: 0, inspections: 0, types: 0 });
    const types = (await get('/equipment/types').expect(200)).body as { key: string }[];
    expect(types.filter((t) => t.key.startsWith('fire-vehicle'))).toHaveLength(3);
  });
});
