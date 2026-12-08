import type { Category, Item } from '@forga/equipment-contracts';

/** Key of the place of an item for the place filter: its vehicle, else its station, else `none`. */
export const placeKey = (item: Pick<Item, 'vehicleId' | 'stationId'>): string => (item.vehicleId ? `v:${item.vehicleId}` : item.stationId ? `s:${item.stationId}` : 'none');

/**
 * What the place column of an item shows, as keys of the place filter: the named location (`l:`), the vehicle (`v:`) and
 * the station (`s:`). An item matches the filter for each of them.
 */
export const placeKeys = (item: Pick<Item, 'vehicleId' | 'stationId' | 'location'>): string[] => [
  ...(item.location ? [`l:${item.location}`] : []),
  ...(item.vehicleId ? [`v:${item.vehicleId}`] : []),
  ...(item.stationId ? [`s:${item.stationId}`] : []),
];

/** A category and all categories below it. */
export function withSubcategories(categories: Category[], key: string): Set<string> {
  const found = new Set([key]);
  for (let grown = true; grown; ) {
    grown = false;
    for (const c of categories) {
      if (c.parentKey && found.has(c.parentKey) && !found.has(c.key)) {
        found.add(c.key);
        grown = true;
      }
    }
  }
  return found;
}

/** The keys of the given categories together with all their parents (a tree option needs its path). */
export function withParents(categories: Category[], keys: Iterable<string>): Set<string> {
  const byKey = new Map(categories.map((c) => [c.key, c]));
  const found = new Set<string>();
  for (const key of keys) {
    for (let current = byKey.get(key); current && !found.has(current.key); current = current.parentKey ? byKey.get(current.parentKey) : undefined) found.add(current.key);
  }
  return found;
}

/**
 * What a filter still offers: the values that occur among the rows matching all the other filters. The value that is
 * chosen stays in the list, so the field never shows a value that is not offered.
 */
export function stillOffered<T>(rows: T[], matchesOthers: (row: T) => boolean, valueOf: (row: T) => string | null | undefined, chosen: string | null): Set<string> {
  const values = new Set<string>();
  for (const row of rows) {
    const value = valueOf(row);
    if (value && matchesOthers(row)) values.add(value);
  }
  if (chosen) values.add(chosen);
  return values;
}
