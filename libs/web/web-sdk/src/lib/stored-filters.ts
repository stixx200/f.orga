import { useCallback, useEffect, useRef, useState } from 'react';

const PREFIX = 'forga:filters:';

function read<T extends Record<string, unknown>>(key: string, defaults: T): T {
  try {
    const raw = sessionStorage.getItem(`${PREFIX}${key}`);
    return raw ? { ...defaults, ...(JSON.parse(raw) as Partial<T>) } : defaults;
  } catch {
    return defaults;
  }
}

/**
 * Filters of a list page that stay as they were when the user leaves for a sub page and comes back (also through a
 * breadcrumb or the menu). Kept per browser tab in the session storage under `key`, so a new tab starts clean;
 * `clearStoredFilters` removes them at logout. Returns the state, a patch function, a reset to the defaults and whether
 * the state differs from them.
 */
export function useStoredFilters<T extends Record<string, unknown>>(key: string, defaults: T): [T, (patch: Partial<T> | ((current: T) => Partial<T>)) => void, () => void, boolean] {
  const initial = useRef(defaults);
  const [state, setState] = useState<T>(() => read(key, defaults));
  useEffect(() => {
    try {
      sessionStorage.setItem(`${PREFIX}${key}`, JSON.stringify(state));
    } catch {
      // Without storage the filters simply start clean next time.
    }
  }, [key, state]);
  const patch = useCallback((change: Partial<T> | ((current: T) => Partial<T>)) => setState((current) => ({ ...current, ...(typeof change === 'function' ? change(current) : change) })), []);
  const reset = useCallback(() => setState(initial.current), []);
  // Whether the filters differ from the defaults, so the page can offer to reset them.
  const changed = JSON.stringify(state) !== JSON.stringify(initial.current);
  return [state, patch, reset, changed];
}

/** Forgets the stored filters of all list pages (at logout, so nothing stays for the next user of the browser). */
export function clearStoredFilters(): void {
  try {
    for (const name of Object.keys(sessionStorage)) if (name.startsWith(PREFIX)) sessionStorage.removeItem(name);
  } catch {
    // Nothing stored.
  }
}
