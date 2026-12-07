import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { ADMIN, setUp, startTestApp, type TestApp, UI } from './testing/test-app';

/**
 * HTTP equivalent of the trust-proxy checks of `data-protection.integration.ts` (which switches Express `trust proxy`
 * inside the process): the server starts with `FORGA_TRUST_PROXY`, so the header of the proxy counts.
 */
let test: TestApp;
let admin: string;

beforeAll(async () => {
  process.env.FORGA_TRUST_PROXY = 'loopback';
  test = await startTestApp();
  admin = await setUp(test);
});

afterAll(async () => {
  delete process.env.FORGA_TRUST_PROXY;
  await test?.app.close();
});

describe('behind a trusted TLS proxy', () => {
  it('sets HSTS and Secure cookies when the proxy says HTTPS, not without', async () => {
    const plain = await test.http.post('/api/core/login').set(UI).send(ADMIN).expect(200);
    expect(plain.headers['strict-transport-security']).toBeUndefined();
    expect(String(plain.headers['set-cookie'])).not.toMatch(/;\s*Secure/i);
    const secure = await test.http.post('/api/core/login').set(UI).set('X-Forwarded-Proto', 'https').send(ADMIN).expect(200);
    expect(secure.headers['strict-transport-security']).toMatch(/^max-age=\d+/);
    expect(String(secure.headers['set-cookie'])).toMatch(/;\s*Secure/i);
    const status = (await test.http.get('/api/core/security/status').set('Cookie', admin).set('X-Forwarded-Proto', 'https').expect(200)).body;
    expect(status).toMatchObject({ https: true, secureCookies: true });
  });

  it('shows the address of the client from the proxy in the list of signed-in devices', async () => {
    await test.http.post('/api/core/login').set(UI).set('X-Forwarded-For', '203.0.113.77').send(ADMIN).expect(200);
    const devices = (await test.http.get('/api/core/me/sessions').set('Cookie', admin).expect(200)).body as { address: string | null }[];
    expect(devices.map((d) => d.address)).toContain('203.0.113.x');
  });
});
