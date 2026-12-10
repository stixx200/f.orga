import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * Personal access tokens: they act as the real user, never with more than he holds and never with administration or
 * security rights, whatever the scopes and the roles say.
 */
let test: TestApp;
let admin: string;
const ids: Record<string, string> = {};
const roles: Record<string, string> = {};

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const del = (path: string, cookie = admin) => test.http.delete(`/api${path}`).set('Cookie', cookie).set(UI);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
/** Requests of an API client: Bearer token, no cookie, no CSRF header. */
const asToken = (method: 'get' | 'post' | 'put' | 'delete', path: string, token: string, body?: object) => {
  const request = test.http[method](`/api${path}`).set('Authorization', `Bearer ${token}`);
  return body ? request.send(body) : request;
};
const user = async (username: string, roleIds: { roleId: string; departmentId?: string | null }[]) =>
  (await post('/core/users', { username, displayName: username, password: `${username}-passwort-1`, roles: roleIds }).expect(201)).body as { id: string };
const login = (username: string, options?: { elevated?: boolean }) => test.login({ username, password: `${username}-passwort-1` }, options);
const createToken = async (cookie: string, scopes: string[], extra: Record<string, unknown> = {}) =>
  (await post('/core/me/tokens', { name: 'Assistent', scopes, ...extra }, cookie).expect(201)).body as { id: string; token: string; prefix: string; scopes: string[]; expiresAt: string };
const names = (rows: { firstName: string }[]) => rows.map((p) => p.firstName).toSorted();
const marker = (firstName: string, departmentId: string) => ({ firstName, lastName: 'Marker', status: 'active', memberships: [{ departmentId, from: '2020-01-01', primary: true }] });
const days = (n: number) => new Date(Date.now() + n * 86_400_000).toISOString().slice(0, 10);

beforeAll(async () => {
  // A proxy in front (the test client is the loopback address): the address of the client is read from the right.
  process.env.FORGA_TRUST_PROXY = 'loopback';
  test = await startTestApp();
  admin = await setUp(test);
  await post('/masterdata/catalog/templates/bw', {}).expect(201);
  ids.a = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  ids.b = (await post('/masterdata/departments', { name: 'Abteilung Nordheim', shortName: 'Nordheim', type: 'operational' }).expect(201)).body.id;
  const person = (firstName: string, departmentId: string) =>
    post('/masterdata/persons', { firstName, lastName: 'Test', status: 'active', memberships: [{ departmentId, from: '2020-01-01', primary: true }] }).expect(201);
  ids.personA = (await person('Anton', ids.a)).body.id;
  ids.personB = (await person('Berta', ids.b)).body.id;
  roles.reader = (await post('/core/roles', { name: 'Leser', permissions: ['masterdata.persons.read', 'core.tokens.personal'] }).expect(201)).body.id;
  roles.writer = (await post('/core/roles', { name: 'Schreiber', permissions: ['masterdata.persons.read', 'masterdata.persons.write', 'core.tokens.personal'] }).expect(201)).body.id;
  // A user with administration rights: the token of such a user must still be without them.
  roles.manager = (await post('/core/roles', {
    name: 'Verwalter',
    permissions: ['masterdata.persons.read', 'core.tokens.personal', 'core.users.manage', 'core.roles.manage', 'core.tokens.manage', 'core.settings.manage', 'core.audit.read'],
  }).expect(201)).body.id;
  roles.noRight = (await post('/core/roles', { name: 'Ohne Recht', permissions: ['masterdata.persons.read'] }).expect(201)).body.id;
  roles.credential = (await post('/core/roles', {
    name: 'Zugangsdaten',
    permissions: ['masterdata.persons.read', 'core.tokens.personal', 'personal.manage', 'personal.read', 'info-terminal.manage', 'info-terminal.read', 'mp-feuer.transfer', 'incidents.compensation.export', 'masterdata.lists.contact', 'training.settings.manage'],
  }).expect(201)).body.id;
  ids.credential = (await user('zugang', [{ roleId: roles.credential }])).id;
  ids.reader = (await user('leser', [{ roleId: roles.reader }])).id;
  ids.writer = (await user('schreiber', [{ roleId: roles.writer }])).id;
  ids.manager = (await user('verwalter', [{ roleId: roles.manager }])).id;
  ids.noRight = (await user('ohnerecht', [{ roleId: roles.noRight }])).id;
  ids.deptReader = (await user('abteilungsleser', [{ roleId: roles.reader, departmentId: ids.a }])).id;
});

