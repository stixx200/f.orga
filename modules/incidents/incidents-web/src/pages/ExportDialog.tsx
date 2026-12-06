import { Button, Checkbox, Group, Radio, Stack, Text, Textarea, TextInput } from '@mantine/core';
import { useState } from 'react';
import type { ReportExportVariant } from '@forga/incidents-contracts';
import { ApiError, apiUrl, useTranslation } from '@forga/web-sdk';
import { ResponsiveDialog, useAction } from '@forga/web-ui';

const VARIANTS: ReportExportVariant[] = ['full', 'redacted', 'insurance', 'summary'];

/** Saves a response as a file (the name comes from the server). */
async function saveAs(response: Response): Promise<void> {
  const name = /filename="([^"]+)"/.exec(response.headers.get('content-disposition') ?? '')?.[1] ?? 'export';
  const url = URL.createObjectURL(await response.blob());
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  URL.revokeObjectURL(url);
}

/** Export of an incident in one of the variants (full, redacted, insurance confirmation, summary). */
export function ExportDialog({ incidentId, onClose }: { incidentId: string; onClose: () => void }) {
  const { t, i18n } = useTranslation('incidents');
  const { t: common } = useTranslation('common');
  const [variant, setVariant] = useState<ReportExportVariant>('summary');
  const [json, setJson] = useState(false);
  const [narrative, setNarrative] = useState(false);
  const [recipient, setRecipient] = useState('');
  const [note, setNote] = useState('');
  const download = useAction(async () => {
    const url = apiUrl(`incidents/incidents/${incidentId}/export`, {
      variant,
      lang: i18n.language.startsWith('de') ? 'de' : 'en',
      ...(variant === 'full' && json ? { format: 'json' } : {}),
      ...(variant === 'redacted' && narrative ? { narrative: 'true' } : {}),
      ...(variant === 'insurance' && recipient.trim() ? { recipient: recipient.trim() } : {}),
      ...(note.trim() ? { note: note.trim() } : {}),
    });
    const response = await fetch(url, { credentials: 'include', headers: { 'x-forga': '1' } });
    if (!response.ok) throw new ApiError(response.status, await response.json().catch(() => undefined));
    await saveAs(response);
  }, { success: t('export.done'), onSuccess: onClose });

  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('export.title')}
      size="lg"
      actions={
        <Group justify="flex-end">
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button loading={download.isPending} onClick={() => download.mutate(undefined)}>{variant === 'full' && json ? t('export.createJson') : t('export.create')}</Button>
        </Group>
      }
    >
      <Stack>
        <Radio.Group value={variant} onChange={(v) => setVariant(v as ReportExportVariant)} label={t('export.variant')}>
          <Stack gap="xs" mt="xs">
            {VARIANTS.map((v) => <Radio key={v} value={v} label={t(`export.variants.${v}`)} description={t(`export.hints.${v}`)} />)}
          </Stack>
        </Radio.Group>
        {variant === 'full' && <Checkbox label={t('export.json')} description={t('export.jsonHint')} checked={json} onChange={(e) => setJson(e.currentTarget.checked)} />}
        {variant === 'redacted' && <Checkbox label={t('export.narrative')} description={t('export.narrativeHint')} checked={narrative} onChange={(e) => setNarrative(e.currentTarget.checked)} />}
        {variant === 'insurance' && <TextInput label={t('export.recipient')} description={t('export.recipientHint')} value={recipient} onChange={(e) => setRecipient(e.currentTarget.value)} maxLength={200} />}
        <Textarea label={t('export.note')} description={t('export.noteHint')} value={note} onChange={(e) => setNote(e.currentTarget.value)} maxLength={200} autosize minRows={1} maxRows={3} />
        <Text size="xs" c="dimmed">{t('export.logged')}</Text>
      </Stack>
    </ResponsiveDialog>
  );
}
