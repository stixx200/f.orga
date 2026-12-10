import { Button, Checkbox, Group, Select, Stack, Switch, Text, TextInput } from '@mantine/core';
import { IconSearch } from '@tabler/icons-react';
import { useState } from 'react';
import { useNavigate } from 'react-router';
import type { Notice, NoticeStatus } from '@forga/cost-recovery-contracts';
import { formatDate, formatMoney, useStoredFilters, useTranslation } from '@forga/web-sdk';
import { DataTable, HeaderCheckbox, PageHeader, SavedFilters } from '@forga/web-ui';
import { type ListFilter, useNotices, useOffenseName } from '../api';
import { HandoverExportDialog } from './HandoverExportDialog';
import { NoticeStatusBadge } from '../parts';

const STATUSES: NoticeStatus[] = ['draft', 'review', 'issued', 'handed-over', 'paid', 'objection', 'cancelled', 'amended', 'discarded'];

/** Notices with search, status and overdue filter; export and handover to the treasury of the selected notices. */
export function NoticesPage() {
  const { t, i18n } = useTranslation('cost-recovery');
  const navigate = useNavigate();
  const offense = useOffenseName();
  const [thisYear] = useState(() => new Date().getFullYear());
  const [filters, setFilters, resetFilters, filtersChanged, applyFilters] = useStoredFilters('cost-recovery.notices', { year: String(thisYear) as string | null, status: null as string | null, q: '', overdue: false, refund: false }, { status: (v) => v === null || STATUSES.includes(v as NoticeStatus), year: (v) => v === null || /^\d{4}$/.test(v) });
  const { year, status, q, overdue, refund } = filters;
  const setYear = (value: string | null) => setFilters({ year: value });
  const setStatus = (value: string | null) => setFilters({ status: value });
  const setQ = (value: string) => setFilters({ q: value });
  const setOverdue = (value: boolean) => setFilters({ overdue: value });
  const setRefund = (value: boolean) => setFilters({ refund: value });
  const [confirm, setConfirm] = useState(false);
  const filter: ListFilter = { year: year ? Number(year) : undefined, status: status ?? undefined, q: q.trim() || undefined, overdue: overdue ? 'true' : undefined, refund: refund ? 'true' : undefined };
  const { data = [], isLoading } = useNotices(filter);
  // Chosen notices (only the shown ones count, so a changed filter cannot export hidden ones).
  const [selection, setSelection] = useState<Set<string>>(() => new Set());
  const chosen = data.filter((n) => selection.has(n.id)).map((n) => n.id);
  const allChosen = data.length > 0 && chosen.length === data.length;
  const toggle = (id: string, checked: boolean) =>
    setSelection((s) => {
      const next = new Set(s);
      if (checked) next.add(id);
      else next.delete(id);
      return next;
    });
  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('notices.title') }]}
        title={t('notices.title')}
        actions={
          <Group gap="sm">
            <Button disabled={!chosen.length} onClick={() => setConfirm(true)}>{t('notices.export')}</Button>
          </Group>
        }
      />
      <Group align="end">
        <TextInput label={t('notices.search')} placeholder={t('notices.searchHint')} leftSection={<IconSearch size={16} />} value={q} onChange={(e) => setQ(e.currentTarget.value)} w={280} />
        <Select label={t('notices.year')} placeholder={t('notices.all')} data={[0, 1, 2, 3].map((n) => String(thisYear - n))} value={year} onChange={setYear} clearable w={120} />
        <Select label={t('fields.status')} placeholder={t('notices.all')} data={STATUSES.map((s) => ({ value: s, label: t(`status.${s}`) }))} value={status} onChange={setStatus} clearable />
        <Switch label={t('notices.onlyOverdue')} checked={overdue} onChange={(e) => setOverdue(e.currentTarget.checked)} mb={8} />
        <Switch label={t('notices.onlyRefund')} checked={refund} onChange={(e) => setRefund(e.currentTarget.checked)} mb={8} />
        <SavedFilters pageKey="cost-recovery.notices" values={filters} changed={filtersChanged} onReset={resetFilters} onApply={applyFilters} />
      </Group>
      <Group gap="md">
        <Text size="sm" c="dimmed">{chosen.length ? t('notices.selected', { count: chosen.length }) : t('notices.selectHint')}</Text>
        {chosen.length > 0 && <Button variant="subtle" size="compact-sm" onClick={() => setSelection(new Set())}>{t('notices.clearSelection')}</Button>}
      </Group>
      <DataTable<Notice>
        rows={data}
        rowKey={(n) => n.id}
        onRowClick={(n) => navigate(`/cost-recovery/notices/${n.id}`)}
        empty={isLoading ? t('loading') : t('notices.empty')}
        columns={[
          {
            key: 'select',
            header: '',
            width: 40,
            heading: (
              <HeaderCheckbox
                label={t('notices.selectAll')}
                checked={allChosen}
                indeterminate={chosen.length > 0 && !allChosen}
                disabled={!data.length}
                onChange={(checked) => setSelection(checked ? new Set(data.map((n) => n.id)) : new Set())}
              />
            ),
            render: (n) => (
              // The checkbox does not open the notice like a click on the row.
              <Checkbox aria-label={t('notices.select')} checked={selection.has(n.id)} onClick={(e) => e.stopPropagation()} onChange={(e) => toggle(n.id, e.currentTarget.checked)} />
            ),
          },
          { key: 'number', header: t('fields.number'), render: (n) => <Text size="sm" fw={700} c="brand">{n.number}</Text> },
          { key: 'incident', header: t('fields.incident'), render: (n) => <><Text size="sm">{n.alarmKeyword} · {n.dispatchNumber}</Text><Text size="xs" c="dimmed">{formatDate(n.alarmedAt, i18n.language)} · {offense(n.offenseKey)}</Text></> },
          { key: 'debtors', header: t('fields.debtors'), render: (n) => n.debtors.map((d) => d.name).join('; ') },
          { key: 'total', header: t('fields.total'), align: 'right', render: (n) => formatMoney(n.total, i18n.language) },
          { key: 'open', header: t('fields.balance'), align: 'right', render: (n) => (n.issuedAt ? <Text size="sm" c={n.balance < 0 ? 'red.8' : undefined}>{formatMoney(n.balance, i18n.language)}</Text> : '') },
          { key: 'due', header: t('fields.dueOn'), render: (n) => formatDate(n.dueOn, i18n.language) },
          { key: 'status', header: t('fields.status'), render: (n) => <NoticeStatusBadge status={n.status} overdue={n.overdue} refund={n.refundDue > 0} /> },
        ]}
      />
      <HandoverExportDialog opened={confirm} ids={chosen} onClose={() => setConfirm(false)} onHandedOver={() => setSelection(new Set())} />
    </Stack>
  );
}
