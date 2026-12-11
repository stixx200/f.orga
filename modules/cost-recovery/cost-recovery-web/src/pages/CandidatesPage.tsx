import { ActionIcon, Anchor, Button, Group, Menu, Select, SegmentedControl, Stack, Text } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { IconFileDescription } from '@tabler/icons-react';
import { useState } from 'react';
import { Link, useNavigate } from 'react-router';
import { type Candidate, CostRecoverySettings, missingConfiguration, type Notice } from '@forga/cost-recovery-contracts';
import { can, formatDateTime, send, useLocalized, useSession, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, Notice as Hint, PageHeader, ResponsiveDialog, SavedFilters, StatusBadge, useAction } from '@forga/web-ui';
import { keys, SETTINGS, useCandidates, useCostSettings, useOffenseName, WRITE } from '../api';
import { NoticeStatusBadge, ReasonField } from '../parts';
import { IncidentSummary } from './IncidentSummary';

type Filter = 'todo' | 'withNotice' | 'declined' | 'all';

const matches = (filter: Filter, c: Candidate) => {
  if (filter === 'all') return true;
  if (filter === 'withNotice') return Boolean(c.noticeId);
  if (filter === 'declined') return c.assessment === 'declined' && !c.noticeId;
  return !c.noticeId && c.assessment !== 'declined';
};

/**
 * Creating a notice: whoever creates it assesses the incident as chargeable, with the reason (ready-made or own text) and
 * the legal ground (preselected with the suggestion).
 */
function CreateDialog({ candidate, onClose }: { candidate: Candidate; onClose: () => void }) {
  const { t } = useTranslation('cost-recovery');
  const localized = useLocalized();
  const navigate = useNavigate();
  const { data: settings } = useCostSettings();
  const [reason, setReason] = useState(candidate.chargeableReason);
  const [offenseKey, setOffenseKey] = useState<string | null>(candidate.suggestedOffense);
  const create = useAction(() => send<Notice>('POST', 'cost-recovery/notices', { incidentId: candidate.incidentId, chargeableReason: reason, offenseKey: offenseKey ?? '' }), {
    invalidate: [keys.all],
    onSuccess: (n) => navigate(`/cost-recovery/notices/${n.id}`),
  });
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('candidates.dialog.title')}
      actions={<Button loading={create.isPending} disabled={!reason.trim()} onClick={() => create.mutate(undefined)}>{t('candidates.create')}</Button>}
    >
      <Text size="sm" fw={700}>{candidate.alarmKeyword} · {candidate.dispatchNumber}</Text>
      <Text size="xs" c="dimmed">{t('candidates.dialog.hint')}</Text>
      <ReasonField value={reason} onChange={setReason} autoFocus />
      <Select
        label={t('candidates.dialog.offense')}
        description={t('candidates.dialog.offenseHint')}
        data={(settings?.offenses ?? []).map((o) => ({ value: o.key, label: `${localized(o.name)} (${o.legalBasis})` }))}
        value={offenseKey}
        onChange={setOffenseKey}
        clearable
      />
    </ResponsiveDialog>
  );
}

