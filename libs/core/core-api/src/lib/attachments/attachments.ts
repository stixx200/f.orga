import {
  BadRequestException,
  Controller,
  Delete,
  ForbiddenException,
  Get,
  HttpCode,
  Injectable,
  NotFoundException,
  Param,
  Post,
  Query,
  Res,
  UploadedFile,
  UseInterceptors,
} from '@nestjs/common';
import { FileInterceptor } from '@nestjs/platform-express';
import { defineEntity, EntityManager, p } from '@mikro-orm/core';
import type { Response } from 'express';
import { v7 as uuidv7 } from 'uuid';
import { ATTACHMENT_MAX_PER_RECORD, ATTACHMENT_MAX_SIZE, ATTACHMENT_TYPES, type Attachment, type AttachmentSource } from '@forga/core-contracts';
import { Audit } from '../audit/audit.js';
import type { AuthenticatedUser } from '../security/authenticated-user.js';
import { CurrentUser } from '../security/decorators.js';
import { stripImageMetadata } from './image-metadata.js';

export const AttachmentSchema = defineEntity({
  name: 'Attachment',
  schema: 'core',
  tableName: 'attachment',
  indexes: [{ properties: ['ownerType', 'ownerId'] }],
  properties: {
    id: p.uuid().primary().onCreate(() => uuidv7()),
    /** Record of a module; no foreign key across modules. */
    ownerType: p.string(),
    ownerId: p.string(),
    fileName: p.string(),
    contentType: p.string(),
    size: p.integer(),
    data: p.blob().lazy(),
    createdBy: p.string(),
    createdAt: p.datetime().onCreate(() => new Date()),
    /** JSON of an `AttachmentSource` for photos found on the internet. */
    source: p.text().nullable(),
  },
});
export class AttachmentEntity extends AttachmentSchema.class {}
AttachmentSchema.setClass(AttachmentEntity);

/** Who may see (`read`) and add or remove (`write`) the attachments of a record. */
export interface AttachmentAccess {
  read: (user: AuthenticatedUser, ownerId: string) => Promise<boolean>;
  write: (user: AuthenticatedUser, ownerId: string) => Promise<boolean>;
  /** At most this many files. `1` replaces the existing file on the next upload. */
  max?: number;
  /** Photos only; a PDF is rejected. */
  imagesOnly?: boolean;
  /**
   * Storage id for this record. The request still names the record the user opened (the permission check uses that
   * id); the returned id is where the files actually lie, so several records can share them.
   */
  locate?(ownerId: string): Promise<string>;
}

/** The content must match the declared type (magic bytes). */
function matchesType(data: Buffer, type: string): boolean {
  switch (type) {
    case 'image/png':
      return data.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
    case 'image/jpeg':
      return data[0] === 0xff && data[1] === 0xd8 && data[2] === 0xff;
    case 'image/webp':
      return data.subarray(0, 4).toString('ascii') === 'RIFF' && data.subarray(8, 12).toString('ascii') === 'WEBP';
    case 'application/pdf':
      return data.subarray(0, 5).toString('ascii') === '%PDF-';
    default:
      return false;
  }
}

const toDto = (a: AttachmentEntity): Attachment => ({
  id: a.id,
  ownerType: a.ownerType,
  ownerId: a.ownerId,
  fileName: a.fileName,
  contentType: a.contentType,
  size: a.size,
  createdBy: a.createdBy,
  createdAt: a.createdAt.toISOString(),
  source: parseSource(a.source),
});

function parseSource(raw: string | null | undefined): AttachmentSource | null {
  if (!raw) return null;
  try {
    return JSON.parse(raw) as AttachmentSource;
  } catch {
    return null;
  }
}

/** The image type of the content (magic bytes), or `null`. */
export function sniffImageType(data: Buffer): 'image/png' | 'image/jpeg' | 'image/webp' | null {
  for (const type of ['image/png', 'image/jpeg', 'image/webp'] as const) if (matchesType(data, type)) return type;
  return null;
}

/**
 * Attachments of module records. Modules register an access check per record type; unknown types are denied.
 * Modules remove the attachments of a record they delete with `removeAll`.
 */
@Injectable()
export class Attachments {
  private readonly access = new Map<string, AttachmentAccess>();

  constructor(
    private readonly em: EntityManager,
    private readonly audit: Audit,
  ) {}

  register(ownerType: string, access: AttachmentAccess): void {
    this.access.set(ownerType, access);
  }

