import { createCipheriv, createHash, createHmac, randomBytes, scryptSync } from 'node:crypto';
import { writeFileSync } from 'node:fs';

/**
 * Writes backup files (`*.forgabackup`, format version 1) for the tests, independent of the Rust implementation that
 * reads them (layout: see `rust/crates/forga-module-backup/src/format.rs`). Everything is built in memory.
 */
const MAGIC = Buffer.from('FORGABAK', 'ascii');
const CHUNK_SIZE = 1024 * 1024;
const FINAL = 0x80000000;

export interface BackupFileHeader {
  format: number;
  app: 'f.orga';
  appVersion: string;
  instance: string;
  instanceId: string;
  createdAt: string;
  trigger: string;
  passphraseId: string | null;
  encryption: Record<string, unknown> | null;
}

/** Entries of the payload, in the order given; the writer adds `checksums.json`. */
export interface PayloadEntries {
  entry(name: string, data: Buffer): Promise<void>;
}

/** Prepares the header and the key of a new backup file (scrypt N = 2^14, enough for tests). */
export function newHeader(
  fields: Omit<BackupFileHeader, 'format' | 'app' | 'encryption'>,
  passphrase: string | null,
): { header: BackupFileHeader; key: Buffer | null } {
  if (!passphrase) return { header: { format: 1, app: 'f.orga', ...fields, passphraseId: null, encryption: null }, key: null };
  const params = { N: 2 ** 14, r: 8, p: 1 };
  const salt = randomBytes(16);
  const key = scryptSync(passphrase.normalize('NFC'), salt, 32, { ...params, maxmem: 64 * 1024 * 1024 });
  const keyCheck = createHmac('sha256', key).update('forga-backup key check').digest().subarray(0, 16).toString('base64');
  const encryption = { cipher: 'aes-256-gcm', kdf: 'scrypt', chunkSize: CHUNK_SIZE, ...params, salt: salt.toString('base64'), keyCheck };
  return { header: { format: 1, app: 'f.orga', ...fields, encryption }, key };
}

const u32 = (value: number) => {
  const buffer = Buffer.alloc(4);
  buffer.writeUInt32BE(value >>> 0);
  return buffer;
};

/** Writes the file; `fill` adds the entries. */
export async function writeBackupFile(path: string, header: BackupFileHeader, key: Buffer | null, fill: (writer: PayloadEntries) => Promise<void>): Promise<void> {
  const entries: [string, Buffer][] = [];
  await fill({ entry: async (name, data) => void entries.push([name, data]) });
  const checksums: Record<string, { sha256: string; size: number }> = {};
  const parts: Buffer[] = [];
  const write = (name: string, data: Buffer) => {
    const nameBytes = Buffer.from(name, 'utf8');
    const head = Buffer.alloc(2);
    head.writeUInt16BE(nameBytes.length);
    parts.push(head, nameBytes);
    for (let offset = 0; offset < data.length; offset += CHUNK_SIZE) {
      const piece = data.subarray(offset, offset + CHUNK_SIZE);
      parts.push(u32(piece.length), piece);
    }
    parts.push(u32(0));
  };
  for (const [name, data] of entries) {
    write(name, data);
    checksums[name] = { sha256: createHash('sha256').update(data).digest('hex'), size: data.length };
  }
  write('checksums.json', Buffer.from(JSON.stringify(checksums), 'utf8'));
  parts.push(Buffer.alloc(2));
  const payload = Buffer.concat(parts);

  const json = Buffer.from(JSON.stringify(header), 'utf8');
  const headerBytes = Buffer.concat([MAGIC, u32(json.length), json]);
  const headerHash = createHash('sha256').update(headerBytes).digest();
  const frames: Buffer[] = [];
  const count = Math.max(1, Math.ceil(payload.length / CHUNK_SIZE));
  for (let index = 0; index < count; index++) {
    const data = payload.subarray(index * CHUNK_SIZE, (index + 1) * CHUNK_SIZE);
    const final = index === count - 1;
    const word = u32(data.length | (final ? FINAL : 0));
    if (!key) {
      frames.push(word, data);
      continue;
    }
    const nonce = randomBytes(12);
    const cipher = createCipheriv('aes-256-gcm', key, nonce);
    const aad = Buffer.alloc(32 + 8 + 1);
    headerHash.copy(aad, 0);
    aad.writeBigUInt64BE(BigInt(index), 32);
    aad[40] = final ? 1 : 0;
    cipher.setAAD(aad);
    frames.push(word, nonce, Buffer.concat([cipher.update(data), cipher.final()]), cipher.getAuthTag());
  }
  writeFileSync(path, Buffer.concat([headerBytes, ...frames]), { mode: 0o600 });
}
