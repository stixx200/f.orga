import { useCallback, useEffect, useRef, useState } from 'react';

const PREFIX = 'forga:filters:';

/** Whether a stored value fits the kind of the default (an array stays an array, a text a text, `null` takes anything but an object). */
function fits(fallback: unknown, value: unknown): boolean {
  if (Array.isArray(fallback)) return Array.isArray(value);
  if (fallback === null) return value === null || typeof value !== 'object' || Array.isArray(value);
  return typeof fallback === typeof value;
}

/**
 * The state from stored or saved values: only the keys of the defaults, values of another kind (from an older version
 * of the page) are replaced by the default. Values that point to things that no longer exist (a deleted department) are
 * taken over by default; the page names the allowed values with `valid` (per key a check of the value) and a value that
 * fails the check becomes the default again (a value of an older version of an enum, a deleted department).
 */
export type FilterValidators<T> = { [K in keyof T]?: (value: T[K]) => boolean };
/** The checks, or a function that returns them when they are needed (so they may use data that the page loads later). */
export type FilterValidation<T> = FilterValidators<T> | (() => FilterValidators<T>);

/** The checks of a validation; a function that fails (it used data that is not there yet) gives no checks. */
export function resolveValidators<T>(valid: FilterValidation<T> | undefined): FilterValidators<T> | undefined {
  if (typeof valid !== 'function') return valid;
  try {
    return valid();
  } catch {
    return undefined;
  }
}

export function mergeFilters<T extends Record<string, unknown>>(defaults: T, values: Record<string, unknown> | null | undefined, valid?: FilterValidators<T>): T {
  const result: Record<string, unknown> = { ...defaults };
  if (!values) return result as T;
  for (const key of Object.keys(defaults) as (keyof T & string)[]) {
    if (!(key in values) || !fits(defaults[key], values[key])) continue;
    const check = valid?.[key] as ((value: unknown) => boolean) | undefined;
    if (check && !safe(check, values[key])) continue;
    result[key] = values[key];
  }
  return result as T;
}

/** A failing check counts as invalid. */
function safe(check: (value: unknown) => boolean, value: unknown): boolean {
  try {
    return check(value);
  } catch {
    return false;
  }
}

function read<T extends Record<string, unknown>>(key: string, defaults: T, valid?: FilterValidation<T>): T {
  try {
    const raw = sessionStorage.getItem(`${PREFIX}${key}`);
    return raw ? mergeFilters(defaults, JSON.parse(raw) as Record<string, unknown>, resolveValidators(valid)) : defaults;
  } catch {
    return defaults;
  }
}

/**
 * Filters of a list page that stay as they were when the user leaves for a sub page and comes back (also through a
 * breadcrumb or the menu). Kept per browser tab in the session storage under `key`, so a new tab starts clean;
 * `clearStoredFilters` removes them at logout. Returns the state, a patch function, a reset to the defaults and whether
 * the state differs from them. `replace` sets the whole state (a saved filter); keys and kinds are checked against the
 * defaults and the values against `valid` (read at the time of the call, so a check may use data that loaded later:
 * it should accept everything while that data is missing).
 */
export function useStoredFilters<T extends Record<string, unknown>>(
  key: string,
  defaults: T,
  valid?: FilterValidation<T>,
): [T, (patch: Partial<T> | ((current: T) => Partial<T>)) => void, () => void, boolean, (values: Record<string, unknown>) => void] {
  const initial = useRef(defaults);
  const validators = useRef(valid);
  // The latest checks, for the calls that come after the render (`replace`).
  useEffect(() => {
    validators.current = valid;
  });
  const [state, setState] = useState<T>(() => read(key, defaults, valid));
  useEffect(() => {
    try {
      sessionStorage.setItem(`${PREFIX}${key}`, JSON.stringify(state));
    } catch {
      // Without storage the filters simply start clean next time.
    }
  }, [key, state]);
  const patch = useCallback((change: Partial<T> | ((current: T) => Partial<T>)) => setState((current) => ({ ...current, ...(typeof change === 'function' ? change(current) : change) })), []);
  const reset = useCallback(() => setState(initial.current), []);
  const replace = useCallback((values: Record<string, unknown>) => setState(mergeFilters(initial.current, values, resolveValidators(validators.current))), []);
  // Whether the filters differ from the defaults, so the page can offer to reset them.
  const changed = JSON.stringify(state) !== JSON.stringify(defaults);
  return [state, patch, reset, changed, replace];
}

/** Forgets the stored filters of all list pages (at logout, so nothing stays for the next user of the browser). */
export function clearStoredFilters(): void {
  try {
    for (const name of Object.keys(sessionStorage)) if (name.startsWith(PREFIX)) sessionStorage.removeItem(name);
  } catch {
    // Nothing stored.
  }
}