  async allowed(user: AuthenticatedUser, ownerType: string, ownerId: string, mode: 'read' | 'write'): Promise<boolean> {
    const access = this.access.get(ownerType);
    return access ? access[mode](user, ownerId) : false;
  }

  /** Limits of a registered type; unknown types have none. */
  rules(ownerType: string): { max?: number; imagesOnly?: boolean } {
    const access = this.access.get(ownerType);
    return { max: access?.max, imagesOnly: access?.imagesOnly };
  }

  /** Where the files of this record are stored. Without `locate`, that is the record id itself. */
  async locate(ownerType: string, ownerId: string): Promise<string> {
    return (await this.access.get(ownerType)?.locate?.(ownerId)) ?? ownerId;
  }

  /** Checks that the user may read (and for `write` also change) the record; not readable looks like not existing. */
  async require(user: AuthenticatedUser, ownerType: string, ownerId: string, mode: 'read' | 'write'): Promise<void> {
    if (!ownerType || !ownerId) throw new BadRequestException({ code: 'validation.failed' });
    if (!(await this.allowed(user, ownerType, ownerId, 'read'))) throw new NotFoundException();
    if (mode === 'write' && !(await this.allowed(user, ownerType, ownerId, 'write'))) throw new ForbiddenException({ code: 'auth.forbidden' });
  }

  /**
   * Stores a file for a record (the user's write permission is checked by the caller): honours `max` (`1` replaces
   * the old file) and `imagesOnly`, removes metadata of photos and writes the audit entry.
   */
  async store(
    user: AuthenticatedUser,
    ownerType: string,
    requestedOwnerId: string,
    file: { fileName: string; contentType: string; data: Buffer; source?: AttachmentSource },
  ): Promise<Attachment> {
    const ownerId = await this.locate(ownerType, requestedOwnerId);
    const rules = this.rules(ownerType);
    if (!(ATTACHMENT_TYPES as readonly string[]).includes(file.contentType) || !matchesType(file.data, file.contentType)) throw new BadRequestException({ code: 'attachments.type' });
    if (rules.imagesOnly && !file.contentType.startsWith('image/')) throw new BadRequestException({ code: 'attachments.type' });
    const em = this.em.fork();
    const existing = await em.find(AttachmentEntity, { ownerType, ownerId }, { orderBy: { createdAt: 'asc' } });
    const max = rules.max ?? ATTACHMENT_MAX_PER_RECORD;
    // One picture of a device: the new file takes the place of the old one.
    if (max === 1 && existing.length) {
      for (const old of existing) em.remove(old);
    } else if (existing.length >= max) {
      throw new BadRequestException({ code: 'attachments.tooMany', max });
    }
    // Position, camera and time of photos are not stored (L27).
    const data = stripImageMetadata(file.data, file.contentType);
    const attachment = em.create(AttachmentEntity, {
      ownerType,
      ownerId,
      fileName: file.fileName,
      contentType: file.contentType,
      size: data.length,
      data,
      createdBy: user.displayName,
      source: file.source ? JSON.stringify(file.source) : null,
    });
    await em.flush();
    await this.audit.log('attachments.added', {
      ownerType,
      ownerId,
      fileName: file.fileName,
      size: data.length,
      metadataRemoved: data.length !== file.data.length,
      ...(file.source ? { source: file.source.providerId } : {}),
    });
    return toDto(attachment);
  }

  async list(ownerType: string, ownerIds: readonly string[]): Promise<Attachment[]> {
    if (!ownerIds.length) return [];
    return (await this.em.fork().find(AttachmentEntity, { ownerType, ownerId: { $in: [...ownerIds] } }, { orderBy: { createdAt: 'asc' } })).map(toDto);
  }

  async removeAll(ownerType: string, ownerId: string): Promise<void> {
    await this.em.fork().nativeDelete(AttachmentEntity, { ownerType, ownerId });
  }

  /** Removes the attachments of several records (e.g. when the retention plan deletes them). */
  async removeFor(ownerType: string, ownerIds: readonly string[]): Promise<number> {
    if (!ownerIds.length) return 0;
    return this.em.fork().nativeDelete(AttachmentEntity, { ownerType, ownerId: { $in: [...ownerIds] } });
  }

  /** The first image of every record of an owner type, by the id the files are stored under. */
  async firstImages(ownerType: string): Promise<Map<string, string>> {
    const rows = await this.em.fork().find(AttachmentEntity, { ownerType, contentType: { $like: 'image/%' } }, { fields: ['id', 'ownerId'], orderBy: { createdAt: 'asc' } });
    const first = new Map<string, string>();
    for (const row of rows) if (!first.has(row.ownerId)) first.set(row.ownerId, row.id);
    return first;
  }

