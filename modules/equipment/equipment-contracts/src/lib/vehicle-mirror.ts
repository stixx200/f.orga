import { vehicleTemplateType } from './template.js';

/** Fields of a master data vehicle that the equipment item of the vehicle mirrors. */
export interface MirrorVehicle {
  id: string;
  designation: string;
  radioCallSign: string;
  licensePlate: string;
  vehicleType: string;
  departmentId: string;
  stationId: string | null;
  status: 'in-service' | 'out-of-service' | 'retired';
}

/** Fields of an equipment item that matter for the mirror. */
export interface MirrorItem {
  id: string;
  inventoryNumber: string;
  name: string;
  typeKey: string | null;
  categoryKey: string;
  departmentId: string;
  stationId: string | null;
  forVehicleId: string | null;
  status: string;
  /** Inspections, defects or usages exist: the item may not be deleted any more. */
  hasHistory: boolean;
  retirement: { date: string; reason: string; disposition: string } | null;
}

/** Marks a retirement made by the mirror (the vehicle was retired); only such a retirement is undone when the vehicle is reactivated. */
export const VEHICLE_RETIREMENT_DISPOSITION = 'vehicle-retired';

export type MirrorAction =
  | { kind: 'create'; vehicleId: string; inventoryNumber: string; name: string; typeKey: string; departmentId: string; stationId: string | null }
  | { kind: 'update'; itemId: string; changes: Partial<{ name: string; typeKey: string; categoryKey: string; departmentId: string; stationId: string | null }> }
  | { kind: 'retire'; itemId: string; date: string }
  | { kind: 'reactivate'; itemId: string }
  /** The vehicle is gone: an empty item is deleted, one with history is retired. */
  | { kind: 'remove'; itemId: string }
  | { kind: 'retire-orphan'; itemId: string; date: string };

export const VEHICLE_ITEM_TYPES = ['fire-vehicle', 'fire-vehicle-light', 'fire-vehicle-medium'] as const;

/** Name of the item: designation and radio call sign, e.g. "LF 10 · Florian Musterstadt 1/44". */
export const mirrorName = (v: Pick<MirrorVehicle, 'designation' | 'radioCallSign'>): string => [v.designation, v.radioCallSign].filter(Boolean).join(' · ');

const slug = (value: string) => value.trim().replaceAll(/\s+/g, '-');

/**
 * Inventory number of a new vehicle item: `FZ-<radio call sign or designation>`. Designations repeat ("Anhänger"), so a
 * taken number gets the license plate, then the first 8 characters of the vehicle ID (deterministic, unique enough).
 */
export function mirrorInventoryNumber(vehicle: MirrorVehicle, taken: ReadonlySet<string>): string {
  const base = `FZ-${slug(vehicle.radioCallSign || vehicle.designation)}`;
  const candidates = [base, ...(vehicle.licensePlate.trim() ? [`${base}-${slug(vehicle.licensePlate)}`] : []), `${base}-${vehicle.id.slice(0, 8)}`];
  return candidates.find((c) => !taken.has(c)) ?? `${base}-${vehicle.id}`;
}

/**
 * Compares master data vehicles with the vehicle items and returns what is to be done so every vehicle has exactly one
 * item that mirrors it:
 * - a vehicle that is not retired and has no item gets one (`create`); inventory numbers are assigned in the order of the vehicle IDs;
 * - name, department and station follow the vehicle, the type follows the vehicle type unless the item uses a
 *   non-vehicle type (the user changed it); a retired item of an active vehicle is only reactivated if the mirror retired it;
 * - a retired vehicle retires its item (`retire`);
 * - an item of a deleted vehicle is removed or retired (`remove`, `retire-orphan`).
 * `takenInventoryNumbers` adds numbers of items not in `items` (when only some items are passed). Vehicles whose type key is unknown fall back to `fire-vehicle` (`vehicleTemplateType`). `today` is `YYYY-MM-DD`.
 */
export function planVehicleMirror(vehicles: readonly MirrorVehicle[], items: readonly MirrorItem[], today: string, options: { categoryOf?: (typeKey: string) => string; takenInventoryNumbers?: Iterable<string> } = {}): MirrorAction[] {
  const categoryOf = options.categoryOf ?? (() => 'vehicles');
  const actions: MirrorAction[] = [];
  const byVehicle = new Map(items.filter((i) => i.forVehicleId).map((i) => [i.forVehicleId!, i]));
  const taken = new Set([...items.map((i) => i.inventoryNumber), ...(options.takenInventoryNumbers ?? [])]);
  for (const vehicle of vehicles.toSorted((a, b) => a.id.localeCompare(b.id))) {
    const item = byVehicle.get(vehicle.id);
    const typeKey = vehicleTemplateType(vehicle.vehicleType);
    if (!item) {
      if (vehicle.status === 'retired') continue;
      const inventoryNumber = mirrorInventoryNumber(vehicle, taken);
      taken.add(inventoryNumber);
      actions.push({ kind: 'create', vehicleId: vehicle.id, inventoryNumber, name: mirrorName(vehicle), typeKey, departmentId: vehicle.departmentId, stationId: vehicle.stationId });
      continue;
    }
    if (vehicle.status === 'retired') {
      if (item.status !== 'retired') actions.push({ kind: 'retire', itemId: item.id, date: today });
      continue;
    }
    if (item.status === 'retired') {
      if (item.retirement?.disposition === VEHICLE_RETIREMENT_DISPOSITION) actions.push({ kind: 'reactivate', itemId: item.id });
      else continue;
    }
    const changes: Extract<MirrorAction, { kind: 'update' }>['changes'] = {};
    if (item.name !== mirrorName(vehicle)) changes.name = mirrorName(vehicle);
    if (item.departmentId !== vehicle.departmentId) changes.departmentId = vehicle.departmentId;
    if ((item.stationId ?? null) !== (vehicle.stationId ?? null)) changes.stationId = vehicle.stationId;
    const ownType = item.typeKey !== null && (VEHICLE_ITEM_TYPES as readonly string[]).includes(item.typeKey);
    if (ownType && item.typeKey !== typeKey) {
      changes.typeKey = typeKey;
      changes.categoryKey = categoryOf(typeKey);
    }
    if (Object.keys(changes).length) actions.push({ kind: 'update', itemId: item.id, changes });
  }
  const known = new Set(vehicles.map((v) => v.id));
  for (const item of items) {
    if (!item.forVehicleId || known.has(item.forVehicleId)) continue;
    if (!item.hasHistory) actions.push({ kind: 'remove', itemId: item.id });
    else if (item.status !== 'retired') actions.push({ kind: 'retire-orphan', itemId: item.id, date: today });
  }
  return actions;
}
