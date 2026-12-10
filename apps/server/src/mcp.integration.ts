import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * The MCP server: an assistant works as the user with a personal access token, never with more than the user holds,
 * only through the fixed read-only tools and only while the module is active.
 */
let test: TestApp;
let admin: string;
const ids: Record<string, string> = {};
const roles: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const user = async (username: string, roleIds: { roleId: string; departmentId?: string | null }[]) =>
  (await post('/core/users', { username, displayName: username, password: `${username}-passwort-1`, roles: roleIds }).expect(201)).body as { id: string };
const login = (username: string) => test.login({ username, password: `${username}-passwort-1` });
const makeToken = async (cookie: string, scopes: string[]) =>
  (await post('/core/me/tokens', { name: 'Assistent', scopes }, cookie).expect(201)).body as { id: string; token: string };
let nextId = 1;
const rpc = (token: string, method: string, params?: unknown) =>
  test.http.post('/api/mcp').set('Authorization', `Bearer ${token}`).send({ jsonrpc: '2.0', id: nextId++, method, params });
const call = async (token: string, name: string, args: Record<string, unknown> = {}) => (await rpc(token, 'tools/call', { name, arguments: args }).expect(200)).body;
const clean = () => test.sql(`update core.api_token set revoked_at = now() where kind = 'personal' and revoked_at is null`);
const names = (rows: { firstName: string }[]) => rows.map((p) => p.firstName).toSorted();

beforeAll(async () => {
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  ids.a = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.b = (await post('/masterdata/departments', { name: 'Abteilung Nordheim', shortName: 'Nordheim', type: 'operational' }).expect(201)).body.id;
  const person = (firstName: string, departmentId: string) =>
    post('/masterdata/persons', { firstName, lastName: 'Test', status: 'active', memberships: [{ departmentId, from: '2020-01-01', primary: true }] }).expect(201);
  await person('Anton', ids.a);
  await person('Berta', ids.b);
  const all = ['core.tokens.personal', 'mcp.use', 'masterdata.persons.read', 'incidents.reports.read', 'training.read'];
  roles.assistant = (await post('/core/roles', { name: 'Assistent', permissions: all }).expect(201)).body.id;
  roles.noMcp = (await post('/core/roles', { name: 'Ohne MCP', permissions: all.filter((p) => p !== 'mcp.use') }).expect(201)).body.id;
  ids.alice = (await user('alice', [{ roleId: roles.assistant }])).id;
  ids.bob = (await user('bob', [{ roleId: roles.noMcp }])).id;
  // Department assignment: persons of one department; `mcp.use` is brigade-wide, so it comes from the all-departments list.
  roles.dept = (await post('/core/roles', { name: 'Abteilungsassistent', permissions: ['masterdata.persons.read', 'core.tokens.personal'], permissionsAllDepartments: ['mcp.use'] }).expect(201)).body.id;
  ids.dora = (await user('dora', [{ roleId: roles.dept, departmentId: ids.a }])).id;
});

afterAll(() => test?.close());

describe('the module is off until an administrator activates it', () => {
  it('answers modules.inactive and offers no way in', async () => {
    const cookie = await login('alice');
    const { token } = await makeToken(cookie, ['mcp.use', 'masterdata.persons.read']);
    expect((await rpc(token, 'ping').expect(404)).body.code).toBe('modules.inactive');
    const modules = (await get('/core/modules/status').expect(200)).body as { id: string; active: boolean }[];
    expect(modules.find((m) => m.id === 'mcp')?.active).toBe(false);
    await put('/core/modules/mcp', { active: true }).expect(200);
    await rpc(token, 'ping').expect(200);
    await put('/core/modules/mcp', { active: false }).expect(200);
    await rpc(token, 'ping').expect(404);
    await put('/core/modules/mcp', { active: true }).expect(200);
  });
});

