import { Anchor, Button, Group, Stack, Text } from '@mantine/core';
import { Link } from 'react-router';
import { formatMoney, useTranslation } from '@forga/web-sdk';
import { Panel } from '@forga/web-ui';
import { useAssessment, useIncidentNotices, useOffenseName } from '../api';
import { NoticeStatusBadge } from '../parts';

/**
 * Card "Kostenersatz" on the incident (extension point `incidents.incident.sections`, for readers of notices): shows the
 * assessment made in cost recovery (chargeable with reason, legal ground) and the notices of the incident. The
 * assessment is made when the notice is created, not on the incident.
 */
export function OffenseSection({ incidentId }: { incidentId?: unknown }) {
  const { t, i18n } = useTranslation('cost-recovery');
  const id = String(incidentId);
  const offense = useOffenseName();
  const { data } = useAssessment(id);
  const { data: notices = [] } = useIncidentNotices(id, true);
  if (!data || (data.chargeable === null && !notices.length)) return null;
  return (
    <Panel title={t('offense.title')}>
      <Stack gap="sm">
        {data.chargeable === true && (
          <Stack gap={2}>
            <Text size="sm"><Text span c="dimmed">{t('offense.chargeable')}: </Text>{data.reason || '–'}</Text>
            {data.offenseKey && <Text size="sm"><Text span c="dimmed">{t('offense.label')}: </Text>{offense(data.offenseKey)}</Text>}
          </Stack>
        )}
        {data.chargeable === false && <Text size="sm">{t('offense.declined')}</Text>}
        {data.chargeable === null && <Text size="sm" c="dimmed">{t('offense.notAssessed')}</Text>}
        {notices.length > 0 && (
          <Stack gap={4}>
            <Text size="sm" fw={700}>{t('offense.notices')}</Text>
            {notices.map((n) => (
              <Group key={n.id} gap="xs">
                <Anchor component={Link} to={`/cost-recovery/notices/${n.id}`} size="sm" fw={700}>{n.number}</Anchor>
                <NoticeStatusBadge status={n.status} />
                <Text size="sm" c="dimmed">{formatMoney(n.total, i18n.language)}</Text>
              </Group>
            ))}
          </Stack>
        )}
        {data.chargeable === null && <Button component={Link} to="/cost-recovery/candidates" size="xs" variant="default" w="fit-content">{t('offense.toBilling')}</Button>}
      </Stack>
    </Panel>
  );
}