afterAll(() => {
  delete process.env.FORGA_TRUST_PROXY;
  return test?.close();
});

/** Starts a test without the tokens of the others (the limit of ten counts per user). */
const clean = () => test.sql(`update core.api_token set revoked_at = now() where kind = 'personal' and revoked_at is null`);

describe('creating a personal access token', () => {
  it('needs the right, a session confirmed with the second factor and shows the plain token once', async () => {
    const cookie = await login('leser', { elevated: false });
    // By default no second factor is needed (even though it is switched on in this instance).
    const first = await createToken(cookie, ['masterdata.persons.read']);
    await del(`/core/me/tokens/${first.id}`, cookie).expect(204);
    // With the setting on, a fresh second factor is required; with the second factor off there is nothing to confirm.
    await test.sql(`update core.setting set value = value || '{"personalTokensRequireStepUp": true}'::jsonb where section = 'security'`);
    const refused = await post('/core/me/tokens', { name: 'Assistent', scopes: ['masterdata.persons.read'] }, cookie).expect(403);
    expect(refused.body.code).toBe('auth.stepUpRequired');
    await test.elevate(cookie);
    const created = await createToken(cookie, ['masterdata.persons.read']);
    const unelevated = await login('leser', { elevated: false });
    await test.sql(`update core.setting set value = value || '{"mfaEnabled": false}'::jsonb where section = 'security'`);
    await del(`/core/me/tokens/${(await createToken(unelevated, ['masterdata.persons.read'])).id}`, unelevated).expect(204);
    await test.sql(`update core.setting set value = value || '{"mfaEnabled": true, "personalTokensRequireStepUp": false}'::jsonb where section = 'security'`);
    expect(created.token).toMatch(/^forga_pat_[A-Za-z0-9_-]{43}$/);
    expect(created.prefix).toBe(created.token.slice(0, 14));
    // The default validity is 90 days (end of that day in Berlin).
    const expires = new Date(created.expiresAt).getTime();
    expect(expires).toBeGreaterThan(Date.now() + 89 * 86_400_000);
    expect(expires).toBeLessThan(Date.now() + 92 * 86_400_000);

    // The list shows metadata, never the token or its hash.
    const list = (await get('/core/me/tokens', cookie).expect(200)).body as { revokedAt: string | null }[];
    expect(list.filter((t) => !t.revokedAt)).toHaveLength(1);
    expect(JSON.stringify(list)).not.toContain(created.token);
    expect(list[0]).not.toHaveProperty('token');
    expect(list[0]).not.toHaveProperty('hash');
    const stored = await test.sql<{ hash: string; kind: string; user_id: string }>('select hash, kind, user_id from core.api_token where id = ?', [created.id]);
    expect(stored[0].kind).toBe('personal');
    expect(stored[0].user_id).toBe(ids.reader);
    expect(stored[0].hash).not.toContain('forga_pat_');

    // A user without the right cannot create one (the second factor does not help).
    const noRight = await login('ohnerecht');
    expect((await post('/core/me/tokens', { name: 'Assistent', scopes: ['masterdata.persons.read'] }, noRight).expect(403)).body.code).toBe('auth.forbidden');
    const audit = (await get('/core/audit?action=tokens.personal.created').expect(200)).body as { details: { tokenId: string; scopes: string[] } }[];
    expect(audit.map((a) => a.details.tokenId)).toContain(created.id);
  });

  it('refuses administration and security scopes, patterns and scopes the user does not hold', async () => {
    const cookie = await login('verwalter');
    const refuse = async (scopes: string[], status: number, code: string) => expect((await post('/core/me/tokens', { name: 'X', scopes }, cookie).expect(status)).body.code).toBe(code);
    // The user holds all of these, the token never gets them.
    await refuse(['core.users.manage'], 400, 'tokens.forbiddenScopes');
    await refuse(['core.tokens.manage'], 400, 'tokens.forbiddenScopes');
    await refuse(['core.tokens.personal'], 400, 'tokens.forbiddenScopes');
    await refuse(['core.settings.manage', 'masterdata.persons.read'], 400, 'tokens.forbiddenScopes');
    await refuse(['backup.manage'], 400, 'tokens.forbiddenScopes');
    await refuse(['privacy.manage'], 400, 'tokens.forbiddenScopes');
    await refuse(['masterdata.persons.sensitive'], 400, 'tokens.forbiddenScopes');
    // No patterns, only permission IDs.
    await refuse(['*'], 400, 'tokens.unknownScopes');
    await refuse(['masterdata.*'], 400, 'tokens.unknownScopes');
    // Not held by the user.
    await refuse(['masterdata.persons.write'], 403, 'tokens.scopesWider');
    await refuse([], 400, 'validation.failed');
    // The scopes offered are the permissions the user holds without those a token never gets.
    const offered = ((await get('/core/me/tokens/scopes', cookie).expect(200)).body as { id: string }[]).map((p) => p.id);
    expect(offered).toEqual(['masterdata.persons.read']);
    await get('/core/me/tokens/scopes', await login('ohnerecht')).expect(403);
  });

  it('validates the expiry, the addresses and the name, and allows ten active tokens', async () => {
    const cookie = await login('schreiber');
    const refuse = async (extra: Record<string, unknown>, code: string) =>
      expect((await post('/core/me/tokens', { name: 'X', scopes: ['masterdata.persons.read'], ...extra }, cookie).expect(400)).body.code).toBe(code);
    await refuse({ expiresOn: days(-1) }, 'tokens.expiryInPast');
    await refuse({ expiresOn: days(367) }, 'tokens.personalExpiryTooLate');
    await refuse({ allowedAddresses: ['kein-netz'] }, 'tokens.addressInvalid');
    await post('/core/me/tokens', { name: '', scopes: ['masterdata.persons.read'] }, cookie).expect(400);
    await post('/core/me/tokens', { name: 'Tag 365', scopes: ['masterdata.persons.read'], expiresOn: days(365) }, cookie).expect(201);
    for (let i = 1; i < 10; i++) await createToken(cookie, ['masterdata.persons.read']);
    const eleventh = await post('/core/me/tokens', { name: 'Elf', scopes: ['masterdata.persons.read'] }, cookie).expect(409);
    expect(eleventh.body.code).toBe('tokens.personalLimit');
    // An expired or revoked token no longer counts.
    const list = (await get('/core/me/tokens', cookie).expect(200)).body as { id: string }[];
    await del(`/core/me/tokens/${list[0].id}`, cookie).expect(204);
    await createToken(cookie, ['masterdata.persons.read']);
  });
});

