import type { INestApplication } from '@nestjs/common';
import { Test } from '@nestjs/testing';
import { MikroORM } from '@mikro-orm/core';
import { spawn, type ChildProcess } from 'node:child_process';
import request from 'supertest';
import { EntityManager } from '@mikro-orm/core';
import { hashSecret, Session, SettingsService } from '@forga/core-api';
import { resetTestDatabase, TEST_DATABASE_URL } from './test-database';

/** Header that marks requests from the UI (CSRF protection). */
export const UI = { 'x-forga': '1' };
export const ADMIN = { username: 'admin', password: 'sehr-geheim-123' };
/** Setup token of the test server (`FORGA_SETUP_TOKEN`). */
export const SETUP_TOKEN = 'test-setup-token';

/**
 * `FORGA_TEST_BACKEND=rust` with `FORGA_RUST_BIN=<path to forga-server>`: the HTTP requests of the tests go to the Rust
 * server, started on the freshly reset test database. The Nest application still runs in the process for what tests
 * do directly (database access, helpers); checks that read in-process state (e.g. the memory mailbox) cannot pass.
 */
async function startRustBackend(databaseUrl: string): Promise<{ url: string; child: ChildProcess }> {
  const bin = process.env.FORGA_RUST_BIN;
  if (!bin) throw new Error('FORGA_RUST_BIN is not set');
  const port = 3400 + Math.floor(Math.random() * 500);
  const child = spawn(bin, [], {
    env: {
      ...process.env,
      DATABASE_URL: databaseUrl,
      FORGA_LISTEN: `127.0.0.1:${port}`,
      FORGA_STAGE: 'test',
      FORGA_SECURE_COOKIES: 'false',
      FORGA_BACKUP_SCHEDULER: 'off',
      RUST_LOG: process.env.RUST_LOG ?? 'warn',
    },
    stdio: ['ignore', 'inherit', 'inherit'],
  });
  const url = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 100; i++) {
    try {
      if ((await fetch(`${url}/api/core/health`)).ok) return { url, child };
    } catch {
      /* not up yet */
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  child.kill();
  throw new Error('the Rust server did not start');
}

export interface TestApp {
  app: INestApplication;
  http: ReturnType<typeof request>;
  /**
   * Logs in and returns the session cookie. The session counts as confirmed with the second factor (step-up), as tests
   * of other features do not go through it; `{ elevated: false }` for a session as after a real login.
   */
  login(credentials?: { username: string; password: string }, options?: { elevated?: boolean }): Promise<string>;
  /** Marks a session as confirmed with the second factor (test shortcut instead of entering a code). */
  elevate(cookie: string): Promise<void>;
}

/** Test shortcut: confirms the session of a cookie for an hour without a code. */
async function elevateSession(app: INestApplication, cookie: string): Promise<void> {
  const token = decodeURIComponent(cookie.replace(/^forga_session=/, ''));
  await app.get(EntityManager).fork().nativeUpdate(Session, { id: hashSecret(token) }, { elevatedUntil: new Date(Date.now() + 60 * 60_000) });
}

/**
 * Starts the full server against an empty test database; `register` options e.g. add plugin modules. With
 * `keepDatabase` it starts like after a restart: the data stays, pending migrations run as in `main.ts`.
 */
export async function startTestApp(options: Parameters<typeof import('../app/app.module.js').AppModule.register>[0] = {}, start: { keepDatabase?: boolean } = {}): Promise<TestApp> {
  if (!start.keepDatabase) await resetTestDatabase();
  process.env.DATABASE_URL = TEST_DATABASE_URL;
  // Collect e-mails in memory and send digests only when a test asks for it.
  process.env.FORGA_MAIL_TRANSPORT = 'memory';
  process.env.FORGA_DIGEST_SCHEDULER = 'off';
  process.env.FORGA_RETENTION_SCHEDULER = 'off';
  process.env.FORGA_PRIVACY_SCHEDULER = 'off';
  process.env.FORGA_STATUS_SCHEDULER = 'off';
  process.env.FORGA_SETUP_TOKEN = SETUP_TOKEN;
  // Imported after DATABASE_URL is set: the ORM configuration is read when the module is evaluated.
  const { AppModule } = await import('../app/app.module.js');
  const { configureHttp } = await import('../app/http.js');
  const moduleRef = await Test.createTestingModule({ imports: [AppModule.register(options)] }).compile();
  const app = moduleRef.createNestApplication();
  configureHttp(app, options.plugins?.states ?? []);
  if (start.keepDatabase) await app.get(MikroORM).migrator.up();
  await app.init();
  // The second factor is off by default; the tests of step-up and of sensitive data run with it switched on.
  if (!start.keepDatabase) await app.get(SettingsService).set('security', { mfaEnabled: true });
  const rust = process.env.FORGA_TEST_BACKEND === 'rust' ? await startRustBackend(TEST_DATABASE_URL) : null;
  if (rust) {
    const close = app.close.bind(app);
    app.close = async () => {
      rust.child.kill();
      await close();
    };
  }
  const http = request(rust ? rust.url : app.getHttpServer());
  return {
    app,
    http,
    async login(credentials = ADMIN, loginOptions = {}) {
      const response = await http.post('/api/core/login').set(UI).send(credentials).expect(200);
      const cookie = String(response.headers['set-cookie']).split(';')[0];
      if (loginOptions.elevated !== false) await elevateSession(app, cookie);
      return cookie;
    },
    elevate: (cookie) => elevateSession(app, cookie),
  };
}

/** Runs the initial setup with the default administrator and returns the session cookie. */
export async function setUp(test: TestApp): Promise<string> {
  const response = await test.http
    .post('/api/core/setup').set(UI)
    .send({ setupToken: SETUP_TOKEN, brigadeName: 'Feuerwehr Musterstadt', displayName: 'Admin', ...ADMIN })
    .expect(201);
  const cookie = String(response.headers['set-cookie']).split(';')[0];
  await test.elevate(cookie);
  return cookie;
}

/** Recipient, purpose and expiry an API token needs (L23), for tests that create tokens. */
export const TOKEN_FIELDS = {
  recipient: 'Testsystem (Beispiel)',
  purpose: 'Integrationstest',
  expiresOn: new Date(Date.now() + 365 * 86_400_000).toISOString().slice(0, 10),
};
