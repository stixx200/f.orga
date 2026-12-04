import { Inject, Injectable } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { z } from 'zod';
import type { ListColumn } from '@forga/core-contracts';
import { type AuthenticatedUser, berlinDate, type ListDefinition, SettingsService, wordsWhere } from '@forga/core-api';
import { EquipmentSettings, type Item, type RecordedForm } from '@forga/equipment-contracts';
import { ORGANIZATION, type Organization, PERSON_DIRECTORY, type PersonDirectory } from '@forga/masterdata-contracts';
import { CategoryEntity, EquipmentItemEntity, EquipmentTypeEntity, InspectionEntity } from '../equipment.entities.js';
import { defectText, ItemsService, READ, WRITE, RESULT_NAMES as RESULT } from '../items/items.service.js';

const col = (key: string, de: string, en: string, width?: number, align?: ListColumn['align']): ListColumn => ({ key, label: { de, en }, ...(width ? { width } : {}), ...(align ? { align } : {}) });
const department = { key: 'departmentId', label: { de: 'Abteilung', en: 'Department' }, type: 'department' as const };

/** Recorded form of an inspection as text: "Field: value unit; …", or the approval with the approving person and day. */
function formText(form: RecordedForm | null, language: 'de' | 'en'): string {
  if (!form) return '';
  if (form.kind === 'approval') {
    return language === 'de' ? `Bestätigt von ${form.approvedBy} am ${form.approvedAt.slice(0, 10)}` : `Approved by ${form.approvedBy} on ${form.approvedAt.slice(0, 10)}`;
  }
  return form.fields
    .map((field) => {
      const label = field.label[language] || field.label.de;
      if (field.type === 'checkbox') return `${label}: ${field.value ? (language === 'de' ? 'ja' : 'yes') : language === 'de' ? 'nein' : 'no'}`;
      if (field.value === null || field.value === '') return `${label}: –`;
      return `${label}: ${field.value}${field.unit ? ` ${field.unit}` : ''}`;
    })
    .join('; ');
}
const Filter = z.object({ departmentId: z.uuid().optional(), categoryKey: z.string().optional(), until: z.iso.date().optional(), from: z.iso.date().optional(), to: z.iso.date().optional(), vehicleId: z.uuid().optional() });
type Filter = z.infer<typeof Filter>;
const SORTS = ['number', 'name', 'type', 'department', 'location', 'vehicle'] as const;
/** Parameters of the inventory list and the count; `checklist` adds the empty columns to tick off and note deviations. */
const InventoryParams = Filter.extend({ typeKey: z.string().optional(), stationId: z.uuid().optional(), sort: z.enum(SORTS).optional(), checklist: z.enum(['yes']).optional() });
type InventoryParams = z.infer<typeof InventoryParams>;
const SORT_LABELS: Record<(typeof SORTS)[number], { de: string; en: string }> = {
  number: { de: 'Inventarnummer', en: 'Inventory number' },
  name: { de: 'Bezeichnung', en: 'Name' },
  type: { de: 'Gerätetyp', en: 'Equipment type' },
  department: { de: 'Abteilung', en: 'Department' },
  location: { de: 'Standort', en: 'Location' },
  vehicle: { de: 'Fahrzeug', en: 'Vehicle' },
};
/** Whether a choice label contains the typed text (no text: everything). */
const matches = (label: string, query: string): boolean => !query.trim() || label.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase());
/** Municipal asset number: a property "Anlagennummer" (or "Asset number") of the equipment type, when it has one. */
const assetNumber = (i: Pick<Item, 'properties'>): string => Object.entries(i.properties).find(([name]) => /^(anlagennummer|asset number)$/i.test(name.trim()))?.[1] ?? '';
const STATUS = { ready: { de: 'einsatzbereit', en: 'ready' }, 'in-inspection': { de: 'in Prüfung', en: 'in inspection' }, defective: { de: 'defekt', en: 'defective' }, 'in-repair': { de: 'in Reparatur', en: 'in repair' }, retired: { de: 'ausgesondert', en: 'retired' } } as const;
const SheetParams = z.object({ itemId: z.uuid(), inspectionKey: z.string().min(1) });
const ReportParams = z.object({ inspectionId: z.uuid().optional(), date: z.iso.date().optional(), departmentId: z.uuid().optional() });
const BLOCKED = { de: 'gesperrt (Prüfung überfällig)', en: 'blocked (inspection overdue)' } as const;

