import { afterEach, vi } from 'vitest';
import { clearStoredFilters } from './stored-filters';

/** A session storage that works like the browser's: `Object.keys` lists the stored names. */
function fakeStorage(initial: Record<string, string>): Storage {
  const data = { ...initial };
  return new Proxy(data as unknown as Storage, {
    get: (target, property) => {
      if (property === 'removeItem') return (name: string) => void delete (target as unknown as Record<string, string>)[name];
      if (property === 'getItem') return (name: string) => (target as unknown as Record<string, string>)[name] ?? null;
      return (target as unknown as Record<string, unknown>)[property as string];
    },
  });
}

afterEach(() => vi.unstubAllGlobals());

describe('clearStoredFilters', () => {
  it('removes the stored filters of all list pages and leaves other entries alone', () => {
    const storage = fakeStorage({ 'forga:filters:equipment.items': '{"q":"a"}', 'forga:filters:incidents.list': '{}', other: 'x' });
    vi.stubGlobal('sessionStorage', storage);
    clearStoredFilters();
    expect(Object.keys(storage)).toEqual(['other']);
  });

  it('does nothing without a session storage', () => {
    vi.stubGlobal('sessionStorage', undefined);
    expect(() => clearStoredFilters()).not.toThrow();
  });
});
