import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import { Client } from 'pg';
import request from 'supertest';
import { migrateTestDatabase, resetTestDatabase, rustBinary, TEST_DATABASE_URL } from './test-database';

/** Header that marks requests from the UI (CSRF protection). */
export const UI = { 'x-forga': '1' };
export const ADMIN = { username: 'admin', password: 'sehr-geheim-123' };
/** Setup token of the test server (`FORGA_SETUP_TOKEN`). */
export const SETUP_TOKEN = 'test-setup-token';

/** Sessions and API tokens are stored as SHA-256 only. */
export const hashSecret = (secret: string): string => createHash('sha256').update(secret).digest('hex');

/**
 * The tests talk to the Rust server (`FORGA_RUST_BIN=<path to forga-server>`, default: the release build in `rust/target`)
 * over HTTP, started on the freshly reset test database. What a test needs besides HTTP goes through `TestApp`: SQL on
 * the test database (`sql`), the memory mailbox (`mail`) and the domain events of the server (`events`).
 */
/** Environment the Rust server reads once at start: a change restarts the server. */
const WATCHED_ENV = [
  'FORGA_SECRET_KEY', 'FORGA_BACKUP_ROOT', 'FORGA_STAGE', 'FORGA_PG_BIN', 'FORGA_MAINTENANCE_FILE', 'FORGA_BACKUP_SCHEDULER',
  'FORGA_RESTORE_EXIT', 'FORGA_IMPORT_URL_ALLOW_PRIVATE', 'FORGA_INSTANCE', 'FORGA_IMAGE_SEARCH', 'FORGA_IMAGE_SEARCH_TEST_URL', 'FORGA_BACKUP_SCHEDULER_TICK_MS', 'FORGA_RUST_BACKUP_SCHEDULER', 'FORGA_MP_FEUER_PART_SIZE', 'FORGA_MP_FEUER_PART_DELAY_MS', 'FORGA_TRUST_PROXY', 'FORGA_PUBLIC_URL', 'FORGA_IMPORT_SCHEDULER',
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
  const bin = rustBinary();
  const port = 3400 + Math.floor(Math.random() * 500);
  const child = spawn(bin, [], {
    env: {
      // Defaults a test may override through its own environment: mails in memory, no schedulers.
      FORGA_MAIL_TRANSPORT: 'memory',
      FORGA_DIGEST_SCHEDULER: 'off',
      FORGA_RETENTION_SCHEDULER: 'off',
      FORGA_PRIVACY_SCHEDULER: 'off',
      FORGA_STATUS_SCHEDULER: 'off',
      FORGA_IMPORT_SCHEDULER: 'off',
      ...process.env,
      FORGA_SETUP_TOKEN: SETUP_TOKEN,
      DATABASE_URL: databaseUrl,
      FORGA_LISTEN: `127.0.0.1:${port}`,
      FORGA_SECURE_COOKIES: 'false',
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

/** A mail of the memory mailbox of the server. */
export interface SentMail {
  to: string;
  subject: string;
  text: string;
  html?: string | null;
}

/** An event of the domain event bus of the server. */
export interface DomainEvent {
  name: string;
  payload: unknown;
}

export interface TestApp {
  http: ReturnType<typeof request>;
  /** Runs SQL on the test database (`?` marks a parameter); the rows of a query. */
  // oxlint-disable-next-line typescript/no-explicit-any -- rows are read untyped, like the former ORM connection
  sql<T = any>(statement: string, params?: unknown[]): Promise<T[]>;
  /** Inserts a row (`schema.table`, camelCase keys become snake_case columns; objects and arrays of JSON columns are serialised). */
  insert(table: string, row: Record<string, unknown>): Promise<void>;
  /** The memory mailbox of the server: a live view of the sent mails; `failWith` makes sending fail with a code. */
  mail: { readonly sent: SentMail[]; failWith: string | null };
  events: {
    /** Calls the handler for every event the server publishes from now on (also those of `publish`). */
    subscribe<T = unknown>(name: string, handler: (payload: T) => unknown): () => void;
    /** Publishes an event on the bus of the server: its receivers run as after the request that publishes it. */
    publish<T = unknown>(name: string, payload: T): Promise<void>;
  };
  /** Stops the server and closes the database connection. */
  close(): Promise<void>;
  /**
   * Logs in and returns the session cookie. The session counts as confirmed with the second factor (step-up), as tests
   * of other features do not go through it; `{ elevated: false }` for a session as after a real login.
   */
  login(credentials?: { username: string; password: string }, options?: { elevated?: boolean }): Promise<string>;
  /** Marks a session as confirmed with the second factor (test shortcut instead of entering a code). */
  elevate(cookie: string): Promise<void>;
}

/** `?` placeholders (outside of quotes) to `$1`, `$2`, … for `pg`. */
function numbered(statement: string): string {
  let index = 0;
  let quote = '';
  let out = '';
  for (const char of statement) {
    if (quote) {
      if (char === quote) quote = '';
    } else if (char === "'" || char === '"') quote = char;
    else if (char === '?') {
      out += `$${++index}`;
      continue;
    }
    out += char;
  }
  return out;
}

/**
 * Starts the server against an empty test database (the Rust migrator builds the schema). With `keepDatabase` it
 * starts like after a restart: the data stays, the migrator runs on the existing data before the server starts.
 */
export async function startTestApp(start: { keepDatabase?: boolean } = {}): Promise<TestApp> {
  if (start.keepDatabase) migrateTestDatabase();
  else await resetTestDatabase();
  process.env.DATABASE_URL = TEST_DATABASE_URL;
  let rust: RustBackend = spawnRust(TEST_DATABASE_URL);
  const db = new Client({ connectionString: TEST_DATABASE_URL });
  // A restore swaps the database away under the connection: that is no error of the test.
  db.on('error', () => undefined);
  await db.connect();
  const sql = async <T>(statement: string, params: unknown[] = []): Promise<T[]> => (await db.query(numbered(statement), params as unknown[])).rows as T[];
  const insert = async (table: string, row: Record<string, unknown>): Promise<void> => {
    const [schema, name] = table.split('.');
    const columns = await sql<{ column_name: string; udt_name: string }>('select column_name, udt_name from information_schema.columns where table_schema = ? and table_name = ?', [schema, name]);
    const json = new Set(columns.filter((c) => c.udt_name === 'jsonb' || c.udt_name === 'json').map((c) => c.column_name));
    const entries = Object.entries(row).map(([key, value]) => [key.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`), value] as const);
    const names = entries.map(([column]) => `"${column}"`).join(', ');
    const values = entries.map(([column]) => (json.has(column) ? '?::jsonb' : '?')).join(', ');
    await sql(`insert into "${schema}"."${name}" (${names}) values (${values})`, entries.map(([column, value]) => (json.has(column) ? JSON.stringify(value) : value)));
  };
  // The second factor is off by default; the tests of step-up and of sensitive data run with it switched on.
  if (!start.keepDatabase) await sql(`insert into core.setting (section, value) values ('security', '{"mfaEnabled": true}') on conflict (section) do update set value = excluded.value`);
  const current = (): string => {
    if (rust.signature !== envSignature()) {
      rust.child.kill();
      sleepSync(200);
      rust = spawnRust(TEST_DATABASE_URL);
    }
    return rust.url;
  };
  const call = (args: string[]) => spawnSync('curl', ['-fs', '-X', args[0], '-H', 'content-type: application/json', ...(args[2] ? ['-d', args[2]] : []), `${current()}${args[1]}`]).stdout?.toString() ?? '';
  const outbox = (): SentMail[] => JSON.parse(call(['GET', '/api/core/test-outbox']) || '[]');
  // A live view: tests keep the array and read it again after further requests.
  const live = new Proxy([] as SentMail[], {
    get: (_target, property) => {
      const list = outbox();
      const value = Reflect.get(list, property);
      return typeof value === 'function' ? value.bind(list) : value;
    },
  });
  const mail = {
    get sent() {
      return live;
    },
    get failWith(): string | null {
      return null;
    },
    set failWith(code: string | null) {
      call(['PUT', '/api/core/test-outbox/fail', JSON.stringify({ code })]);
    },
  };
  // Events: the server records every event it publishes; the handlers of a test run after each request.
  type Handler = (payload: unknown) => unknown;
  const handlers: { event: string; handler: Handler; from: number }[] = [];
  let delivered = 0;
  let deliveredUrl = '';
  const eventLog = (): DomainEvent[] => JSON.parse(call(['GET', '/api/core/test-events']) || '[]');
  const flushEvents = async () => {
    if (deliveredUrl !== rust.url) {
      deliveredUrl = rust.url;
      delivered = 0;
    }
    const log = eventLog();
    for (; delivered < log.length; delivered++) {
      for (const h of handlers.filter((t) => t.event === log[delivered].name && t.from <= delivered)) await h.handler(log[delivered].payload);
    }
  };
  const events: TestApp['events'] = {
    subscribe(name, handler) {
      const entry = { event: name, handler: handler as Handler, from: eventLog().length };
      handlers.push(entry);
      return () => {
        handlers.splice(handlers.indexOf(entry), 1);
      };
    },
    async publish(name, payload) {
      const response = await fetch(`${current()}/api/core/test-events`, { method: 'POST', headers: { 'content-type': 'application/json', ...UI }, body: JSON.stringify({ name, payload }) });
      if (!response.ok) throw new Error(`Publishing ${name} failed: ${response.status}`);
      await flushEvents();
    },
  };
  const http = new Proxy({}, {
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
  }) as ReturnType<typeof request>;
  const elevate = async (cookie: string) => {
    const token = decodeURIComponent(cookie.replace(/^forga_session=/, ''));
    await sql(`update core.session set elevated_until = now() + interval '1 hour' where id = ?`, [hashSecret(token)]);
  };
  return {
    http,
    sql,
    insert,
    mail,
    events,
    async close() {
      rust.child.kill();
      await db.end().catch(() => undefined);
    },
    async login(credentials = ADMIN, loginOptions = {}) {
      const response = await http.post('/api/core/login').set(UI).send(credentials).expect(200);
      const cookie = String(response.headers['set-cookie']).split(';')[0];
      if (loginOptions.elevated !== false) await elevate(cookie);
      return cookie;
    },
    elevate,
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
