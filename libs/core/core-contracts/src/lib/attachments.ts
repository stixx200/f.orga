import { z } from 'zod';

/** A file attached to a record of a module, e.g. a photo of a defect or the protocol of a test bench. */
export interface Attachment {
  id: string;
  /** Kind of record, e.g. `equipment.defect`. */
  ownerType: string;
  ownerId: string;
  fileName: string;
  contentType: string;
  size: number;
  createdBy: string;
  createdAt: string;
  /** Where a photo came from when it was found on the internet (licence, author, link); otherwise `null`. */
  source: AttachmentSource | null;
}

/** Origin and licence of a photo found by the image search. */
export const AttachmentSource = z.object({
  /** Provider of the search result, e.g. `openverse`, `wikimedia`. */
  providerId: z.string().max(40),
  title: z.string().max(300).nullable(),
  creator: z.string().max(300).nullable(),
  license: z.string().max(100).nullable(),
  licenseUrl: z.string().max(2048).nullable(),
  /** Page of the photo at the provider. */
  sourceUrl: z.string().max(2048).nullable(),
});
export type AttachmentSource = z.infer<typeof AttachmentSource>;

/** Accepted file types: photos and PDF. */
export const ATTACHMENT_TYPES = ['image/png', 'image/jpeg', 'image/webp', 'application/pdf'] as const;
export const ATTACHMENT_MAX_SIZE = 10 * 1024 * 1024;
/** At most this many attachments per record (`attachments.tooMany`). */
export const ATTACHMENT_MAX_PER_RECORD = 50;

/** Add a photo by address (`POST core/attachments/from-url`). */
export const AttachmentFromUrlRequest = z.object({ url: z.string().trim().min(1).max(2048) });
export type AttachmentFromUrlRequest = z.infer<typeof AttachmentFromUrlRequest>;

/** A photo found on the internet. The thumbnail is a `data:` URI made by the server (the browser never loads third-party images). */
export interface ImageCandidate extends AttachmentSource {
  imageUrl: string;
  thumbnail: string;
  width: number | null;
  height: number | null;
}

/** Take over a candidate (`POST core/attachments/image-search/apply`). */
export const ImageApplyRequest = AttachmentSource.extend({ imageUrl: z.string().trim().min(1).max(2048) });
export type ImageApplyRequest = z.infer<typeof ImageApplyRequest>;

/** Search and take over the best candidate (`POST core/attachments/image-search/auto`). */
export const ImageAutoRequest = z.object({ q: z.string().trim().min(2).max(200) });
export type ImageAutoRequest = z.infer<typeof ImageAutoRequest>;

/** What the instance offers for photos (`GET core/attachments/capabilities`). */
export interface AttachmentCapabilities {
  /** Search on the internet and automatic mode (`FORGA_IMAGE_SEARCH`). */
  imageSearch: boolean;
}
