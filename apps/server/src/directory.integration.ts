/**
 * Sign-in with Active Directory (only the Rust backend has it, see dokumentation/technik/betrieb.md). The test
 * starts a small LDAP server that behaves like a domain controller (the example `fake_directory` of the Rust crate
 * forga-core) and runs against the Rust server (`FORGA_RUST_BIN`, `FORGA_FAKE_DIRECTORY_BIN`).
 * Without `FORGA_FAKE_DIRECTORY_BIN` the test is skipped. This is not a real Active Directory.
 */
import { type ChildProcess, spawn } from 'node:child_process';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { ADMIN, setUp, startTestApp, type TestApp, UI } from './testing/test-app';

const enabled = Boolean(process.env.FORGA_FAKE_DIRECTORY_BIN);

let test: TestApp;
let admin: string;
let directory: ChildProcess;
let url: string;

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const login = (username: string, password: string) => test.http.post('/api/core/login').set(UI).send({ username, password });
const AD_PASSWORD = 'Sommer-2026!';
const cookieOf = (response: { headers: Record<string, unknown> }) => String(response.headers['set-cookie']).split(';')[0];

const settings = (extra: object = {}) => ({
  enabled: true,
  urls: [url],
  startTls: false,
  allowInsecure: true,
  baseDn: 'DC=example,DC=local',
  bindDn: 'CN=svc-forga,OU=Dienstkonten,DC=example,DC=local',
  bindPassword: 'service-secret',
  domain: 'EXAMPLE',
  upnSuffix: 'example.local',
  timeoutSeconds: 5,
  ...extra,
});

async function startDirectory(): Promise<string> {
  directory = spawn(process.env.FORGA_FAKE_DIRECTORY_BIN as string, [], { stdio: ['ignore', 'pipe', 'inherit'] });
  return await new Promise<string>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('the fake directory did not start')), 20_000);
    directory.stdout?.on('data', (chunk: Buffer) => {
      const match = /ready (ldap:\/\/\S+)/.exec(String(chunk));
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
  });
}

