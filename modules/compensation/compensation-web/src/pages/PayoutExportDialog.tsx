import { Button, ScrollArea, Stack, Table, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import type { PayoutExportPreview } from '@forga/compensation-contracts';
import { api, apiUrl, openAfterStepUp, useTranslation, withQuery } from '@forga/web-sdk';
import { Notice, ResponsiveDialog } from '@forga/web-ui';

/** Preview of a payout export profile for a run: first rows, the persons left out, and the download. */
export function PayoutExportDialog({ runId, profile, name, onClose }: { runId: string; profile: string | null; name: string; onClose: () => void }) {
  const { t } = useTranslation('compensation');
  const { data, isPending, isError } = useQuery({
    queryKey: ['compensation', 'runs', runId, 'export-preview', profile],
    queryFn: () => api<PayoutExportPreview>(withQuery(`compensation/runs/${runId}/export/preview`, { profile: profile ?? '' })),
    enabled: profile !== null,
    retry: false,
  });
  const reasons = (reason: PayoutExportPreview['leftOut'][number]['reason']) => t(`payoutExport.reasons.${reason}`);
  return (
    <ResponsiveDialog
      opened={profile !== null}
      onClose={onClose}
      title={`${t('payoutExport.title')}: ${name}`}
      size="xl"
      actions={
        <>
          <Button variant="default" onClick={onClose}>{t('payoutExport.close')}</Button>
          <Button disabled={!data || data.rowCount === 0 || Boolean(data.unsupportedCharacters?.length)} onClick={() => void openAfterStepUp(apiUrl(`compensation/runs/${runId}/export`, { profile: profile ?? '' }))}>{t('payoutExport.download')}</Button>
        </>
      }
    >
      {isPending && !isError && <Text size="sm" c="dimmed">{t('payoutExport.loading')}</Text>}
      {isError && <Notice kind="error">{t('payoutExport.failed')}</Notice>}
      {data && (
        <Stack gap="sm">
          <Text size="sm">{t('payoutExport.summary', { rows: data.rowCount, persons: data.persons })}</Text>
          {data.rows.length > 0 && (
            <ScrollArea>
              <Table withTableBorder withColumnBorders fz="xs">
                <Table.Thead><Table.Tr>{data.columns.map((h, i) => <Table.Th key={i}>{h}</Table.Th>)}</Table.Tr></Table.Thead>
                <Table.Tbody>{data.rows.map((r, i) => <Table.Tr key={i}>{r.map((cell, j) => <Table.Td key={j}>{cell}</Table.Td>)}</Table.Tr>)}</Table.Tbody>
              </Table>
            </ScrollArea>
          )}
          {data.unsupportedCharacters && data.unsupportedCharacters.length > 0 && (
            <Notice kind="error">{t('payoutExport.unsupported', { characters: data.unsupportedCharacters.map((u) => `${u.character} (${u.column})`).join(', ') })}</Notice>
          )}
          {data.rowCount === 0 && <Notice kind="warning">{t('payoutExport.noRows')}</Notice>}
          {data.leftOut.length > 0 && (
            <Notice kind="info">
              <Text size="sm" fw={600}>{t('payoutExport.leftOut', { count: data.leftOut.length })}</Text>
              <Text size="sm">{data.leftOut.map((l) => `${l.name} (${reasons(l.reason)})`).join('; ')}</Text>
            </Notice>
          )}
        </Stack>
      )}
    </ResponsiveDialog>
  );
}
