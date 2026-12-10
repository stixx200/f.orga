import { Button, Group, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { formatDateTime, send, useTranslation } from '@forga/web-sdk';
import { Notice as Hint, Panel, useAction } from '@forga/web-ui';
import { keys, useAssessment } from '../api';
import { ReasonField } from '../parts';

/** Values of `setBy` that stem from the system, not from a person. */
const SYSTEM_NAMES: Record<string, string> = { 'Migration 0008': 'notice.assessment.systemNames.migration', Import: 'notice.assessment.systemNames.import' };

/**
 * Chargeability of the incident of a notice: reason (ready-made or own text). Whoever prepares the notice assesses it;
 * until the notice is in effect the reason can still be changed, afterwards it stays as it was.
 */
export function AssessmentPanel({ incidentId, editable }: { incidentId: string; editable: boolean }) {
  const { t, i18n } = useTranslation('cost-recovery');
  const { data } = useAssessment(incidentId);
  const [reason, setReason] = useState<string | null>(null);
  const save = useAction((value: string) => send('PUT', `cost-recovery/incidents/${incidentId}/assessment`, { chargeable: true, chargeableReason: value }), {
    success: t('notice.assessment.saved'),
    invalidate: [keys.all],
    onSuccess: () => setReason(null),
  });
  if (!data) return null;
  const canEdit = editable && !data.locked;
  const current = reason ?? data.reason;
  return (
    <Panel title={t('notice.assessment.title')}>
      <Stack gap="sm">
        {data.chargeable === null && <Text size="sm" c="dimmed">{t('notice.assessment.empty')}</Text>}
        {data.chargeable === false && <Text size="sm">{t('notice.assessment.declined')}</Text>}
        {canEdit ? (
          <>
            <ReasonField value={current} onChange={setReason} />
            <Group justify="flex-end">
              <Button loading={save.isPending} disabled={!current.trim() || (current === data.reason && data.chargeable === true)} onClick={() => save.mutate(current)}>{t('notice.assessment.save')}</Button>
            </Group>
          </>
        ) : (
          data.chargeable && <Text size="sm"><Text span c="dimmed">{t('notice.assessment.chargeable')}: </Text>{data.reason}</Text>
        )}
        {data.setBy && data.setAt && <Text size="xs" c="dimmed">{t('notice.assessment.by', { name: SYSTEM_NAMES[data.setBy] ? t(SYSTEM_NAMES[data.setBy]!) : data.setBy, at: formatDateTime(data.setAt, i18n.language) })}</Text>}
        {data.locked && editable && <Hint kind="info">{t('notice.assessment.locked')}</Hint>}
      </Stack>
    </Panel>
  );
}