/** Incidents released for billing: the worklist of whoever prepares notices; the assessment as chargeable is made when creating the notice. */
export function CandidatesPage() {
  const { t, i18n } = useTranslation('cost-recovery');
  const navigate = useNavigate();
  const session = useSession().data;
  const offense = useOffenseName();
  const { data: settings, isSuccess } = useCostSettings();
  const [year] = useState(() => new Date().getFullYear());
  // Kept while the user opens an incident and comes back (per browser tab, see `useStoredFilters`).
  const [filters, patchFilters, resetFilters, filtersChanged, applyFilters] = useStoredFilters<{ from: string | null; to: string | null; filter: Filter }>('cost-recovery.candidates', {
    from: `${year - 1}-01-01`,
    to: `${year}-12-31`,
    filter: 'todo',
  });
  const [creating, setCreating] = useState<Candidate | null>(null);
  const [summary, setSummary] = useState<string | null>(null);
  const { from, to, filter } = filters;
  const { data = [], isLoading } = useCandidates({ from: from ?? undefined, to: to ?? undefined });
  const missing = isSuccess ? missingConfiguration(CostRecoverySettings.parse(settings ?? {})) : [];
  const decline = useAction((incidentId: string) => send('PUT', `cost-recovery/incidents/${incidentId}/assessment`, { chargeable: false }), { invalidate: [keys.all], success: t('candidates.declineSaved') });
  const rows = data.filter((c) => matches(filter, c));
  return (
    <Stack gap="lg">
      <PageHeader breadcrumbs={[{ label: t('module') }, { label: t('candidates.title') }]} title={t('candidates.title')} subtitle={t('candidates.subtitle')} />
      {missing.length > 0 && (
        <Hint kind="warning" action={can(session, SETTINGS) ? <Button component={Link} to="/cost-recovery/settings" size="xs" variant="default">{t('candidates.toSettings')}</Button> : undefined}>
          {t('settings.missing', { parts: missing.map((p) => t(`settings.parts.${p}`)).join(', ') })}
        </Hint>
      )}
      <Group align="flex-end">
        <DateInput label={t('candidates.from')} value={from} onChange={(v) => patchFilters({ from: v })} valueFormat="DD.MM.YYYY" />
        <DateInput label={t('candidates.to')} value={to} onChange={(v) => patchFilters({ to: v })} valueFormat="DD.MM.YYYY" />
        <SegmentedControl
          aria-label={t('candidates.filter')}
          value={filter}
          onChange={(v) => patchFilters({ filter: v as Filter })}
          data={(['todo', 'withNotice', 'declined', 'all'] as const).map((f) => ({ value: f, label: t(`candidates.filters.${f}`) }))}
        />
        <SavedFilters pageKey="cost-recovery.candidates" values={filters} changed={filtersChanged} onReset={resetFilters} onApply={applyFilters} />
      </Group>
      <DataTable<Candidate>
        rows={rows}
        rowKey={(c) => c.incidentId}
        empty={isLoading ? t('loading') : t('candidates.empty')}
        columns={[
          { key: 'date', header: t('fields.alarmedAt'), render: (c) => formatDateTime(c.alarmedAt, i18n.language) },
          {
            key: 'incident',
            header: t('fields.incident'),
            render: (c) => (
              <>
                <Group gap={6} wrap="nowrap">
                  <Anchor component={Link} to={`/incidents/incidents/${c.incidentId}`} size="sm" fw={700}>{c.alarmKeyword} · {c.dispatchNumber}</Anchor>
                  <ActionIcon variant="subtle" size="sm" aria-label={t('summary.button')} title={t('summary.button')} onClick={() => setSummary(c.incidentId)}>
                    <IconFileDescription size={16} />
                  </ActionIcon>
                </Group>
                <Text size="xs" c="dimmed">{[c.object, c.location].filter(Boolean).join(' · ')}</Text>
              </>
            ),
          },
          {
            key: 'assessment',
            header: t('candidates.assessment'),
            render: (c) => (
              <>
                <StatusBadge tone={c.assessment === 'chargeable' ? 'primary' : c.assessment === 'declined' ? 'neutral' : 'warning'}>
                  {c.assessment === 'chargeable' ? t('candidates.chargeable') : c.assessment === 'declined' ? t('candidates.declined') : t('candidates.notAssessed')}
                </StatusBadge>
                {c.chargeableReason && <Text size="xs">{c.chargeableReason}</Text>}
              </>
            ),
          },
          { key: 'offense', header: t('fields.offense'), render: (c) => offense(c.suggestedOffense) },
          { key: 'released', header: t('candidates.report'), render: (c) => <StatusBadge tone={c.released ? 'done' : 'warning'}>{c.released ? t('candidates.released') : t('candidates.notReleased')}</StatusBadge> },
          {
            key: 'notice',
            header: t('candidates.notice'),
            align: 'right',
            render: (c) =>
              c.noticeId ? (
                <Group gap="xs" justify="flex-end"><NoticeStatusBadge status={c.noticeStatus!} /><Button size="compact-xs" variant="default" onClick={() => navigate(`/cost-recovery/notices/${c.noticeId}`)}>{t('candidates.open')}</Button></Group>
              ) : (
                can(session, WRITE) && (
                  <Group gap="xs" justify="flex-end" wrap="nowrap">
                    <Button size="compact-xs" disabled={missing.length > 0} onClick={() => setCreating(c)}>{t('candidates.create')}</Button>
                    {c.assessment !== 'declined' && (
                      <Menu position="bottom-end">
                        <Menu.Target><Button size="compact-xs" variant="default" aria-label={t('notice.more')}>…</Button></Menu.Target>
                        <Menu.Dropdown><Menu.Item disabled={decline.isPending} onClick={() => decline.mutate(c.incidentId)}>{t('candidates.decline')}</Menu.Item></Menu.Dropdown>
                      </Menu>
                    )}
                  </Group>
                )
              ),
          },
        ]}
      />
      {creating && <CreateDialog candidate={creating} onClose={() => setCreating(null)} />}
      {summary && <IncidentSummary incidentId={summary} opened onClose={() => setSummary(null)} />}
    </Stack>
  );
}
