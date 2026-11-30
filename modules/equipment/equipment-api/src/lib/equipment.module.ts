import { Global, Inject, Module, type OnModuleInit } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { type AuthenticatedUser, Attachments, AuditReferenceRegistry, CodeRegistry, DeadlineRegistry, defineModule, ExportRegistry, HistoryAccessRegistry, ImportRegistry, ListRegistry, PersonDataRegistry, RetentionRegistry, SearchRegistry } from '@forga/core-api';
import { EQUIPMENT_MANIFEST, EQUIPMENT_SETTINGS, EQUIPMENT_USAGE } from '@forga/equipment-contracts';
import { CATALOG_REFERENCES, type CatalogReferences, ORGANIZATION_REFERENCES, type OrganizationReferences } from '@forga/masterdata-contracts';
import { EQUIPMENT_MIGRATIONS } from '../migrations/index.js';
import { registerAuditReferences } from './audit/audit.references.js';
import { CatalogController, INSPECTION_TYPE_ATTACHMENTS } from './catalog/catalog.controller.js';
import { EquipmentData } from './data/equipment.data.js';
import { EquipmentRetention } from './data/equipment.retention.js';
import { CategoryEntity, DefectEntity, EquipmentItemEntity, EquipmentTypeEntity, InspectionEntity, InspectionTypeEntity, RecentBulkCategoryEntity, UsageEntity } from './equipment.entities.js';
import { InventoryImport } from './imports/inventory.import.js';
import { EquipmentLookups } from './imports/lookups.js';
import { ItemsController } from './items/items.controller.js';
import { equipmentGroupKey } from './items/item-group.js';
import { INSPECTOR_QUALIFICATIONS, ItemsService, READ } from './items/items.service.js';
import { EquipmentLists } from './lists/equipment.lists.js';
import { VehicleMirror, VEHICLE_DOCUMENTS } from './vehicles/vehicle-mirror.service.js';
import { VehiclesController } from './vehicles/vehicles.controller.js';

/** Global, so other modules can inject `EQUIPMENT_USAGE` (consumables of an incident report). */
@Global()
@Module({
  controllers: [CatalogController, ItemsController, VehiclesController],
  providers: [ItemsService, VehicleMirror, EquipmentLists, EquipmentData, EquipmentRetention, InventoryImport, EquipmentLookups, { provide: EQUIPMENT_USAGE, useExisting: ItemsService }],
  exports: [EQUIPMENT_USAGE],
})
export class EquipmentModule implements OnModuleInit {
  constructor(
    private readonly em: EntityManager,
    private readonly lists: ListRegistry,
    private readonly moduleLists: EquipmentLists,
    private readonly deadlines: DeadlineRegistry,
    private readonly search: SearchRegistry,
    private readonly codes: CodeRegistry,
    private readonly exports: ExportRegistry,
    private readonly imports: ImportRegistry,
    private readonly historyAccess: HistoryAccessRegistry,
    private readonly data: EquipmentData,
    private readonly inventory: InventoryImport,
    private readonly lookups: EquipmentLookups,
    private readonly attachments: Attachments,
    private readonly items: ItemsService,
    private readonly vehicleMirror: VehicleMirror,
    @Inject(ORGANIZATION_REFERENCES) private readonly references: OrganizationReferences,
    @Inject(CATALOG_REFERENCES) private readonly catalogReferences: CatalogReferences,
    private readonly auditReferences: AuditReferenceRegistry,
    private readonly retention: RetentionRegistry,
    private readonly retentionCategory: EquipmentRetention,
    private readonly personData: PersonDataRegistry,
  ) {}