  /** Number of attachments per record. */
  async count(ownerType: string, ownerIds: readonly string[]): Promise<Map<string, number>> {
    const counts = new Map<string, number>();
    if (!ownerIds.length) return counts;
    const rows = await this.em.fork().find(AttachmentEntity, { ownerType, ownerId: { $in: [...ownerIds] } }, { fields: ['id', 'ownerId'] });
    for (const row of rows) counts.set(row.ownerId, (counts.get(row.ownerId) ?? 0) + 1);
    return counts;
  }
}

@Controller('core/attachments')
export class AttachmentsController {
  constructor(
    private readonly em: EntityManager,
    private readonly attachments: Attachments,
    private readonly audit: Audit,
  ) {}

  private require(user: AuthenticatedUser, ownerType: string, ownerId: string, mode: 'read' | 'write'): Promise<void> {
    return this.attachments.require(user, ownerType, ownerId, mode);
  }

  @Get()
  async list(@Query('type') ownerType: string, @Query('id') ownerId: string, @CurrentUser() user: AuthenticatedUser): Promise<Attachment[]> {
    await this.require(user, ownerType, ownerId, 'read');
    return this.attachments.list(ownerType, [await this.attachments.locate(ownerType, ownerId)]);
  }

  /**
   * The first photo of every record of one owner type (`[{ ownerId, id }]`), for thumbnails in tables. The file itself is
   * still only delivered to those who may read the record.
   */
  @Get('photos')
  async photos(@Query('type') ownerType: string): Promise<{ ownerId: string; id: string }[]> {
    if (!ownerType) throw new BadRequestException({ code: 'validation.failed' });
    return [...(await this.attachments.firstImages(ownerType))].map(([ownerId, id]) => ({ ownerId, id }));
  }

  @Post()
  @UseInterceptors(FileInterceptor('file', { limits: { fileSize: ATTACHMENT_MAX_SIZE } }))
  async upload(
    @Query('type') ownerType: string,
    @Query('id') ownerId: string,
    @UploadedFile() file: { originalname: string; mimetype: string; buffer: Buffer } | undefined,
    @CurrentUser() user: AuthenticatedUser,
  ): Promise<Attachment> {
    await this.require(user, ownerType, ownerId, 'write');
    if (!file) throw new BadRequestException({ code: 'imports.fileMissing' });
    // Browsers send the name as Latin-1; restore UTF-8 umlauts and keep only the base name.
    const fileName = Buffer.from(file.originalname, 'latin1').toString('utf8').split(/[\\/]/).pop()!.slice(0, 200) || 'datei';
    return this.attachments.store(user, ownerType, ownerId, { fileName, contentType: file.mimetype, data: file.buffer });
  }

  @Get(':id/file')
  async file(@Param('id') id: string, @CurrentUser() user: AuthenticatedUser, @Res() res: Response): Promise<void> {
    const attachment = await this.em.fork().findOne(AttachmentEntity, id, { populate: ['data'] });
    if (!attachment) throw new NotFoundException();
    await this.require(user, attachment.ownerType, attachment.ownerId, 'read');
    res.setHeader('Content-Type', attachment.contentType);
    res.setHeader('Content-Disposition', `inline; filename*=UTF-8''${encodeURIComponent(attachment.fileName)}`);
    res.setHeader('X-Content-Type-Options', 'nosniff');
    res.setHeader('Content-Security-Policy', "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; sandbox");
    // The content of an attachment never changes (a new photo is a new attachment), so thumbnails may be reused briefly.
    res.setHeader('Cache-Control', 'private, max-age=300');
    res.send(Buffer.from(attachment.data));
  }

  @Delete(':id')
  @HttpCode(204)
  async remove(@Param('id') id: string, @CurrentUser() user: AuthenticatedUser): Promise<void> {
    const em = this.em.fork();
    const attachment = await em.findOne(AttachmentEntity, id);
    if (!attachment) throw new NotFoundException();
    await this.require(user, attachment.ownerType, attachment.ownerId, 'write');
    em.remove(attachment);
    await em.flush();
    await this.audit.log('attachments.removed', { ownerType: attachment.ownerType, ownerId: attachment.ownerId, fileName: attachment.fileName });
  }
}