/** List templates of the equipment module. */
@Injectable()
export class EquipmentLists {
  constructor(
    private readonly em: EntityManager,
    private readonly items: ItemsService,
    private readonly settings: SettingsService,
    @Inject(ORGANIZATION) private readonly organization: Organization,
    @Inject(PERSON_DIRECTORY) private readonly directory: PersonDirectory,
  ) {}

  definitions(): ListDefinition<never>[] {
    return [this.due(), this.inventory(), this.counts(), this.loading(), this.history(), this.report(), this.sheet(), this.defects(), this.retired(), this.stock()] as ListDefinition<never>[];
  }

  private async places(): Promise<(i: Item) => string> {
    const vehicles = new Map((await this.organization.vehicles({ includeRetired: true })).map((v) => [v.id, v.radioCallSign || v.designation]));
    const stations = new Map((await this.organization.stations()).map((s) => [s.id, s.name]));
    return (i) => {
      const assigned = i.vehicleId ? `${vehicles.get(i.vehicleId) ?? ''}${i.loadingPlace ? ` · ${i.loadingPlace}` : ''}` : i.stationId ? (stations.get(i.stationId) ?? '') : i.loadingPlace;
      return [i.location, assigned].filter(Boolean).join(' · ');
    };
  }

  private async categoryNames(language: 'de' | 'en'): Promise<Map<string, string>> {
    return new Map((await this.em.fork().find(CategoryEntity, {})).map((c) => [c.key, c.name[language]]));
  }

  private due(): ListDefinition<Filter> {
    return {
      id: 'equipment.due',
      name: { de: 'Fällige Prüfungen', en: 'Inspections due' },
      permission: WRITE,
      parameters: [{ key: 'until', label: { de: 'Fällig bis', en: 'Due until' }, type: 'date' }, department],
      schema: Filter,
      orientation: 'landscape',
      signatureColumn: true,
      columns: [col('due', 'Fällig', 'Due'), col('inspection', 'Prüfung', 'Inspection', 2), col('number', 'Inventar-Nr.', 'Inventory no.'), col('name', 'Gerät', 'Item', 2), col('place', 'Standort', 'Location', 1.5), col('last', 'Zuletzt', 'Last')],
      rows: async (user, params, language) => {
        const { dueSoonDays } = EquipmentSettings.parse((await this.settings.get('equipment.settings')) ?? {});
        const until = params.until ?? berlinDate(new Date(Date.now() + dueSoonDays * 86_400_000));
        const place = await this.places();
        const items = await this.items.list(user, { departmentId: params.departmentId });
        return {
          subtitle: `≤ ${until}`,
          rows: items
            .flatMap((i) => i.dues.filter((d) => d.dueOn && d.dueOn <= until).map((d) => ({ due: d.dueOn, inspection: d.name[language], number: i.inventoryNumber, name: i.name, place: place(i), last: d.lastDate })))
            .toSorted((a, b) => String(a.due).localeCompare(String(b.due))),
        };
      },
    };
  }

