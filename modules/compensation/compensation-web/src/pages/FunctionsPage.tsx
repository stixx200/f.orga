import { ActionIcon, Button, Group, Select, SimpleGrid, Stack, Text } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { IconTrash } from '@tabler/icons-react';
import { useState } from 'react';
import type { FunctionHolder, FunctionHolderInput, FunctionYearRow } from '@forga/compensation-contracts';
import { formatDate, formatMoney, send, useLocalized, useTranslation } from '@forga/web-sdk';
import { DataTable, Notice, PageHeader, Panel, ResponsiveDialog, StatusBadge, useAction } from '@forga/web-ui';
import { keys, useCompensationSettings, useFunctionYear, useHolders, usePersons } from '../api';

function HolderDialog({ holder, onClose }: { holder?: FunctionHolder; onClose: () => void }) {
  const { t } = useTranslation('compensation');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const { data: persons = [] } = usePersons();
  const { data: settings } = useCompensationSettings();
  const [form, setForm] = useState<FunctionHolderInput>(() => ({ personId: holder?.personId ?? '', functionKey: holder?.functionKey ?? '', from: holder?.from ?? `${new Date().getFullYear()}-01-01`, to: holder?.to ?? null }));
  const save = useAction(() => (holder ? send('PUT', `compensation/functions/${holder.id}`, form) : send('POST', 'compensation/functions', form)), { success: t('functions.saved'), invalidate: [keys.all], onSuccess: onClose });
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={holder ? t('functions.edit') : t('functions.add')}
      actions={
        <Group justify="flex-end">
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button loading={save.isPending} disabled={!form.personId || !form.functionKey} onClick={() => save.mutate(undefined)}>{common('actions.save')}</Button>
        </Group>
      }
    >
      <SimpleGrid cols={{ base: 1, sm: 2 }}>
        <Select label={t('functions.function')} data={(settings?.functionAllowances ?? []).filter((f) => !f.office).map((f) => ({ value: f.key, label: localized(f.name) }))} value={form.functionKey || null} onChange={(v) => setForm({ ...form, functionKey: v ?? '' })} required />
        <Select label={t('run.name')} data={persons.filter((p) => p.status !== 'left').map((p) => ({ value: p.id, label: `${p.lastName}, ${p.firstName}` }))} value={form.personId || null} onChange={(v) => setForm({ ...form, personId: v ?? '' })} searchable required />
        <DateInput label={t('functions.from')} value={form.from} onChange={(v) => v && setForm({ ...form, from: v })} valueFormat="DD.MM.YYYY" required />
        <DateInput label={t('functions.to')} value={form.to ?? null} onChange={(v) => setForm({ ...form, to: v })} valueFormat="DD.MM.YYYY" clearable />
      </SimpleGrid>
    </ResponsiveDialog>
  );
}

/** The function holders of one year with their holding period, allowance and state. */
export function FunctionsPage() {
  const { t, i18n } = useTranslation('compensation');
  const localized = useLocalized();
  const { data: holders = [] } = useHolders();
  const { data: settings } = useCompensationSettings();
  const [thisYear] = useState(() => new Date().getFullYear());
  const [year, setYear] = useState(String(thisYear));
  const { data: rows = [] } = useFunctionYear(Number(year));
  const [editing, setEditing] = useState<FunctionHolder | 'new' | null>(null);
  const [result, setResult] = useState<{ items: number; exceeded: { functionKey: string; holders: number; maxHolders: number }[] } | null>(null);
  const generate = useAction(() => send<NonNullable<typeof result>>('POST', 'compensation/functions/generate', { year: Number(year) }), { invalidate: [keys.all], onSuccess: setResult });
  const remove = useAction((id: string) => send('DELETE', `compensation/functions/${id}`), { invalidate: [keys.all] });
  const functionName = (key: string) => {
    const f = settings?.functionAllowances.find((x) => x.key === key);
    return f ? localized(f.name) : key;
  };
  const total = rows.reduce((sum, r) => sum + r.amount, 0);
  const state = (r: FunctionYearRow) => (r.amount <= 0 ? '' : r.paid ? t('functions.paid') : r.generated ? t('functions.generatedState') : t('functions.notGenerated'));

  return (
    <Stack gap="lg">
      <PageHeader breadcrumbs={[{ label: t('module') }, { label: t('functions.title') }]} title={t('functions.title')} subtitle={t('functions.subtitle')} />
      <Group justify="space-between">
        <Select aria-label={t('functions.yearLabel')} w={110} data={[1, 0, -1, -2, -3].map((n) => String(thisYear + n))} value={year} onChange={(v) => { if (v) { setYear(v); setResult(null); } }} allowDeselect={false} />
        <Group gap="sm">
          <Button variant="default" onClick={() => setEditing('new')}>{t('functions.add')}</Button>
          <Button loading={generate.isPending} onClick={() => generate.mutate(undefined)}>{t('functions.generate')}</Button>
        </Group>
      </Group>
      {result && <Notice kind="done">{t('functions.generated', { count: result.items })}</Notice>}
      {result?.exceeded.map((e) => <Notice key={e.functionKey} kind="warning">{t('functions.exceeded', { name: functionName(e.functionKey), holders: e.holders, max: e.maxHolders })}</Notice>)}
      <Panel title={t('functions.holdersIn', { year })}>
        <DataTable<FunctionYearRow>
          rows={rows}
          rowKey={(r) => `${r.functionKey}:${r.personId}`}
          onRowClick={(r) => {
            const holder = r.holderId ? holders.find((h) => h.id === r.holderId) : undefined;
            if (holder) setEditing(holder);
          }}
          empty={t('functions.empty', { year })}
          columns={[
            { key: 'function', header: t('functions.function'), render: (r) => <Text size="sm" fw={700}>{functionName(r.functionKey)}</Text> },
            { key: 'name', header: t('run.name'), render: (r) => r.personName },
            { key: 'period', header: t('functions.period'), render: (r) => `${formatDate(r.from, i18n.language)} – ${formatDate(r.to, i18n.language)} (${t('functions.months', { count: r.months })})` },
            { key: 'amount', header: t('functions.amount'), align: 'right', render: (r) => <Text size="sm" fw={700}>{formatMoney(r.amount, i18n.language)}</Text> },
            { key: 'state', header: t('functions.state'), render: (r) => state(r) && <StatusBadge>{state(r)}</StatusBadge> },
            { key: 'source', header: '', render: (r) => r.source === 'masterdata' && <StatusBadge>{t('functions.fromOffices')}</StatusBadge> },
            { key: 'actions', header: '', align: 'right', render: (r) => r.source === 'module' && r.holderId && <ActionIcon variant="subtle" color="red" aria-label={t('functions.delete')} onClick={(e) => { e.stopPropagation(); remove.mutate(r.holderId as string); }}><IconTrash size={16} /></ActionIcon> },
          ]}
        />
        {rows.length > 0 && (
          <Group justify="flex-end" mt="sm">
            <Text size="sm" fw={700}>{t('functions.total')}: {formatMoney(total, i18n.language)}</Text>
          </Group>
        )}
      </Panel>
      {editing && <HolderDialog holder={editing === 'new' ? undefined : editing} onClose={() => setEditing(null)} />}
    </Stack>
  );
}
