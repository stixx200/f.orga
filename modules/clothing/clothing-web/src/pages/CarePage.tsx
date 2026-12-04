import { Button, Checkbox, Group, SegmentedControl, SimpleGrid, Stack, Text, TextInput, Tooltip } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { useMemo, useState } from 'react';
import type { CareKind, Item } from '@forga/clothing-contracts';
import { formatDate, localDate, send, useTranslation } from '@forga/web-sdk';
import { ActionBar, DataTable, matchesSearch, PageHeader, Panel, useAction } from '@forga/web-ui';
import { keys, useArticleName, useArticles, useItems, usePersonName } from '../api';
import { BlockBadges, Due, findByCode, ScanField, useUnknownCode } from '../parts';

/**
 * Washing and impregnation of many textile pieces at once, e.g. after collecting them from the laundry. Pieces are
 * ticked or scanned (barcode, RFID chip). Impregnating always includes washing.
 */
/** Washed pieces whose person still holds a swap garment: one step issues the piece and takes the swap garment back. */
function SwapBack({ items, date }: { items: Item[]; date: string | null }) {
  const { t } = useTranslation('clothing');
  const articleName = useArticleName();
  const personName = usePersonName();
  const rows = items
    .filter((swap) => swap.status === 'issued' && swap.swapForId)
    .map((swap) => ({ swap, washed: items.find((i) => i.id === swap.swapForId && i.status === 'stock') }))
    .filter((r): r is { swap: Item; washed: Item } => Boolean(r.washed));
  const finish = useAction((row: { swap: Item; washed: Item }) => send('POST', `clothing/items/${row.washed.id}/finish-laundry`, { date, notes: '' }), {
    success: t('care.swapBack.done'),
    invalidate: [keys.all],
  });
  if (!rows.length) return null;
  return (
    <Panel title={t('care.swapBack.title')}>
      <Stack gap="xs">
        <Text size="xs" c="dimmed">{t('care.swapBack.hint')}</Text>
        <DataTable<{ swap: Item; washed: Item }>
          exportable={false}
          rows={rows}
          rowKey={(r) => r.washed.id}
          columns={[
            { key: 'washed', header: t('items.inventoryNumber'), render: (r) => <Group gap={4}><Text fw={700} size="sm">{r.washed.inventoryNumber}</Text><BlockBadges item={{ blockedBy: r.washed.blockedBy.filter((b) => b === 'laundry') }} /></Group> },
            { key: 'article', header: t('items.article'), render: (r) => articleName(r.washed.articleKey) },
            { key: 'person', header: t('care.swapBack.person'), render: (r) => personName(r.swap.holderId) },
            { key: 'swap', header: t('care.swapBack.swap'), render: (r) => r.swap.inventoryNumber },
            {
              key: 'action',
              header: '',
              render: (r) => {
                const waiting = r.washed.blockedBy.includes('laundry');
                return (
                  <Tooltip label={t('care.swapBack.waitsForWash')} disabled={!waiting}>
                    <span><Button size="xs" disabled={waiting || !date} loading={finish.isPending} onClick={() => finish.mutate(r)}>{t('care.swapBack.action')}</Button></span>
                  </Tooltip>
                );
              },
            },
          ]}
        />
      </Stack>
    </Panel>
  );
}

