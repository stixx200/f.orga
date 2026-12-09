import { Badge, Button, Checkbox, Group, Stack, Table, Text, TextInput } from '@mantine/core';
import { useState } from 'react';
import { applySuggestions, type ChartImportResult, type ImportedChart } from '@forga/masterdata-contracts';
import { send, useTranslation } from '@forga/web-sdk';
import { notifyError, ResponsiveDialog } from '@forga/web-ui';
import { useQueryClient } from '@tanstack/react-query';

interface Row {
  key: string;
  title: string;
  de: string;
  en: string;
  create: boolean;
  nodes: number;
}

/** Result of the draw.io import: what was recognised and which missing functions get a catalog entry. */
export function ImportDialog({ result, onClose, onDone }: { result: ChartImportResult; onClose: () => void; onDone: (chart: ImportedChart) => void }) {
  const { t } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const queryClient = useQueryClient();
  const [rows, setRows] = useState<Row[]>(() => result.summary.missing.map((m) => ({ key: m.key, title: m.title, de: m.title, en: m.title, create: true, nodes: m.nodeIds.length })));
  const [busy, setBusy] = useState(false);
  const patch = (key: string, p: Partial<Row>) => setRows((r) => r.map((x) => (x.key === key ? { ...x, ...p } : x)));

  const apply = async () => {
    setBusy(true);
    const created = new Set<string>();
    try {
      for (const row of rows.filter((r) => r.create && r.de.trim())) {
        await send('POST', 'masterdata/catalog', { kind: 'office', key: row.key, name: { de: row.de.trim(), en: row.en.trim() || row.de.trim() }, sortOrder: 1000 });
        created.add(row.key);
      }
      await queryClient.invalidateQueries({ queryKey: ['masterdata', 'catalog'] });
      onDone(applySuggestions(result.definition, created));
    } catch (error) {
      notifyError(error);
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
                    <Table.Td><Checkbox aria-label={t('orgChart.import.createFor', { name: row.title })} checked={row.create} onChange={(e) => patch(row.key, { create: e.currentTarget.checked })} /></Table.Td>
                    <Table.Td><TextInput size="xs" aria-label={t('orgChart.import.nameDe')} value={row.de} onChange={(e) => patch(row.key, { de: e.currentTarget.value })} /></Table.Td>
                    <Table.Td><TextInput size="xs" aria-label={t('orgChart.import.nameEn')} value={row.en} onChange={(e) => patch(row.key, { en: e.currentTarget.value })} /></Table.Td>
                    <Table.Td>{row.nodes}</Table.Td>
                  </Table.Tr>
                ))}
              </Table.Tbody>
            </Table>
          </div>
        )}
      </Stack>
    </ResponsiveDialog>
  );
}
