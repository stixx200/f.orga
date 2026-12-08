import { useCallback, useState } from 'react';
import { useSession } from './session';

/** A named set of filter values of a list page, saved by the user. */
export interface SavedFilter {
  id: string;
  name: string;
  values: Record<string, unknown>;
  savedAt: string;
}

export const MAX_SAVED_FILTERS = 20;
export const MAX_FILTER_NAME_LENGTH = 60;

const PREFIX = 'forga:saved-filters:';
const VERSION = 1;

/** Storage key of the saved filters of one user on one page. */
export function savedFiltersKey(userId: string, pageKey: string): string {
  return `${PREFIX}${userId}:${pageKey}`;
}

/** The storage key for the user of the session, or `null` while there is none: without a user nothing is saved or read. */
export function savedFiltersKeyFor(userId: string | null | undefined, pageKey: string): string | null {
  return userId ? savedFiltersKey(userId, pageKey) : null;
}

/** The browser's local storage, or `null` where it is missing or blocked (private window, blocked site data). */
export function localStorageOrNull(): Storage | null {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch {
    return null;
  }
}

const isPlainObject = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);

/**
 * Reads the saved filters defensively: anything that is not in the expected shape is left out, so a damaged or
 * foreign entry never breaks the page. At most `MAX_SAVED_FILTERS` come back, names are trimmed and unique.
 */
export function parseSavedFilters(raw: string | null): SavedFilter[] {
  if (!raw) return [];
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!isPlainObject(data) || data['v'] !== VERSION || !Array.isArray(data['filters'])) return [];
  const names = new Set<string>();
  const result: SavedFilter[] = [];
  for (const entry of data['filters'] as unknown[]) {
    if (!isPlainObject(entry)) continue;
    const { id, name, values, savedAt } = entry;
    if (typeof id !== 'string' || !id || typeof name !== 'string' || !isPlainObject(values)) continue;
    const trimmed = name.trim().slice(0, MAX_FILTER_NAME_LENGTH);
    if (!trimmed || names.has(trimmed.toLowerCase())) continue;
    names.add(trimmed.toLowerCase());
    result.push({ id, name: trimmed, values, savedAt: typeof savedAt === 'string' ? savedAt : '' });
    if (result.length >= MAX_SAVED_FILTERS) break;
  }
  return result;
}

export function readSavedFilters(storage: Storage | null, key: string): SavedFilter[] {
  if (!storage) return [];
  try {
    return parseSavedFilters(storage.getItem(key));
  } catch {
    return [];
  }
}

/** Writes the list; `false` if the storage refuses (full, blocked). */
export function writeSavedFilters(storage: Storage | null, key: string, filters: SavedFilter[]): boolean {
  if (!storage) return false;
  try {
    if (filters.length === 0) storage.removeItem(key);
    else storage.setItem(key, JSON.stringify({ v: VERSION, filters }));
    return true;
  } catch {
    return false;
  }
}

/** The saved filter with this name (case-insensitive, surrounding blanks ignored), if any. */
export function findByName(filters: SavedFilter[], name: string): SavedFilter | undefined {
  const wanted = name.trim().toLowerCase();
  return filters.find((f) => f.name.toLowerCase() === wanted);
}

export type SaveResult = { ok: true; filters: SavedFilter[]; replaced: boolean } | { ok: false; error: 'name' | 'limit' | 'exists' };

/**
 * Adds the filter. An existing name is only replaced with `overwrite` (the page asks first); an empty name and a
 * full list are refused.
 */
export function addSavedFilter(filters: SavedFilter[], name: string, values: Record<string, unknown>, options: { overwrite?: boolean; now?: Date; id?: string } = {}): SaveResult {
  const trimmed = name.trim().slice(0, MAX_FILTER_NAME_LENGTH);
  if (!trimmed) return { ok: false, error: 'name' };
  const existing = findByName(filters, trimmed);
  const savedAt = (options.now ?? new Date()).toISOString();
  if (existing) {
    if (!options.overwrite) return { ok: false, error: 'exists' };
    return { ok: true, replaced: true, filters: filters.map((f) => (f.id === existing.id ? { ...f, name: trimmed, values, savedAt } : f)) };
  }
  if (filters.length >= MAX_SAVED_FILTERS) return { ok: false, error: 'limit' };
  const id = options.id ?? `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 8)}`;
  return { ok: true, replaced: false, filters: [...filters, { id, name: trimmed, values, savedAt }] };
}

export function removeSavedFilter(filters: SavedFilter[], id: string): SavedFilter[] {
  return filters.filter((f) => f.id !== id);
}

/**
 * The saved filters of the user on one page, kept in this browser (local storage under the id of the user and the
 * page): they stay across sessions and logouts and are not shared with other browsers or users.
 */
export function useSavedFilters(pageKey: string) {
  // Without a user (the session is not loaded) nothing is read or saved: there is no shared bucket.
  const userId = useSession().data?.user.id ?? null;
  const key = savedFiltersKeyFor(userId, pageKey);
  const read = (k: string | null) => (k ? readSavedFilters(localStorageOrNull(), k) : []);
  // The list belongs to the key (the user is known only once the session is loaded): when the key changes, it is read again.
  const [stored, setStored] = useState(() => ({ key, filters: read(key) }));
  if (stored.key !== key) setStored({ key, filters: read(key) });
  const filters = stored.key === key ? stored.filters : [];
  const setFilters = useCallback((next: SavedFilter[]) => setStored({ key, filters: next }), [key]);
  /** Reads the list again, e.g. when the menu opens: another tab may have saved or removed a filter. */
  const reload = useCallback(() => setStored({ key, filters: key ? readSavedFilters(localStorageOrNull(), key) : [] }), [key]);

  const save = useCallback(
    (name: string, values: Record<string, unknown>, overwrite = false): SaveResult | { ok: false; error: 'storage' } => {
      const storage = localStorageOrNull();
      if (!key) return { ok: false, error: 'storage' };
      // Read again: another tab may have saved a filter meanwhile.
      const result = addSavedFilter(readSavedFilters(storage, key), name, values, { overwrite });
      if (!result.ok) return result;
      if (!writeSavedFilters(storage, key, result.filters)) return { ok: false, error: 'storage' };
      setFilters(result.filters);
      return result;
    },
    [key, setFilters],
  );

  const remove = useCallback(
    (id: string) => {
      if (!key) return;
      const storage = localStorageOrNull();
      const next = removeSavedFilter(readSavedFilters(storage, key), id);
      writeSavedFilters(storage, key, next);
      setFilters(next);
    },
    [key, setFilters],
  );

  return { filters, save, remove, reload, available: key !== null && localStorageOrNull() !== null };
}
