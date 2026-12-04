import { Body, Controller, ForbiddenException, Get, Inject, Injectable, Optional, Post, Query, BadRequestException } from '@nestjs/common';
import {
  ATTACHMENT_MAX_SIZE,
  AttachmentFromUrlRequest,
  ImageApplyRequest,
  ImageAutoRequest,
  type Attachment,
  type AttachmentCapabilities,
  type AttachmentSource,
  type ImageCandidate,
} from '@forga/core-contracts';
import { safeFetch, UrlImportError } from '../imports/url-fetch.js';
import type { AuthenticatedUser } from '../security/authenticated-user.js';
import { CurrentUser } from '../security/decorators.js';
import { ZodPipe } from '../zod.pipe.js';
import { Attachments, sniffImageType } from './attachments.js';

/** `FORGA_IMAGE_SEARCH=false` switches the search on the internet and the automatic mode off; adding by address stays. */
export const imageSearchEnabled = (): boolean => process.env['FORGA_IMAGE_SEARCH'] !== 'false';
/** `FORGA_IMPORT_URL_ALLOW_PRIVATE=true` (tests, closed networks): private addresses and plain http are allowed. */
const allowPrivate = (): boolean => process.env['FORGA_IMPORT_URL_ALLOW_PRIVATE'] === 'true';

export const IMAGE_USER_AGENT = 'f.orga image search (+https://github.com/stixx200/f.orga)';
const RESULTS = 8;
const MIN_WIDTH = 400;
const THUMBNAIL_MAX_BYTES = 300 * 1024;

/** A search result of a provider before the thumbnail is loaded. */
export interface RawImage extends AttachmentSource {
  imageUrl: string;
  thumbnailUrl: string | null;
  width: number | null;
  height: number | null;
}

/** An image search provider; throws if it cannot be reached or refuses (rate limit). */
export interface ImageSearchProvider {
  id: string;
  search(query: string, limit: number): Promise<RawImage[]>;
}

/** Injection token of the provider list. */
export const IMAGE_SEARCH_PROVIDERS = 'FORGA_IMAGE_SEARCH_PROVIDERS';

let providerOverride: ImageSearchProvider[] | null = null;
/** Replaces the providers of every `ImageSearch` (tests: no network); `null` restores them. */
export function overrideImageSearchProviders(providers: ImageSearchProvider[] | null): void {
  providerOverride = providers;
}

async function getJson(url: string): Promise<unknown> {
  const { body } = await safeFetch(url, { accept: 'application/json', userAgent: IMAGE_USER_AGENT, protocols: ['https:'], maxBytes: 2 * 1024 * 1024, timeoutMs: 10_000 });
  try {
    return JSON.parse(body.toString('utf8'));
  } catch {
    throw new UrlImportError('imageSearch.unavailable');
  }
}

const str = (value: unknown): string | null => (typeof value === 'string' && value.trim() ? value.trim() : null);
const num = (value: unknown): number | null => (typeof value === 'number' && Number.isFinite(value) ? value : null);

/** Parses the answer of the Openverse API (`/v1/images/`). */
export function parseOpenverse(json: unknown): RawImage[] {
  const results = (json as { results?: unknown })?.results;
  if (!Array.isArray(results)) return [];
  const images: RawImage[] = [];
  for (const entry of results as Record<string, unknown>[]) {
    const imageUrl = str(entry['url']);
    if (!imageUrl) continue;
    const code = str(entry['license']);
    const version = str(entry['license_version']);
    images.push({
      providerId: 'openverse',
      title: str(entry['title']),
      creator: str(entry['creator']),
      license: code ? [code === 'cc0' ? 'CC0' : code === 'pdm' ? 'PDM' : `CC ${code.toUpperCase()}`, version].filter(Boolean).join(' ') : null,
      licenseUrl: str(entry['license_url']),
      sourceUrl: str(entry['foreign_landing_url']),
      imageUrl,
      thumbnailUrl: str(entry['thumbnail']),
      width: num(entry['width']),
      height: num(entry['height']),
    });
  }
  return images;
}