describe('what a personal access token can do', () => {
  it('never exceeds the rights of the user or the scopes of the token', async () => {
    await clean();
    const cookie = await login('schreiber');
    const readOnly = await createToken(cookie, ['masterdata.persons.read']);
    const writing = await createToken(cookie, ['masterdata.persons.read', 'masterdata.persons.write']);
    const body = { firstName: 'Clara', lastName: 'Test', status: 'active', memberships: [{ departmentId: ids.a, from: '2020-01-01', primary: true }] };

    // Scope reading only: the user may write, the token not.
    await asToken('get', '/masterdata/persons', readOnly.token).expect(200);
    expect((await asToken('post', '/masterdata/persons', readOnly.token, body).expect(403)).body.code).toBe('auth.forbidden');
    // Scope writing: the same user rights, no CSRF header needed for a token.
    await asToken('post', '/masterdata/persons', writing.token, body).expect(201);
    // Nothing outside the scopes: equipment is not held by the user and not named.
    await asToken('get', '/equipment/items', writing.token).expect(403);

    // The session shows exactly the effective permissions and says the request came with a token.
    const session = (await asToken('get', '/core/session', readOnly.token).expect(200)).body;
    expect(session.viaToken).toBe(true);
    expect(Object.keys(session.permissions)).toEqual(['masterdata.persons.read']);
    expect(session.user.username).toBe('schreiber');
    expect((await get('/core/session', cookie).expect(200)).body.viaToken).toBeFalsy();

    // The rights of the user count as of now: take the write permission away and the token loses it, too.
    const role = (await get('/core/roles')).body.find((r: { id: string }) => r.id === roles.writer);
    await put(`/core/roles/${roles.writer}`, { ...role, permissions: ['masterdata.persons.read', 'core.tokens.personal'] }).expect(200);
    await asToken('post', '/masterdata/persons', writing.token, body).expect(403);
    await asToken('get', '/masterdata/persons', writing.token).expect(200);
    await put(`/core/roles/${roles.writer}`, { ...role, permissions: role.permissions }).expect(200);
    await asToken('post', '/masterdata/persons', writing.token, { ...body, firstName: 'Dora' }).expect(201);
  });

  it('sees exactly what the user sees in the browser, with the department of the user', async () => {
    await clean();
    const cookie = await login('abteilungsleser');
    const created = await createToken(cookie, ['masterdata.persons.read']);
    const inBrowser = names((await get('/masterdata/persons', cookie).expect(200)).body);
    const viaToken = names((await asToken('get', '/masterdata/persons', created.token).expect(200)).body);
    expect(viaToken).toEqual(inBrowser);
    expect(viaToken).toContain('Anton');
    expect(viaToken).not.toContain('Berta');
    // The person of the other department is not reachable by id either (as in the browser: it does not exist for the user).
    await get(`/masterdata/persons/${ids.personB}`, cookie).expect(404);
    await asToken('get', `/masterdata/persons/${ids.personB}`, created.token).expect(404);
    await asToken('get', `/masterdata/persons/${ids.personA}`, created.token).expect(200);
  });

  it('cannot manage tokens, users, roles, settings, the second factor or the password, even for an administrator', async () => {
    await clean();
    const cookie = await login('verwalter');
    const created = await createToken(cookie, ['masterdata.persons.read']);
    const token = created.token;
    // The user does hold the rights in the browser ...
    await get('/core/users', cookie).expect(200);
    await get('/core/tokens', cookie).expect(200);
    // ... the token does not reach any of them.
    for (const [method, path, body] of [
      ['get', '/core/users', undefined],
      ['post', '/core/users', { username: 'x', displayName: 'x', password: 'xxxxxxxxxxxx' }],
      ['put', `/core/users/${ids.manager}`, {}],
      ['get', '/core/roles', undefined],
      ['post', '/core/roles', { name: 'Hintertür', permissions: ['*'] }],
      ['get', '/core/tokens', undefined],
      ['post', '/core/tokens', { name: 'x', scopes: ['masterdata.persons.read'] }],
      ['delete', `/core/tokens/${created.id}`, undefined],
      ['get', '/core/me/tokens', undefined],
      ['post', '/core/me/tokens', { name: 'Kind', scopes: ['masterdata.persons.read'] }],
      ['delete', `/core/me/tokens/${created.id}`, undefined],
      ['get', '/core/settings/security', undefined],
      ['put', '/core/settings/security', { mfaEnabled: false }],
      ['get', '/core/audit', undefined],
      ['post', '/core/step-up', { code: '123456' }],
      ['post', '/core/mfa/enrolment', { password: 'x' }],
      ['put', '/core/password', { current: 'verwalter-passwort-1', new: 'neues-passwort-123' }],
      ['put', '/core/profile', { language: 'en', receiveDigest: true }],
      ['post', `/core/users/${ids.reader}/impersonate`, { reason: 'Test' }],
      ['post', '/core/login', { username: 'verwalter', password: 'verwalter-passwort-1' }],
      ['get', '/core/export', undefined],
      ['get', '/backup/backups', undefined],
      ['post', '/backup/restore', {}],
      ['get', '/privacy/register', undefined],
      ['get', '/privacy/me/consents', undefined],
    ] as const) {
      const response = await asToken(method, path, token, body as object | undefined);
      expect([response.status, path], `${method} ${path}`).toEqual([403, path]);
      expect(response.body.code, `${method} ${path}`).toBe('auth.tokenForbidden');
    }
    // The same endpoints stay closed to a token that is wrong or expired (the prefix decides, not the validity).
    expect((await asToken('get', '/core/users', 'forga_pat_unbekannt').expect(403)).body.code).toBe('auth.tokenForbidden');
    // Nothing changed.
    expect(((await get('/core/tokens').expect(200)).body as { kind: string; revokedAt: string | null }[]).filter((t) => t.kind === 'personal' && !t.revokedAt)).toHaveLength(1);
    expect((await get('/core/users').expect(200)).body).toHaveLength(7);
  });

  it('is no session: no step-up, no cookies, no token management for service tokens either', async () => {
    await clean();
    const cookie = await login('leser');
    const created = await createToken(cookie, ['masterdata.persons.read']);
    const response = await asToken('get', '/masterdata/persons', created.token).expect(200);
    expect(response.headers['set-cookie']).toBeUndefined();
    // A service token (technical user) cannot create personal access tokens either.
    const service = (await post('/core/tokens', { name: 'Alarmfax', recipient: 'Testsystem', purpose: 'Test', scopes: ['incidents.api.create'], expiresOn: days(30) }).expect(201)).body;
    expect(service.token).toMatch(/^forga_[A-Za-z0-9_-]{43}$/);
    expect(service.token.startsWith('forga_pat_')).toBe(false);
    expect(service.kind).toBe('service');
    expect((await asToken('post', '/core/me/tokens', service.token, { name: 'x', scopes: ['incidents.api.create'] }).expect(403)).body.code).toBe('auth.sessionRequired');
    // The two kinds do not work under each other's rules.
    const rows = await test.sql<{ id: string }>(`select id from core.api_token where kind = 'service'`);
    expect(rows).toHaveLength(1);
    await test.sql(`update core.api_token set kind = 'personal' where id = ?`, [rows[0].id]);
    await asToken('get', '/core/session', service.token).expect(401);
    await test.sql(`update core.api_token set kind = 'service' where id = ?`, [rows[0].id]);
    await asToken('get', '/core/session', service.token).expect(200);
    // The overview of the administrator lists both kinds, with the owner of a personal token.
    const all = (await get('/core/tokens').expect(200)).body as { kind: string; ownerName: string | null; token?: string }[];
    expect(all.some((t) => t.kind === 'service' && t.ownerName === null)).toBe(true);
    expect(all.some((t) => t.kind === 'personal' && t.ownerName === 'leser')).toBe(true);
    // Only metadata: the prefix, never the token or its hash.
    expect(all.every((t) => t.token === undefined && !('hash' in t))).toBe(true);
  });
});