  /** Choices for the filters of the inventory: what the visible items actually have, filtered by the typed text. */
  private parameters(): ListDefinition<InventoryParams>['parameters'] {
    return [
      department,
      {
        key: 'categoryKey',
        label: { de: 'Kategorie', en: 'Category' },
        type: 'choice',
        choices: async (user, query, language) => {
          const present = new Set((await this.items.list(user, {})).map((i) => i.categoryKey));
          const names = await this.categoryNames(language);
          return [...present].map((key) => ({ value: key, label: names.get(key) ?? key })).filter((o) => matches(o.label, query)).toSorted((a, b) => a.label.localeCompare(b.label, language));
        },
      },
      {
        key: 'typeKey',
        label: { de: 'Gerätetyp', en: 'Equipment type' },
        type: 'choice',
        choices: async (user, query, language) => {
          const present = new Set((await this.items.list(user, {})).map((i) => i.typeKey).filter(Boolean));
          const types = await this.em.fork().find(EquipmentTypeEntity, {});
          return types.filter((t) => present.has(t.key)).map((t) => ({ value: t.key, label: t.name[language] || t.name.de })).filter((o) => matches(o.label, query)).toSorted((a, b) => a.label.localeCompare(b.label, language));
        },
      },
      {
        key: 'stationId',
        label: { de: 'Wache', en: 'Station' },
        type: 'choice',
        choices: async (user, query, language) => {
          const present = new Set((await this.items.list(user, {})).map((i) => i.stationId).filter(Boolean));
          return (await this.organization.stations()).filter((s) => present.has(s.id)).map((s) => ({ value: s.id, label: s.name })).filter((o) => matches(o.label, query)).toSorted((a, b) => a.label.localeCompare(b.label, language));
        },
      },
      {
        key: 'vehicleId',
        label: { de: 'Fahrzeug', en: 'Vehicle' },
        type: 'choice',
        choices: async (user, query, language) => {
          const present = new Set((await this.items.list(user, {})).map((i) => i.vehicleId).filter(Boolean));
          return (await this.organization.vehicles()).filter((v) => present.has(v.id)).map((v) => ({ value: v.id, label: v.radioCallSign || v.designation })).filter((o) => matches(o.label, query)).toSorted((a, b) => a.label.localeCompare(b.label, language));
        },
      },
      { key: 'sort', label: { de: 'Sortierung', en: 'Sort by' }, type: 'select', options: SORTS.map((value) => ({ value, label: SORT_LABELS[value] })) },
      { key: 'checklist', label: { de: 'Mit Spalten zum Abhaken', en: 'With columns to tick off' }, type: 'select', options: [{ value: 'yes', label: { de: 'Ja (Geprüft, Bemerkung)', en: 'Yes (checked, remark)' } }] },
    ];
  }

  /** The items of the filters, with the names the sort and the columns need. */
  private async inventoryItems(user: AuthenticatedUser, params: InventoryParams, language: 'de' | 'en') {
    const { categoryKey, typeKey, departmentId, vehicleId } = params;
    const [items, place, categories, types, departments, vehicles] = await Promise.all([
      this.items.list(user, { departmentId, categoryKey, typeKey, vehicleId }),
      this.places(),
      this.categoryNames(language),
      this.em.fork().find(EquipmentTypeEntity, {}),
      this.organization.departments(),
      this.organization.vehicles({ includeRetired: true }),
    ]);
    const typeNames = new Map(types.map((t) => [t.key, t.name[language] || t.name.de]));
    const departmentNames = new Map(departments.map((d) => [d.id, d.shortName || d.name]));
    const vehicleNames = new Map(vehicles.map((v) => [v.id, v.radioCallSign || v.designation]));
    return items
      .filter((i) => !params.stationId || i.stationId === params.stationId)
      .map((item) => ({
        item,
        place: place(item),
        category: categories.get(item.categoryKey) ?? item.categoryKey,
        type: (item.typeKey && typeNames.get(item.typeKey)) || '',
        department: departmentNames.get(item.departmentId) ?? '',
        vehicle: item.vehicleId ? (vehicleNames.get(item.vehicleId) ?? '') : '',
      }));
  }

