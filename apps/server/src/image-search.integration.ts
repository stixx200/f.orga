import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { type ImageSearchProvider, overrideImageSearchProviders, type RawImage } from '@forga/core-api';
import { setUp, startTestApp, type TestApp, UI } from './testing/test-app';

let test: TestApp;
let admin: string;
let officer: string;
let leader: string;
let server: Server;
let origin: string;
let article: string;
let generation = 0;

/** 1x1 PNG. */
const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==', 'base64');

const post = (path: string, body: unknown, cookie = admin) => test.http.post(`/api${path}`).set('Cookie', cookie).set(UI).send(body as object);
const get = (path: string, cookie = admin) => test.http.get(`/api${path}`).set('Cookie', cookie);
const owner = () => `type=clothing.article&id=${article}`;

const raw = (over: Partial<RawImage>): RawImage => ({
  providerId: 'stub',
  title: 'Jacke',
  creator: 'Erika Muster',
  license: 'CC BY 4.0',
  licenseUrl: 'https://creativecommons.org/licenses/by/4.0/',
  sourceUrl: 'https://example.org/jacke',
  imageUrl: `${origin}/photo.png`,
  thumbnailUrl: `${origin}/thumb.png`,
  width: 1200,
  height: 800,
  ...over,
});
const stub = (images: () => RawImage[]): ImageSearchProvider[] => [{ id: 'stub', search: async () => images() }];

// Against Rust the providers are a fake server (`FORGA_IMAGE_SEARCH_TEST_URL`); in the Nest process they are replaced directly.
const rust = process.env['FORGA_TEST_BACKEND'] === 'rust';
let served: (() => RawImage[]) | 'fail' = () => [];
const openverseOf = (image: RawImage) => {
  const match = /^CC0?\s*([A-Z-]*)\s*([\d.]*)$/i.exec(image.license ?? '');
  const code = (image.license ?? '').toUpperCase().startsWith('CC0') ? 'cc0' : (match?.[1] || '').toLowerCase();
  return {
    url: image.imageUrl, title: image.title, creator: image.creator, license: code, license_version: match?.[2] || (code === 'cc0' ? '1.0' : null),
    license_url: image.licenseUrl, foreign_landing_url: image.sourceUrl, thumbnail: image.thumbnailUrl, width: image.width, height: image.height,
  };
};
const useImages = (images: (() => RawImage[]) | 'fail') => {
  if (rust) served = images;
  else overrideImageSearchProviders(images === 'fail' ? [{ id: 'down', search: async () => { throw new Error('429'); } }] : stub(images));
};

