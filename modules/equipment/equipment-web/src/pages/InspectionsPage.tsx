import { Button, Group, Stack, Select, Switch, Text } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { Link, useNavigate } from 'react-router';
import { useEffect } from 'react';
import type { Due, Item } from '@forga/equipment-contracts';
import { apiUrl, formatDate, localDate, useLocalized, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, PageHeader, Panel, SavedFilters } from '@forga/web-ui';
import { useCategoryName, useDepartments, useDueSoon, useItemAccess, useItems, usePlace } from '../api';
import { DueDate } from '../parts';

type Row = { item: Item; due: Due };

const label = (item: Item) => `${item.inventoryNumber} · ${item.name}`;

/** Inspections due until a date; recording many at once is on the bulk inspection page. */
export function InspectionsPage() {
  const { t, i18n } = useTranslation('equipment');
  const localized = useLocalized();
  const navigate = useNavigate();
  const place = usePlace();
  const categoryName = useCategoryName();
  const access = useItemAccess();
  const { soon } = useDueSoon();
  const { data: departments = [] } = useDepartments();
  // The filters stay when the user opens an item and comes back; `until` is `'default'` until the date was changed.
  // A date chosen on an earlier day starts over with the default (the days of the period move on).
  const [filters, setFilters, resetFilters, filtersChanged, applyFilters] = useStoredFilters('equipment.due', { departmentId: null as string | null, until: 'default' as string | null, untilChosenOn: null as string | null, grouped: true }, () => ({ departmentId: (v) => v === null || departments.length === 0 || departments.some((d) => d.id === v) }));
  const { departmentId, grouped } = filters;
  const until = filters.until === 'default' ? soon : filters.until;
  const today = localDate();
  useEffect(() => {
    if (filters.untilChosenOn && filters.untilChosenOn !== today) setFilters({ until: 'default', untilChosenOn: null });
  }, [filters.untilChosenOn, today, setFilters]);
  const { data: items = [], isLoading } = useItems({ departmentId: departmentId ?? undefined });
  const rows: Row[] = items.flatMap((item) => item.dues.filter((d) => d.dueOn && (!until || d.dueOn <= until)).map((due) => ({ item, due }))).toSorted((a, b) => String(a.due.dueOn).localeCompare(String(b.due.dueOn)));
  // Rows grouped by the category of the item, the groups in alphabetical order, the rows in each by due date.
  const byCategory = new Map<string, Row[]>();
  for (const row of rows) byCategory.set(row.item.categoryKey, [...(byCategory.get(row.item.categoryKey) ?? []), row]);
  const groups = [...byCategory].map(([key, list]) => ({ key, name: categoryName(key), rows: list })).toSorted((a, b) => a.name.localeCompare(b.name, i18n.language));
  // An expiry entry is no inspection: it opens the item itself, where the item can be retired.
  const open = (r: Row) => navigate(`/equipment/items/${r.item.id}${r.due.expiry ? '' : '?tab=inspections'}`);
  const columns = (withCategory: boolean) => [
    { key: 'due', header: t('inspection.due'), render: (r: Row) => <DueDate dueOn={r.due.dueOn} /> },
    { key: 'type', header: t('inspection.type'), render: (r: Row) => localized(r.due.name) },
    { key: 'item', header: t('fields.name'), render: (r: Row) => <Text size="sm" fw={700} c="brand" style={{ cursor: 'pointer' }} onClick={() => open(r)}>{label(r.item)}</Text> },
    ...(withCategory ? [{ key: 'category', header: t('fields.category'), render: (r: Row) => categoryName(r.item.categoryKey) }] : []),
    { key: 'place', header: t('fields.place'), render: (r: Row) => place(r.item) },
    { key: 'last', header: t('inspection.last'), render: (r: Row) => formatDate(r.due.lastDate, i18n.language) },
  ];

  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('duePage.title') }]}
        title={t('duePage.title')}
        subtitle={t('duePage.subtitle')}
        actions={
          <Group gap="sm">
            {access.booksAnything && <Button component={Link} to="/equipment/bulk" variant="default">{t('bulk.title')}</Button>}
            <Button component="a" href={apiUrl('core/lists/equipment.inspection-report/export/pdf', { departmentId: departmentId ?? undefined, lang: i18n.language })} target="_blank" variant="default">{t('protocol.today')}</Button>
          </Group>
        }
      />
      <Group align="end">
        <DateInput label={t('duePage.until')} value={until} onChange={(value) => setFilters({ until: value, untilChosenOn: today })} valueFormat="DD.MM.YYYY" clearable />
        <Select label={t('fields.department')} placeholder={t('items.all')} data={departments.map((d) => ({ value: d.id, label: d.name }))} value={departmentId} onChange={(value) => setFilters({ departmentId: value })} clearable />
        <Switch label={t('duePage.group')} checked={grouped} onChange={(e) => setFilters({ grouped: e.currentTarget.checked })} mb={8} />
        <SavedFilters pageKey="equipment.due" values={filters} changed={filtersChanged} onReset={resetFilters} onApply={applyFilters} />
      </Group>
      {grouped && rows.length > 0 ? (
        groups.map((group) => (
          <Panel key={group.key} title={group.name}>
            <DataTable<Row> rows={group.rows} rowKey={(r) => `${r.item.id}:${r.due.key}`} onRowClick={open} columns={columns(false)} />
          </Panel>
        ))
      ) : (
        <DataTable<Row>
          scroll
          rows={rows}
          rowKey={(r) => `${r.item.id}:${r.due.key}`}
          onRowClick={open}
          empty={isLoading ? t('loading') : t('duePage.empty')}
          columns={columns(true)}
        />
      )}
    </Stack>
  );
}