  private inventory(): ListDefinition<InventoryParams> {
    const base = [
      col('number', 'Inventar-Nr.', 'Inventory no.'),
      col('asset', 'Anlagen-Nr.', 'Asset no.'),
      col('name', 'Gerät', 'Item', 2),
      col('type', 'Gerätetyp', 'Equipment type', 1.5),
      col('category', 'Kategorie', 'Category'),
      col('department', 'Abteilung', 'Department'),
      col('serial', 'Seriennr.', 'Serial no.'),
      col('place', 'Standort', 'Location', 1.5),
      col('quantity', 'Menge', 'Qty', 0.6, 'right'),
      col('purchasedOn', 'Angeschafft', 'Purchased'),
      col('price', 'Preis', 'Price', 0.8, 'right'),
      col('status', 'Status', 'Status'),
      col('next', 'Nächste Prüfung', 'Next inspection'),
    ];
    const tick = [col('checked', 'Geprüft', 'Checked', 0.7, 'center'), col('remark', 'Bemerkung', 'Remark', 2)];
    return {
      id: 'equipment.inventory',
      name: { de: 'Inventarliste', en: 'Inventory' },
      description: { de: 'Bestandsliste für die Inventur, filterbar und sortierbar, auf Wunsch mit Spalten zum Abhaken', en: 'Stock list for the stocktaking, filterable and sortable, with columns to tick off on request' },
      permission: WRITE,
      parameters: this.parameters(),
      schema: InventoryParams,
      orientation: 'landscape',
      columns: [...base, ...tick],
      rows: async (user, params, language) => {
        const rows = await this.inventoryItems(user, params, language);
        const sort = params.sort ?? 'number';
        const key = (r: (typeof rows)[number]): string => (sort === 'number' ? r.item.inventoryNumber : sort === 'name' ? r.item.name : sort === 'type' ? r.type : sort === 'department' ? r.department : sort === 'location' ? r.place : r.vehicle);
        const sorted = rows.toSorted((a, b) => key(a).localeCompare(key(b), language, { numeric: true }) || a.item.inventoryNumber.localeCompare(b.item.inventoryNumber, language, { numeric: true }));
        return {
          columns: params.checklist ? [...base, ...tick] : base,
          subtitle: `${SORT_LABELS[sort][language]} · ${sorted.length}`,
          rows: sorted.map(({ item: i, place, category, type, department: departmentName }) => ({
            number: i.inventoryNumber,
            asset: assetNumber(i),
            name: i.name,
            type,
            category,
            department: departmentName,
            serial: i.serialNumber,
            place,
            quantity: i.quantity,
            purchasedOn: i.purchasedOn,
            price: i.price,
            status: (i.blocked ? BLOCKED : STATUS[i.status])[language],
            next: i.nextDue,
            checked: '',
            remark: '',
          })),
        };
      },
    };
  }

  /** How many items of which type are where (sum of the quantities), with the totals per type and overall. */
  private counts(): ListDefinition<InventoryParams> {
    return {
      id: 'equipment.counts',
      name: { de: 'Bestandszählung', en: 'Stock count' },
      description: { de: 'Anzahl je Gerätetyp und Standort mit Summen, zum Vergleich bei der Inventur', en: 'Count per equipment type and location with totals, for comparison at the stocktaking' },
      permission: WRITE,
      parameters: this.parameters()!.filter((p) => p.key !== 'sort' && p.key !== 'checklist'),
      schema: InventoryParams,
      orientation: 'portrait',
      columns: [col('type', 'Gerätetyp', 'Equipment type', 2), col('category', 'Kategorie', 'Category'), col('place', 'Standort', 'Location', 2), col('count', 'Anzahl', 'Count', 0.7, 'right')],
      rows: async (user, params, language) => {
        const items = await this.inventoryItems(user, params, language);
        const none = language === 'de' ? '(ohne Typ)' : '(no type)';
        const nowhere = language === 'de' ? '(ohne Standort)' : '(no location)';
        const groups = new Map<string, { type: string; category: string; place: string; count: number }>();
        for (const { item, place, category, type } of items) {
          const name = type || item.name || none;
          const key = `${item.categoryKey}\u0000${name}\u0000${place}`;
          const group = groups.get(key) ?? { type: type || none, category, place: place || nowhere, count: 0 };
          group.count += item.quantity;
          groups.set(key, group);
        }
        const sorted = [...groups.values()].toSorted((a, b) => a.category.localeCompare(b.category, language) || a.type.localeCompare(b.type, language) || a.place.localeCompare(b.place, language));
        const rows: Record<string, string | number>[] = [];
        const total = language === 'de' ? 'Summe' : 'Total';
        for (let i = 0; i < sorted.length; i++) {
          const group = sorted[i]!;
          rows.push({ type: group.type, category: group.category, place: group.place, count: group.count });
          const next = sorted[i + 1];
          if (!next || next.type !== group.type || next.category !== group.category) {
            const sum = sorted.filter((g) => g.type === group.type && g.category === group.category).reduce((n, g) => n + g.count, 0);
            if (sorted.filter((g) => g.type === group.type && g.category === group.category).length > 1) rows.push({ type: `${total} ${group.type}`, category: '', place: '', count: sum });
          }
        }
        rows.push({ type: total, category: '', place: '', count: sorted.reduce((n, g) => n + g.count, 0) });
        return { subtitle: `${items.length}`, rows };
      },
    };
  }