  onModuleInit(): void {
    registerAuditReferences(this.auditReferences, this.em);
    for (const definition of this.moduleLists.definitions()) this.lists.register('equipment', definition);
    this.deadlines.register(this.data);
    this.search.register('equipment', (user, query) => this.data.search(user, query));
    this.codes.register('equipment', (user, code) => this.data.code(user, code));
    this.exports.register('equipment', {
      all: () => this.data.exportAll(),
      person: (id) => this.data.exportPerson(id),
      describePerson: (id, ctx) => this.data.describePerson(id, ctx),
    });
    this.imports.register('equipment', this.inventory.profile());
    for (const lookup of this.lookups.lookups()) this.imports.registerLookup('equipment', lookup);
    this.retentionCategory.register(this.retention);
    this.personData.register('equipment', { anonymize: (ids) => this.retentionCategory.anonymize(ids), erasure: (id, ctx) => this.retentionCategory.erasure(id, ctx), erase: (id, areas) => this.retentionCategory.erase(id, areas) });
    // Inspections by a competent person are checked against these qualifications.
    for (const key of Object.values(INSPECTOR_QUALIFICATIONS)) this.catalogReferences.require('equipment', 'qualification', key);
    this.historyAccess.register('equipment.item', async (user, id) => {
      const item = await this.em.fork().findOne(EquipmentItemEntity, id);
      return { allowed: Boolean(item) && user.can(READ, item!.departmentId) };
    });
    this.historyAccess.registerPermission('equipment.category', 'equipment.settings.manage');
    // Protocols and photos of inspections: like the inspection itself.
    const inspection = (id: string) => this.em.fork().findOne(InspectionEntity, id, { populate: ['item'] });
    const breathing = async (categoryKey: string) => (await this.items.breathingCategories()).has(categoryKey);
    this.attachments.register('equipment.inspection', {
      read: async (user, id) => {
        const i = await inspection(id);
        return Boolean(i) && user.can(READ, i!.item.departmentId);
      },
      write: async (user, id) => {
        const i = await inspection(id);
        return Boolean(i) && this.items.may(user, 'inspect', i!.item, await breathing(i!.item.categoryKey));
      },
    });
    // Photos of defects: the reporter adds them while the defect is open, the equipment officer always.
    const defect = (id: string) => this.em.fork().findOne(DefectEntity, id, { populate: ['item'] });
    this.attachments.register('equipment.defect', {
      read: async (user, id) => {
        const d = await defect(id);
        return Boolean(d) && (user.can(READ, d!.item.departmentId) || d!.reportedByUserId === user.id);
      },
      write: async (user, id) => {
        const d = await defect(id);
        return Boolean(d) && (this.items.may(user, 'write', d!.item, await breathing(d!.item.categoryKey)) || (d!.reportedByUserId === user.id && d!.status === 'reported'));
      },
    });
    // Photo and documents belong to the kind of device (category, type, name), not to one inventory number.
    const itemOf = (id: string) => /^[0-9a-f-]{36}$/i.test(id) ? this.em.fork().findOne(EquipmentItemEntity, id) : Promise.resolve(null);
    const inGroup = async (id: string) => {
      if (!id.startsWith('group:')) return [];
      const items = await this.em.fork().find(EquipmentItemEntity, {}, { fields: ['categoryKey', 'typeKey', 'name', 'departmentId'] });
      return items.filter((item) => equipmentGroupKey(item) === id);
    };
    const shared = {
      read: async (user: AuthenticatedUser, id: string) => {
        const item = await itemOf(id);
        const candidates = item ? [item] : await inGroup(id);
        return candidates.some((candidate) => user.can(READ, candidate.departmentId));
      },
      write: async (user: AuthenticatedUser, id: string) => {
        const item = await itemOf(id);
        const candidates = item ? [item] : await inGroup(id);
        for (const candidate of candidates) {
          if (this.items.may(user, 'write', candidate, await breathing(candidate.categoryKey))) return true;
        }
        return false;
      },
      locate: async (id: string) => {
        const item = await itemOf(id);
        return item ? equipmentGroupKey(item) : id;
      },
    };
    this.attachments.register('equipment.item', { ...shared, max: 1, imagesOnly: true });
    this.attachments.register('equipment.item-document', shared);
    // Documents of a vehicle (registration papers, HU reports, insurance) belong to the one item of the vehicle: no
    // `locate`, so vehicles with the same designation ("Anhänger") never share files.
    const ownItem = {
      read: async (user: AuthenticatedUser, id: string) => {
        const item = await itemOf(id);
        return Boolean(item) && user.can(READ, item!.departmentId);
      },
      write: async (user: AuthenticatedUser, id: string) => {
        const item = await itemOf(id);
        return Boolean(item) && this.items.may(user, 'write', item!, await breathing(item!.categoryKey));
      },
    };
    this.attachments.register(VEHICLE_DOCUMENTS, ownItem);
    this.historyAccess.registerPermission('equipment.equipment_type', 'equipment.settings.manage');
    this.historyAccess.registerPermission('equipment.inspection_type', 'equipment.settings.manage');
    // Document of an inspection type of the catalog (test routine, PDF): read like the inspections, written in the settings.
    this.attachments.register(INSPECTION_TYPE_ATTACHMENTS, {
      read: async (user) => Boolean(user.grant(READ)),
      write: async (user) => user.can('equipment.settings.manage'),
      max: 1,
    });
    // Departments, stations and vehicles with equipment cannot be deleted. A vehicle is blocked by equipment loaded on it
    // and by its own item once the item has inspections, defects, usages or documents; an empty item does not block, the
    // mirror removes it after the deletion.
    this.references.register('equipment', async (kind, id) => {
      if (kind === 'vehicle') {
        return (await this.em.fork().count(EquipmentItemEntity, { vehicleId: id, status: { $ne: 'retired' } })) + (await this.vehicleMirror.blockingReferences(id));
      }
      return this.em.fork().count(EquipmentItemEntity, { ...(kind === 'department' ? { departmentId: id } : { stationId: id }), status: { $ne: 'retired' } });
    });
  }
}

export const equipmentModule = defineModule({
  manifest: EQUIPMENT_MANIFEST,
  nestModule: EquipmentModule,
  entities: [CategoryEntity, InspectionTypeEntity, EquipmentTypeEntity, EquipmentItemEntity, InspectionEntity, DefectEntity, UsageEntity, RecentBulkCategoryEntity],
  historized: [CategoryEntity, InspectionTypeEntity, EquipmentTypeEntity, EquipmentItemEntity, { entity: InspectionEntity, parent: 'item' }, { entity: DefectEntity, parent: 'item' }],
  migrations: EQUIPMENT_MIGRATIONS,
  settings: EQUIPMENT_SETTINGS,
});