describe('defaults of a restored database', () => {
  it('treats a missing module row as inactive', async () => {
    await clean();
    const { token } = await makeToken(await login('alice'), ['mcp.use']);
    await test.sql(`delete from core.module where id = 'mcp'`);
    expect((await rpc(token, 'ping').expect(404)).body.code).toBe('modules.inactive');
    // Toggling any module creates the missing rows with the default of the module: `mcp` stays off.
    await put('/core/modules/cost-recovery', { active: true }).expect(200);
    expect(await test.sql(`select active from core.module where id = 'mcp'`)).toEqual([{ active: false }]);
    await rpc(token, 'ping').expect(404);
    await put('/core/modules/mcp', { active: true }).expect(200);
    await rpc(token, 'ping').expect(200);
  });
});

describe('protocol', () => {
  it('negotiates the version, lists only the tools within the scopes and answers ping', async () => {
    await clean();
    const cookie = await login('alice');
    const { token } = await makeToken(cookie, ['mcp.use', 'masterdata.persons.read', 'incidents.reports.read']);
    const init = (await rpc(token, 'initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'test', version: '1' } }).expect(200)).body;
    expect(init.result.protocolVersion).toBe('2025-06-18');
    expect(init.result.capabilities.tools).toBeDefined();
    expect(init.result.serverInfo.name).toBe('f.orga');
    expect((await rpc(token, 'initialize', { protocolVersion: '1999-01-01' }).expect(200)).body.result.protocolVersion).toBe('2025-11-25');
    expect((await rpc(token, 'ping').expect(200)).body.result).toEqual({});
    const list = (await rpc(token, 'tools/list').expect(200)).body.result.tools as { name: string; description: string; inputSchema: { type: string }; annotations: { readOnlyHint: boolean; destructiveHint: boolean } }[];
    // Held by the user and named by the token: persons and incidents. Training is held but not named.
    expect(list.map((t) => t.name).toSorted()).toEqual(['get_incident', 'list_incidents', 'list_my_tasks', 'list_persons']);
    expect(list.every((t) => t.annotations.readOnlyHint && !t.annotations.destructiveHint && t.inputSchema.type === 'object' && t.description.length > 0)).toBe(true);
    // A notification gets no body; GET and batches are not offered.
    await test.http.post('/api/mcp').set('Authorization', `Bearer ${token}`).send({ jsonrpc: '2.0', method: 'notifications/initialized' }).expect(202);
    expect((await test.http.get('/api/mcp').set('Authorization', `Bearer ${token}`).expect(405)).headers.allow).toBe('POST');
    const batch = await test.http.post('/api/mcp').set('Authorization', `Bearer ${token}`).send([{ jsonrpc: '2.0', id: 1, method: 'ping' }]).expect(200);
    expect(batch.body.error.code).toBe(-32600);
    expect((await rpc(token, 'resources/list').expect(200)).body.error.code).toBe(-32601);
    const broken = await test.http.post('/api/mcp').set('Authorization', `Bearer ${token}`).set('content-type', 'application/json').send('{nope');
    expect(broken.body.error.code).toBe(-32700);
  });

  it('only takes a personal access token with the permission mcp.use, from the own origin', async () => {
    await clean();
    const cookie = await login('alice');
    const withoutScope = await makeToken(cookie, ['masterdata.persons.read']);
    expect((await rpc(withoutScope.token, 'ping').expect(403)).body.code).toBe('auth.forbidden');
    // Nothing at all, a wrong token, a cookie and a service token do not work.
    await test.http.post('/api/mcp').send({ jsonrpc: '2.0', id: 1, method: 'ping' }).expect(401);
    await rpc('forga_pat_unbekannt', 'ping').expect(401);
    await test.http.post('/api/mcp').set('Cookie', cookie).set(UI).send({ jsonrpc: '2.0', id: 1, method: 'ping' }).expect(401);
    const service = (await post('/core/tokens', { name: 'Alarmfax', recipient: 'Testsystem', purpose: 'Test', scopes: ['incidents.api.create'], expiresOn: new Date(Date.now() + 30 * 86_400_000).toISOString().slice(0, 10) }).expect(201)).body;
    await rpc(service.token, 'ping').expect(401);
    // A user whose role does not hold mcp.use cannot even name it as a scope.
    const bob = await login('bob');
    expect((await post('/core/me/tokens', { name: 'X', scopes: ['mcp.use'] }, bob).expect(403)).body.code).toBe('tokens.scopesWider');
    // A page in a browser from another origin is refused.
    const good = await makeToken(cookie, ['mcp.use']);
    const ping = (origin: string, host?: string) => {
      const request = test.http.post('/api/mcp').set('Authorization', `Bearer ${good.token}`).set('Origin', origin);
      return (host ? request.set('Host', host) : request).send({ jsonrpc: '2.0', id: 1, method: 'ping' });
    };
    await ping('https://evil.example.com').expect(403);
    // Without a configured address no browser page is accepted; the Host header of the request does not count.
    await ping('https://forga.example.org').expect(403);
    await test.sql(`update core.setting set value = value || '{"publicUrl": "https://forga.example.org"}'::jsonb where section = 'brigade'`);
    await ping('https://forga.example.org').expect(200);
    await ping('https://evil.example.com', 'evil.example.com').expect(403);
    await ping('https://forga.example.org.evil.com').expect(403);
    // An `Origin` that is no plain text is refused, not treated as missing.
    await ping('https://forga.exämple.org').expect(403);
  });
});

describe('tools', () => {
  it('give the user exactly what the interface gives, with the department of the user', async () => {
    await clean();
    const cookie = await login('dora');
    const { token } = await makeToken(cookie, ['mcp.use', 'masterdata.persons.read']);
    const inBrowser = names((await get('/masterdata/persons', cookie).expect(200)).body);
    const result = await call(token, 'list_persons');
    expect(result.result.isError).toBe(false);
    const viaMcp = names(result.result.structuredContent.items);
    expect(viaMcp).toEqual(inBrowser);
    expect(viaMcp).toContain('Anton');
    expect(viaMcp).not.toContain('Berta');
    expect(JSON.parse(result.result.content[0].text).items).toHaveLength(viaMcp.length);
    // The administrator sees both, with the same tool.
    const all = await makeToken(await login('alice'), ['mcp.use', 'masterdata.persons.read']);
    expect(names((await call(all.token, 'list_persons')).result.structuredContent.items)).toEqual(['Anton', 'Berta']);
  });

  it('refuse a tool outside the scopes, a right the user lost and wrong arguments', async () => {
    await clean();
    const cookie = await login('alice');
    const { token } = await makeToken(cookie, ['mcp.use', 'masterdata.persons.read', 'incidents.reports.read']);
    // Held by the user, but not named by the token.
    const outside = await call(token, 'list_training_sessions');
    expect(outside.result.isError).toBe(true);
    expect(outside.result.structuredContent.error.code).toBe('auth.forbidden');
    // Named by the token, taken from the user afterwards.
    const role = (await get('/core/roles')).body.find((r: { id: string }) => r.id === roles.assistant);
    await put(`/core/roles/${roles.assistant}`, { ...role, permissions: role.permissions.filter((p: string) => p !== 'incidents.reports.read') }).expect(200);
    const lost = await call(token, 'list_incidents');
    expect(lost.result.isError).toBe(true);
    expect(lost.result.structuredContent.error.code).toBe('auth.forbidden');
    await put(`/core/roles/${roles.assistant}`, { ...role, permissions: role.permissions }).expect(200);
    expect((await call(token, 'list_incidents')).result.isError).toBe(false);
    // Unknown tool and invalid arguments are protocol errors, nothing reaches an endpoint.
    expect((await rpc(token, 'tools/call', { name: 'delete_everything', arguments: {} }).expect(200)).body.error.code).toBe(-32602);
    expect((await rpc(token, 'tools/call', { name: 'list_incidents', arguments: { limit: 500 } }).expect(200)).body.error.code).toBe(-32602);
    expect((await rpc(token, 'tools/call', { name: 'list_incidents', arguments: { path: '/core/users' } }).expect(200)).body.error.code).toBe(-32602);
    expect((await rpc(token, 'tools/call', { name: 'get_incident', arguments: { id: '../core/users' } }).expect(200)).body.error.code).toBe(-32602);
    expect((await rpc(token, 'tools/call', { name: 'get_incident', arguments: {} }).expect(200)).body.error.code).toBe(-32602);
    // An endpoint answer with an error becomes a tool error with the stable code.
    const missing = await call(token, 'get_incident', { id: '0190c0de-0000-7000-8000-000000000001' });
    expect(missing.result.isError).toBe(true);
    expect(missing.result.structuredContent.error.status).toBe(404);
  });

  it('are audited with tool and token, never with arguments, and limited per token', async () => {
    await clean();
    const cookie = await login('alice');
    const { token, id } = await makeToken(cookie, ['mcp.use', 'masterdata.persons.read']);
    await call(token, 'list_persons', { status: 'active' });
    const rows = await test.sql<{ details: { tool: string; tokenId: string; ok: boolean; status?: string } }>(`select details from core.audit where action = 'mcp.tool-called' order by "timestamp" desc limit 1`);
    expect(rows[0].details.tool).toBe('list_persons');
    expect(rows[0].details.tokenId).toBe(id);
    expect(JSON.stringify(rows[0].details)).not.toContain('active');
    // The administration page shows address, tools and usage; a token never reads it.
    const info = (await get('/mcp/info').expect(200)).body;
    expect(info.tools.length).toBeGreaterThan(5);
    expect(info.tools.every((t: { readOnly: boolean }) => t.readOnly)).toBe(true);
    expect(info.usage.callsLast24Hours).toBeGreaterThan(0);
    expect(info.readScopes).toContain('mcp.use');
    await get('/mcp/info', await login('bob')).expect(403);
    expect((await test.http.get('/api/mcp/info').set('Authorization', `Bearer ${token}`).expect(403)).body.code).toBe('auth.sessionRequired');
    // Refused calls and the connection are audited, too; the audit holds no text of the client.
    await rpc(token, 'tools/call', { name: 'delete_everything <script>', arguments: {} }).expect(200);
    await rpc(token, 'initialize', { protocolVersion: '2025-06-18' }).expect(200);
    const refused = await test.sql<{ details: Record<string, unknown> }>(`select details from core.audit where action = 'mcp.tool-called' and details->>'ok' = 'false' order by "timestamp" desc limit 1`);
    expect(refused[0].details.tool).toBe('unknown');
    expect(refused[0].details.reason).toBe('invalid');
    expect(JSON.stringify(refused[0].details)).not.toContain('script');
    expect((await test.sql(`select 1 from core.audit where action = 'mcp.session' and details->>'method' = 'initialize'`)).length).toBeGreaterThan(0);
    // A tool call counts once against the limit of the token: 60 calls fit into 300 requests, so the 61st is limited by MCP.
    // Unknown tools and invalid arguments count against the limit, too.
    const limited = await makeToken(cookie, ['mcp.use']);
    let invalidStatus = 200;
    for (let i = 0; i < 65 && invalidStatus === 200; i++) invalidStatus = (await rpc(limited.token, 'tools/call', { name: 'nope', arguments: {} })).status;
    expect(invalidStatus).toBe(429);
    // 60 calls per minute and token.
    let last = 200;
    for (let i = 0; i < 65 && last === 200; i++) last = (await rpc(token, 'tools/call', { name: 'list_my_tasks', arguments: {} })).status;
    expect(last).toBe(429);
    const other = await makeToken(cookie, ['mcp.use']);
    await rpc(other.token, 'tools/call', { name: 'list_my_tasks', arguments: {} }).expect(200);
  });
});
