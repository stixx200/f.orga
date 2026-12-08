import { addSavedFilter, findByName, MAX_FILTER_NAME_LENGTH, MAX_SAVED_FILTERS, parseSavedFilters, readSavedFilters, removeSavedFilter, savedFiltersKey, writeSavedFilters, type SavedFilter } from './saved-filters';
import { mergeFilters } from './stored-filters';

const NOW = new Date('2026-12-08T10:00:00Z');

function memoryStorage(initial: Record<string, string> = {}, options: { failWrites?: boolean } = {}): Storage {
  const data = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => {
      if (options.failWrites) throw new Error('QuotaExceededError');
      data.set(key, value);
    },
    removeItem: (key: string) => void data.delete(key),
    clear: () => data.clear(),
    key: (index: number) => [...data.keys()][index] ?? null,
    get length() {
      return data.size;
    },
  };
}

const filter = (name: string, values: Record<string, unknown> = { q: 'a' }, id = name): SavedFilter => ({ id, name, values, savedAt: '' });

describe('savedFiltersKey', () => {
  it('has the user and the page in it', () => {
    expect(savedFiltersKey('u1', 'equipment.items')).toBe('forga:saved-filters:u1:equipment.items');
  });
});

describe('parseSavedFilters', () => {
  it('returns nothing for missing, damaged or foreign data', () => {
    expect(parseSavedFilters(null)).toEqual([]);
    expect(parseSavedFilters('')).toEqual([]);
    expect(parseSavedFilters('{not json')).toEqual([]);
    expect(parseSavedFilters('[]')).toEqual([]);
    expect(parseSavedFilters('{"v":2,"filters":[]}')).toEqual([]);
    expect(parseSavedFilters('{"v":1,"filters":"x"}')).toEqual([]);
  });

  it('leaves out entries of the wrong shape and keeps the valid ones', () => {
    const raw = JSON.stringify({
      v: 1,
      filters: [{ id: 'a', name: ' Offen ', values: { q: 'x' }, savedAt: '2026-01-01' }, null, 'x', { id: 'b', name: '', values: {} }, { id: 'c', name: 'Ohne Werte' }, { name: 'Ohne Id', values: {} }, { id: 'd', name: 'Mit Liste', values: [] }],
    });
    expect(parseSavedFilters(raw)).toEqual([{ id: 'a', name: 'Offen', values: { q: 'x' }, savedAt: '2026-01-01' }]);
  });

  it('keeps names unique (case-insensitive), trims them to the maximum and limits the number', () => {
    const many = Array.from({ length: MAX_SAVED_FILTERS + 5 }, (_, i) => ({ id: `i${i}`, name: `Filter ${i}`, values: {} }));
    const raw = JSON.stringify({ v: 1, filters: [{ id: 'x', name: 'Doppelt', values: {} }, { id: 'y', name: 'DOPPELT', values: {} }, ...many] });
    const parsed = parseSavedFilters(raw);
    expect(parsed).toHaveLength(MAX_SAVED_FILTERS);
    expect(parsed.filter((f) => f.name.toLowerCase() === 'doppelt')).toHaveLength(1);
    const long = parseSavedFilters(JSON.stringify({ v: 1, filters: [{ id: 'l', name: 'x'.repeat(200), values: {} }] }));
    expect(long[0]?.name).toHaveLength(MAX_FILTER_NAME_LENGTH);
  });
});

describe('reading and writing', () => {
  it('round-trips through a storage', () => {
    const storage = memoryStorage();
    expect(writeSavedFilters(storage, 'k', [filter('Offen')])).toBe(true);
    expect(readSavedFilters(storage, 'k')).toEqual([filter('Offen')]);
  });

  it('removes the entry when the list is empty', () => {
    const storage = memoryStorage({ k: '{"v":1,"filters":[]}' });
    expect(writeSavedFilters(storage, 'k', [])).toBe(true);
    expect(storage.getItem('k')).toBeNull();
  });

  it('survives a missing or refusing storage', () => {
    expect(readSavedFilters(null, 'k')).toEqual([]);
    expect(writeSavedFilters(null, 'k', [filter('Offen')])).toBe(false);
    expect(writeSavedFilters(memoryStorage({}, { failWrites: true }), 'k', [filter('Offen')])).toBe(false);
    const throwing = {
      getItem: () => {
        throw new Error('blocked');
      },
    } as unknown as Storage;
    expect(readSavedFilters(throwing, 'k')).toEqual([]);
  });
});

describe('addSavedFilter', () => {
  it('adds a filter with the trimmed name', () => {
    const result = addSavedFilter([], '  Offene Mängel ', { status: 'open' }, { now: NOW, id: 'n1' });
    expect(result).toEqual({ ok: true, replaced: false, filters: [{ id: 'n1', name: 'Offene Mängel', values: { status: 'open' }, savedAt: NOW.toISOString() }] });
  });

  it('refuses an empty name', () => {
    expect(addSavedFilter([], '   ', {})).toEqual({ ok: false, error: 'name' });
  });

  it('asks before it replaces a name (case-insensitive) and then keeps the id', () => {
    const list = [filter('Offen', { q: 'a' }, 'keep')];
    expect(addSavedFilter(list, 'OFFEN', { q: 'b' })).toEqual({ ok: false, error: 'exists' });
    const result = addSavedFilter(list, 'OFFEN', { q: 'b' }, { overwrite: true, now: NOW });
    expect(result).toEqual({ ok: true, replaced: true, filters: [{ id: 'keep', name: 'OFFEN', values: { q: 'b' }, savedAt: NOW.toISOString() }] });
  });

  it('refuses a new filter when the list is full, but still replaces an existing one', () => {
    const full = Array.from({ length: MAX_SAVED_FILTERS }, (_, i) => filter(`F${i}`));
    expect(addSavedFilter(full, 'Neu', {})).toEqual({ ok: false, error: 'limit' });
    expect(addSavedFilter(full, 'f3', { q: 'z' }, { overwrite: true }).ok).toBe(true);
  });
});

describe('removeSavedFilter and findByName', () => {
  it('removes by id and finds by name', () => {
    const list = [filter('A'), filter('B')];
    expect(removeSavedFilter(list, 'A').map((f) => f.name)).toEqual(['B']);
    expect(removeSavedFilter(list, 'unknown')).toHaveLength(2);
    expect(findByName(list, ' b ')?.name).toBe('B');
    expect(findByName(list, 'C')).toBeUndefined();
  });
});

describe('mergeFilters', () => {
  const defaults = { query: '', departmentIds: [] as string[], category: null as string | null, onlyDue: false };

  it('takes the saved values and the defaults for the rest', () => {
    expect(mergeFilters(defaults, { query: 'x', departmentIds: ['d1'] })).toEqual({ query: 'x', departmentIds: ['d1'], category: null, onlyDue: false });
  });

  it('ignores unknown keys and values of another kind', () => {
    expect(mergeFilters(defaults, { query: 5, departmentIds: 'd1', onlyDue: 'yes', other: 1 })).toEqual(defaults);
  });

  it('takes over values that point to things that no longer exist', () => {
    expect(mergeFilters(defaults, { departmentIds: ['gone'], category: 'gone' })).toEqual({ ...defaults, departmentIds: ['gone'], category: 'gone' });
  });

  it('returns the defaults without values', () => {
    expect(mergeFilters(defaults, null)).toEqual(defaults);
  });
});
