import { Inject, Injectable, type OnModuleInit } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { Attachments, berlinDate, DomainEvents, HistoryEntry } from '@forga/core-api';
import {
  CategoryInput,
  EQUIPMENT_EVENTS,
  EquipmentTypeInput,
  InspectionType,
  type ItemStatusChangedEvent,
  type MirrorAction,
  type MirrorItem,
  OPEN_DEFECT,
  planVehicleMirror,
  VEHICLE_CATEGORY,
  VEHICLE_EQUIPMENT_TYPES,
  VEHICLE_INSPECTIONS,
  VEHICLE_RETIREMENT_DISPOSITION,
} from '@forga/equipment-contracts';
import { MASTERDATA_EVENTS, ORGANIZATION, type Organization, type Vehicle, type VehicleChangedEvent } from '@forga/masterdata-contracts';
import { CategoryEntity, DefectEntity, EquipmentItemEntity, EquipmentTypeEntity, InspectionEntity, InspectionTypeEntity, UsageEntity } from '../equipment.entities.js';

/** Attachments of a vehicle item (registration papers, HU reports, insurance): per item, not shared per group like `equipment.item-document`. */
export const VEHICLE_DOCUMENTS = 'equipment.vehicle-document';

export interface MirrorResult {
  created: number;
  updated: number;
  retired: number;
  reactivated: number;
  removed: number;
}

/**
 * Keeps one equipment item per vehicle of the master data (`EquipmentItemEntity.forVehicleId`), so vehicles have
 * inspections (HU, UVV), defects and documents like other equipment. The master data module does not know equipment: it
 * publishes `masterdata.vehicle.changed` after every change and this service follows (`reconcile` for the vehicle). The
 * manual sync (`POST equipment/vehicles/sync`) reconciles all vehicles, so a missed event heals itself.
 */
@Injectable()
export class VehicleMirror implements OnModuleInit {
  constructor(
    private readonly em: EntityManager,
    private readonly events: DomainEvents,
    private readonly attachments: Attachments,
    @Inject(ORGANIZATION) private readonly organization: Organization,
  ) {}

  onModuleInit(): void {
    this.events.subscribe<VehicleChangedEvent>(MASTERDATA_EVENTS.vehicleChanged, (e) => this.reconcile(e.vehicleId));
  }

  /**
   * Adds the category, inspection types and types of the vehicles that are missing (idempotent), so existing
   * installations get them without applying the template again. Existing entries are never changed.
   */
  async ensureVehicleEquipment(em: EntityManager): Promise<void> {
    if (!(await em.count(CategoryEntity, { key: VEHICLE_CATEGORY.key }))) em.create(CategoryEntity, CategoryInput.parse(VEHICLE_CATEGORY));
    const inspections = new Set((await em.find(InspectionTypeEntity, { key: { $in: VEHICLE_INSPECTIONS.map((x) => x.key) } })).map((x) => x.key));
    for (const missing of VEHICLE_INSPECTIONS.filter((x) => !inspections.has(x.key))) em.create(InspectionTypeEntity, InspectionType.parse(missing));
    const types = new Set((await em.find(EquipmentTypeEntity, { key: { $in: VEHICLE_EQUIPMENT_TYPES.map((x) => x.key) } })).map((x) => x.key));
    for (const missing of VEHICLE_EQUIPMENT_TYPES.filter((x) => !types.has(x.key))) em.create(EquipmentTypeEntity, EquipmentTypeInput.parse(missing));
    await em.flush();
  }

  /** Items with inspections, defects, usages or documents may not be deleted; `true` per item ID. */
  private async history(em: EntityManager, ids: string[]): Promise<Set<string>> {
    if (!ids.length) return new Set();
    const [inspections, defects, usages, documents] = await Promise.all([
      em.find(InspectionEntity, { item: { $in: ids } }, { fields: ['item'] }),
      em.find(DefectEntity, { item: { $in: ids } }, { fields: ['item'] }),
      em.find(UsageEntity, { item: { $in: ids } }, { fields: ['item'] }),
      this.attachments.count(VEHICLE_DOCUMENTS, ids),
    ]);
    return new Set([...inspections.map((x) => x.item.id), ...defects.map((x) => x.item.id), ...usages.map((x) => x.item.id), ...documents.keys()]);
  }

  /** Number of references of the vehicle item for the deletion check of the master data: 1 while it has history. */
  async blockingReferences(vehicleId: string): Promise<number> {
    const em = this.em.fork();
    const item = await em.findOne(EquipmentItemEntity, { forVehicleId: vehicleId }, { fields: ['id'] });
    return item && (await this.history(em, [item.id])).has(item.id) ? 1 : 0;
  }

