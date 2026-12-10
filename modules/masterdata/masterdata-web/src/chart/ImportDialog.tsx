import { Badge, Button, Checkbox, Group, Stack, Table, Text, TextInput } from '@mantine/core';
import { useQueryClient } from '@tanstack/react-query';
import { useMemo, useRef, useState } from 'react';
import { applySuggestions, type ChartImportResult, confirmFreeText, type ImportedChart } from '@forga/masterdata-contracts';
import { ApiError, send, useTranslation } from '@forga/web-sdk';
import { Notice, notifyError, ResponsiveDialog } from '@forga/web-ui';

interface Row {
  key: string;
  title: string;
  de: string;
  en: string;
  create: boolean;
  nodes: number;
}

/**
 * Result of the draw.io import: what was recognised, which missing functions get a catalog entry and which free texts
 * of the file stay in the chart (they may contain names: nothing is kept without a tick).
 */
export function ImportDialog({ result, canCreate, onClose, onDone }: { result: ChartImportResult; canCreate: boolean; onClose: () => void; onDone: (chart: ImportedChart) => void }) {
  const { t } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const queryClient = useQueryClient();
  const [rows, setRows] = useState<Row[]>(() => result.summary.missing.map((m) => ({ key: m.key, title: m.title, de: m.title, en: m.title, create: canCreate, nodes: m.nodeIds.length })));
  const [keep, setKeep] = useState<Set<string>>(() => new Set());
  const [busy, setBusy] = useState(false);
  // Created in this dialog; survives a retry after a failure in the middle.
  const created = useRef<Set<string>>(new Set());
  // Keys this dialog already tried to create (a request may have succeeded although the answer got lost).
  const attempted = useRef<Set<string>>(new Set());
  const [createdList, setCreatedList] = useState<string[]>([]);
  const patch = (key: string, p: Partial<Row>) => setRows((r) => r.map((x) => (x.key === key ? { ...x, ...p } : x)));
  // The same text occurs once per department column: one tick for all of them.
  const freeGroups = useMemo(() => {
    const byText = new Map<string, string[]>();
    for (const f of result.summary.freeText) byText.set(f.text, [...(byText.get(f.text) ?? []), f.id]);
    return [...byText.entries()].map(([text, ids]) => ({ text, ids }));
  }, [result.summary.freeText]);
  const toggleKeep = (ids: string[], on: boolean) => setKeep((s) => { const n = new Set(s); for (const id of ids) { if (on) n.add(id); else n.delete(id); } return n; });

  const apply = async () => {
    setBusy(true);
    try {
      for (const row of rows.filter((r) => r.create && r.de.trim() && !created.current.has(r.key))) {
        const retried = attempted.current.has(row.key);
        attempted.current.add(row.key);
        try {
          await send('POST', 'masterdata/catalog', { kind: 'office', key: row.key, name: { de: row.de.trim(), en: row.en.trim() || row.de.trim() }, sortOrder: 1000 });
        } catch (error) {
          // Taken by an earlier attempt of this dialog: fine. Taken by someone else: the key is not ours.
          if (!(error instanceof ApiError && error.code === 'catalog.keyTaken' && retried)) throw error;
        }
        created.current.add(row.key);
        setCreatedList([...created.current]);
      }
      await queryClient.invalidateQueries({ queryKey: ['masterdata', 'catalog'] });
      onDone(confirmFreeText(applySuggestions(result.definition, new Set(created.current)), keep));
    } catch (error) {
      notifyError(error);
      await queryClient.invalidateQueries({ queryKey: ['masterdata', 'catalog'] });
    } finally {
      setBusy(false);
    }
  };

  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('orgChart.import.title')}
      size="xl"
      actions={
        <>
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button loading={busy} onClick={apply}>{t('orgChart.import.apply')}</Button>
        </>
      }
    >
      <Stack gap="md">
        <Group gap="xs">
          <Badge variant="light">{t('orgChart.import.boxes', { count: result.summary.boxes })}</Badge>
          <Badge variant="light" color="green">{t('orgChart.import.bound', { count: result.summary.bound })}</Badge>
          <Badge variant="light" color="orange">{t('orgChart.import.unbound', { count: result.summary.unbound })}</Badge>
          {result.summary.roles > 0 && <Badge variant="light" color="gray">{t('orgChart.import.roles', { count: result.summary.roles })}</Badge>}
        </Group>
        <Text size="sm">{t('orgChart.import.hint')}</Text>
        {createdList.length > 0 && <Notice kind="warning">{t('orgChart.import.createdSoFar', { list: createdList.join(', ') })}</Notice>}
        {rows.length > 0 && !canCreate && <Notice kind="info">{t('orgChart.import.noCatalogRight')}</Notice>}
        {rows.length > 0 && (
          <div style={{ overflowX: 'auto' }}>
            <Table withRowBorders>
              <Table.Thead>
                <Table.Tr>
                  <Table.Th>{t('orgChart.import.create')}</Table.Th>
                  <Table.Th>{t('orgChart.import.nameDe')}</Table.Th>
                  <Table.Th>{t('orgChart.import.nameEn')}</Table.Th>
                  <Table.Th>{t('orgChart.import.used')}</Table.Th>
                </Table.Tr>
              </Table.Thead>
              <Table.Tbody>
                {rows.map((row) => (
                  <Table.Tr key={row.key}>
                    <Table.Td><Checkbox disabled={!canCreate || createdList.includes(row.key)} aria-label={t('orgChart.import.createFor', { name: row.title })} checked={row.create} onChange={(e) => patch(row.key, { create: e.currentTarget.checked })} /></Table.Td>
                    <Table.Td><TextInput size="xs" aria-label={t('orgChart.import.nameDe')} value={row.de} onChange={(e) => patch(row.key, { de: e.currentTarget.value })} /></Table.Td>
                    <Table.Td><TextInput size="xs" aria-label={t('orgChart.import.nameEn')} value={row.en} onChange={(e) => patch(row.key, { en: e.currentTarget.value })} /></Table.Td>
                    <Table.Td>{row.nodes}</Table.Td>
                  </Table.Tr>
                ))}
              </Table.Tbody>
            </Table>
          </div>
        )}
        {result.summary.freeText.length > 0 && (
          <Stack gap={4}>
            <Text fw={600} size="sm">{t('orgChart.import.freeTextTitle')}</Text>
            <Text size="sm" c="dimmed">{t('orgChart.import.freeTextHint')}</Text>
            <Group gap="xs">
              <Button size="compact-xs" variant="subtle" onClick={() => setKeep(new Set(result.summary.freeText.map((f) => f.id)))}>{t('orgChart.import.keepAll')}</Button>
              <Button size="compact-xs" variant="subtle" onClick={() => setKeep(new Set())}>{t('orgChart.import.keepNone')}</Button>
            </Group>
            <div style={{ maxHeight: 240, overflowY: 'auto' }}>
              {freeGroups.map((f) => (
                <Checkbox key={f.text} mb={4} label={f.ids.length > 1 ? `${f.text} (${f.ids.length}×)` : f.text} checked={f.ids.every((id) => keep.has(id))} onChange={(e) => toggleKeep(f.ids, e.currentTarget.checked)} />
              ))}
            </div>
          </Stack>
        )}
      </Stack>
    </ResponsiveDialog>
  );
}