describe('the end of a personal access token', () => {
  it('is revoked by the owner only; a foreign token does not exist for others', async () => {
    await clean();
    const owner = await login('leser');
    const created = await createToken(owner, ['masterdata.persons.read']);
    const other = await login('schreiber');
    expect(((await get('/core/me/tokens', other).expect(200)).body as { id: string }[]).map((t) => t.id)).not.toContain(created.id);
    await del(`/core/me/tokens/${created.id}`, other).expect(404);
    await asToken('get', '/masterdata/persons', created.token).expect(200);
    await del(`/core/me/tokens/${created.id}`, owner).expect(204);
    await asToken('get', '/masterdata/persons', created.token).expect(401);
    const audit = (await get('/core/audit?action=tokens.personal.revoked').expect(200)).body as { details: { tokenId: string } }[];
    expect(audit.map((a) => a.details.tokenId)).toContain(created.id);
  });

  it('can be revoked by an administrator without locking the account of the user', async () => {
    await clean();
    const owner = await login('leser');
    const created = await createToken(owner, ['masterdata.persons.read']);
    await del(`/core/tokens/${created.id}`).expect(204);
    await asToken('get', '/masterdata/persons', created.token).expect(401);
    // The user is still active and logs in as before.
    await login('leser');
    expect((await test.sql<{ active: boolean }>(`select active from core."user" where id = ?`, [ids.reader]))[0].active).toBe(true);
  });

  it('ends at the expiry date, at deactivation, at a password reset by the administrator and without the right', async () => {
    await clean();
    const cookie = await login('leser');
    const expiring = await createToken(cookie, ['masterdata.persons.read']);
    await asToken('get', '/core/session', expiring.token).expect(200);
    await test.sql(`update core.api_token set expires_at = now() - interval '1 minute' where id = ?`, [expiring.id]);
    await asToken('get', '/core/session', expiring.token).expect(401);

    // Without an expiry a personal token does not work at all.
    const noExpiry = await createToken(cookie, ['masterdata.persons.read']);
    await test.sql(`update core.api_token set expires_at = null where id = ?`, [noExpiry.id]);
    await asToken('get', '/core/session', noExpiry.token).expect(401);

    // Deactivating the user stops the token, reactivating does not bring back revoked ones.
    const other = await login('schreiber');
    const token = await createToken(other, ['masterdata.persons.read']);
    const target = (await get(`/core/users/${ids.writer}`).expect(200)).body;
    await put(`/core/users/${ids.writer}`, { ...target, active: false }).expect(200);
    await asToken('get', '/core/session', token.token).expect(401);
    await put(`/core/users/${ids.writer}`, { ...target, active: true }).expect(200);
    await asToken('get', '/core/session', token.token).expect(401);

    // A password reset by the administrator revokes the personal tokens.
    const second = await login('schreiber');
    const next = await createToken(second, ['masterdata.persons.read']);
    await asToken('get', '/core/session', next.token).expect(200);
    await put(`/core/users/${ids.writer}`, { ...target, password: 'neues-passwort-123' }).expect(200);
    await asToken('get', '/core/session', next.token).expect(401);
    // Back to the known password for the following tests.
    await put(`/core/users/${ids.writer}`, { ...target, password: 'schreiber-passwort-1' }).expect(200);

    // The administrator takes the right to hold personal tokens away: existing tokens stop working.
    const holder = await login('verwalter');
    const last = await createToken(holder, ['masterdata.persons.read']);
    await asToken('get', '/core/session', last.token).expect(200);
    const role = (await get('/core/roles')).body.find((r: { id: string }) => r.id === roles.manager);
    await put(`/core/roles/${roles.manager}`, { ...role, permissions: role.permissions.filter((p: string) => p !== 'core.tokens.personal') }).expect(200);
    await asToken('get', '/core/session', last.token).expect(401);
  });

  it('only works from the allowed addresses', async () => {
    await clean();
    const cookie = await login('leser');
    const bound = await createToken(cookie, ['masterdata.persons.read'], { allowedAddresses: ['192.0.2.7'] });
    // The test client comes from the loopback address.
    await asToken('get', '/core/session', bound.token).expect(401);
    const open = await createToken(cookie, ['masterdata.persons.read'], { allowedAddresses: ['127.0.0.0/8', '::1'] });
    await asToken('get', '/core/session', open.token).expect(200);
  });

  it('is limited per token', async () => {
    await clean();
    const cookie = await login('leser');
    const limited = await createToken(cookie, ['masterdata.persons.read']);
    const another = await createToken(cookie, ['masterdata.persons.read']);
    let last = 200;
    for (let i = 0; i < 310 && last === 200; i++) last = (await asToken('get', '/core/session', limited.token)).status;
    expect(last).toBe(429);
    expect((await asToken('get', '/core/session', limited.token).expect(429)).body.code).toBe('tokens.rateLimited');
    // Another token of the same user has its own limit.
    await asToken('get', '/core/session', another.token).expect(200);
  });

  it('is not created while an administrator acts as the user', async () => {
    const started = await post(`/core/users/${ids.reader}/impersonate`, { reason: 'Test der Ansicht' }).expect(200);
    const cookie = String(started.headers['set-cookie']).split(',').map((c) => c.trim().split(';')[0]).find((c) => c.startsWith('forga_session='))!;
    await test.elevate(cookie);
    expect((await post('/core/me/tokens', { name: 'X', scopes: ['masterdata.persons.read'] }, cookie).expect(403)).body.code).toBe('tokens.impersonation');
    await post('/core/impersonation/end', {}, cookie).expect(200);
  });
});

