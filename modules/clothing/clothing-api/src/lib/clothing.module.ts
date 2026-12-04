import { Global, Inject, Module, type OnModuleInit } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { Attachments, CodeRegistry, DeadlineRegistry, defineModule, ExportRegistry, HistoryAccessRegistry, ImportRegistry, ListRegistry, PersonDataRegistry, SearchRegistry } from '@forga/core-api';
import { CLOTHING_HELD, CLOTHING_MANIFEST, CLOTHING_SETTINGS } from '@forga/clothing-contracts';
import { ORGANIZATION_REFERENCES, type OrganizationReferences, PERSON_HOLDINGS, type PersonHoldings } from '@forga/masterdata-contracts';
import { CLOTHING_MIGRATIONS } from '../migrations/index.js';
import { ClothingController } from './clothing.controller.js';
import { ClothingData } from './clothing.data.js';
import { ArticleEntity, CareEntity, ClothingInspectionEntity, ClothingItemEntity, ConsumableReceiptEntity, IssueEntity, SizeProfileEntity } from './clothing.entities.js';
import { ClothingService, ISSUE, MANAGE, READ, SELF, SETTINGS } from './clothing.service.js';
import { ClothingInventoryImport } from './imports/inventory.import.js';

/** Global, so other modules can inject `CLOTHING_HELD`. */
@Global()
@Module({
  controllers: [ClothingController],
  providers: [ClothingService, ClothingData, ClothingInventoryImport, { provide: CLOTHING_HELD, useExisting: ClothingService }],
  exports: [CLOTHING_HELD],
})
export class ClothingModule implements OnModuleInit {
  constructor(
    private readonly em: EntityManager,
    private readonly service: ClothingService,
    private readonly data: ClothingData,
    private readonly lists: ListRegistry,
    private readonly deadlines: DeadlineRegistry,
    private readonly search: SearchRegistry,
    private readonly codes: CodeRegistry,
    private readonly exports: ExportRegistry,
    private readonly historyAccess: HistoryAccessRegistry,
    @Inject(ORGANIZATION_REFERENCES) private readonly references: OrganizationReferences,
    @Inject(PERSON_HOLDINGS) private readonly holdings: PersonHoldings,
    private readonly personData: PersonDataRegistry,
    private readonly imports: ImportRegistry,
    private readonly clothingImport: ClothingInventoryImport,
    private readonly attachments: Attachments,
  ) {}

  onModuleInit(): void {
    // One photo per article: everyone who works with the clothing store sees it, the settings manager changes it.
    const article = async (id: string) => /^[0-9a-f-]{36}$/i.test(id) && (await this.em.fork().count(ArticleEntity, { id })) > 0;
    this.attachments.register('clothing.article', {
      read: async (user, id) => (user.can(READ) || user.can(ISSUE) || user.can(SELF)) && (await article(id)),
      write: async (user, id) => user.grant(SETTINGS) === 'brigade' && (await article(id)),
      max: 1,
      imagesOnly: true,
    });
    // A piece may carry its own photo (another model of the same article); without one the page shows the article photo.
    const piece = async (id: string) => (/^[0-9a-f-]{36}$/i.test(id) ? this.em.fork().findOne(ClothingItemEntity, { id }) : null);
    this.attachments.register('clothing.item', {
      read: async (user, id) => {
        const item = await piece(id);
        return Boolean(item) && (user.can(READ, item!.departmentId) || user.can(ISSUE, item!.departmentId) || user.can(SELF));
      },
      write: async (user, id) => {
        const item = await piece(id);
        return Boolean(item) && user.can(MANAGE, item!.departmentId);
      },
      max: 1,
      imagesOnly: true,
    });
    for (const definition of this.data.lists()) this.lists.register('clothing', definition);
    this.deadlines.register(this.data);
    this.search.register('clothing', (user, query) => this.data.search(user, query));
    this.codes.register('clothing', (user, code) => this.data.code(user, code));
    this.exports.register('clothing', {
      all: () => this.data.exportAll(),
      person: (id) => this.data.exportPerson(id),
      describePerson: (id, ctx) => this.data.describePerson(id, ctx),
    });
    this.personData.register('clothing', { anonymize: (ids) => this.data.anonymize(ids), erasure: (id) => this.data.erasure(id), erase: (id, areas) => this.data.erase(id, areas) });
    this.imports.register('clothing', this.clothingImport.profile());
    for (const lookup of this.clothingImport.lookups()) this.imports.registerLookup('clothing', lookup);
    this.historyAccess.register('clothing.item', async (user, id) => {
      const item = await this.em.fork().findOne(ClothingItemEntity, id);
      return { allowed: Boolean(item) && user.can(READ, item!.departmentId) };
    });
    this.historyAccess.registerPermission('clothing.article', MANAGE);
    this.historyAccess.registerPermission('clothing.size_profile', ISSUE);
    this.historyAccess.registerPermission('clothing.consumable_receipt', READ);
    // Leaving the brigade or moving to the veterans: no protective equipment may still be assigned.
    this.holdings.register('clothing', (personId) => this.service.held(personId));
    this.references.register('clothing', (kind, id) => (kind === 'department' ? this.data.countDepartment(id) : Promise.resolve(0)));
  }
}

export const clothingModule = defineModule({
  manifest: CLOTHING_MANIFEST,
  nestModule: ClothingModule,
  entities: [ArticleEntity, ClothingItemEntity, IssueEntity, CareEntity, ClothingInspectionEntity, SizeProfileEntity, ConsumableReceiptEntity],
  historized: [ArticleEntity, ClothingItemEntity, { entity: CareEntity, parent: 'item' }, { entity: ClothingInspectionEntity, parent: 'item' }, SizeProfileEntity, ConsumableReceiptEntity],
  migrations: CLOTHING_MIGRATIONS,
  settings: CLOTHING_SETTINGS,
});