  /** Reconciles one vehicle (`vehicleId`) or all vehicles with their items. */
  async reconcile(vehicleId?: string): Promise<MirrorResult> {
    const em = this.em.fork();
    await this.ensureVehicleEquipment(em);
    const all: Vehicle[] = await this.organization.vehicles({ includeRetired: true });
    const vehicles = vehicleId ? all.filter((v) => v.id === vehicleId) : all;
    const items = await em.find(EquipmentItemEntity, vehicleId ? { forVehicleId: vehicleId } : { forVehicleId: { $ne: null } });
    // Inventory numbers are unique over all items, so a full sync has to know them too.
    const taken = (await em.find(EquipmentItemEntity, {}, { fields: ['inventoryNumber'] })).map((i) => i.inventoryNumber);
    const types = new Map((await em.find(EquipmentTypeEntity, { key: { $in: VEHICLE_EQUIPMENT_TYPES.map((x) => x.key) } })).map((t) => [t.key, t]));
    const withHistory = await this.history(em, items.map((i) => i.id));
    const mirror: MirrorItem[] = items.map((i) => ({
      id: i.id,
      inventoryNumber: i.inventoryNumber,
      name: i.name,
      typeKey: i.typeKey ?? null,
      categoryKey: i.categoryKey,
      departmentId: i.departmentId,
      stationId: i.stationId ?? null,
      forVehicleId: i.forVehicleId ?? null,
      status: i.status,
      hasHistory: withHistory.has(i.id),
      retirement: i.retirement ?? null,
    }));
    const today = berlinDate();
    const actions = planVehicleMirror(
      vehicles.map((v) => ({ id: v.id, designation: v.designation, radioCallSign: v.radioCallSign, licensePlate: v.licensePlate, vehicleType: v.vehicleType, departmentId: v.departmentId, stationId: v.stationId, status: v.status })),
      mirror,
      today,
      { categoryOf: (typeKey) => types.get(typeKey)?.categoryKey ?? VEHICLE_CATEGORY.key, takenInventoryNumbers: taken },
    );
    const result: MirrorResult = { created: 0, updated: 0, retired: 0, reactivated: 0, removed: 0 };
    const byId = new Map(items.map((i) => [i.id, i]));
    const after: ItemStatusChangedEvent[] = [];
    for (const action of actions) await this.apply(em, action, byId, types, result, after);
    await em.flush();
    for (const event of after) await this.events.publish<ItemStatusChangedEvent>(EQUIPMENT_EVENTS.statusChanged, event);
    for (const action of actions) if (action.kind === 'remove') await this.removeDocuments(em, action.itemId);
    return result;
  }

  private async apply(em: EntityManager, action: MirrorAction, items: Map<string, EquipmentItemEntity>, types: Map<string, EquipmentTypeEntity>, result: MirrorResult, after: ItemStatusChangedEvent[]): Promise<void> {
    const item = 'itemId' in action ? items.get(action.itemId) : undefined;
    switch (action.kind) {
      case 'create':
        em.create(EquipmentItemEntity, {
          inventoryNumber: action.inventoryNumber,
          name: action.name,
          typeKey: action.typeKey,
          categoryKey: types.get(action.typeKey)?.categoryKey ?? VEHICLE_CATEGORY.key,
          departmentId: action.departmentId,
          stationId: action.stationId,
          forVehicleId: action.vehicleId,
          status: 'ready',
        });
        result.created++;
        return;
      case 'update':
        if (item) Object.assign(item, action.changes);
        result.updated++;
        return;
      case 'retire':
      case 'retire-orphan':
        if (!item) return;
        await this.retire(em, item, action.date, action.kind === 'retire' ? VEHICLE_RETIREMENT_DISPOSITION : 'vehicle-deleted', after);
        result.retired++;
        return;
      case 'reactivate':
        if (!item) return;
        after.push({ itemId: item.id, previous: item.status, status: 'ready' });
        item.status = 'ready';
        item.retirement = null;
        result.reactivated++;
        return;
      case 'remove':
        if (item) em.remove(item);
        result.removed++;
    }
  }

  private async retire(em: EntityManager, item: EquipmentItemEntity, date: string, reason: string, after: ItemStatusChangedEvent[]): Promise<void> {
    after.push({ itemId: item.id, previous: item.status, status: 'retired' });
    item.status = 'retired';
    item.retirement = { date, reason, disposition: reason };
    // Open defects end with the retirement, like when the item is retired by hand.
    for (const defect of await em.find(DefectEntity, { item, status: { $in: [...OPEN_DEFECT] } })) {
      defect.status = 'retired';
      defect.resolvedAt = new Date();
    }
  }

  private async removeDocuments(em: EntityManager, itemId: string): Promise<void> {
    await this.attachments.removeAll(VEHICLE_DOCUMENTS, itemId);
    await em.fork().nativeDelete(HistoryEntry, { $or: [{ entity: 'equipment.item', entityId: itemId }, { parentEntity: 'equipment.item', parentId: itemId }] });
  }
}
