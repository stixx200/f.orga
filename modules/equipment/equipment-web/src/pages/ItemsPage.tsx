import { Button, Group, Select, Stack, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconScan, IconSearch } from '@tabler/icons-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import { Link, useNavigate } from 'react-router';
import type { Item } from '@forga/equipment-contracts';
import { can, useLocalized, useSession, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, PageHeader, PhotoThumb, SavedFilters, signalScan, StatusBadge, treeOptions, usePhotoIndex } from '@forga/web-ui';
import { BREATHING_WRITE, useCategories, useCategoryName, useDepartments, useDueSoon, useItemAccess, useItems, usePlace, usePlaceNames, useTypes, WRITE } from '../api';
import { placeKeys, stillOffered, withParents, withSubcategories } from '../facets';
import { DueDate, ItemStatusBadge } from '../parts';
import { InspectionDialog } from './InspectionDialog';
import { InspectionStart } from './InspectionStart';
import { ItemDialog } from './ItemDialog';
import { matchesCode, ScanDialog, scannedCode } from './ScanDialog';

/** The options sorted by label. */
const sortedByLabel = <T extends { label: string }>(list: T[], language: string): T[] => list.toSorted((a, b) => a.label.localeCompare(b.label, language));

/** Equipment with search and filters; next inspection with traffic light. */
export function ItemsPage() {
  const photos = usePhotoIndex('equipment.item', 'equipment/item-photos');
  const { t, i18n } = useTranslation('equipment');
  const navigate = useNavigate();
  const session = useSession().data;
  const localized = useLocalized();
  const category = useCategoryName();
  const place = usePlace();
  const placeNames = usePlaceNames();
  const { data: categories = [] } = useCategories();
  const { data: departments = [] } = useDepartments();
  const { data: types = [] } = useTypes();
  // The filters stay when the user opens an item and comes back.
  const [filters, setFilters, resetFilters, filtersChanged, applyFilters] = useStoredFilters('equipment.items', { q: '', categoryKey: null as string | null, typeKey: null as string | null, departmentId: null as string | null, status: null as string | null, due: null as string | null, location: null as string | null }, () => ({ departmentId: (v) => v === null || departments.length === 0 || departments.some((d) => d.id === v), status: (v) => v === null || ['ready', 'in-inspection', 'defective', 'in-repair', 'retired'].includes(v), due: (v) => v === null || v === 'overdue' || v === 'soon', location: (v) => v === null || /^[lsv]:./.test(v), categoryKey: (v) => v === null || categories.length === 0 || categories.some((c) => c.key === v), typeKey: (v) => v === null || types.length === 0 || types.some((x) => x.key === v) }));
  const { q, categoryKey, typeKey, departmentId, status, due, location } = filters;
  const setQ = (value: string) => setFilters({ q: value });
  const setCategoryKey = (value: string | null) => setFilters({ categoryKey: value });
  const setTypeKey = (value: string | null) => setFilters({ typeKey: value });
  const setDepartmentId = (value: string | null) => setFilters({ departmentId: value });
  const setStatus = (value: string | null) => setFilters({ status: value });
  const setDue = (value: string | null) => setFilters({ due: value });
  const setLocation = (value: string | null) => setFilters({ location: value });
  const [debounced] = useDebouncedValue(q, 250);
  const [creating, setCreating] = useState(false);
  const access = useItemAccess();
  // Inspection started from a row: first the choice of the inspection, then the recording dialog.
  const [starting, setStarting] = useState<Item | null>(null);
  const [carryOut, setCarryOut] = useState<{ item: Item; key: string } | null>(null);
  // A code typed or scanned into the search field (hand scanner: code, then Enter) that finds nothing sounds the failure tone.
  const entered = useRef<string | null>(null);
  const { soon, today, days } = useDueSoon();
  const { data: found = [], isLoading, isFetching } = useItems({
    q: debounced.trim() || undefined,
    categoryKey: categoryKey ?? undefined,
    typeKey: typeKey ?? undefined,
    departmentId: departmentId ?? undefined,
    status: status ?? undefined,
    dueBefore: due === 'overdue' ? today : due === 'soon' ? soon : undefined,
  });
  // The place (named location, vehicle, station as the place column shows them) is no filter of the API: the complete list is narrowed here.
  const data = useMemo(() => (location ? found.filter((i) => placeKeys(i).includes(location)) : found), [found, location]);
  const [scanning, setScanning] = useState(false);
  // Every item the user may see: for the scan and for what the filters still offer.
  const all = useItems({ includeRetired: 'true' });
  const offered = useMemo(() => {
    const rows = all.data ?? [];
    const subtree = categoryKey ? withSubcategories(categories, categoryKey) : null;
    const dueLimit = due === 'overdue' ? today : due === 'soon' ? soon : null;
    // Whether an item fits all filters except the one named (the status filter shows active items without a choice).
    const fits = (skip: string) => (i: Item) =>
      (skip === 'category' || !subtree || subtree.has(i.categoryKey)) &&
      (skip === 'type' || !typeKey || i.typeKey === typeKey) &&
      (skip === 'department' || !departmentId || i.departmentId === departmentId) &&
      (skip === 'location' || !location || placeKeys(i).includes(location)) &&
      (skip === 'status' || (status ? i.status === status : i.status !== 'retired')) &&
      (skip === 'due' || !dueLimit || Boolean(i.nextDue && i.nextDue <= dueLimit));
    const dueFits = fits('due');
    return {
      categories: withParents(categories, stillOffered(rows, fits('category'), (i) => i.categoryKey, categoryKey)),
      types: stillOffered(rows, fits('type'), (i) => i.typeKey, typeKey),
      departments: stillOffered(rows, fits('department'), (i) => i.departmentId, departmentId),
      // The chosen place stays in the list, also when no item matches the other filters.
      places: (() => {
        const keys = new Set(rows.filter(fits('location')).flatMap(placeKeys));
        if (location) keys.add(location);
        return keys;
      })(),
      statuses: stillOffered(rows, fits('status'), (i) => i.status, status),
      overdue: rows.some((i) => dueFits(i) && i.nextDue && i.nextDue <= today),
      soon: rows.some((i) => dueFits(i) && i.nextDue && i.nextDue <= soon),
    };
  }, [all.data, categories, categoryKey, typeKey, departmentId, location, status, due, today, soon]);
  // Every value the place column can show: named locations, stations and vehicles, grouped like the item form.
  const placeOptions = (() => {
    const items = { l: [] as { value: string; label: string }[], s: [] as { value: string; label: string }[], v: [] as { value: string; label: string }[] };
    for (const value of offered.places) {
      const kind = value.slice(0, 1) as 'l' | 's' | 'v';
      const id = value.slice(2);
      const label = kind === 'l' ? id : kind === 's' ? placeNames.station(id) : placeNames.vehicle(id);
      if (items[kind] && label) items[kind].push({ value, label });
    }
    return [
      { group: t('fields.locationGroup'), items: sortedByLabel(items.l, i18n.language) },
      { group: t('fields.stationGroup'), items: sortedByLabel(items.s, i18n.language) },
      { group: t('fields.vehicleGroup'), items: sortedByLabel(items.v, i18n.language) },
    ].filter((g) => g.items.length > 0) as { group: string; items: { value: string; label: string }[] }[];
  })();
  useEffect(() => {
    const wanted = entered.current;
    if (wanted === null || isFetching || debounced.trim() !== wanted) return;
    entered.current = null;
    if (wanted && data.length === 0) signalScan(false);
  }, [debounced, isFetching, data]);
  const onScan = async (text: string) => {
    const items = all.data ?? (await all.refetch()).data ?? [];
    const item = items.find((i) => matchesCode(i, scannedCode(text)));
    if (!item) return { message: t('itemScan.unknown', { code: scannedCode(text).code ?? text }), ok: false };
    void navigate(`/equipment/items/${item.id}`);
    return { message: t('itemScan.found', { item: `${item.inventoryNumber} · ${item.name}` }), ok: true };
  };

  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('items.title') }]}
        title={t('items.title')}
        actions={
          <Group gap="sm">
            <Button variant="default" leftSection={<IconScan size={16} />} onClick={() => setScanning(true)}>{t('itemScan.open')}</Button>
            <Button component={Link} to="/equipment/labels" variant="default">{t('labels.title')}</Button>
            {(can(session, WRITE) || can(session, BREATHING_WRITE)) && <Button onClick={() => setCreating(true)}>{t('item.new')}</Button>}
          </Group>
        }
      />
      <Group align="end">
        <TextInput label={t('items.search')} leftSection={<IconSearch size={16} />} value={q} onChange={(e) => setQ(e.currentTarget.value)} onKeyDown={(e) => { if (e.key === 'Enter') entered.current = q.trim(); }} w={260} />
        <Select label={t('fields.category')} placeholder={t('items.all')} data={treeOptions(categories, (c) => localized(c.name), { include: (c) => offered.categories.has(c.key) })} value={categoryKey} onChange={setCategoryKey} clearable searchable miw={280} />
        <Select label={t('fields.type')} placeholder={t('items.all')} data={types.filter((x) => offered.types.has(x.key)).map((x) => ({ value: x.key, label: localized(x.name) })).toSorted((a, b) => a.label.localeCompare(b.label, 'de'))} value={typeKey} onChange={setTypeKey} clearable searchable miw={220} />
        <Select label={t('fields.department')} placeholder={t('items.all')} data={departments.filter((d) => offered.departments.has(d.id)).map((d) => ({ value: d.id, label: d.name }))} value={departmentId} onChange={setDepartmentId} clearable />
        {placeOptions.length > 0 && <Select label={t('fields.location')} placeholder={t('items.all')} data={placeOptions} value={location} onChange={setLocation} clearable searchable miw={260} comboboxProps={{ width: 'max-content', position: 'bottom-start' }} />}
        <Select label={t('fields.status')} placeholder={t('items.active')} data={(['ready', 'in-inspection', 'defective', 'in-repair', 'retired'] as const).filter((s) => offered.statuses.has(s)).map((s) => ({ value: s, label: t(`status.${s}`) }))} value={status} onChange={setStatus} clearable />
        <Select label={t('items.due')} placeholder={t('items.all')} data={[{ value: 'overdue', label: t('items.overdue') }, { value: 'soon', label: t('items.dueSoon', { count: days }) }].filter((o) => o.value === due || (o.value === 'overdue' ? offered.overdue : offered.soon))} value={due} onChange={setDue} clearable />
        <SavedFilters pageKey="equipment.items" values={filters} changed={filtersChanged} onReset={resetFilters} onApply={applyFilters} />
      </Group>
      <DataTable<Item>
        rows={data}
        rowKey={(i) => i.id}
        onRowClick={(i) => navigate(`/equipment/items/${i.id}`)}
        empty={isLoading ? t('loading') : t('items.empty')}
        columns={[
          { key: 'number', header: t('fields.inventoryNumber'), render: (i) => <Text fw={700} size="sm" c="brand">{i.inventoryNumber}</Text> },
          { key: 'name', header: t('fields.name'), render: (i) => (
            <Group gap="sm" wrap="nowrap">
              <PhotoThumb photos={photos} id={i.id} />
              <div><Text size="sm" fw={700}>{i.name}{i.quantity > 1 ? ` × ${i.quantity}` : ''}</Text><Text size="xs" c="dimmed">{category(i.categoryKey)}</Text></div>
            </Group>
          ) },
          { key: 'place', header: t('fields.place'), render: (i) => place(i) },
          { key: 'status', header: t('fields.status'), render: (i) => <Group gap={4}><ItemStatusBadge status={i.status} blocked={i.blocked} />{i.openDefects > 0 && <StatusBadge tone="error">{t('items.defects', { count: i.openDefects })}</StatusBadge>}</Group> },
          { key: 'next', header: t('items.nextInspection'), render: (i) => <DueDate dueOn={i.nextDue} notRecorded={i.dues.some((d) => d.notRecorded)} /> },
          { key: 'inspect', header: '', render: (i) => (access.canInspect(i) && i.status !== 'retired' && i.inspections.length > 0 ? <Button size="compact-sm" variant="default" aria-label={`${t('inspection.inspectShort')}: ${i.inventoryNumber}`} onClick={(e) => { e.stopPropagation(); setStarting(i); }}>{t('inspection.inspectShort')}</Button> : null) },
        ]}
      />
      {creating && <ItemDialog onClose={() => setCreating(false)} />}
      {starting && <InspectionStart item={starting} onChoose={(key) => { setCarryOut({ item: starting, key }); setStarting(null); }} onClose={() => setStarting(null)} />}
      {carryOut && <InspectionDialog item={carryOut.item} inspectionKey={carryOut.key} onClose={() => setCarryOut(null)} />}
      {scanning && <ScanDialog onScan={onScan} onClose={() => setScanning(false)} />}
    </Stack>
  );
}
