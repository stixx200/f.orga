import type { INestApplication } from '@nestjs/common';
import { Test } from '@nestjs/testing';
import { MikroORM } from '@mikro-orm/core';
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import request from 'supertest';
import { EntityManager } from '@mikro-orm/core';
import { DomainEvents, hashSecret, MailService, Session, SettingsService } from '@forga/core-api';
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
/** Environment the Rust server reads once at start; Nest reads it per request, so a change restarts the server. */
const WATCHED_ENV = [
  'FORGA_SECRET_KEY', 'FORGA_BACKUP_ROOT', 'FORGA_STAGE', 'FORGA_PG_BIN', 'FORGA_MAINTENANCE_FILE', 'FORGA_BACKUP_SCHEDULER',
  'FORGA_RESTORE_EXIT', 'FORGA_IMPORT_URL_ALLOW_PRIVATE', 'FORGA_INSTANCE', 'FORGA_IMAGE_SEARCH', 'FORGA_IMAGE_SEARCH_TEST_URL', 'FORGA_BACKUP_SCHEDULER_TICK_MS', 'FORGA_RUST_BACKUP_SCHEDULER', 'FORGA_MP_FEUER_PART_SIZE', 'FORGA_MP_FEUER_PART_DELAY_MS', 'FORGA_TRUST_PROXY', 'FORGA_PUBLIC_URL', 'FORGA_PLUGINS_DIR',
];

interface RustBackend {
  url: string;
  child: ChildProcess;
  signature: string;
}

const sleepSync = (ms: number) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
const envSignature = () => JSON.stringify(WATCHED_ENV.map((name) => process.env[name] ?? null));

/** Starts the server and waits (synchronously, so a request helper can restart it between two calls). */
function spawnRust(databaseUrl: string): RustBackend {
  const bin = process.env.FORGA_RUST_BIN;
  if (!bin) throw new Error('FORGA_RUST_BIN is not set');
  const port = 3400 + Math.floor(Math.random() * 500);
  const child = spawn(bin, [], {
    env: {
      ...process.env,
      DATABASE_URL: databaseUrl,
      FORGA_LISTEN: `127.0.0.1:${port}`,
      FORGA_SECURE_COOKIES: 'false',
      // `FORGA_RUST_BACKUP_SCHEDULER` switches the scheduler of the Rust server only (the Nest process of the harness keeps its own).
      FORGA_BACKUP_SCHEDULER: process.env.FORGA_RUST_BACKUP_SCHEDULER ?? process.env.FORGA_BACKUP_SCHEDULER ?? 'off',
      RUST_LOG: process.env.RUST_LOG ?? 'warn',
    },
    stdio: ['ignore', 'inherit', 'inherit'],
  });
  const url = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 150; i++) {
    if (spawnSync('curl', ['-fs', '-o', '/dev/null', `${url}/api/core/health`]).status === 0) return { url, child, signature: envSignature() };
    sleepSync(100);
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
  let rust: RustBackend | null = process.env.FORGA_TEST_BACKEND === 'rust' ? spawnRust(TEST_DATABASE_URL) : null;
  if (rust) {
    const close = app.close.bind(app);
    app.close = async () => {
      rust?.child.kill();
      await close();
    };
  }
  const current = (): string => {
    if (rust && rust.signature !== envSignature()) {
      rust.child.kill();
      sleepSync(200);
      rust = spawnRust(TEST_DATABASE_URL);
    }
    return rust!.url;
  };
  if (rust) {
    // The Rust server keeps the memory mailbox: `MailService.sent` and `failWith` of the tests go to its outbox.
    const mailer = app.get(MailService) as unknown as { sent: unknown[]; failWith: string | null };
    const call = (args: string[]) => spawnSync('curl', ['-fs', '-X', args[0], '-H', 'content-type: application/json', ...(args[2] ? ['-d', args[2]] : []), `${current()}${args[1]}`]).stdout?.toString() ?? '';
    const outbox = (): unknown[] => JSON.parse(call(['GET', '/api/core/test-outbox']) || '[]');
    // A live view: tests keep the array and read it again after further requests.
    const live = new Proxy([] as unknown[], {
      get: (_target, property) => {
        const list = outbox();
        const value = Reflect.get(list, property);
        return typeof value === 'function' ? value.bind(list) : value;
      },
    });
    Object.defineProperty(mailer, 'sent', { configurable: true, get: () => live });
    Object.defineProperty(mailer, 'failWith', { configurable: true, get: () => null, set: (code: string | null) => {
        call(['PUT', '/api/core/test-outbox/fail', JSON.stringify({ code })]);
      },
    });
  }
  // Events: tests subscribe in the Nest process; the events of the Rust server are handed to those handlers (only the
  // handlers registered by the test, not the modules of the Nest process) after each request.
  type Handler = (payload: unknown) => unknown;
  const testHandlers: { event: string; handler: Handler; from: number }[] = [];
  let delivered = 0;
  let deliveredUrl = '';
  const eventLog = (): { name: string; payload: unknown }[] => JSON.parse(spawnSync('curl', ['-fs', `${current()}/api/core/test-events`]).stdout?.toString() || '[]');
  const flushEvents = async () => {
    if (!rust) return;
    if (deliveredUrl !== rust.url) {
      deliveredUrl = rust.url;
      delivered = 0;
    }
    const log = eventLog();
    for (; delivered < log.length; delivered++) {
      for (const h of testHandlers.filter((t) => t.event === log[delivered].name && t.from <= delivered)) await h.handler(log[delivered].payload);
    }
  };
  if (rust) {
    const bus = app.get(DomainEvents) as unknown as { subscribe: (event: string, handler: Handler) => () => void };
    const subscribe = bus.subscribe.bind(bus);
    bus.subscribe = (event, handler) => {
      const entry = { event, handler, from: eventLog().length };
      testHandlers.push(entry);
      // Also in the Nest process: events published there (tests of the event bus itself) reach the handler as well.
      const unsubscribe = subscribe(event, handler);
      return () => {
        unsubscribe();
        testHandlers.splice(testHandlers.indexOf(entry), 1);
      };
    };
  }
  const http = (rust
    ? new Proxy({}, {
        get: (_target, method: string) => (...args: unknown[]) => {
          const r = (request(current()) as unknown as Record<string, (...a: unknown[]) => { then: (a: (x: unknown) => unknown, b?: (e: unknown) => unknown) => unknown }>)[method](...args);
          // The request is awaited by the test: the events of the server are handed over before the result is given on.
          const key = ['th', 'en'].join('');
          const original = r.then.bind(r);
          Reflect.set(r, key, (resolve: ((x: unknown) => unknown) | undefined, reject: (e: unknown) => unknown) =>
            original(async (x: unknown) => {
              await flushEvents();
              return resolve ? resolve(x) : x;
            }, reject));
          return r;
        },
      })
    : request(app.getHttpServer())) as ReturnType<typeof request>;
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
