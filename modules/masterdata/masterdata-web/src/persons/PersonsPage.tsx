import { Button, Chip, Group, MultiSelect, Stack, Text, TextInput } from '@mantine/core';
import { useEffect, useMemo } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router';
import type { PersonSummary } from '@forga/masterdata-contracts';
import { can, useSession, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, matchesSearch, PageHeader, SavedFilters, StatusBadge, type Tone } from '@forga/web-ui';
import { READ, useCatalog, useCatalogNames, useDepartments, useGroups, useMyGroups, usePersons, WRITE } from '../api';
import { HonorCertificatesDialog } from './HonorCertificatesDialog';

const STATUSES = ['active', 'probation', 'youth', 'veterans', 'passive', 'left'] as const;
type Status = (typeof STATUSES)[number];

export const STATUS_TONES: Record<PersonSummary['status'], Tone> = {
  active: 'done',
  probation: 'warning',
  passive: 'neutral',
  youth: 'highlight',
  veterans: 'neutral',
  left: 'neutral',
};

/**
 * Persons with search and filters by status, department, qualification and rank; each filter takes several values
 * (any of them matches). The departments start with the own ones.
 */
export function PersonsPage() {
  const { t, i18n } = useTranslation('masterdata');
  const navigate = useNavigate();
  const session = useSession().data;
  // `?q=` (e.g. from the global search) searches all departments and statuses except those who left.
  const [search, setSearchParams] = useSearchParams();
  const initialQuery = search.get('q') ?? '';
  // The filters stay when the user opens a person and comes back; a search from outside (`?q=`) starts a new search.
  const { data: departments = [] } = useDepartments();
  const [filters, setFilters, resetFilters, filtersChanged, applyFilters] = useStoredFilters('masterdata.persons', { statuses: ['active'] as Status[], query: '', chosenDepartments: null as string[] | null, groupIds: [] as string[], qualifications: [] as string[], ranks: [] as string[], certificates: false }, () => ({ statuses: (v) => v.every((s) => (STATUSES as readonly string[]).includes(s)), chosenDepartments: (v) => v === null || departments.length === 0 || v.every((id) => departments.some((d) => d.id === id)) }));
  useEffect(() => {
    if (!initialQuery) return;
    setFilters({ statuses: STATUSES.filter((s) => s !== 'left'), query: initialQuery, chosenDepartments: [], groupIds: [], qualifications: [], ranks: [], certificates: false });
    // Taken over once: coming back later must show the filters as they were left, not search again.
    setSearchParams({}, { replace: true });
  }, [initialQuery, setFilters, setSearchParams]);
  const { statuses, query, chosenDepartments, groupIds, qualifications, ranks, certificates } = filters;
  const setStatuses = (value: Status[]) => setFilters({ statuses: value });
  const setQuery = (value: string) => setFilters({ query: value });
  const setDepartmentIds = (value: string[] | null) => setFilters({ chosenDepartments: value });
  const setGroupIds = (value: string[]) => setFilters({ groupIds: value });
  const setQualifications = (value: string[]) => setFilters({ qualifications: value });
  const setRanks = (value: string[]) => setFilters({ ranks: value });
  const setCertificates = (value: boolean) => setFilters({ certificates: value });
  const { data: groups = [] } = useGroups();
  const { data: myGroups = [] } = useMyGroups();
  const { data: persons = [], isLoading } = usePersons(undefined, { includeLeft: true });

  // Until the user chooses: the own departments (of the own person, otherwise those the user may read persons in).
  const ownDepartments = useMemo(() => {
    const own = persons.find((p) => p.id === session?.user.personId)?.departmentIds;
    const grant = session?.permissions[READ];
    return own?.length ? own : Array.isArray(grant) ? grant : [];
  }, [persons, session]);
  const departmentIds = chosenDepartments ?? ownDepartments;
  const { data: qualificationEntries = [] } = useCatalog('qualification');
  const { data: rankEntries = [] } = useCatalog('rank');
  const rankName = useCatalogNames('rank');
  const qualificationName = useCatalogNames('qualification');
  const department = (id: string | null) => departments.find((d) => d.id === id)?.shortName ?? '';
  const name = (entry: { name: { de: string; en: string } }) => (i18n.language === 'en' ? entry.name.en : entry.name.de);

  // The rows and, per filter, what it still offers: the values among the persons that fit all the other filters.
  const { rows, offered } = useMemo(() => {
    const q = query.trim().toLowerCase();
    const fits = (skip: string) => (p: (typeof persons)[number]) =>
      (!statuses.length || statuses.includes(p.status)) &&
      (skip === 'department' || !departmentIds.length || p.departmentIds.some((d) => departmentIds.includes(d))) &&
      matchesSearch([p.firstName, p.lastName, p.personnelNumber, p.email, p.phoneMobile], q) &&
      (skip === 'qualification' || !qualifications.length || p.qualifications.some((x) => qualifications.includes(x))) &&
      (skip === 'rank' || !ranks.length || (p.rank !== null && ranks.includes(p.rank))) &&
      (skip === 'group' || !groupIds.length || groups.some((g) => groupIds.includes(g.id) && (g.memberIds.includes(p.id) || g.leaderId === p.id)));
    const gather = (skip: string, chosen: string[], values: (p: (typeof persons)[number]) => (string | null)[]) => {
      const found = new Set(chosen);
      for (const p of persons.filter(fits(skip))) for (const v of values(p)) if (v) found.add(v);
      return found;
    };
    return {
      rows: persons.filter(fits('')),
      offered: {
        departments: gather('department', departmentIds, (p) => p.departmentIds),
        qualifications: gather('qualification', qualifications, (p) => p.qualifications),
        ranks: gather('rank', ranks, (p) => [p.rank]),
        groups: new Set([...groupIds, ...groups.filter((g) => persons.filter(fits('group')).some((p) => g.memberIds.includes(p.id) || g.leaderId === p.id)).map((g) => g.id)]),
      },
    };
  }, [persons, statuses, departmentIds, query, qualifications, ranks, groupIds, groups]);
  // "Meine Gruppe": the groups the user leads, in all departments and statuses except those who left.
  const mine = myGroups.length > 0 && groupIds.length === myGroups.length && myGroups.every((g) => groupIds.includes(g.id));
  const showMine = () => {
    setGroupIds(myGroups.map((g) => g.id));
    setDepartmentIds([]);
    setStatuses(STATUSES.filter((s) => s !== 'left'));
  };

  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('persons.title') }]}
        title={t('persons.title')}
        actions={
          <Group>
            <Button component={Link} to="/lists" variant="default">{t('persons.lists')}</Button>
            {can(session, WRITE) && <Button variant="default" onClick={() => setCertificates(true)}>{t('certificates.open')}</Button>}
            {can(session, WRITE) && <Button component={Link} to="/masterdata/persons/new">{t('persons.create')}</Button>}
          </Group>
        }
      />
      <Chip.Group multiple value={statuses} onChange={(v) => setStatuses(v as Status[])}>
        <Group gap="xs">
          {STATUSES.map((v) => (
            <Chip key={v} value={v} radius="xs">{t(`persons.views.${v}`)}</Chip>
          ))}
          <Button variant="subtle" size="compact-sm" onClick={() => setStatuses(statuses.length === STATUSES.length ? ['active'] : [...STATUSES])}>
            {statuses.length === STATUSES.length ? t('persons.views.reset') : t('persons.views.all')}
          </Button>
          {myGroups.length > 0 && (
            <Button variant={mine ? 'filled' : 'outline'} size="compact-sm" onClick={() => (mine ? setGroupIds([]) : showMine())}>
              {t('persons.myGroup')}
            </Button>
          )}
        </Group>
      </Chip.Group>
      <Group justify="flex-end"><SavedFilters pageKey="masterdata.persons" values={filters} changed={filtersChanged} onReset={resetFilters} onApply={applyFilters} /></Group>
      <Group grow align="end">
        <TextInput type="search" label={t('persons.search')} placeholder={t('persons.searchPlaceholder')} value={query} onChange={(e) => setQuery(e.currentTarget.value)} />
        <MultiSelect label={t('persons.department')} placeholder={departmentIds.length ? undefined : t('persons.allDepartments')} data={departments.filter((d) => offered.departments.has(d.id)).map((d) => ({ value: d.id, label: d.name }))} value={departmentIds} onChange={setDepartmentIds} clearable searchable />
        <MultiSelect label={t('persons.qualification')} placeholder={qualifications.length ? undefined : t('persons.all')} data={qualificationEntries.filter((q) => offered.qualifications.has(q.key)).map((q) => ({ value: q.key, label: name(q) }))} value={qualifications} onChange={setQualifications} clearable searchable />
        <MultiSelect label={t('persons.rank')} placeholder={ranks.length ? undefined : t('persons.all')} data={rankEntries.filter((r) => offered.ranks.has(r.key)).map((r) => ({ value: r.key, label: name(r) }))} value={ranks} onChange={setRanks} clearable searchable />
        {groups.length > 0 && (
          <MultiSelect
            label={t('persons.group')}
            placeholder={groupIds.length ? undefined : t('persons.all')}
            data={groups.filter((g) => offered.groups.has(g.id)).map((g) => ({ value: g.id, label: `${g.name} (${departments.find((d) => d.id === g.departmentId)?.shortName ?? ''})` }))}
            value={groupIds}
            onChange={setGroupIds}
            clearable
            searchable
          />
        )}
      </Group>
      <DataTable<PersonSummary>
        // The table shows mobile numbers: its Excel export only with the permission for contact lists (L11).
        exportable={can(session, 'masterdata.lists.contact')}
        rows={rows}
        rowKey={(p) => p.id}
        onRowClick={(p) => !p.restricted && navigate(`/masterdata/persons/${p.id}`)}
        empty={isLoading ? t('loading') : t('persons.empty')}
        columns={[
          {
            key: 'name',
            header: t('persons.name'),
            render: (p) => (
              <>
                <Text fw={700} size="sm" c={p.restricted ? undefined : 'brand'}>{p.lastName}, {p.firstName}</Text>
                {p.personnelNumber && <Text size="xs" c="dimmed">{t('persons.number', { number: p.personnelNumber })}</Text>}
                {p.restricted && <Text size="xs" c="dimmed">{t('persons.restricted')}</Text>}
              </>
            ),
          },
          { key: 'department', header: t('persons.department'), render: (p) => department(p.primaryDepartmentId) },
          { key: 'rank', header: t('persons.rank'), render: (p) => rankName(p.rank, i18n.language) },
          { key: 'mobile', header: t('person.phoneMobile'), render: (p) => p.phoneMobile },
          {
            key: 'qualifications',
            header: t('persons.qualifications'),
            render: (p) => (
              <Group gap={4}>
                {p.qualifications.filter((q) => ['breathing-apparatus', 'machinist', 'group-leader', 'platoon-leader'].includes(q)).map((q) => <StatusBadge key={q}>{qualificationName(q, i18n.language)}</StatusBadge>)}
              </Group>
            ),
          },
          { key: 'status', header: t('persons.status'), render: (p) => <StatusBadge tone={STATUS_TONES[p.status]}>{t(`status.${p.status}`)}</StatusBadge> },
        ]}
      />
      <Text size="xs" c="dimmed">{t('persons.count', { count: rows.length })}</Text>
      {certificates && <HonorCertificatesDialog onClose={() => setCertificates(false)} />}
    </Stack>
  );
}