describe('credentials and bulk exports', () => {
  const CREDENTIAL = ['personal.manage', 'personal.read', 'info-terminal.manage', 'info-terminal.read', 'mp-feuer.transfer', 'incidents.compensation.export', 'masterdata.lists.contact', 'training.settings.manage'];

  it('are refused as scopes, and a token that somehow holds them reaches nothing that hands out logins or links', async () => {
    await clean();
    const cookie = await login('zugang');
    for (const scope of CREDENTIAL) {
      expect((await post('/core/me/tokens', { name: 'X', scopes: [scope] }, cookie).expect(400)).body.code, scope).toBe('tokens.forbiddenScopes');
    }
    expect(((await get('/core/me/tokens/scopes', cookie).expect(200)).body as { id: string }[]).map((p) => p.id)).toEqual(['masterdata.persons.read']);
    // Even written into the database (restored dump, manual change) the scopes grant nothing.
    const { token, id } = await createToken(cookie, ['masterdata.persons.read']);
    await test.sql(`update core.api_token set scopes = ?::jsonb where id = ?`, [JSON.stringify(['masterdata.persons.read', ...CREDENTIAL]), id]);
    const session = (await asToken('get', '/core/session', token).expect(200)).body;
    expect(Object.keys(session.permissions)).toEqual(['masterdata.persons.read']);
    for (const [method, path] of [
      ['get', '/personal/links'],
      ['get', `/personal/persons/${ids.personA}/link`],
      ['post', `/personal/persons/${ids.personA}/link/show`],
      ['post', `/personal/persons/${ids.personA}/link/mail`],
      ['get', '/info-terminal/terminals'],
      ['post', '/info-terminal/terminals/1/link'],
      ['post', '/info-terminal/terminals/1/rotate'],
      ['post', '/info-terminal/kiosk/session'],
      ['get', '/mp-feuer/runs'],
      ['get', '/training/feed-links'],
      ['get', '/incidents/compensation/export'],
      ['post', `/masterdata/persons/${ids.personA}/device-tokens`],
      ['get', '/somenewmodule/anything'],
    ] as const) {
      const response = await asToken(method, path, token, method === 'post' ? {} : undefined);
      // Closed by path, or open module path but without the permission (the scope grants nothing).
      expect(response.status, `${method} ${path}`).toBe(403);
      expect(['auth.tokenForbidden', 'auth.forbidden'], `${method} ${path}`).toContain(response.body.code);
    }
  });
});

