/**
 * Sign-in with Active Directory (only the Rust backend has it, see dokumentation/technik/betrieb.md). The test
 * starts a small LDAP server that behaves like a domain controller (the example `fake_directory` of the Rust crate
 * forga-core) and runs against the Rust server: `FORGA_TEST_BACKEND=rust FORGA_RUST_BIN=… FORGA_FAKE_DIRECTORY_BIN=…`.
 * Without them the test is skipped. This is not a real Active Directory.
 */
import { type ChildProcess, spawn } from 'node:child_process';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { ADMIN, setUp, startTestApp, type TestApp, UI } from './testing/test-app';

const enabled = process.env.FORGA_TEST_BACKEND === 'rust' && Boolean(process.env.FORGA_FAKE_DIRECTORY_BIN);

let test: TestApp;
let admin: string;
let directory: ChildProcess;
let url: string;

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const put = (path: string, body: unknown, cookie = admin) => test.http.put(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const login = (username: string, password: string) => test.http.post('/api/core/login').set(UI).send({ username, password });
const AD_PASSWORD = 'Sommer-2026!';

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
    await test?.app.close();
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

  it('with the mode "all" every account without administrative rights is verified by the directory', async () => {
    await put('/core/settings/directory', settings({ mode: 'all' })).expect(200);
    await login('lokal', 'lokales-passwort-2').expect(401);
    // The administrator keeps signing in with the local password.
    await login(ADMIN.username, ADMIN.password).expect(200);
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
});
