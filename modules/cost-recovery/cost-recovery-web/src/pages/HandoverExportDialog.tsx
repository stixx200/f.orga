import { Button, ScrollArea, Select, Stack, Table, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import type { CostExportPreview } from '@forga/cost-recovery-contracts';
import { api, can, useSession, useTranslation, withQuery } from '@forga/web-sdk';
import { Notice, notifySuccess, ResponsiveDialog, useAction } from '@forga/web-ui';
import { download, keys, useExportProfiles, WRITE } from '../api';

/** Handover to the treasury of the chosen notices: profile, preview of the first rows, download only or download and mark as handed over. */
export function HandoverExportDialog({ opened, ids, onClose, onHandedOver }: { opened: boolean; ids: string[]; onClose: () => void; onHandedOver: () => void }) {
  const { t } = useTranslation('cost-recovery');
  const session = useSession().data;
  const { data: profiles = [] } = useExportProfiles(opened);
  const [chosen, setChosen] = useState<string | null>(null);
  const profile = chosen && profiles.some((p) => p.key === chosen) ? chosen : (profiles[0]?.key ?? '');
  const filter = { ids: ids.join(','), profile };
  const { data, isPending, isError } = useQuery({
    queryKey: [...keys.all, 'export-preview', filter],
    queryFn: () => api<CostExportPreview>(withQuery('cost-recovery/export/preview', filter)),
    enabled: opened && Boolean(profile) && ids.length > 0,
    retry: false,
  });
  const blocked = !data || data.rowCount === 0 || Boolean(data.unsupportedCharacters?.length);
  const downloadOnly = useAction(() => download('GET', 'cost-recovery/export', filter), { invalidate: [keys.all] });
  const handOver = useAction(() => download('POST', 'cost-recovery/export/hand-over', filter), {
    invalidate: [keys.all],
    onSuccess: (response) => {
      onClose();
      onHandedOver();
      notifySuccess(t('notices.handedOver', { count: Number(response.headers.get('X-Handed-Over') ?? 0), changes: Number(response.headers.get('X-Changes') ?? 0) }));
    },
  });
  return (
    <ResponsiveDialog
      opened={opened}
      onClose={onClose}
      title={t('handoverExport.title')}
      size="xl"
      actions={
        <>
          <Button variant="default" onClick={onClose}>{t('handoverExport.close')}</Button>
          <Button variant="default" disabled={blocked} loading={downloadOnly.isPending} onClick={() => downloadOnly.mutate(undefined)}>{t('handoverExport.download')}</Button>
          {can(session, WRITE) && <Button disabled={blocked} loading={handOver.isPending} onClick={() => handOver.mutate(undefined)}>{t('handoverExport.downloadAndMark')}</Button>}
        </>
      }
    >
      <Stack gap="sm">
        <Text size="sm" c="dimmed">{t('handoverExport.hint')}</Text>
        {profiles.length > 1 && <Select label={t('handoverExport.profile')} data={profiles.map((p) => ({ value: p.key, label: p.name }))} value={profile} onChange={setChosen} allowDeselect={false} w={280} />}
        {isPending && !isError && <Text size="sm" c="dimmed">{t('handoverExport.loading')}</Text>}
        {isError && <Notice kind="error">{t('handoverExport.failed')}</Notice>}
        {data && (
          <>
            <Text size="sm">{t('handoverExport.summary', { rows: data.rowCount, receivables: data.receivables, changes: data.changes, cancellations: data.cancellations })}</Text>
            {data.rows.length > 0 && (
              <ScrollArea>
                <Table withTableBorder withColumnBorders fz="xs">
                  <Table.Thead><Table.Tr>{data.columns.map((h, i) => <Table.Th key={i}>{h}</Table.Th>)}</Table.Tr></Table.Thead>
                  <Table.Tbody>{data.rows.map((r, i) => <Table.Tr key={i}>{r.map((cell, j) => <Table.Td key={j}>{cell}</Table.Td>)}</Table.Tr>)}</Table.Tbody>
                </Table>
              </ScrollArea>
            )}
            {data.unsupportedCharacters && data.unsupportedCharacters.length > 0 && (
              <Notice kind="error">{t('handoverExport.unsupported', { characters: data.unsupportedCharacters.map((u) => `${u.character} (${u.column})`).join(', ') })}</Notice>
            )}
            {data.rowCount === 0 && <Notice kind="warning">{t('handoverExport.noRows')}</Notice>}
          </>
        )}
      </Stack>
    </ResponsiveDialog>
  );
}