describe('address, token in history and audit, lifecycle', () => {
  it('reads the address of the client from the right, so a spoofed X-Forwarded-For does not pass the address filter', async () => {
    await clean();
    const cookie = await login('leser');
    const bound = await createToken(cookie, ['masterdata.persons.read'], { allowedAddresses: ['192.0.2.7'] });
    const from = (forwarded: string) => test.http.get('/api/core/session').set('Authorization', `Bearer ${bound.token}`).set('X-Forwarded-For', forwarded);
    // The proxy (loopback) appends the address it saw.
    await from('192.0.2.7').expect(200);
    await from('::ffff:192.0.2.7').expect(200);
    // The client wrote 192.0.2.7 itself in front of its real address: the entry from the right counts.
    await from('192.0.2.7, 198.51.100.9').expect(401);
    await from('198.51.100.9').expect(401);
    await from('not-an-address').expect(401);
  });

  it('treats an unreadable X-Forwarded-For line as an unknown address, in trusted-proxy and in hop-count mode', async () => {
    await clean();
    const cookie = await login('leser');
    // The proxy itself (the loopback address of the test client) is inside the allowed network: a header the server cannot
    // read must not fall back to it.
    const bound = await createToken(cookie, ['masterdata.persons.read'], { allowedAddresses: ['127.0.0.0/8'] });
    // One header line per entry (superagent sends an array as several lines).
    const from = (lines: string[]) => test.http.get('/api/core/session').set('Authorization', `Bearer ${bound.token}`).set({ 'X-Forwarded-For': lines } as unknown as Record<string, string>);
    for (const mode of ['loopback', '1']) {
      process.env.FORGA_TRUST_PROXY = mode;
      await from(['127.0.0.1']).expect(200);
      await from(['203.0.113.9\u00ff']).expect(401);
      await from(['127.0.0.1', '\u00ff']).expect(401);
      await from(['\u00ff, 127.0.0.1']).expect(401);
    }
    process.env.FORGA_TRUST_PROXY = 'loopback';
  });

  it('marks changes made with a token in history and audit', async () => {
    await clean();
    const cookie = await login('schreiber');
    const writing = await createToken(cookie, ['masterdata.persons.read', 'masterdata.persons.write']);
    const viaToken = (await asToken('post', '/masterdata/persons', writing.token, marker('Mit', ids.a)).expect(201)).body.id;
    const own = (await post('/masterdata/persons', marker('Ohne', ids.a), cookie).expect(201)).body.id;
    const rows = await test.sql<{ entity_id: string; token_id: string | null }>(`select entity_id, token_id from core.history where entity = 'masterdata.person' and entity_id in (?, ?)`, [viaToken, own]);
    expect(rows.find((r) => r.entity_id === viaToken)?.token_id).toBe(writing.id);
    expect(rows.find((r) => r.entity_id === own)?.token_id).toBeNull();
    // The audit entry of the creation holds the token, in the same transaction as the token itself.
    const created = await test.sql<{ details: { tokenId: string } }>(`select details from core.audit where action = 'tokens.personal.created' and details->>'tokenId' = ?`, [writing.id]);
    expect(created).toHaveLength(1);
    // The history names the token ("über Token …"); a change without a token names none.
    const history = (await get(`/core/history/masterdata.person/${viaToken}`).expect(200)).body as { tokenId: string | null; tokenName: string | null }[];
    expect(history[0]).toMatchObject({ tokenId: writing.id, tokenName: 'Assistent' });
    expect((await get(`/core/history/masterdata.person/${own}`).expect(200)).body[0]).toMatchObject({ tokenId: null, tokenName: null });
    // The audit log names it as well, for an entry with `viaTokenId` (here written directly: the token itself reads and writes only person data).
    await test.sql(`insert into core.audit (id, "timestamp", user_id, action, details) values (gen_random_uuid(), now(), null, 'masterdata.test-via-token', ?::jsonb)`, [JSON.stringify({ viaTokenId: writing.id })]);
    const entries = (await get('/core/audit?action=masterdata.test-via-token').expect(200)).body as { viaTokenName: string | null }[];
    expect(entries[0]?.viaTokenName).toBe('Assistent');
  });

  it('ends at a new password and when all other sessions are ended; anonymised names and the export', async () => {
    await clean();
    const cookie = await login('leser');
    const first = await createToken(cookie, ['masterdata.persons.read']);
    await asToken('get', '/core/session', first.token).expect(200);
    await post('/core/me/sessions/end-others', {}, cookie).expect(200);
    await asToken('get', '/core/session', first.token).expect(401);
    const second = await createToken(cookie, ['masterdata.persons.read']);
    await put('/core/password', { current: 'leser-passwort-1', new: 'leser-neues-passwort-2' }, cookie).expect(200);
    await asToken('get', '/core/session', second.token).expect(401);
    await put('/core/password', { current: 'leser-neues-passwort-2', new: 'leser-passwort-1' }, await test.login({ username: 'leser', password: 'leser-neues-passwort-2' })).expect(200);
    // The export of the administrator names the kind.
    const exported = (JSON.parse((await get('/core/export/core').expect(200)).text) as { data: { apiTokens: { kind: string }[] } }).data;
    expect(exported.apiTokens.some((t) => t.kind === 'personal')).toBe(true);
  });
});