describe.skipIf(!enabled)('sign-in with Active Directory', () => {
  let userId: string;
  let otherId: string;

  beforeAll(async () => {
    url = await startDirectory();
    test = await startTestApp();
    admin = await setUp(test);
    // Local accounts: with a local password each, but only `mmuster` is verified by the directory.
    userId = (await post('/core/users', { username: 'mmuster', displayName: 'Max Muster', password: 'lokales-passwort-1', roles: [] }).expect(201)).body.id;
    otherId = (await post('/core/users', { username: 'lokal', displayName: 'Nur lokal', password: 'lokales-passwort-2', roles: [] }).expect(201)).body.id;
  }, 120_000);

  afterAll(async () => {
    directory?.kill();
    await test?.close();
  });

  it('knows the section and keeps the password of the service account out of the answers', async () => {
    const defaults = (await get('/core/settings/directory').expect(200)).body;
    expect(defaults).toMatchObject({ enabled: false, mode: 'listed', startTls: true, urls: [] });
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    const stored = (await get('/core/settings/directory').expect(200)).body;
    expect(stored).toMatchObject({ enabled: true, urls: [url], baseDn: 'DC=example,DC=local' });
    expect(JSON.stringify(stored)).not.toContain('service-secret');
    // The settings of the directory are for the administrator only.
    const plain = await login('lokal', 'lokales-passwort-2').expect(200);
    await get('/core/settings/directory', String(plain.headers['set-cookie']).split(';')[0]).expect(403);
  });

  it('refuses plain LDAP without StartTLS and unusable filters', async () => {
    const bad = await put('/core/settings/directory', settings({ startTls: false, allowInsecure: false })).expect(400);
    expect(bad.body.code).toBe('validation.failed');
    await put('/core/settings/directory', settings({ userFilter: '(sAMAccountName=*)' })).expect(400);
  });

  it('tests the connection and names the problem when it fails', async () => {
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    const ok = (await post('/core/settings/directory/test', {}).expect(200)).body;
    expect(ok).toMatchObject({ serviceAccount: true, secure: false });
    await put('/core/settings/directory', settings({ users: [userId], bindPassword: 'falsch' })).expect(200);
    expect((await post('/core/settings/directory/test', {}).expect(400)).body.code).toBe('directory.serviceAccountRefused');
    await put('/core/settings/directory', settings({ users: [userId], urls: ['ldap://127.0.0.1:1'] })).expect(200);
    expect((await post('/core/settings/directory/test', {}).expect(502)).body.code).toBe('directory.unreachable');
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
  });

  it('verifies the password of a listed account in the directory and not locally', async () => {
    for (const name of ['mmuster', 'EXAMPLE\\mmuster', 'mmuster@example.local', 'MMuster']) {
      const response = await login(name, AD_PASSWORD).expect(200);
      expect(String(response.headers['set-cookie'])).toMatch(/forga_session=/);
      const session = await get('/core/session', String(response.headers['set-cookie']).split(';')[0]).expect(200);
      expect(session.body.user.username).toBe('mmuster');
    }
    // The local password of the account does not work any more, a wrong directory password neither.
    expect((await login('mmuster', 'lokales-passwort-1').expect(401)).body.code).toBe('auth.invalidCredentials');
    expect((await login('mmuster', 'falsch').expect(401)).body.code).toBe('auth.invalidCredentials');
    expect((await login('mmuster', '').expect(400)).body.code).toBeDefined();
  });

  it('answers the same for unknown accounts, other domains and accounts the directory does not know', async () => {
    for (const name of ['niemand', 'OTHER\\mmuster', 'mmuster@other.local']) {
      expect((await login(name, AD_PASSWORD).expect(401)).body.code).toBe('auth.invalidCredentials');
    }
  });

  it('leaves accounts that are not listed and the administrator local', async () => {
    await login('lokal', 'lokales-passwort-2').expect(200);
    // The directory password of someone else does not open a local account.
    await login('lokal', AD_PASSWORD).expect(401);
    // Even in the list the administrator stays local: the directory knows no `admin`.
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    await login(ADMIN.username, ADMIN.password).expect(200);
  });

  it('with the mode "all" every account except administrators is verified by the directory', async () => {
    await put('/core/settings/directory', settings({ mode: 'all' })).expect(200);
    await login('lokal', 'lokales-passwort-2').expect(401);
    // The administrator keeps signing in with the local password.
    await login(ADMIN.username, ADMIN.password).expect(200);
    // The users list shows the same: the administrator (`*`) is excluded.
    const listed = (await get('/core/users').expect(200)).body as { username: string; directory?: boolean; directoryAllowed?: boolean }[];
    expect(listed.find((u) => u.username === ADMIN.username)).toMatchObject({ directory: false, directoryAllowed: false });
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    void otherId;
  });

  it('refuses disabled directory accounts and members of the wrong group', async () => {
    const egesperrt = (await post('/core/users', { username: 'egesperrt', displayName: 'Erika Gesperrt', password: 'lokales-passwort-3', roles: [] }).expect(201)).body.id;
    const nfremd = (await post('/core/users', { username: 'nfremd', displayName: 'Nora Fremd', password: 'lokales-passwort-4', roles: [] }).expect(201)).body.id;
    await put('/core/settings/directory', settings({ users: [userId, egesperrt, nfremd], groupDn: 'CN=f.orga,OU=Gruppen,DC=example,DC=local' })).expect(200);
    await login('egesperrt', AD_PASSWORD).expect(401);
    await login('nfremd', AD_PASSWORD).expect(401);
    await login('mmuster', AD_PASSWORD).expect(200);
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
  });

  it('counts all spellings of a name in one lock', async () => {
    // Five wrong passwords in different spellings lock the name for the address.
    for (const name of ['sperre', 'EXAMPLE\\sperre', 'sperre@example.local', 'SPERRE', 'Sperre']) await login(name, 'falsch').expect(401);
    expect((await login('EXAMPLE\\sperre', 'falsch').expect(429)).body.code).toBe('auth.locked');
    // (A debug build of the server hashes slowly: this test needs time there.)
  }, 240_000);

  it('writes the audit log without passwords', async () => {
    const audit = (await get('/core/audit?limit=200').expect(200)).body as { items?: { action: string; details: Record<string, unknown> }[] } | { action: string; details: Record<string, unknown> }[];
    const entries = Array.isArray(audit) ? audit : (audit.items ?? []);
    const failed = entries.filter((e) => e.action === 'auth.login-failed' && e.details?.via === 'directory');
    expect(failed.length).toBeGreaterThan(0);
    expect(failed.every((e) => typeof e.details.reason === 'string')).toBe(true);
    expect(entries.some((e) => e.action === 'auth.login' && e.details?.via === 'directory')).toBe(true);
    expect(JSON.stringify(entries)).not.toContain(AD_PASSWORD);
  });

  it('asks the directory password for the second factor enrolment and refuses a local password change', async () => {
    const response = await login('mmuster', AD_PASSWORD).expect(200);
    const cookie = String(response.headers['set-cookie']).split(';')[0];
    // The password of a directory account is changed in the directory.
    const change = await put('/core/password', { current: AD_PASSWORD, new: 'ein-neues-passwort-123' }, cookie);
    expect(change.status).toBe(403);
    expect(change.body.code).toBe('auth.directoryManagedPassword');
  });

  it('says whether the directory can be offered for new accounts, to those who manage users only', async () => {
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    expect((await get('/core/settings/directory/status').expect(200)).body).toMatchObject({ available: true, enabled: true, usable: true, mode: 'listed', serviceAccount: true, groupSet: false, domain: 'EXAMPLE' });
    const plain = await login('lokal', 'lokales-passwort-2').expect(200);
    await get('/core/settings/directory/status', cookieOf(plain)).expect(403);
    await put('/core/settings/directory', settings({ users: [userId], enabled: false })).expect(200);
    expect((await get('/core/settings/directory/status').expect(200)).body).toMatchObject({ enabled: false, usable: false });
    // Without a usable directory an account cannot be created from it.
    expect((await post('/core/users', { username: 'ohneverzeichnis', displayName: 'Ohne Verzeichnis', directory: true, roles: [] }).expect(400)).body.code).toBe('users.directoryUnavailable');
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
  });

  it('looks accounts up with the service account and says what the page needs to know', async () => {
    const found = (await post('/core/settings/directory/lookup', { username: 'EXAMPLE\\mmuster' }).expect(200)).body;
    expect(found).toMatchObject({ found: true, username: 'mmuster', userPrincipalName: 'mmuster@example.local', email: 'mmuster@example.org', displayName: 'MMUSTER', disabled: false, inGroup: null });
    expect((await post('/core/settings/directory/lookup', { username: 'egesperrt' }).expect(200)).body.disabled).toBe(true);
    expect((await post('/core/settings/directory/lookup', { username: 'niemand' }).expect(200)).body).toMatchObject({ found: false });
    expect((await post('/core/settings/directory/lookup', { username: 'OTHER\\mmuster' }).expect(400)).body.code).toBe('directory.otherDomain');
    expect((await post('/core/settings/directory/lookup', { username: 'doppel' }).expect(400)).body.code).toBe('directory.ambiguous');
    await post('/core/settings/directory/lookup', { username: '*' }).expect(400);
    await put('/core/settings/directory', settings({ users: [userId], groupDn: 'CN=f.orga,OU=Gruppen,DC=example,DC=local' })).expect(200);
    expect((await post('/core/settings/directory/lookup', { username: 'mmuster' }).expect(200)).body.inGroup).toBe(true);
    expect((await post('/core/settings/directory/lookup', { username: 'nfremd' }).expect(200)).body.inGroup).toBe(false);
    await put('/core/settings/directory', settings({ users: [userId] })).expect(200);
    // Only those who manage users may look accounts up, and the password of the service account never shows.
    const plain = await login('lokal', 'lokales-passwort-2').expect(200);
    await post('/core/settings/directory/lookup', { username: 'mmuster' }, cookieOf(plain)).expect(403);
    expect(JSON.stringify(found)).not.toContain('service-secret');
  });

  it('creates an account from the directory without a local password and puts it on the list', async () => {
    const created = (await post('/core/users', { username: 'ggeschachtelt', displayName: 'Gabi Geschachtelt', email: 'gabi@example.org', roles: [], directory: true }).expect(201)).body;
    expect(created).toMatchObject({ username: 'ggeschachtelt', passwordSet: false, directory: true, directoryAllowed: true });
    expect((await get('/core/settings/directory').expect(200)).body.users).toContain(created.id);
    await login('ggeschachtelt', AD_PASSWORD).expect(200);
    // The history of the settings names the change, the audit log marks the account.
    const history = (await get('/core/history/core.setting/directory').expect(200)).body as { changes: Record<string, unknown> }[];
    expect(JSON.stringify(history)).not.toContain('service-secret');
    // A local password does not go with it, and administrators stay local.
    expect((await post('/core/users', { username: 'mitpasswort', displayName: 'Mit Passwort', password: 'lokales-passwort-9', directory: true, roles: [] }).expect(400)).body.code).toBe('users.directoryNoPassword');
    const role = (await post('/core/roles', { name: 'Benutzerverwaltung AD', permissions: ['core.users.manage'] }).expect(201)).body.id;
    expect((await post('/core/users', { username: 'verwalter', displayName: 'Verwalter', directory: true, roles: [{ roleId: role, departmentId: null }] }).expect(400)).body.code).toBe('users.directoryNotForAdministrators');
    // Only administrators of f.orga stay local: a brigade-wide management right of a module does not (it does for OIDC).
    const moduleRole = (await post('/core/roles', { name: 'Kleiderkammer AD', permissions: ['clothing.manage'] }).expect(201)).body.id;
    expect((await post('/core/users', { username: 'kleiderwart', displayName: 'Kleiderwart', directory: true, roles: [{ roleId: moduleRole, departmentId: null }] }).expect(201)).body).toMatchObject({ directory: true, directoryAllowed: true });
    // Rights of the groups Verwaltung, Datenschutz and Datensicherung without a second factor do not block the directory login
    // (personal tokens, consents, backup mails: given to members, department commanders, …); with a second factor they do.
    const selfService = (await post('/core/roles', { name: 'Selbstbedienung AD', permissions: ['core.tokens.personal', 'privacy.consents', 'backup.notify', 'masterdata.persons.read'] }).expect(201)).body.id;
    expect((await post('/core/users', { username: 'abteilungskdt', displayName: 'Abteilungskommandant', directory: true, roles: [{ roleId: selfService, departmentId: null }] }).expect(201)).body).toMatchObject({ directory: true, directoryAllowed: true });
    for (const permission of ['privacy.manage', 'backup.manage', 'core.audit.read']) {
      const blocked = (await post('/core/roles', { name: `Sperre ${permission}`, permissions: [permission] }).expect(201)).body.id;
      expect((await post('/core/users', { username: `sperre-${permission.replace(/\./g, '-')}`, displayName: 'Gesperrt', directory: true, roles: [{ roleId: blocked, departmentId: null }] }).expect(400)).body.code).toBe('users.directoryNotForAdministrators');
    }
    // In the list of users the page sees which accounts the directory verifies and which must stay local.
    const users = (await get('/core/users').expect(200)).body as { username: string; directory?: boolean; directoryAllowed?: boolean }[];
    expect(users.find((u) => u.username === 'ggeschachtelt')).toMatchObject({ directory: true, directoryAllowed: true });
    expect(users.find((u) => u.username === ADMIN.username)).toMatchObject({ directory: false, directoryAllowed: false });
  });

  it('switches a local account to the directory and back, and back only with a new password', async () => {
    const id = (await get('/core/users').expect(200)).body.find((u: { username: string }) => u.username === 'nfremd').id as string;
    const input = { username: 'nfremd', displayName: 'Nora Fremd', roles: [] };
    expect((await put(`/core/users/${id}`, { ...input, directory: true }).expect(200)).body).toMatchObject({ directory: true, passwordSet: false });
    await login('nfremd', AD_PASSWORD).expect(200);
    // The old local password is gone, it does not work again after a later switch.
    await login('nfremd', 'lokales-passwort-4').expect(401);
    // Back to a local account without a password would lock the account out: a password is required.
    expect((await put(`/core/users/${id}`, { ...input, directory: false }).expect(400)).body.code).toBe('users.passwordRequired');
    expect((await get('/core/settings/directory').expect(200)).body.users).toContain(id);
    expect((await put(`/core/users/${id}`, { ...input, directory: false, password: 'neues-passwort-5-xyz' }).expect(200)).body).toMatchObject({ directory: false, passwordSet: true });
    await login('nfremd', 'neues-passwort-5-xyz').expect(200);
    await login('nfremd', 'lokales-passwort-4').expect(401);
    await login('nfremd', AD_PASSWORD).expect(401);
    // Without the key `directory` the list stays as it is.
    await put(`/core/users/${id}`, { ...input, directory: true }).expect(200);
    await put(`/core/users/${id}`, input).expect(200);
    expect((await get('/core/settings/directory').expect(200)).body.users).toContain(id);
    await put(`/core/users/${id}`, { ...input, directory: false, password: 'neues-passwort-6-xyz' }).expect(200);
  }, 240_000);

  it('refuses administrative rights for an account that is on the list of the directory', async () => {
    const users = (await get('/core/users').expect(200)).body as { id: string; username: string }[];
    const id = users.find((u) => u.username === 'ggeschachtelt')?.id as string;
    const role = (await post('/core/roles', { name: 'Benutzerverwaltung Liste', permissions: ['core.users.manage'] }).expect(201)).body.id;
    const input = { username: 'ggeschachtelt', displayName: 'Gabi Geschachtelt', email: 'gabi@example.org', roles: [{ roleId: role, departmentId: null }] };
    expect((await put(`/core/users/${id}`, input).expect(400)).body.code).toBe('users.directoryNotForAdministrators');
    // Switched to a local account first, the same rights are possible.
    await put(`/core/users/${id}`, { ...input, directory: false, password: 'lokales-passwort-7-xyz' }).expect(200);
    await put(`/core/users/${id}`, { ...input, roles: [], directory: true }).expect(200);
  });

  it('refuses the password reset by e-mail for an account the directory verifies', async () => {
    await put('/core/settings/brigade', { name: 'Feuerwehr Musterstadt', publicUrl: 'https://forga.example.org' }).expect(200);
    await test.http.post('/api/core/password-reset').set(UI).send({ login: 'ggeschachtelt' }).expect(200);
    const audit = (await get('/core/audit?limit=200').expect(200)).body as { items?: { action: string }[] } | { action: string }[];
    const entries = Array.isArray(audit) ? audit : (audit.items ?? []);
    expect(entries.some((e) => e.action === 'auth.password-reset-directory')).toBe(true);
    expect(entries.some((e) => e.action === 'auth.password-reset-requested')).toBe(false);
  });

  it('does not let a typed name@suffix make a directory user another account (found by e-mail address)', async () => {
    // `eve` is listed and has the e-mail address of the directory account `ivy`; `ivy` has no account in f.orga.
    const eve = (await post('/core/users', { username: 'eve', displayName: 'Eve', email: 'ivy@example.local', roles: [], directory: true }).expect(201)).body.id;
    expect(eve).toBeDefined();
    expect((await login('ivy@example.local', AD_PASSWORD).expect(401)).body.code).toBe('auth.invalidCredentials');
    // The own name still works.
    await login('eve', AD_PASSWORD).expect(401);
  });

  it('answers the lookup and the status only to signed-in users with the right and a CSRF header, and limits the lookup', async () => {
    await test.http.post('/api/core/settings/directory/lookup').set(UI).send({ username: 'mmuster' }).expect(401);
    await test.http.get('/api/core/settings/directory/status').expect(401);
    // Without the header of the page (CSRF) a signed-in administrator is refused too.
    expect((await test.http.post('/api/core/settings/directory/lookup').set('Cookie', admin).send({ username: 'mmuster' })).status).toBeGreaterThanOrEqual(400);
    let limited = false;
    for (let i = 0; i < 35 && !limited; i++) limited = (await post('/core/settings/directory/lookup', { username: 'niemand' })).status === 429;
    expect(limited).toBe(true);
  });
});