beforeAll(async () => {
  server = createServer((req, res) => {
    if (req.url?.startsWith('/openverse') || req.url?.startsWith('/commons')) {
      if (served === 'fail') {
        res.writeHead(429);
        res.end('rate limit');
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(req.url.startsWith('/openverse') ? { results: served().map(openverseOf) } : {}));
      return;
    }
    if (req.url?.startsWith('/photo.png') || req.url?.startsWith('/thumb.png') || req.url?.startsWith('/fake.png')) {
      if (req.url.startsWith('/fake.png')) {
        res.writeHead(200, { 'content-type': 'image/png' });
        res.end('<svg xmlns="http://www.w3.org/2000/svg"/>');
        return;
      }
      res.writeHead(200, { 'content-type': 'image/png' });
      res.end(PNG);
    } else {
      res.writeHead(200, { 'content-type': 'text/html' });
      res.end('<html>no image</html>');
    }
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'] = 'true';
  process.env['FORGA_IMAGE_SEARCH_TEST_URL'] = origin;

  test = await startTestApp();
  admin = await setUp(test);
  const musterstadt = (await post('/masterdata/departments', { name: 'Abteilung Musterstadt', shortName: 'Musterstadt', type: 'operational' }).expect(201)).body.id;
  await post('/clothing/articles/template', {}).expect(201);
  article = ((await get('/clothing/articles').expect(200)).body as { id: string; key: string }[]).find((a) => a.key === 'jacket')!.id;
  const roles = (await get('/core/roles')).body as { id: string; templateKey: string }[];
  const role = (key: string) => roles.find((r) => r.templateKey === key)!.id;
  await post('/core/users', { username: 'kleiderwart', displayName: 'Kleiderwart', password: 'auch-sehr-geheim', roles: [{ roleId: role('clothing-officer'), departmentId: musterstadt }] }).expect(201);
  // A user without any right in the clothing store: the group leader role holds `clothing.self`, so it would be able to read.
  const withoutClothing = (await post('/core/roles', { name: 'Test ohne Kleiderkammer', permissions: ['equipment.read'] }).expect(201)).body.id as string;
  await post('/core/users', { username: 'gruppenfuehrer', displayName: 'GF', password: 'auch-sehr-geheim', roles: [{ roleId: withoutClothing, departmentId: musterstadt }] }).expect(201);
  officer = await test.login({ username: 'kleiderwart', password: 'auch-sehr-geheim' });
  leader = await test.login({ username: 'gruppenfuehrer', password: 'auch-sehr-geheim' });
});

afterAll(async () => {
  overrideImageSearchProviders(null);
  delete process.env['FORGA_IMAGE_SEARCH_TEST_URL'];
  delete process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'];
  delete process.env['FORGA_IMAGE_SEARCH'];
  await test?.app.close();
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

describe('photo by address', () => {
  it('downloads a PNG, stores it served from our origin and replaces the previous photo (max 1)', async () => {
    const created = await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png?v=1` }).expect(201);
    expect(created.body).toMatchObject({ ownerType: 'clothing.article', ownerId: article, contentType: 'image/png', fileName: 'photo.png', source: null });
    const file = await get(`/core/attachments/${created.body.id}/file`).expect(200);
    expect(file.headers['content-type']).toBe('image/png');
    expect(file.body).toEqual(PNG);
    await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png?v=2` }).expect(201);
    expect((await get(`/core/attachments?${owner()}`).expect(200)).body).toHaveLength(1);
  });

  it('lists the photo of every record of a type for thumbnails in tables', async () => {
    const [stored] = (await get(`/core/attachments?${owner()}`).expect(200)).body as { id: string }[];
    expect((await get('/core/attachments/photos?type=clothing.article').expect(200)).body).toEqual([{ ownerId: article, id: stored!.id }]);
    expect((await get('/core/attachments/photos?type=unknown.type').expect(200)).body).toEqual([]);
    await get('/core/attachments/photos').expect(400);
  });

  it('keeps its own photo per piece next to the photo of the article', async () => {
    const departmentId = ((await get('/masterdata/departments').expect(200)).body as { id: string }[])[0]!.id;
    const piece = (await post('/clothing/items', { articleKey: 'jacket', inventoryNumber: 'J-PHOTO', size: '52', departmentId }).expect(201)).body.id as string;
    const own = `type=clothing.item&id=${piece}`;
    expect((await get(`/core/attachments?${own}`).expect(200)).body).toEqual([]);
    const created = await post(`/core/attachments/from-url?${own}`, { url: `${origin}/photo.png?v=3` }).expect(201);
    expect(created.body).toMatchObject({ ownerType: 'clothing.item', ownerId: piece });
    expect((await get('/core/attachments/photos?type=clothing.item').expect(200)).body).toEqual([{ ownerId: piece, id: created.body.id }]);
    // The photo of the article stays untouched, and a user without rights in the clothing store sees neither.
    expect(((await get('/core/attachments/photos?type=clothing.article').expect(200)).body as unknown[]).length).toBe(1);
    await get(`/core/attachments?${own}`, leader).expect(404);
    await post(`/core/attachments/from-url?${own}`, { url: `${origin}/photo.png?v=4` }, officer).expect(201);
    expect((await get(`/core/attachments?${own}`).expect(200)).body).toHaveLength(1);
  });

  it('refuses content that is no image, also if it claims to be one', async () => {
    expect((await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/page.html` }).expect(400)).body.code).toBe('attachments.urlNotImage');
    expect((await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/fake.png` }).expect(400)).body.code).toBe('attachments.urlNotImage');
    expect((await post(`/core/attachments/from-url?${owner()}`, { url: 'ftp://example.org/a.png' }).expect(400)).body.code).toBe('attachments.urlInvalid');
    expect((await post(`/core/attachments/from-url?${owner()}`, {}).expect(400)).body.code).toBe('validation.failed');
  });

  it('refuses local addresses unless FORGA_IMPORT_URL_ALLOW_PRIVATE is set', async () => {
    delete process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'];
    try {
      expect((await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png` }).expect(400)).body.code).toBe('attachments.urlForbidden');
    } finally {
      process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'] = 'true';
    }
  });

  it('needs write access to the record; what the user cannot read does not exist', async () => {
    await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png` }, officer).expect(403);
    await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png` }, leader).expect(404);
    await post('/core/attachments/from-url?type=unknown.type&id=1', { url: `${origin}/photo.png` }).expect(404);
  });
});

describe('image search', () => {
  it('lists candidates with thumbnails as data URIs, without the thumbnail address', async () => {
    useImages(() => [raw({}), raw({ title: 'Zu klein', width: 100, height: 80, imageUrl: `${origin}/small.png` }), raw({ title: 'Nicht kommerziell', license: 'CC BY-NC 4.0' })]);
    const list = (await get(`/core/attachments/image-search?${owner()}&q=Einsatzjacke`).expect(200)).body as { title: string; thumbnail: string }[];
    expect(list).toHaveLength(1);
    expect(list[0]).toMatchObject({ title: 'Jacke', creator: 'Erika Muster', license: 'CC BY 4.0', imageUrl: `${origin}/photo.png` });
    expect(list[0].thumbnail).toBe(`data:image/png;base64,${PNG.toString('base64')}`);
    expect(list[0]).not.toHaveProperty('thumbnailUrl');
    await get(`/core/attachments/image-search?${owner()}&q=x`).expect(400);
  });

  it('applies a candidate and keeps author, licence and source with the photo', async () => {
    const candidate = raw({});
    const applied = await post(`/core/attachments/image-search/apply?${owner()}`, {
      imageUrl: candidate.imageUrl,
      providerId: candidate.providerId,
      title: candidate.title,
      creator: candidate.creator,
      license: candidate.license,
      licenseUrl: candidate.licenseUrl,
      sourceUrl: candidate.sourceUrl,
    }).expect(201);
    expect(applied.body.source).toMatchObject({ creator: 'Erika Muster', license: 'CC BY 4.0', sourceUrl: 'https://example.org/jacke', providerId: 'stub' });
    const listed = (await get(`/core/attachments?${owner()}`).expect(200)).body as { source: unknown }[];
    expect(listed).toHaveLength(1);
    expect(listed[0].source).toMatchObject({ creator: 'Erika Muster' });
    await post(`/core/attachments/image-search/apply?${owner()}`, { imageUrl: `${origin}/page.html`, providerId: 'stub', title: null, creator: null, license: null, licenseUrl: null, sourceUrl: null }).expect(400);
  });

  it('picks the best candidate in automatic mode: public domain before attribution', async () => {
    useImages(() => [raw({ title: 'Mit Namensnennung' }), raw({ title: 'Gemeinfrei', license: 'CC0 1.0', creator: null })]);
    const result = (await post(`/core/attachments/image-search/auto?${owner()}`, { q: 'Einsatzjacke Feuerwehr' }).expect(201)).body;
    expect(result.source).toMatchObject({ title: 'Gemeinfrei', license: 'CC0 1.0' });
    expect(result.attachment.source).toMatchObject({ title: 'Gemeinfrei' });
    expect((await get(`/core/attachments?${owner()}`).expect(200)).body).toHaveLength(1);
  });

  it('answers with clear codes when nothing is found or the provider fails', async () => {
    useImages(() => []);
    expect((await post(`/core/attachments/image-search/auto?${owner()}`, { q: 'Nichts' }).expect(400)).body.code).toBe('imageSearch.noResult');
    useImages('fail');
    expect((await post(`/core/attachments/image-search/auto?${owner()}`, { q: 'Jacke' }).expect(400)).body.code).toBe('imageSearch.unavailable');
    expect((await get(`/core/attachments/image-search?${owner()}&q=Jacke`).expect(400)).body.code).toBe('imageSearch.unavailable');
  });

  it('needs write access to the record', async () => {
    useImages(() => [raw({})]);
    await get(`/core/attachments/image-search?${owner()}&q=Jacke`, officer).expect(403);
    await post(`/core/attachments/image-search/auto?${owner()}`, { q: 'Jacke' }, officer).expect(403);
    await get(`/core/attachments/image-search?${owner()}&q=Jacke`, leader).expect(404);
  });

  it('is switched off by FORGA_IMAGE_SEARCH=false; adding by address stays', async () => {
    expect((await get('/core/attachments/capabilities').expect(200)).body).toEqual({ imageSearch: true });
    process.env['FORGA_IMAGE_SEARCH'] = 'false';
    try {
      expect((await get('/core/attachments/capabilities').expect(200)).body).toEqual({ imageSearch: false });
      expect((await get(`/core/attachments/image-search?${owner()}&q=Jacke`).expect(403)).body.code).toBe('imageSearch.disabled');
      expect((await post(`/core/attachments/image-search/auto?${owner()}`, { q: 'Jacke' }).expect(403)).body.code).toBe('imageSearch.disabled');
      await post(`/core/attachments/from-url?${owner()}`, { url: `${origin}/photo.png?v=${++generation}` }).expect(201);
    } finally {
      delete process.env['FORGA_IMAGE_SEARCH'];
    }
  });
});