export function CarePage() {
  const { t, i18n } = useTranslation('clothing');
  const { data: articles = [] } = useArticles();
  const { data: items = [], isLoading } = useItems({});
  const articleName = useArticleName();
  const personName = usePersonName();
  const unknown = useUnknownCode();
  const [kind, setKind] = useState<CareKind>('wash');
  const [date, setDate] = useState<string | null>(() => localDate());
  const [place, setPlace] = useState('');
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const textile = useMemo(() => new Set(articles.filter((a) => a.textile).map((a) => a.key)), [articles]);
  const [soon] = useState(() => localDate(new Date(Date.now() + 30 * 86_400_000)));
  const textiles = useMemo(() => items.filter((i) => textile.has(i.articleKey)), [items, textile]);
  const rows = useMemo(() => {
    const q = query.trim().toLowerCase();
    return textiles
      .filter((i) => selected.has(i.id) || matchesSearch([i.inventoryNumber, i.barcode, i.rfid, i.serialNumber, personName(i.holderId), articleName(i.articleKey)], q))
      .toSorted((a, b) => Number(b.blockedBy.includes('laundry')) - Number(a.blockedBy.includes('laundry')) || String(a.impregnationDueOn ?? '9').localeCompare(String(b.impregnationDueOn ?? '9')));
  }, [textiles, selected, query, personName, articleName]);
  const toggle = (id: string, on: boolean) => setSelected((s) => { const next = new Set(s); if (on) next.add(id); else next.delete(id); return next; });
  const scan = (code: string) => {
    const item = findByCode(textiles, code);
    if (item) toggle(item.id, true);
    else unknown(code);
  };
  const due = (i: Item) => i.blockedBy.includes('laundry') || Boolean(i.impregnationDueOn && i.impregnationDueOn <= soon);
  const save = useAction(() => send('POST', 'clothing/care', { itemIds: [...selected], kind, date, place }), {
    success: t(`care.saved.${kind}`, { count: selected.size }),
    invalidate: [keys.all],
    onSuccess: () => setSelected(new Set()),
  });

  return (
    <Stack gap="lg" pb={80}>
      <PageHeader breadcrumbs={[{ label: t('module') }, { label: t('care.page') }]} title={t('care.page')} subtitle={t('care.subtitle')} />
      <Panel>
        <SimpleGrid cols={{ base: 1, sm: 3 }}>
          <Stack gap={4}>
            <Text size="sm" fw={500}>{t('care.kind')}</Text>
            <SegmentedControl value={kind} onChange={(v) => setKind(v as CareKind)} data={(['wash', 'impregnation'] as const).map((k) => ({ value: k, label: t(`care.kinds.${k}`) }))} />
            <Text size="xs" c="dimmed">{t('care.impregnationHint')}</Text>
          </Stack>
          <DateInput label={t('care.date')} value={date} onChange={setDate} maxDate={localDate()} valueFormat="DD.MM.YYYY" required />
          <TextInput label={t('care.place')} description={t('care.placeHint')} value={place} onChange={(e) => setPlace(e.currentTarget.value)} />
        </SimpleGrid>
      </Panel>
      <SwapBack items={items} date={date} />
      <Group align="end" grow>
        <ScanField onCode={scan} />
        <TextInput type="search" label={t('items.search')} placeholder={t('care.searchPlaceholder')} value={query} onChange={(e) => setQuery(e.currentTarget.value)} />
      </Group>
      <Group justify="flex-end">
        <Button variant="default" onClick={() => setSelected(new Set(rows.filter(due).map((r) => r.id)))}>{t('care.selectDue')}</Button>
      </Group>
      <DataTable<Item>
        exportable={false}
        scroll
        rows={rows}
        rowKey={(i) => i.id}
        empty={isLoading ? t('loading') : t('care.noTextiles')}
        columns={[
          { key: 'select', header: '', width: 40, render: (i) => <Checkbox aria-label={i.inventoryNumber} checked={selected.has(i.id)} onChange={(e) => toggle(i.id, e.currentTarget.checked)} /> },
          {
            key: 'number',
            header: t('items.inventoryNumber'),
            render: (i) => (
              <Group gap={4}>
                <Text fw={700} size="sm">{i.inventoryNumber}</Text>
                <BlockBadges item={{ blockedBy: i.blockedBy.filter((b) => b === 'laundry') }} />
              </Group>
            ),
          },
          { key: 'article', header: t('items.article'), render: (i) => articleName(i.articleKey) },
          { key: 'holder', header: t('items.holder'), render: (i) => personName(i.holderId) },
          { key: 'washed', header: t('items.lastWashed'), render: (i) => formatDate(i.lastWashedOn, i18n.language) },
          { key: 'impregnated', header: t('items.lastImpregnated'), render: (i) => formatDate(i.lastImpregnatedOn, i18n.language) },
          { key: 'due', header: t('items.impregnationDue'), render: (i) => <Due date={i.impregnationDueOn} /> },
        ]}
      />
      <ActionBar info={t('care.selected', { count: selected.size })}>
        <Button disabled={!selected.size || !date} loading={save.isPending} onClick={() => save.mutate(undefined)}>{t('care.save')}</Button>
      </ActionBar>
    </Stack>
  );
}