/** Removes HTML tags and entities of a Commons metadata value. */
export function plainText(html: string | null): string | null {
  if (!html) return null;
  const text = html
    .replace(/<[^>]*>/g, '')
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#0?39;/g, "'")
    .replace(/\s+/g, ' ')
    .trim();
  return text || null;
}

/** Parses the answer of the Wikimedia Commons API (`generator=search`, `prop=imageinfo`). */
export function parseCommons(json: unknown): RawImage[] {
  const pages = (json as { query?: { pages?: Record<string, unknown> } })?.query?.pages;
  if (!pages || typeof pages !== 'object') return [];
  const images: RawImage[] = [];
  const entries = (Object.values(pages) as { index?: number; title?: string; imageinfo?: Record<string, unknown>[] }[]).toSorted((a, b) => (a.index ?? 0) - (b.index ?? 0));
  for (const page of entries) {
    const info = page.imageinfo?.[0];
    const imageUrl = str(info?.['url']);
    if (!info || !imageUrl) continue;
    const mime = str(info['mime']);
    if (mime && !['image/jpeg', 'image/png', 'image/webp'].includes(mime)) continue;
    const meta = (info['extmetadata'] ?? {}) as Record<string, { value?: unknown } | undefined>;
    const field = (name: string) => plainText(str(meta[name]?.value));
    images.push({
      providerId: 'wikimedia',
      title: field('ObjectName') ?? (page.title ? page.title.replace(/^File:/, '') : null),
      creator: field('Artist'),
      license: field('LicenseShortName'),
      licenseUrl: field('LicenseUrl'),
      sourceUrl: str(info['descriptionurl']),
      imageUrl,
      thumbnailUrl: str(info['thumburl']),
      width: num(info['width']),
      height: num(info['height']),
    });
  }
  return images;
}

export const openverseProvider: ImageSearchProvider = {
  id: 'openverse',
  async search(query, limit) {
    const url = `https://api.openverse.org/v1/images/?${new URLSearchParams({ q: query, page_size: String(limit * 2), license_type: 'commercial,modification', mature: 'false' })}`;
    return parseOpenverse(await getJson(url));
  },
};

export const commonsProvider: ImageSearchProvider = {
  id: 'wikimedia',
  async search(query, limit) {
    const url = `https://commons.wikimedia.org/w/api.php?${new URLSearchParams({
      action: 'query',
      format: 'json',
      generator: 'search',
      gsrsearch: `${query} filetype:bitmap`,
      gsrnamespace: '6',
      gsrlimit: String(limit * 2),
      prop: 'imageinfo',
      iiprop: 'url|extmetadata|size|mime',
      iiurlwidth: '320',
    })}`;
    return parseCommons(await getJson(url));
  },
};

export const DEFAULT_IMAGE_PROVIDERS: ImageSearchProvider[] = [openverseProvider, commonsProvider];

/** 3 = public domain, 2 = attribution (CC BY, CC BY-SA), 0 = anything else (not offered). */
export function licenseRank(license: string | null): number {
  const text = (license ?? '').toLowerCase().replace(/[-_]/g, ' ').trim();
  if (/^(cc0|pdm|public domain|pd\b)/.test(text)) return 3;
  if (/^cc by( sa)?( \d|$)/.test(text) && !/\b(nc|nd)\b/.test(text)) return 2;
  return 0;
}