  private loading(): ListDefinition<Filter> {
    return {
      id: 'equipment.loading',
      name: { de: 'Beladeliste', en: 'Loading list' },
      description: { de: 'Beladung je Fahrzeug nach Beladeplatz', en: 'Equipment per vehicle by loading place' },
      permission: WRITE,
      parameters: [department],
      schema: Filter,
      signatureColumn: true,
      columns: [col('vehicle', 'Fahrzeug', 'Vehicle'), col('place', 'Beladeplatz', 'Loading place'), col('name', 'Gerät', 'Item', 2), col('number', 'Inventar-Nr.', 'Inventory no.'), col('quantity', 'Menge', 'Qty', 0.6, 'right')],
      rows: async (user, params) => {
        const vehicles = new Map((await this.organization.vehicles()).map((v) => [v.id, v.radioCallSign || v.designation]));
        const items = (await this.items.list(user, { departmentId: params.departmentId })).filter((i) => i.vehicleId);
        return {
          rows: items
            .map((i) => ({ vehicle: vehicles.get(i.vehicleId!) ?? '', place: i.loadingPlace, name: i.name, number: i.inventoryNumber, quantity: i.quantity }))
            .toSorted((a, b) => a.vehicle.localeCompare(b.vehicle) || a.place.localeCompare(b.place) || a.name.localeCompare(b.name)),
        };
      },
    };
  }

  private history(): ListDefinition<Filter> {
    return {
      id: 'equipment.inspections',
      name: { de: 'Prüfhistorie', en: 'Inspection history' },
      permission: WRITE,
      personalData: 'names',
      parameters: [{ key: 'from', label: { de: 'Von', en: 'From' }, type: 'date' }, { key: 'to', label: { de: 'Bis', en: 'To' }, type: 'date' }, department],
      schema: Filter,
      orientation: 'landscape',
      columns: [col('date', 'Datum', 'Date'), col('number', 'Inventar-Nr.', 'Inventory no.'), col('name', 'Gerät', 'Item', 2), col('inspection', 'Prüfung', 'Inspection', 1.5), col('result', 'Ergebnis', 'Result'), col('by', 'Prüfer', 'Inspector', 1.2), col('next', 'Nächste', 'Next')],
      rows: async (user: AuthenticatedUser, params, language) => {
        const visible = this.items.visible(user);
        if (!visible) return { rows: [] };
        const year = berlinDate().slice(0, 4);
        const from = params.from ?? `${year}-01-01`;
        const to = params.to ?? `${year}-12-31`;
        const rows = await this.em.fork().find(
          InspectionEntity,
          { date: { $gte: from, $lte: to }, cancelled: false, item: { ...(visible as object), ...(params.departmentId ? { departmentId: params.departmentId } : {}) } },
          { populate: ['item'], orderBy: { date: 'asc' } },
        );
        const items = await this.items.toDtos([...new Map(rows.map((r) => [r.item.id, r.item])).values()]);
        const name = (itemId: string, key: string) => items.find((i) => i.id === itemId)?.inspections.find((t) => t.key === key)?.name[language] ?? key;
        return {
          subtitle: `${from} – ${to}`,
          // Inspectors who are members (others are named by company or user name only).
          personIds: rows.flatMap((r) => (r.inspectorPersonId ? [r.inspectorPersonId] : [])),
          rows: rows.map((r) => ({ date: r.date, number: r.item.inventoryNumber, name: r.item.name, inspection: name(r.item.id, r.inspectionKey), result: RESULT[r.result][language], by: r.inspectorCompany || r.recordedBy, next: r.nextDueOn ?? null })),
        };
      },
    };
  }

