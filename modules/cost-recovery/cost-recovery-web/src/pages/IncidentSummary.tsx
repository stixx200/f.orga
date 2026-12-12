import { Anchor, Badge, Button, Group, Modal, Paper, SimpleGrid, Stack, Table, Text } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { Link } from 'react-router';
import type { NoticeIncident } from '@forga/cost-recovery-contracts';
import { api, formatDateTime, formatTime, useLocalized, useTranslation } from '@forga/web-sdk';
import { Notice as Hint } from '@forga/web-ui';
import { keys } from '../api';

/** Heading of a section: red and in capitals, so it is clear what stands where. */
function Heading({ children }: { children: React.ReactNode }) {
  return (
    <Text size="xs" fw={800} tt="uppercase" c="red.7" style={{ letterSpacing: '0.06em', borderBottom: '2px solid var(--mantine-color-red-2)', paddingBottom: 2 }}>
      {children}
    </Text>
  );
}

/** A labelled text of the report; nothing when it is empty. */
function Fact({ label, children }: { label: string; children: React.ReactNode }) {
  if (!children) return null;
  return (
    <div>
      <Text size="xs" c="red.7" fw={700}>{label}</Text>
      <Text size="sm" style={{ whiteSpace: 'pre-wrap' }}>{children}</Text>
    </div>
  );
}

/** A time with its caption, side by side with the others. */
function TimeCell({ label, value }: { label: string; value: string }) {
  return (
    <div>
      <Text size="xs" c="dimmed" fw={700}>{label}</Text>
      <Text size="md" fw={700}>{value}</Text>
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
 * actions, cause), the vehicles and all persons (with or without vehicle, standby included). The full incident with all reports and personnel opens from here.
 */
export function IncidentSummary({ incidentId, opened, onClose }: { incidentId: string; opened: boolean; onClose: () => void }) {
  const { t, i18n } = useTranslation('cost-recovery');
  const localized = useLocalized();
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

  type Report = NoticeIncident['reports'][number];
  /** One report: heading, times in a row, then the texts and (for the main report) the vehicles. */
  const section = (heading: string, r: Report, withVehicles: boolean) => {
    const span = minutesBetween(r.alarmedAt, r.returnedAt);
    return (
      <Stack gap="xs">
        <Heading>{heading}</Heading>
        <SimpleGrid cols={{ base: 2, xs: 4 }} spacing="xs">
          <TimeCell label={t('summary.alarm')} value={time(r.alarmedAt)} />
          <TimeCell label={t('summary.departed')} value={time(r.departedAt)} />
          <TimeCell label={t('summary.returned')} value={time(r.returnedAt)} />
          <TimeCell label={t('summary.durationLabel')} value={span !== null ? t('summary.duration', { minutes: span }) : '–'} />
        </SimpleGrid>
        <Fact label={t('incident.commander')}>{r.incidentCommander}</Fact>
        <Paper withBorder p="xs" bg="var(--mantine-color-gray-0)">
          <Stack gap="xs">
            <Fact label={t('incident.situation')}>{r.situation}</Fact>
            <Fact label={t('incident.actions')}>{r.actions}</Fact>
            <Fact label={t('incident.cause')}>{r.cause}</Fact>
          </Stack>
        </Paper>
        {withVehicles && r.vehicles.length > 0 && (
          <div>
            <Text size="xs" c="red.7" fw={700}>{t('incident.vehicles')}</Text>
            <Group gap="xs" mt={2}>
              {r.vehicles.map((v) => (
                <Badge key={v.vehicleId} variant="light" color="gray" size="lg" tt="none">{v.name} · {t('incident.crew', { count: v.crew })}</Badge>
              ))}
            </Group>
          </div>
        )}
        {r.personnel.length > 0 && (
          <div>
            <Text size="xs" c="red.7" fw={700}>{t('incident.personnel')} ({r.personnel.length})</Text>
            <Table fz="xs" withRowBorders={false} verticalSpacing={2} horizontalSpacing="xs">
              <Table.Tbody>
                {r.personnel.map((p, index) => (
                  <Table.Tr key={index}>
                    <Table.Td>{p.name}</Table.Td>
                    <Table.Td>{p.function ? localized(p.function) : ''}</Table.Td>
                    <Table.Td>{p.standby ? t('incident.standby') : p.vehicle || t('incident.withoutVehicle')}</Table.Td>
                    <Table.Td>{time(p.from)} – {time(p.to)}</Table.Td>
                  </Table.Tr>
                ))}
              </Table.Tbody>
            </Table>
          </div>
        )}
      </Stack>
    );
  };

  return (
    <Modal opened={opened} onClose={onClose} size="lg" title={incident ? t('incident.title', { number: incident.dispatchNumber }) : t('summary.title')}>
      {isLoading && <Text c="dimmed">{t('incident.loading')}</Text>}
      {error && <Hint kind="error">{t('incident.notAvailable')}</Hint>}
      {incident && (
        <Stack gap="md">
          <Stack gap="xs">
            <Heading>{t('summary.incident')}</Heading>
            <Text fw={700}>{incident.alarmKeyword}{incident.alarmMessage ? ` – ${incident.alarmMessage}` : ''}</Text>
            <Text size="sm">{formatDateTime(incident.alarmedAt, i18n.language)}{incident.location ? ` · ${incident.location}` : ''}</Text>
          </Stack>
          {main ? section(`${t('summary.mainReport')}: ${main.department} · ${t('incident.report', { number: main.number })}`, main, true) : <Text size="sm">{t('summary.noReport')}</Text>}
          {duty && duty !== main && section(t('summary.dutyReport'), duty, false)}
          {incident.notes && (
            <Stack gap="xs">
              <Heading>{t('incident.notes')}</Heading>
              <Text size="sm" style={{ whiteSpace: 'pre-wrap' }}>{incident.notes}</Text>
            </Stack>
          )}
          {others > 0 && <Text size="xs" c="dimmed">{t('summary.otherReports', { count: others })}</Text>}
          <Group justify="space-between">
            <Anchor component={Link} to={`/incidents/incidents/${incident.incidentId}`} size="sm">{t('incident.open')}</Anchor>
            <Button variant="default" size="xs" onClick={onClose}>{t('summary.close')}</Button>
          </Group>
        </Stack>
      )}
    </Modal>
  );
}