describe('every change of the credentials ends the personal access tokens', () => {
  it('ends them at the password reset by e-mail and when a new e-mail address is confirmed', async () => {
    await clean();
    await put('/core/settings/brigade', { name: 'Feuerwehr Musterstadt', publicUrl: 'https://forga.example.org' }).expect(200);
    const target = (await get(`/core/users/${ids.reader}`).expect(200)).body;
    await put(`/core/users/${ids.reader}`, { ...target, email: 'leser@example.org' }).expect(200);
    const cookie = await login('leser');
    const token = await createToken(cookie, ['masterdata.persons.read']);
    await asToken('get', '/core/session', token.token).expect(200);
    await test.http.post('/api/core/password-reset').set(UI).send({ login: 'leser' }).expect(200);
    const link = /reset-password\?token=([\w-]+)/.exec(test.mail.sent.at(-1)!.text)![1];
    await test.http.post('/api/core/password-reset/confirm').set(UI).send({ token: link, password: 'leser-passwort-1' }).expect(200);
    await asToken('get', '/core/session', token.token).expect(401);
    // The administrator changing the address ends them as well.
    const again = await createToken(await login('leser'), ['masterdata.persons.read']);
    await put(`/core/users/${ids.reader}`, { ...target, email: 'leser2@example.org' }).expect(200);
    await asToken('get', '/core/session', again.token).expect(401);
  });
});

describe('documents and bulk exports', () => {
  it('stay closed to a token in every open module', async () => {
    await clean();
    const { token } = await createToken(await login('leser'), ['masterdata.persons.read']);
    for (const path of [
      '/compensation/runs/1/export.xlsx',
      '/compensation/runs/1/statements.pdf',
      '/cost-recovery/export',
      '/incidents/incidents/1/export',
      '/incidents/reports/1/pdf',
      '/masterdata/persons/honors/certificates.pdf',
      '/promotions/lists/1/certificates.pdf',
      '/equipment/items/labels/printed',
    ]) {
      expect((await asToken('get', path, token).expect(403)).body.code, path).toBe('auth.tokenForbidden');
    }
    const roleScopes = (await get('/core/me/tokens/scopes', await login('leser')).expect(200)).body as { id: string }[];
    expect(roleScopes.map((p) => p.id)).not.toContain('compensation.runs.read');
    expect((await post('/core/me/tokens', { name: 'X', scopes: ['compensation.runs.read'] }, await login('zugang')).expect(400)).body.code).toBe('tokens.forbiddenScopes');
  });
});