  /** Inspection report (Prüfprotokoll) of one inspection or of all inspections of a day, with checklist, measurements and signature. */
  private report(): ListDefinition<z.infer<typeof ReportParams>> {
    return {
      id: 'equipment.inspection-report',
      name: { de: 'Prüfprotokoll', en: 'Inspection report' },
      description: { de: 'Eine Prüfung oder alle Prüfungen eines Tages mit Checkliste, Messwerten und Unterschrift', en: 'One inspection or all inspections of a day with checklist, measurements and signature' },
      permission: WRITE,
      personalData: 'names',
      parameters: [{ key: 'date', label: { de: 'Tag', en: 'Day' }, type: 'date' }, department, {
          key: 'inspectionId',
          label: { de: 'Einzelne Prüfung', en: 'Single inspection' },
          type: 'choice',
          // The latest inspections of the visible items, found by inventory number or name.
          choices: async (user, query) => {
            const visible = this.items.visible(user);
            if (!visible) return [];
            const words = wordsWhere(query, ['inventoryNumber', 'name']);
            const found = await this.em.fork().find(
              InspectionEntity,
              { $and: [{ cancelled: false }, { item: { $and: [visible, ...(words ? [words] : [])] } as object }] },
              { populate: ['item'], orderBy: { date: 'desc' }, limit: 50 },
            );
            return found.map((i) => ({ value: i.id, label: `${i.item.inventoryNumber} ${i.item.name}`, description: `${i.date} · ${i.inspectionKey}` }));
          },
        },
      ],
      schema: ReportParams,
      orientation: 'landscape',
      signatureColumn: true,
      columns: [
        col('item', 'Gerät', 'Item', 2),
        col('inspection', 'Prüfung', 'Inspection', 1.3),
        col('result', 'Ergebnis', 'Result'),
        col('checklist', 'Checkliste', 'Checklist', 3),
        col('form', 'Formular / Bestätigung', 'Form / approval', 2),
        col('measurements', 'Messwerte / Bemerkung', 'Measurements / notes', 2),
        col('by', 'Prüfer', 'Inspector', 1.3),
        col('next', 'Nächste', 'Next'),
      ],
      rows: async (user: AuthenticatedUser, params, language) => {
        const visible = this.items.visible(user);
        if (!visible) return { rows: [] };
        const date = params.date ?? berlinDate();
        const where = params.inspectionId ? { id: params.inspectionId } : { date, cancelled: false, ...(params.departmentId ? { item: { departmentId: params.departmentId } } : {}) };
        const rows = await this.em.fork().find(InspectionEntity, { $and: [where, { item: visible as object }] }, { populate: ['item'], orderBy: { date: 'asc', item: { inventoryNumber: 'asc' } } });
        const items = await this.items.toDtos([...new Map(rows.map((r) => [r.item.id, r.item])).values()]);
        const name = (itemId: string, key: string) => items.find((i) => i.id === itemId)?.inspections.find((t) => t.key === key)?.name[language] ?? key;
        const inspectors = new Map((await this.directory.summaries(rows.flatMap((r) => (r.inspectorPersonId ? [r.inspectorPersonId] : [])))).map((p) => [p.id, `${p.lastName}, ${p.firstName}`]));
        const ok = language === 'de' ? 'i. O.' : 'OK';
        const notOk = language === 'de' ? 'n. i. O.' : 'not OK';
        const point = (c: { point: string; state: string; value: string }) => `${c.point}: ${c.state === 'ok' ? ok : c.state === 'not-ok' ? notOk : c.value}`;
        return {
          subtitle: params.inspectionId ? (rows[0]?.date ?? '') : date,
          personIds: [...inspectors.keys()],
          rows: rows.map((r) => ({
            item: `${r.item.inventoryNumber} ${r.item.name}`,
            inspection: name(r.item.id, r.inspectionKey),
            result: RESULT[r.result][language],
            checklist: r.checklist.map(point).join('; '),
            form: formText(r.form ?? null, language),
            measurements: [r.measurements, r.notes].filter(Boolean).join(' · '),
            by: r.inspectorCompany || (r.inspectorPersonId ? (inspectors.get(r.inspectorPersonId) ?? '') : '') || r.recordedBy,
            next: r.nextDueOn ?? null,
          })),
        };
      },
    };
  }

