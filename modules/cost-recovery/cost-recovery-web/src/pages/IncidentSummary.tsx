import { Anchor, Button, Group, Modal, Stack, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { Link } from 'react-router';
import type { NoticeIncident } from '@forga/cost-recovery-contracts';
import { api, formatDateTime, formatTime, useTranslation } from '@forga/web-sdk';
import { Notice as Hint } from '@forga/web-ui';
import { keys } from '../api';

function Fact({ label, children }: { label: string; children: React.ReactNode }) {
  if (!children) return null;
  return (
    <div>
      <Text size="xs" c="dimmed" fw={700}>{label}</Text>
      <Text size="sm" style={{ whiteSpace: 'pre-wrap' }}>{children}</Text>
    </div>
  );
}

/** Whole minutes between two ISO instants, `null` when one is not valid or the span is negative. */
function minutesBetween(from: string, to: string): number | null {
  const span = new Date(to).getTime() - new Date(from).getTime();
  return Number.isFinite(span) && span >= 0 ? Math.round(span / 60_000) : null;
}

/**
 * The essentials of an incident for deciding on a notice: alarm, place, the main report (times, commander, situation,
 * actions, cause) and the vehicles. The full incident with all reports and personnel opens from here.
 */
export function IncidentSummary({ incidentId, opened, onClose }: { incidentId: string; opened: boolean; onClose: () => void }) {
  const { t, i18n } = useTranslation('cost-recovery');
  const { data: incident, isLoading, error } = useQuery({
    queryKey: [...keys.all, 'incident-summary', incidentId],
    queryFn: () => api<NoticeIncident>(`cost-recovery/incidents/${incidentId}/summary`),
    enabled: opened,
  });
  const reports = incident?.reports ?? [];
  const duty = reports.find((r) => r.unit === 'duty-officer');
  const main = reports.find((r) => r.unit !== 'duty-officer') ?? reports[0];
  const others = reports.filter((r) => r !== main && r !== duty).length;
  const time = (value: string | null) => (value ? formatTime(value, i18n.language) : '–');
  const minutes = main ? minutesBetween(main.alarmedAt, main.returnedAt) : null;

  return (
    <Modal opened={opened} onClose={onClose} size="lg" title={incident ? t('incident.title', { number: incident.dispatchNumber }) : t('summary.title')}>
      {isLoading && <Text c="dimmed">{t('incident.loading')}</Text>}
      {error && <Hint kind="error">{t('incident.notAvailable')}</Hint>}
      {incident && (
        <Stack gap="sm">
          <div>
            <Text fw={700}>{incident.alarmKeyword}{incident.alarmMessage ? ` – ${incident.alarmMessage}` : ''}</Text>
            <Text size="sm">{formatDateTime(incident.alarmedAt, i18n.language)}{incident.location ? ` · ${incident.location}` : ''}</Text>
          </div>
          {main ? (
            <>
              <Text size="sm">
                {main.department} · {t('incident.report', { number: main.number })}
              </Text>
              <Text size="sm">
                {t('incident.times', { alarm: time(main.alarmedAt), departed: time(main.departedAt), returned: time(main.returnedAt) })}
                {minutes !== null ? ` · ${t('summary.duration', { minutes })}` : ''}
              </Text>
              <Fact label={t('incident.commander')}>{main.incidentCommander}</Fact>
              <Fact label={t('incident.situation')}>{main.situation}</Fact>
              <Fact label={t('incident.actions')}>{main.actions}</Fact>
              <Fact label={t('incident.cause')}>{main.cause}</Fact>
              <Fact label={t('incident.vehicles')}>{main.vehicles.map((v) => `${v.name} (${t('incident.crew', { count: v.crew })})`).join(', ')}</Fact>
              {others > 0 && <Text size="xs" c="dimmed">{t('summary.otherReports', { count: others })}</Text>}
            </>
          ) : (
            <Text size="sm">{t('summary.noReport')}</Text>
          )}
          {duty && duty !== main && (
            <Stack gap="xs" pt="sm" style={{ borderTop: '1px solid var(--mantine-color-gray-3)' }}>
              <Text size="sm" fw={700}>{t('summary.dutyReport')}</Text>
              <Text size="sm">{t('incident.times', { alarm: time(duty.alarmedAt), departed: time(duty.departedAt), returned: time(duty.returnedAt) })}</Text>
              <Fact label={t('incident.commander')}>{duty.incidentCommander}</Fact>
              <Fact label={t('incident.situation')}>{duty.situation}</Fact>
              <Fact label={t('incident.actions')}>{duty.actions}</Fact>
              <Fact label={t('incident.cause')}>{duty.cause}</Fact>
            </Stack>
          )}
          <Fact label={t('incident.notes')}>{incident.notes}</Fact>
          <Group justify="space-between" mt="xs">
            <Anchor component={Link} to={`/incidents/incidents/${incident.incidentId}`} size="sm">{t('incident.open')}</Anchor>
            <Button variant="default" size="xs" onClick={onClose}>{t('summary.close')}</Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
