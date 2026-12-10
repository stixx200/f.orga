import { ActionIcon, Button, Group, Loader, Select, SimpleGrid, Stack, Text } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { IconEraser, IconPencil, IconTrash } from '@tabler/icons-react';
import { useState } from 'react';
import type { FunctionHolder, FunctionHolderInput, FunctionYearRow } from '@forga/compensation-contracts';
import { ApiError, formatDate, formatMoney, send, useLocalized, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, DataTable, Notice, PageHeader, Panel, ResponsiveDialog, StatusBadge, useAction } from '@forga/web-ui';
import { keys, useCompensationSettings, useFunctionYear, useHolders, usePersons } from '../api';

function HolderDialog({ holder, onClose, onSaved }: { holder?: FunctionHolder; onClose: () => void; onSaved: (input: FunctionHolderInput) => void }) {
  const { t } = useTranslation('compensation');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const { data: persons = [] } = usePersons();
  const { data: settings } = useCompensationSettings();
  const [form, setForm] = useState<FunctionHolderInput>(() => ({ personId: holder?.personId ?? '', functionKey: holder?.functionKey ?? '', from: holder?.from ?? `${new Date().getFullYear()}-01-01`, to: holder?.to ?? null }));
  const save = useAction(() => (holder ? send('PUT', `compensation/functions/${holder.id}`, form) : send('POST', 'compensation/functions', form)), { success: t('functions.saved'), invalidate: [keys.all], onSuccess: () => { onSaved(form); onClose(); } });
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

const yearOf = (date: string) => Number(date.slice(0, 4));

/** Years to offer: from the earliest holding to the latest one, always including the current and the next year. */
function offeredYears(holders: FunctionHolder[], thisYear: number): string[] {
  const starts = holders.map((h) => yearOf(h.from));
  const ends = holders.map((h) => (h.to ? yearOf(h.to) : thisYear + 1));
  const first = Math.max(2000, Math.min(thisYear, ...starts));
  const last = Math.min(2100, Math.max(thisYear + 1, ...starts, ...ends));
  return Array.from({ length: last - first + 1 }, (_, i) => String(last - i));
}

/** The holdings of one person and function that make up a merged row: edit or delete each. */
function HoldingsDialog({ holdings, title, onEdit, onDelete, onClose }: { holdings: FunctionHolder[]; title: string; onEdit: (h: FunctionHolder) => void; onDelete: (id: string) => void; onClose: () => void }) {
  const { t, i18n } = useTranslation('compensation');
  const { t: common } = useTranslation('common');
  return (
    <ResponsiveDialog opened onClose={onClose} title={title} actions={<Group justify="flex-end"><Button variant="default" onClick={onClose}>{common('actions.close')}</Button></Group>}>
      <Stack gap="xs">
        {holdings.map((h) => (
          <Group key={h.id} justify="space-between">
            <Text size="sm">{formatDate(h.from, i18n.language)} – {h.to ? formatDate(h.to, i18n.language) : t('functions.open')}</Text>
            <Group gap="xs">
              <ActionIcon variant="subtle" aria-label={t('functions.edit')} onClick={() => onEdit(h)}><IconPencil size={16} /></ActionIcon>
              <ActionIcon variant="subtle" color="red" aria-label={t('functions.delete')} onClick={() => onDelete(h.id)}><IconTrash size={16} /></ActionIcon>
            </Group>
          </Group>
        ))}
      </Stack>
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
  const { data: rows = [], isLoading, error } = useFunctionYear(Number(year));
  const [editing, setEditing] = useState<FunctionHolder | 'new' | null>(null);
  const [merged, setMerged] = useState<FunctionYearRow | null>(null);
  const [result, setResult] = useState<{ items: number; exceeded: { functionKey: string; holders: number; maxHolders: number }[] } | null>(null);
  const generate = useAction(() => send<NonNullable<typeof result>>('POST', 'compensation/functions/generate', { year: Number(year) }), { invalidate: [keys.all], onSuccess: (r) => { setResult(r); setRemoved(null); } });
  const [removing, setRemoving] = useState<{ functionKey?: string; personId?: string; removable: number; kept: number } | null>(null);
  const [removed, setRemoved] = useState<{ removed: number; kept: number } | null>(null);
  const removeGenerated = useAction(
    (scope: NonNullable<typeof removing>) => send<NonNullable<typeof removed>>('POST', 'compensation/functions/remove-generated', { year: Number(year), functionKey: scope.functionKey, personId: scope.personId }),
    { invalidate: [keys.all], onSuccess: (r) => { setRemoved(r); setResult(null); setRemoving(null); } },
  );
  const remove = useAction((id: string) => send('DELETE', `compensation/functions/${id}`), { invalidate: [keys.all], onSuccess: () => setResult(null) });
  const functionName = (key: string) => {
    const f = settings?.functionAllowances.find((x) => x.key === key);
    return f ? localized(f.name) : key;
  };
  const total = rows.reduce((sum, r) => sum + r.amount, 0);
  const state = (r: FunctionYearRow) => {
    if (r.generated && r.generatedAmount !== null && Math.abs(r.generatedAmount - r.amount) >= 0.005) return t('functions.changed');
    if (r.amount <= 0 && !r.generated) return '';
    return r.paid ? t('functions.paid') : r.generated ? t('functions.generatedState') : t('functions.notGenerated');
  };
  const removable = rows.filter((r) => r.generated && !r.paid).length;
  const settled = rows.filter((r) => r.paid).length;
  const holdingsOf = (r: FunctionYearRow) => holders.filter((h) => r.holderIds.includes(h.id));
  // A saved holding outside the selected year switches the page to the year it starts in.
  const saved = (input: FunctionHolderInput) => {
    setResult(null);
    const start = input.from.slice(0, 4);
    const end = input.to?.slice(0, 4);
    if (start > year || (end !== undefined && end < year)) setYear(start);
  };

  return (
    <Stack gap="lg">
      <PageHeader breadcrumbs={[{ label: t('module') }, { label: t('functions.title') }]} title={t('functions.title')} subtitle={t('functions.subtitle')} />
      <Group justify="space-between">
        <Select aria-label={t('functions.yearLabel')} w={110} data={offeredYears(holders, thisYear)} value={year} onChange={(v) => { if (v) { setYear(v); setResult(null); } }} allowDeselect={false} />
        <Group gap="sm">
          <Button variant="default" onClick={() => setEditing('new')}>{t('functions.add')}</Button>
          <Button variant="default" disabled={!rows.some((r) => r.generated)} onClick={() => setRemoving({ removable, kept: settled })}>{t('functions.removeGenerated')}</Button>
          <Button loading={generate.isPending} onClick={() => generate.mutate(undefined)}>{t('functions.generate')}</Button>
        </Group>
      </Group>
      {result && <Notice kind="done">{t('functions.generated', { count: result.items })}</Notice>}
      {removed && <Notice kind="done">{removed.kept > 0 ? t('functions.removedKept', { removed: removed.removed, kept: removed.kept }) : t('functions.removedDone', { count: removed.removed })}</Notice>}
      {result?.exceeded.map((e) => <Notice key={e.functionKey} kind="warning">{t('functions.exceeded', { name: functionName(e.functionKey), holders: e.holders, max: e.maxHolders })}</Notice>)}
      {error && <Notice kind="error">{error instanceof ApiError ? error.translated() : String(error)}</Notice>}
      <Panel title={t('functions.holdersIn', { year })}>
        {isLoading ? (
          <Group gap="sm"><Loader size="sm" /><Text size="sm">{t('loading')}</Text></Group>
        ) : (
          <>
            <DataTable<FunctionYearRow>
              rows={rows}
              rowKey={(r) => `${r.functionKey}:${r.personId}`}
              onRowClick={(r) => {
                const own = holdingsOf(r);
                if (own.length === 1) setEditing(own[0]);
                else if (own.length > 1) setMerged(r);
              }}
              empty={t('functions.empty', { year })}
              columns={[
                { key: 'function', header: t('functions.function'), render: (r) => <Text size="sm" fw={700}>{functionName(r.functionKey)}</Text> },
                { key: 'name', header: t('run.name'), render: (r) => r.personName },
                { key: 'period', header: t('functions.period'), render: (r) => `${formatDate(r.from, i18n.language)} – ${formatDate(r.to, i18n.language)} (${t('functions.months', { count: r.months })})` },
                { key: 'amount', header: t('functions.amount'), align: 'right', render: (r) => <Text size="sm" fw={700}>{formatMoney(r.amount, i18n.language)}</Text> },
                { key: 'state', header: t('functions.state'), render: (r) => state(r) && <StatusBadge>{state(r)}</StatusBadge> },
                { key: 'source', header: '', render: (r) => r.source === 'masterdata' && <StatusBadge>{t('functions.fromOffices')}</StatusBadge> },
                {
                  key: 'actions',
                  header: '',
                  align: 'right',
                  render: (r) => (
                    <Group gap={4} justify="flex-end" wrap="nowrap">
                      {r.generated && !r.paid && (
                        <ActionIcon variant="subtle" aria-label={t('functions.removeRow')} onClick={(e) => { e.stopPropagation(); setRemoving({ functionKey: r.functionKey, personId: r.personId, removable: 1, kept: 0 }); }}><IconEraser size={16} /></ActionIcon>
                      )}
                      {r.holderIds.length === 1 ? (
                      <ActionIcon variant="subtle" color="red" aria-label={t('functions.delete')} onClick={(e) => { e.stopPropagation(); remove.mutate(r.holderIds[0] as string); }}><IconTrash size={16} /></ActionIcon>
                    ) : r.holderIds.length > 1 ? (
                      <ActionIcon variant="subtle" aria-label={t('functions.edit')} onClick={(e) => { e.stopPropagation(); setMerged(r); }}><IconPencil size={16} /></ActionIcon>
                    ) : null}
                    </Group>
                  ),
                },
              ]}
            />
            {rows.length > 0 && (
              <Group justify="flex-end" mt="sm">
                <Text size="sm" fw={700}>{t('functions.total')}: {formatMoney(total, i18n.language)}</Text>
              </Group>
            )}
          </>
        )}
      </Panel>
      {merged && (
        <HoldingsDialog
          holdings={holdingsOf(merged)}
          title={`${functionName(merged.functionKey)} · ${merged.personName}`}
          onEdit={(h) => { setMerged(null); setEditing(h); }}
          onDelete={(id) => remove.mutate(id, { onSuccess: () => setMerged(null) })}
          onClose={() => setMerged(null)}
        />
      )}
      {removing && (
        <ConfirmDialog
          opened
          onClose={() => setRemoving(null)}
          title={removing.personId ? t('functions.removeRow') : t('functions.removeGenerated')}
          description={`${removing.personId ? t('functions.removeRowText', { year, count: removing.removable }) : t('functions.removeText', { year, count: removing.removable })}${removing.kept > 0 ? ` ${t('functions.removeKeptText', { count: removing.kept })}` : ''} ${t('functions.removeConsequence')}`}
          confirmLabel={t('functions.removeConfirm')}
          loading={removeGenerated.isPending}
          onConfirm={() => removeGenerated.mutate(removing)}
        />
      )}
      {editing && <HolderDialog holder={editing === 'new' ? undefined : editing} onClose={() => setEditing(null)} onSaved={saved} />}
    </Stack>
  );
}