  /**
   * The procedure of one inspection of one item as a printable sheet to take along and fill in by hand: the check
   * points of the inspection type with boxes for "OK" / "not OK", lines for measurements, the result and the next due
   * date, and the signature. Recording the inspection in f.orga stays the same step afterwards.
   */
  private sheet(): ListDefinition<z.infer<typeof SheetParams>> {
    return {
      id: 'equipment.inspection-sheet',
      name: { de: 'Prüfablauf zum Ausfüllen', en: 'Inspection procedure to fill in' },
      description: { de: 'Leerer Prüfablauf mit den Prüfpunkten einer Prüfart für ein Gerät, zum Ausdrucken und Ausfüllen', en: 'Blank procedure with the check points of an inspection type for one item, to print and fill in' },
      permission: READ,
      parameters: [
        {
          key: 'itemId',
          label: { de: 'Gerät', en: 'Item' },
          type: 'choice',
          choices: async (user, query) => {
            const visible = this.items.visible(user);
            if (!visible) return [];
            const words = wordsWhere(query, ['inventoryNumber', 'name']);
            const found = await this.em.fork().find(EquipmentItemEntity, { $and: [visible, ...(words ? [words] : [])] }, { orderBy: { inventoryNumber: 'asc' }, limit: 50 });
            return found.map((i) => ({ value: i.id, label: `${i.inventoryNumber} ${i.name}` }));
          },
        },
        { key: 'inspectionKey', label: { de: 'Prüfart (Schlüssel)', en: 'Inspection type (key)' }, type: 'text' },
      ],
      schema: SheetParams,
      orientation: 'portrait',
      signatureColumn: true,
      columns: [col('point', 'Prüfpunkt', 'Check point', 4), col('ok', 'i. O.', 'OK', 0.7, 'center'), col('notOk', 'n. i. O.', 'not OK', 0.7, 'center'), col('note', 'Bemerkung', 'Remark', 3)],
      rows: async (user: AuthenticatedUser, params, language) => {
        const visible = this.items.visible(user);
        if (!visible) return { rows: [] };
        const entity = await this.em.fork().findOne(EquipmentItemEntity, { $and: [{ id: params.itemId }, visible] });
        if (!entity) return { rows: [] };
        const [item] = await this.items.toDtos([entity]);
        const type = item.inspections.find((t) => t.key === params.inspectionKey);
        if (!type) return { rows: [] };
        const de = language === 'de';
        const box = '[   ]';
        const due = item.dues.find((d) => d.key === type.key);
        const subtitle = [`${item.inventoryNumber} ${item.name}`, type.name[language] || type.name.de, due?.dueOn ? `${de ? 'fällig' : 'due'} ${due.dueOn}` : ''].filter(Boolean).join(' · ');
        const points = type.checklist.map((point) => ({ point, ok: box, notOk: box, note: '' }));
        const extra = [
          { point: de ? 'Messwerte' : 'Measurements', ok: '', notOk: '', note: '' },
          { point: de ? 'Gesamtergebnis: bestanden / mit Mängeln / nicht bestanden' : 'Overall result: passed / with defects / failed', ok: '', notOk: '', note: '' },
          { point: de ? 'Datum der Prüfung / nächste Prüfung fällig am' : 'Date of inspection / next inspection due', ok: '', notOk: '', note: '' },
        ];
        return { subtitle, rows: [...points, ...extra] };
      },
    };
  }

