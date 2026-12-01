import { Button, Chip, Group, Select, Stack, Text, TextInput } from '@mantine/core';
import { useEffect, useMemo, useState } from 'react';
import { useNavigate, useSearchParams } from 'react-router';
import type { Incident, ReportStatus } from '@forga/incidents-contracts';
import { can, formatDateTime, useSession, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, matchesSearch, Notice, PageHeader, ResetFilters } from '@forga/web-ui';
import { type IncidentFilter, READ, RELEASE, useDepartments, useIncidents, useNames, WRITE } from '../api';
import { CreateIncidentDialog } from './CreateIncidentDialog';
import { DepartmentBadge, incidentStatus, keywordLabel, locationLabel, ReportStatusBadge } from '../parts';

type View = 'all' | 'mine' | 'draft' | 'review' | 'released' | 'withoutStatistics';

const VIEWS: View[] = ['all', 'mine', 'draft', 'review', 'released', 'withoutStatistics'];
const STATUS_OF_VIEW: Partial<Record<View, ReportStatus>> = { draft: 'draft', review: 'review' };

/**
 * Incidents of the chosen year with their reports; search over number, keyword and location.
 * `?view=…&year=…` opens a view directly, e.g. the incidents without statistics from the annual statistics.
 */
export function IncidentsPage() {
  const { t, i18n } = useTranslation('incidents');
  const navigate = useNavigate();
  const session = useSession().data;
  const names = useNames();
  const [params, setParams] = useSearchParams();
  const [thisYear] = useState(() => String(new Date().getFullYear()));
  // The filters stay when the user opens a report and comes back; `?view=` and `?year=` (links from elsewhere) win.
  const [filters, setFilters, resetFilters, filtersChanged] = useStoredFilters('incidents.list', { view: 'all' as View, year: thisYear, departmentId: null as string | null, query: '' });
  useEffect(() => {
    const linked = params.get('view');
    const linkedYear = params.get('year');
    if (!VIEWS.includes(linked as View) && !linkedYear) return;
    setFilters({ ...(VIEWS.includes(linked as View) ? { view: linked as View } : {}), ...(linkedYear ? { year: linkedYear } : {}) });
    // Taken over once: coming back later must show the filters as they were left.
    setParams({}, { replace: true });
  }, [params, setFilters, setParams]);
  const { view, year, departmentId, query } = filters;
  const setView = (value: View) => setFilters({ view: value });
  const setYear = (value: string) => setFilters({ year: value });
  const setDepartmentId = (value: string | null) => setFilters({ departmentId: value });
  const setQuery = (value: string) => setFilters({ query: value });
  const [creating, setCreating] = useState(false);
  const filter: IncidentFilter = {
    from: `${year}-01-01`,
    to: `${year}-12-31`,
    departmentId: departmentId ?? undefined,
    status: STATUS_OF_VIEW[view],
    mine: view === 'mine',
    withoutStatistics: view === 'withoutStatistics',
  };
  const { data: incidents = [], isLoading } = useIncidents(filter);
  // Only for the annual statistics: the incidents of the year whose statistics details are still missing.
  const statisticsRole = can(session, 'incidents.statistics');
  const { data: missingStatistics = [] } = useIncidents({ from: `${year}-01-01`, to: `${year}-12-31`, withoutStatistics: true }, statisticsRole);
  const writable = can(session, WRITE) || can(session, 'incidents.reports.release');

  const rows = useMemo(() => {
    const q = query.trim().toLowerCase();
    return incidents
      .filter((i) => view !== 'released' || i.reports.every((r) => r.status.startsWith('released')))
      .filter((i) => matchesSearch([i.dispatchNumber, i.alarmKeyword, i.alarmMessage, locationLabel(i)], q));
  }, [incidents, query, view]);
  const years = Array.from({ length: 4 }, (_, i) => String(Number(thisYear) - i));
  // All departments the user may read, not only those of the incidents already filtered.
  const { data: departments = [] } = useDepartments();
  const departmentOptions = departments
    .filter((d) => session?.permissions[RELEASE] === 'brigade' || can(session, READ, d.id))
    .map((d) => ({ value: d.id, label: d.name }));

  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('incidents.title') }]}
        title={t('incidents.title')}
        actions={writable && <Button onClick={() => setCreating(true)}>{t('incidents.create')}</Button>}
      />
      {missingStatistics.length > 0 && <Notice kind="warning" action={<Button size="xs" variant="outline" onClick={() => setView('withoutStatistics')}>{t('incidents.views.withoutStatistics')}</Button>}>{t('incidents.statisticsMissing')}</Notice>}
      <Chip.Group value={view} onChange={(value) => setView(value as View)}>
        <Group gap="xs">
          {VIEWS.map((v) => (
            <Chip key={v} value={v} radius="xs">{t(`incidents.views.${v}`)}</Chip>
          ))}
        </Group>
      </Chip.Group>
      {filtersChanged && <Group justify="flex-end"><ResetFilters changed={filtersChanged} onReset={resetFilters} /></Group>}
      <Group grow align="end">
        <TextInput type="search" label={t('incidents.search')} placeholder={t('incidents.searchPlaceholder')} value={query} onChange={(e) => setQuery(e.currentTarget.value)} />
        <Select label={t('incidents.year')} data={years} value={year} onChange={(value) => setYear(value ?? year)} allowDeselect={false} />
        <Select label={t('fields.department')} placeholder={t('incidents.allDepartments')} data={departmentOptions} value={departmentId} onChange={setDepartmentId} clearable />
      </Group>
      <DataTable<Incident>
        rows={rows}
        rowKey={(i) => i.id}
        onRowClick={(i) => navigate(`/incidents/incidents/${i.id}`)}
        empty={isLoading ? t('loading') : t('incidents.empty')}
        columns={[
          {
            key: 'keyword',
            header: t('fields.keyword'),
            render: (i) => (
              <>
                <Text fw={700} size="sm" c="brand">{keywordLabel(i)}</Text>
                <Text size="xs" c="dimmed">{i.dispatchNumber}</Text>
              </>
            ),
          },
          { key: 'alarm', header: t('fields.alarmedAt'), render: (i) => formatDateTime(i.alarmedAt, i18n.language) },
          { key: 'location', header: t('fields.location'), render: (i) => locationLabel(i) },
          {
            key: 'reports',
            header: t('incidents.reports'),
            render: (i) => (
              <Group gap={4}>
                {i.reports.map((r) => <DepartmentBadge key={r.id} name={names.owner(r)} primary={r.primary} unit={Boolean(r.unit)} />)}
              </Group>
            ),
          },
          {
            key: 'status',
            header: t('fields.status'),
            render: (i) => {
              const status = incidentStatus(i);
              return status && <ReportStatusBadge status={status} locked={i.reports.length > 0 && i.reports.every((r) => r.locked)} />;
            },
          },
        ]}
      />
      <Text size="xs" c="dimmed">{t('incidents.legend', { count: rows.length })}</Text>
      {creating && <CreateIncidentDialog opened onClose={() => setCreating(false)} />}
    </Stack>
  );
}