const FORBIDDEN_EXTENSIONS = /\.(svg|gif|tiff?|pdf|ogv|webm|xcf)(\?|#|$)/i;

/**
 * Filters and orders candidates: only permissive licences, no svg/gif/tif, at least 400 px wide (unknown sizes are
 * kept but ranked lower), public domain before attribution, landscape or square before portrait. The order of the
 * provider (relevance) decides between equals.
 */
export function rankCandidates(images: readonly RawImage[]): RawImage[] {
  const scored = images
    .map((image, index) => ({ image, index }))
    .filter(({ image }) => licenseRank(image.license) > 0 && !FORBIDDEN_EXTENSIONS.test(image.imageUrl) && (image.width === null || image.width >= MIN_WIDTH))
    .map(({ image, index }) => {
      const ratio = image.width && image.height ? image.width / image.height : null;
      const score = licenseRank(image.license) + (ratio === null ? 0 : ratio >= 0.9 && ratio <= 2 ? 2 : ratio >= 0.6 ? 1 : 0) + (image.width === null ? 0 : 1);
      return { image, index, score };
    });
  return scored.toSorted((a, b) => b.score - a.score || a.index - b.index).map((s) => s.image);
}

const imageExtension = { 'image/png': 'png', 'image/jpeg': 'jpg', 'image/webp': 'webp' } as const;

/** File name for a downloaded image: the base name of the address if it is plain, else `image.<ext>`. */
export function imageFileName(url: URL, contentType: keyof typeof imageExtension): string {
  const base = decodeURIComponent(url.pathname.split('/').pop() ?? '').replace(/[^\p{L}\p{N}._-]/gu, '_').slice(0, 120);
  const extension = imageExtension[contentType];
  if (!base || base.startsWith('.')) return `image.${extension}`;
  return new RegExp(`\\.${extension === 'jpg' ? '(jpe?g)' : extension}$`, 'i').test(base) ? base : `${base.replace(/\.[A-Za-z0-9]{1,5}$/, '')}.${extension}`;
}

/** Downloads a photo (png, jpeg, webp, up to 10 MB), checked by its content, not by the declared type. */
export async function downloadImage(raw: string, options: { httpsOnly?: boolean; maxBytes?: number } = {}): Promise<{ data: Buffer; contentType: keyof typeof imageExtension; fileName: string }> {
  const priv = allowPrivate();
  const { body, url } = await safeFetch(raw, {
    accept: 'image/png, image/jpeg, image/webp, image/*;q=0.5',
    userAgent: IMAGE_USER_AGENT,
    protocols: options.httpsOnly && !priv ? ['https:'] : ['https:', 'http:'],
    allowPrivate: priv,
    maxBytes: options.maxBytes ?? ATTACHMENT_MAX_SIZE,
  });
  const contentType = sniffImageType(body);
  if (!contentType) throw new UrlImportError('attachments.urlNotImage');
  return { data: body, contentType, fileName: imageFileName(url, contentType) };
}

/** Maps address errors to HTTP 400; `imports.url*` become `attachments.url*` (their texts speak of images, not calendars). */
function asHttp(error: unknown): never {
  if (error instanceof UrlImportError) throw new BadRequestException({ code: error.code.replace(/^imports\.url/, 'attachments.url'), ...error.params });
  throw error;
}

/** Search for photos on the internet (Openverse, Wikimedia Commons) and take-over of a result. */
@Injectable()
export class ImageSearch {
  constructor(
    private readonly attachments: Attachments,
    @Optional() @Inject(IMAGE_SEARCH_PROVIDERS) providers?: ImageSearchProvider[],
  ) {
    this.injected = providers ?? DEFAULT_IMAGE_PROVIDERS;
  }

  private readonly injected: ImageSearchProvider[];

  private get providers(): ImageSearchProvider[] {
    return providerOverride ?? this.injected;
  }

  enabled = imageSearchEnabled;

  /**
   * Ranked results of the first provider that has usable ones. Throws `imageSearch.unavailable` if no provider
   * answered at all.
   */
  async search(query: string, limit = RESULTS): Promise<RawImage[]> {
    let answered = false;
    for (const provider of this.providers) {
      try {
        const ranked = rankCandidates(await provider.search(query, limit)).slice(0, limit);
        answered = true;
        if (ranked.length) return ranked;
      } catch {
        // Timeout, rate limit or outage: try the next provider.
      }
    }
    if (!answered) throw new BadRequestException({ code: 'imageSearch.unavailable' });
    return [];
  }

  /** Loads the preview image of each result through the server; results without a usable preview are dropped. */
  async candidates(query: string): Promise<ImageCandidate[]> {
    const raw = await this.search(query);
    const loaded = await Promise.all(
      raw.map(async (image): Promise<ImageCandidate | null> => {
        if (!image.thumbnailUrl) return null;
        try {
          const { data, contentType } = await downloadImage(image.thumbnailUrl, { httpsOnly: true, maxBytes: THUMBNAIL_MAX_BYTES });
          const { thumbnailUrl: _thumbnailUrl, ...rest } = image;
          return { ...rest, thumbnail: `data:${contentType};base64,${data.toString('base64')}` };
        } catch {
          return null;
        }
      }),
    );
    return loaded.filter((c): c is ImageCandidate => c !== null);
  }

  async apply(user: AuthenticatedUser, ownerType: string, ownerId: string, request: ImageApplyRequest): Promise<Attachment> {
    const { imageUrl, ...source } = request;
    let image;
    try {
      image = await downloadImage(imageUrl, { httpsOnly: true });
    } catch (error) {
      asHttp(error);
    }
    return this.attachments.store(user, ownerType, ownerId, { fileName: image.fileName, contentType: image.contentType, data: image.data, source });
  }

  /** Takes over the best result that can be downloaded. */
  async auto(user: AuthenticatedUser, ownerType: string, ownerId: string, query: string): Promise<{ attachment: Attachment; source: AttachmentSource }> {
    const raw = await this.search(query, RESULTS);
    for (const image of raw) {
      const { imageUrl, thumbnailUrl: _thumbnailUrl, width: _width, height: _height, ...source } = image;
      try {
        return { attachment: await this.apply(user, ownerType, ownerId, { ...source, imageUrl }), source };
      } catch (error) {
        // Wrong access or limits are not the fault of this result.
        const code = error instanceof BadRequestException ? (error.getResponse() as { code?: string }).code : undefined;
        if (error instanceof ForbiddenException || code === 'attachments.tooMany' || code === 'attachments.type') throw error;
      }
    }
    throw new BadRequestException({ code: 'imageSearch.noResult' });
  }
}

@Controller('core/attachments')
export class ImageSearchController {
  constructor(
    private readonly attachments: Attachments,
    private readonly images: ImageSearch,
  ) {}

  private requireSearch(): void {
    if (!this.images.enabled()) throw new ForbiddenException({ code: 'imageSearch.disabled' });
  }

  @Get('capabilities')
  capabilities(): AttachmentCapabilities {
    return { imageSearch: this.images.enabled() };
  }

  @Post('from-url')
  async fromUrl(
    @Query('type') ownerType: string,
    @Query('id') ownerId: string,
    @Body(new ZodPipe(AttachmentFromUrlRequest)) request: AttachmentFromUrlRequest,
    @CurrentUser() user: AuthenticatedUser,
  ): Promise<Attachment> {
    await this.attachments.require(user, ownerType, ownerId, 'write');
    let image;
    try {
      image = await downloadImage(request.url);
    } catch (error) {
      asHttp(error);
    }
    return this.attachments.store(user, ownerType, ownerId, { fileName: image.fileName, contentType: image.contentType, data: image.data });
  }

  @Get('image-search')
  async search(@Query('type') ownerType: string, @Query('id') ownerId: string, @Query('q') query: string, @CurrentUser() user: AuthenticatedUser): Promise<ImageCandidate[]> {
    this.requireSearch();
    await this.attachments.require(user, ownerType, ownerId, 'write');
    if (!ImageAutoRequest.safeParse({ q: query }).success) throw new BadRequestException({ code: 'validation.failed' });
    return this.images.candidates(query.trim());
  }

  @Post('image-search/apply')
  async apply(
    @Query('type') ownerType: string,
    @Query('id') ownerId: string,
    @Body(new ZodPipe(ImageApplyRequest)) request: ImageApplyRequest,
    @CurrentUser() user: AuthenticatedUser,
  ): Promise<Attachment> {
    this.requireSearch();
    await this.attachments.require(user, ownerType, ownerId, 'write');
    return this.images.apply(user, ownerType, ownerId, request);
  }

  @Post('image-search/auto')
  async auto(
    @Query('type') ownerType: string,
    @Query('id') ownerId: string,
    @Body(new ZodPipe(ImageAutoRequest)) request: ImageAutoRequest,
    @CurrentUser() user: AuthenticatedUser,
  ): Promise<{ attachment: Attachment; source: AttachmentSource }> {
    this.requireSearch();
    await this.attachments.require(user, ownerType, ownerId, 'write');
    return this.images.auto(user, ownerType, ownerId, request.q);
  }
}
