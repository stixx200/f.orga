import { Button, Group, Select, Stack, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconScan, IconSearch } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { Link, useNavigate } from 'react-router';
import type { Item } from '@forga/equipment-contracts';
import { can, useLocalized, useSession, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, PageHeader, PhotoThumb, ResetFilters, signalScan, StatusBadge, treeOptions, usePhotoIndex } from '@forga/web-ui';
import { BREATHING_WRITE, useCategories, useCategoryName, useDepartments, useDueSoon, useItemAccess, useItems, usePlace, useTypes, WRITE } from '../api';
import { DueDate, ItemStatusBadge } from '../parts';
import { InspectionDialog } from './InspectionDialog';
import { InspectionStart } from './InspectionStart';
import { ItemDialog } from './ItemDialog';
import { matchesCode, ScanDialog, scannedCode } from './ScanDialog';

/** Equipment with search and filters; next inspection with traffic light. */
export function ItemsPage() {
  const photos = usePhotoIndex('equipment.item');
  const { t } = useTranslation('equipment');
  const navigate = useNavigate();
  const session = useSession().data;
  const localized = useLocalized();
  const category = useCategoryName();
  const place = usePlace();
  const { data: categories = [] } = useCategories();
  const { data: departments = [] } = useDepartments();
  const { data: types = [] } = useTypes();
  // The filters stay when the user opens an item and comes back.
  const [filters, setFilters, resetFilters, filtersChanged] = useStoredFilters('equipment.items', { q: '', categoryKey: null as string | null, typeKey: null as string | null, departmentId: null as string | null, status: null as string | null, due: null as string | null });
  const { q, categoryKey, typeKey, departmentId, status, due } = filters;
  const setQ = (value: string) => setFilters({ q: value });
  const setCategoryKey = (value: string | null) => setFilters({ categoryKey: value });
  const setTypeKey = (value: string | null) => setFilters({ typeKey: value });
  const setDepartmentId = (value: string | null) => setFilters({ departmentId: value });
  const setStatus = (value: string | null) => setFilters({ status: value });
  const setDue = (value: string | null) => setFilters({ due: value });
  const [debounced] = useDebouncedValue(q, 250);
  const [creating, setCreating] = useState(false);
  const access = useItemAccess();
  // Inspection started from a row: first the choice of the inspection, then the recording dialog.
  const [starting, setStarting] = useState<Item | null>(null);
  const [carryOut, setCarryOut] = useState<{ item: Item; key: string } | null>(null);
  // A code typed or scanned into the search field (hand scanner: code, then Enter) that finds nothing sounds the failure tone.
  const entered = useRef<string | null>(null);
  const { soon, today, days } = useDueSoon();
  const { data = [], isLoading, isFetching } = useItems({
    q: debounced.trim() || undefined,
    categoryKey: categoryKey ?? undefined,
    typeKey: typeKey ?? undefined,
    departmentId: departmentId ?? undefined,
    status: status ?? undefined,
    dueBefore: due === 'overdue' ? today : due === 'soon' ? soon : undefined,
  });
  const [scanning, setScanning] = useState(false);
  useEffect(() => {
    const wanted = entered.current;
    if (wanted === null || isFetching || debounced.trim() !== wanted) return;
    entered.current = null;
    if (wanted && data.length === 0) signalScan(false);
  }, [debounced, isFetching, data]);
  // Searches every item the user may see, not only the filtered table.
  const all = useItems({ includeRetired: 'true' }, scanning);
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
        <Select label={t('fields.category')} placeholder={t('items.all')} data={treeOptions(categories, (c) => localized(c.name))} value={categoryKey} onChange={setCategoryKey} clearable searchable miw={280} />
        <Select label={t('fields.type')} placeholder={t('items.all')} data={types.map((x) => ({ value: x.key, label: localized(x.name) })).toSorted((a, b) => a.label.localeCompare(b.label, 'de'))} value={typeKey} onChange={setTypeKey} clearable searchable miw={220} />
        <Select label={t('fields.department')} placeholder={t('items.all')} data={departments.map((d) => ({ value: d.id, label: d.name }))} value={departmentId} onChange={setDepartmentId} clearable />
        <Select label={t('fields.status')} placeholder={t('items.active')} data={(['ready', 'in-inspection', 'defective', 'in-repair', 'retired'] as const).map((s) => ({ value: s, label: t(`status.${s}`) }))} value={status} onChange={setStatus} clearable />
        <Select label={t('items.due')} placeholder={t('items.all')} data={[{ value: 'overdue', label: t('items.overdue') }, { value: 'soon', label: t('items.dueSoon', { count: days }) }]} value={due} onChange={setDue} clearable />
        <ResetFilters changed={filtersChanged} onReset={resetFilters} />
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