  private defects(): ListDefinition<Filter> {
    return {
      id: 'equipment.defects',
      name: { de: 'Offene Mängel', en: 'Open defects' },
      permission: WRITE,
      personalData: 'names',
      parameters: [department],
      schema: Filter,
      columns: [col('date', 'Gemeldet', 'Reported'), col('number', 'Inventar-Nr.', 'Inventory no.'), col('name', 'Gerät', 'Item', 1.5), col('description', 'Mangel', 'Defect', 2.5), col('by', 'Von', 'By')],
      rows: async (user, params, language) => {
        const defects = (await this.items.defects(user, { open: true })).filter((d) => !params.departmentId || d.departmentId === params.departmentId);
        return { rows: defects.map((d) => ({ date: d.reportedAt.slice(0, 10), number: d.inventoryNumber, name: d.itemName, description: defectText(d, language), by: d.reportedBy })) };
      },
    };
  }

  private retired(): ListDefinition<Filter> {
    return {
      id: 'equipment.retired',
      name: { de: 'Ausgesonderte Geräte', en: 'Retired equipment' },
      permission: WRITE,
      parameters: [{ key: 'from', label: { de: 'Von', en: 'From' }, type: 'date' }, { key: 'to', label: { de: 'Bis', en: 'To' }, type: 'date' }, department],
      schema: Filter,
      columns: [col('date', 'Datum', 'Date'), col('number', 'Inventar-Nr.', 'Inventory no.'), col('name', 'Gerät', 'Item', 2), col('reason', 'Grund', 'Reason', 2), col('disposition', 'Verbleib', 'Disposition', 1.5)],
      rows: async (user, params) => {
        const from = params.from ?? '1900-01-01';
        const to = params.to ?? '2999-12-31';
        const items = (await this.items.list(user, { departmentId: params.departmentId, status: 'retired' })).filter((i) => i.retirement && i.retirement.date >= from && i.retirement.date <= to);
        return { rows: items.map((i) => ({ date: i.retirement!.date, number: i.inventoryNumber, name: i.name, reason: i.retirement!.reason, disposition: i.retirement!.disposition })) };
      },
    };
  }

  private stock(): ListDefinition<Filter> {
    return {
      id: 'equipment.stock',
      name: { de: 'Bestand (Schläuche, Verbrauchsmaterial)', en: 'Stock (hoses, consumables)' },
      permission: WRITE,
      parameters: [department],
      schema: Filter,
      columns: [col('category', 'Kategorie', 'Category'), col('name', 'Art', 'Kind', 2), col('place', 'Standort', 'Location', 1.5), col('quantity', 'Menge', 'Qty', 0.7, 'right')],
      rows: async (user, params, language) => {
        const stock = new Map((await this.em.fork().find(CategoryEntity, { tracking: 'stock' })).map((c) => [c.key, c.name[language]]));
        const place = await this.places();
        const items = (await this.items.list(user, { departmentId: params.departmentId })).filter((i) => stock.has(i.categoryKey));
        return { rows: items.map((i) => ({ category: stock.get(i.categoryKey) ?? '', name: i.name, place: place(i), quantity: i.quantity })).toSorted((a, b) => a.category.localeCompare(b.category) || a.name.localeCompare(b.name)) };
      },
    };
  }
}

