import { describe, expect, it } from 'vitest';
import { DGUV_CATEGORIES, DGUV_INSPECTIONS, DGUV_TYPES, VEHICLE_EQUIPMENT_TYPES, vehicleTemplateType } from './template.js';
import { type MirrorItem, type MirrorVehicle, mirrorInventoryNumber, planVehicleMirror, VEHICLE_RETIREMENT_DISPOSITION } from './vehicle-mirror.js';

const vehicle = (over: Partial<MirrorVehicle> = {}): MirrorVehicle => ({
  id: '00000000-0000-4000-8000-000000000001', designation: 'LF 10', radioCallSign: 'Florian Musterstadt 1/44', licensePlate: '', vehicleType: 'lf-10',
  departmentId: 'dep-1', stationId: null, status: 'in-service', ...over,
});
const item = (over: Partial<MirrorItem> = {}): MirrorItem => ({
  id: 'item-1', inventoryNumber: 'FZ-Florian-Musterstadt-1/44', name: 'LF 10 · Florian Musterstadt 1/44', typeKey: 'fire-vehicle', categoryKey: 'vehicles',
  departmentId: 'dep-1', stationId: null, forVehicleId: '00000000-0000-4000-8000-000000000001', status: 'ready', hasHistory: false, retirement: null, ...over,
});
const TODAY = '2026-05-01';
const keys = (type: string) => VEHICLE_EQUIPMENT_TYPES.find((t) => t.key === type)!.inspectionKeys;

describe('vehicle template types', () => {
  it('maps vehicle types to weight classes', () => {
    expect(vehicleTemplateType('kdow')).toBe('fire-vehicle-light');
    expect(vehicleTemplateType('trailer')).toBe('fire-vehicle-light');
    expect(vehicleTemplateType('mlf')).toBe('fire-vehicle-medium');
    expect(vehicleTemplateType('lf-20')).toBe('fire-vehicle');
    expect(vehicleTemplateType('unknown')).toBe('fire-vehicle');
  });

  it('is part of the template with the statutory inspections', () => {
    expect(DGUV_CATEGORIES.some((c) => c.key === 'vehicles')).toBe(true);
    expect(keys('fire-vehicle-light')).toEqual(['vehicle-hu-24', 'vehicle-uvv', 'vehicle-check']);
    expect(keys('fire-vehicle-medium')).toEqual(['vehicle-hu-12', 'vehicle-uvv', 'vehicle-check']);
    expect(keys('fire-vehicle')).toEqual(['vehicle-hu-12', 'vehicle-uvv', 'vehicle-check']);
    for (const t of VEHICLE_EQUIPMENT_TYPES) expect(DGUV_TYPES).toContain(t);
    const intervals = Object.fromEntries(DGUV_INSPECTIONS.filter((i) => i.key.startsWith('vehicle-')).map((i) => [i.key, i.intervalMonths]));
    expect(intervals).toEqual({ 'vehicle-hu-12': 12, 'vehicle-hu-24': 24, 'vehicle-uvv': 12, 'vehicle-check': 1 });
  });
});

describe('planVehicleMirror', () => {
  it('creates an item for a vehicle without one', () => {
    expect(planVehicleMirror([vehicle()], [], TODAY)).toEqual([
      { kind: 'create', vehicleId: vehicle().id, inventoryNumber: 'FZ-Florian-Musterstadt-1/44', name: 'LF 10 · Florian Musterstadt 1/44', typeKey: 'fire-vehicle', departmentId: 'dep-1', stationId: null },
    ]);
  });

  it('does not create items for retired vehicles', () => {
    expect(planVehicleMirror([vehicle({ status: 'retired' })], [], TODAY)).toEqual([]);
  });

  it('resolves inventory number collisions deterministically', () => {
    const a = vehicle({ id: 'aaaaaaaa-0000-4000-8000-000000000001', designation: 'Anhänger', radioCallSign: '', licensePlate: 'XX-1' });
    const b = vehicle({ id: 'bbbbbbbb-0000-4000-8000-000000000002', designation: 'Anhänger', radioCallSign: '', licensePlate: 'XX-1' });
    const c = vehicle({ id: 'cccccccc-0000-4000-8000-000000000003', designation: 'Anhänger', radioCallSign: '', licensePlate: '' });
    const numbers = planVehicleMirror([c, b, a], [], TODAY).map((x) => (x.kind === 'create' ? x.inventoryNumber : ''));
    expect(numbers).toEqual(['FZ-Anhänger', 'FZ-Anhänger-XX-1', 'FZ-Anhänger-cccccccc']);
    expect(mirrorInventoryNumber(c, new Set(['FZ-Anhänger', 'FZ-Anhänger-cccccccc']))).toBe('FZ-Anhänger-cccccccc-0000-4000-8000-000000000003');
    expect(mirrorInventoryNumber(a, new Set(['FZ-Anhänger']))).toBe('FZ-Anhänger-XX-1');
  });

  it('is idempotent for a current item', () => {
    expect(planVehicleMirror([vehicle()], [item()], TODAY)).toEqual([]);
  });

  it('updates stale name, department and station, and follows the weight class', () => {
    const v = vehicle({ designation: 'LF 20', departmentId: 'dep-2', stationId: 'st-1', vehicleType: 'mlf' });
    expect(planVehicleMirror([v], [item()], TODAY, { categoryOf: () => 'vehicles' })).toEqual([
      { kind: 'update', itemId: 'item-1', changes: { name: 'LF 20 · Florian Musterstadt 1/44', departmentId: 'dep-2', stationId: 'st-1', typeKey: 'fire-vehicle-medium', categoryKey: 'vehicles' } },
    ]);
  });

  it('keeps a type the user chose', () => {
    expect(planVehicleMirror([vehicle({ vehicleType: 'mlf' })], [item({ typeKey: 'scba', categoryKey: 'breathing' })], TODAY)).toEqual([]);
  });

  it('retires the item of a retired vehicle and reactivates only its own retirement', () => {
    expect(planVehicleMirror([vehicle({ status: 'retired' })], [item()], TODAY)).toEqual([{ kind: 'retire', itemId: 'item-1', date: TODAY }]);
    const byMirror = item({ status: 'retired', retirement: { date: '2025-01-01', reason: 'x', disposition: VEHICLE_RETIREMENT_DISPOSITION } });
    expect(planVehicleMirror([vehicle()], [byMirror], TODAY)).toEqual([{ kind: 'reactivate', itemId: 'item-1' }]);
    const byUser = item({ status: 'retired', retirement: { date: '2025-01-01', reason: 'sold', disposition: '' } });
    expect(planVehicleMirror([vehicle()], [byUser], TODAY)).toEqual([]);
  });

  it('removes an empty item of a deleted vehicle and retires one with history', () => {
    expect(planVehicleMirror([], [item()], TODAY)).toEqual([{ kind: 'remove', itemId: 'item-1' }]);
    expect(planVehicleMirror([], [item({ hasHistory: true })], TODAY)).toEqual([{ kind: 'retire-orphan', itemId: 'item-1', date: TODAY }]);
    expect(planVehicleMirror([], [item({ hasHistory: true, status: 'retired' })], TODAY)).toEqual([]);
  });

  it('ignores items that are no vehicle items', () => {
    expect(planVehicleMirror([], [item({ forVehicleId: null })], TODAY)).toEqual([]);
  });
});
