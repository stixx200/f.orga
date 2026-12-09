import { Button, Checkbox, Group, Modal, NumberInput, PasswordInput, Select, SimpleGrid, Stack, Switch, Table, Text, TextInput } from '@mantine/core';
import { IconBookmark, IconCalendarRepeat } from '@tabler/icons-react';
import { useState } from 'react';
import type {
  ImportMapping,
  ImportProfileInfo,
  SavedImportItem,
  SavedImportPreview,
  SavedImportRequest,
  SavedImportRunRequest,
  SavedImports as SavedImportsResponse,
} from '@forga/core-contracts';
import { send, translateCode, useLocalized, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, DataTable, KpiTile, Notice, notifyError, notifySuccess, Panel, StatusBadge, type Tone, useAction } from '@forga/web-ui';
import { ResultView } from './ImportResult';

export const SAVED_KEY = ['core', 'imports', 'saved'];
const TONES: Record<string, Tone> = { ok: 'done', partial: 'warning', failed: 'error' };
// The server schedules in Europe/Berlin, so times are shown there.
const formatTime = (iso: string, language: string) => new Date(iso).toLocaleString(language, { dateStyle: 'medium', timeStyle: 'short', timeZone: 'Europe/Berlin' });

/** Calendar columns with their meaning; the labels come from the translation (`imports.saved.columns.*`). */
const columnLabel = (t: (key: string) => string, column: string) => `${t(`imports.saved.columns.${column}`)} (${column})`;

/** What a run would do or did: counts and rows, the deletions and why they were refused, the events as the calendar delivers them. */
function Preview({ result, saved, onChoice }: { result: SavedImportPreview; saved: SavedImportItem; onChoice: (confirm: boolean) => void }) {
  const { t } = useTranslation('shell');
  const refused = result.sync.refused;
  return (
    <Stack gap="md">
      <Text size="sm">{t('imports.saved.eventCount', { count: result.eventCount })}</Text>
      {refused && <Notice kind="warning">{translateCode(refused.code, (refused.params ?? {}) as Record<string, string | number>)}</Notice>}
      {result.sync.candidates.length > 0 && (
        <Stack gap="xs">
          <Text size="sm" fw={700}>{t('imports.saved.wouldDelete')}</Text>
          <DataTable
            rows={result.sync.candidates}
            rowKey={(c) => c.uid}
            empty=""
            columns={[
              { key: 'label', header: t('imports.record'), render: (c) => c.label },
              { key: 'uid', header: t('imports.saved.columns.UID'), render: (c) => <Text size="xs" c="dimmed">{c.uid}</Text> },
            ]}
          />
          {refused?.code === 'imports.sync.tooManyDeletions' && <Checkbox label={t('imports.saved.confirmDeletions', { count: result.sync.candidates.length })} onChange={(e) => onChoice(e.currentTarget.checked)} />}
        </Stack>
      )}
      <ResultView result={result} />
      {result.sample.length > 0 && (
        <Stack gap="xs">
          <Text size="sm" fw={700}>{t('imports.saved.sampleTitle')}</Text>
          <Table withTableBorder striped>
            <Table.Thead>
              <Table.Tr>{Object.keys(result.sample[0]).map((c) => <Table.Th key={c}>{columnLabel(t, c)}</Table.Th>)}</Table.Tr>
            </Table.Thead>
            <Table.Tbody>
              {result.sample.map((event, i) => (
                <Table.Tr key={i}>{Object.keys(result.sample[0]).map((c) => <Table.Td key={c}><Text size="xs">{event[c]}</Text></Table.Td>)}</Table.Tr>
              ))}
            </Table.Tbody>
          </Table>
        </Stack>
      )}
      {saved.deleteMissing && result.sync.enabled && !refused && result.sync.candidates.length === 0 && <Text size="sm" c="dimmed">{t('imports.saved.nothingToDelete')}</Text>}
    </Stack>
  );
}

/** One saved import: mapping of the calendar fields, options, deletion, schedule, preview and the last run. */
function SavedImportCard({ item, profile, calendarColumns, canStore }: { item: SavedImportItem; profile: ImportProfileInfo | undefined; calendarColumns: string[]; canStore: boolean }) {
  const { t, i18n } = useTranslation('shell');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const [name, setName] = useState(item.name);
  const [url, setUrl] = useState('');
  const [mapping, setMapping] = useState<ImportMapping>(item.mapping);
  const [options, setOptions] = useState<Record<string, boolean>>(item.options);
  const [deleteMissing, setDeleteMissing] = useState(item.deleteMissing);
  const [enabled, setEnabled] = useState(item.schedule.enabled);
  const [rhythm, setRhythm] = useState<string>(item.schedule.rhythm);
  const [weekday, setWeekday] = useState<string>(String(item.schedule.weekday));
  const [hour, setHour] = useState<number | string>(item.schedule.hour);
  const dirty =
    name !== item.name || url.trim() !== '' || JSON.stringify(mapping) !== JSON.stringify(item.mapping) || JSON.stringify(options) !== JSON.stringify(item.options) ||
    deleteMissing !== item.deleteMissing || enabled !== item.schedule.enabled || rhythm !== item.schedule.rhythm || weekday !== String(item.schedule.weekday) || Number(hour) !== item.schedule.hour;

  const save = useAction(
    (body: SavedImportRequest) => send<SavedImportItem>('PUT', `core/imports/saved/${item.id}`, body),
    { invalidate: [SAVED_KEY], success: t('imports.saved.saved'), onSuccess: () => setUrl('') },
  );
  const [previewing, setPreviewing] = useState(false);
  const [result, setResult] = useState<SavedImportPreview | null>(null);
  const [runDelete, setRunDelete] = useState(item.deleteMissing);
  const [confirm, setConfirm] = useState(false);
  const runBody = (): SavedImportRunRequest => ({ deleteMissing: runDelete, confirmDeletions: confirm });
  const preview = useAction((body: SavedImportRunRequest) => send<SavedImportPreview>('POST', `core/imports/saved/${item.id}/preview`, body), { onSuccess: setResult });
  const run = useAction(() => send<SavedImportItem>('POST', `core/imports/saved/${item.id}/run`, runBody()), {
    invalidate: [SAVED_KEY],
    onSuccess: (done) => {
      setPreviewing(false);
      setResult(null);
      if (done.lastRun?.status === 'ok') notifySuccess(t('imports.saved.runDone'));
      else notifyError(new Error(t(`imports.saved.status.${done.lastRun?.status ?? 'failed'}`)));
    },
  });
  const [removing, setRemoving] = useState(false);
  const remove = useAction(() => send<void>('DELETE', `core/imports/saved/${item.id}`), { invalidate: [SAVED_KEY], success: t('imports.saved.removed') });
  const last = item.lastRun;
  const locked = item.lockedInTestStage;
  const weekdays = [1, 2, 3, 4, 5, 6, 7].map((d) => ({ value: String(d), label: t(`settings.weekdays.${d}`) }));
  const columnData = calendarColumns.map((c) => ({ value: c, label: columnLabel(t, c) }));
  const example = result?.sample[0];
  const missingRequired = profile?.fields.filter((f) => f.required && !mapping[f.key]) ?? [];
  const openPreview = () => {
    setRunDelete(item.deleteMissing);
    setConfirm(false);
    setResult(null);
    setPreviewing(true);
    preview.mutate({ deleteMissing: item.deleteMissing });
  };

  return (
    <Panel title={item.name} maw={940}>
      <Stack gap="md">
        <Text size="sm" c="dimmed">{t('imports.saved.source', { profile: item.profileName ? localized(item.profileName) : item.profile, address: item.display })}</Text>
        {!canStore && <Notice kind="warning">{t('imports.saved.cannotStore')}</Notice>}
        {locked && <Notice kind="warning">{t('imports.lockedInTestStage')}</Notice>}
        <form
          onSubmit={(e) => {
            e.preventDefault();
            save.mutate({
              name, mapping, options, deleteMissing, url: url.trim() || undefined,
              schedule: { enabled, rhythm: rhythm as 'weekly' | 'daily', weekday: Number(weekday), hour: Number(hour) },
            });
          }}
        >
          <Stack gap="md">
            <TextInput label={t('imports.saved.name')} value={name} onChange={(e) => setName(e.currentTarget.value)} maxLength={120} required />

            <Stack gap="xs">
              <Text fw={700} size="sm">{t('imports.saved.mappingTitle')}</Text>
              <Text size="sm" c="dimmed">{t('imports.saved.mappingHint')}</Text>
              {profile && (
                <Table withTableBorder striped>
                  <Table.Thead>
                    <Table.Tr>
                      <Table.Th>{t('imports.saved.target')}</Table.Th>
                      <Table.Th>{t('imports.saved.calendarField')}</Table.Th>
                      <Table.Th visibleFrom="sm">{t('imports.sample')}</Table.Th>
                    </Table.Tr>
                  </Table.Thead>
                  <Table.Tbody>
                    {profile.fields.map((field) => (
                      <Table.Tr key={field.key}>
                        <Table.Td><Text size="sm" fw={field.required ? 700 : 400}>{localized(field.label)}{field.required ? ' *' : ''}</Text></Table.Td>
                        <Table.Td>
                          <Select
                            aria-label={localized(field.label)}
                            placeholder={t('imports.notImported')}
                            data={columnData}
                            value={mapping[field.key] ?? null}
                            onChange={(value) => setMapping((m) => ({ ...m, [field.key]: value }))}
                            clearable={!field.required}
                            allowDeselect={!field.required}
                          />
                        </Table.Td>
                        <Table.Td visibleFrom="sm"><Text size="xs" c="dimmed">{(mapping[field.key] && example?.[mapping[field.key]!]) || '—'}</Text></Table.Td>
                      </Table.Tr>
                    ))}
                  </Table.Tbody>
                </Table>
              )}
              {missingRequired.length > 0 && profile && <Notice kind="warning">{t('imports.requiredMissing', { fields: missingRequired.map((f) => localized(f.label)).join(', ') })}</Notice>}
              {profile?.description && <Text size="sm" c="dimmed">{localized(profile.description)}</Text>}
              {profile && profile.options.length > 0 && (
                <Stack gap="xs">
                  {profile.options.map((o) => (
                    <Checkbox key={o.key} label={localized(o.label)} checked={options[o.key] ?? o.default} onChange={(e) => { const checked = e.currentTarget.checked; setOptions((v) => ({ ...v, [o.key]: checked })); }} />
                  ))}
                </Stack>
              )}
            </Stack>

            {item.supportsDeletion && (
              <Stack gap={4}>
                <Checkbox label={t('imports.saved.deleteMissing')} description={t('imports.saved.deleteMissingHint')} checked={deleteMissing} onChange={(e) => setDeleteMissing(e.currentTarget.checked)} />
                <Text size="xs" c="dimmed">{t('imports.saved.tracked', { count: item.trackedEntries })}</Text>
              </Stack>
            )}

            <PasswordInput
              label={t('imports.saved.address')}
              description={t('imports.saved.addressStored', { address: item.display })}
              placeholder={t('imports.saved.addressKeep')}
              value={url}
              onChange={(e) => setUrl(e.currentTarget.value)}
              disabled={!canStore}
              autoComplete="new-password"
              name="calendar-address"
              data-1p-ignore
              data-lpignore="true"
            />

            <Stack gap="sm">
              <Group gap="xs"><IconCalendarRepeat size={18} /><Text fw={700} size="sm">{t('imports.saved.scheduleTitle')}</Text></Group>
              <Switch label={t('imports.saved.enabled')} description={t('imports.saved.enabledHint')} checked={enabled} onChange={(e) => setEnabled(e.currentTarget.checked)} />
              <SimpleGrid cols={{ base: 1, sm: 3 }}>
                <Select label={t('imports.saved.rhythm')} data={[{ value: 'weekly', label: t('imports.saved.weekly') }, { value: 'daily', label: t('imports.saved.daily') }]} value={rhythm} onChange={(v) => v && setRhythm(v)} allowDeselect={false} />
                {rhythm === 'weekly' && <Select label={t('imports.saved.weekday')} data={weekdays} value={weekday} onChange={(v) => v && setWeekday(v)} allowDeselect={false} />}
                <NumberInput label={t('imports.saved.hour')} description={t('imports.saved.hourHint')} min={0} max={23} step={1} allowDecimal={false} clampBehavior="strict" required value={hour} onChange={setHour} error={hour === '' ? t('imports.saved.invalidHour') : undefined} />
              </SimpleGrid>
              {item.schedule.enabled && item.schedule.nextRunAt && <Text size="sm" c="dimmed">{t('imports.saved.next', { time: formatTime(item.schedule.nextRunAt, i18n.language) })}</Text>}
              {item.configuredBy && <Text size="sm" c="dimmed">{t('imports.saved.actsAs', { user: item.configuredBy })}</Text>}
              <Text size="sm" c="dimmed">{t('imports.saved.rememberedValues')}</Text>
            </Stack>

            {dirty && <Text size="sm" c="dimmed">{t('imports.saved.saveFirst')}</Text>}
            <Group justify="space-between">
              <Button variant="subtle" color="red" loading={remove.isPending} onClick={() => setRemoving(true)}>{t('imports.saved.remove')}</Button>
              <Group gap="xs">
                <Button variant="light" disabled={dirty || !canStore || locked} onClick={openPreview}>{t('imports.saved.preview')}</Button>
                <Button type="submit" disabled={!canStore || hour === '' || !name.trim() || missingRequired.length > 0} loading={save.isPending}>{common('actions.save')}</Button>
              </Group>
            </Group>
          </Stack>
        </form>

        <Modal opened={previewing} onClose={() => setPreviewing(false)} title={t('imports.saved.previewTitle', { name: item.name })} size="xl">
          <Stack gap="md">
            {item.supportsDeletion && (
              <Checkbox label={t('imports.saved.deleteMissing')} checked={runDelete} onChange={(e) => { setRunDelete(e.currentTarget.checked); setConfirm(false); setResult(null); }} />
            )}
            {!result && <Button variant="light" loading={preview.isPending} onClick={() => preview.mutate({ deleteMissing: runDelete })}>{t('imports.saved.preview')}</Button>}
            {result && <Notice kind="info">{t('imports.saved.previewOk')}</Notice>}
            {result && <Preview result={result} saved={item} onChoice={setConfirm} />}
            <Group justify="flex-end">
              <Button variant="default" onClick={() => setPreviewing(false)}>{common('actions.cancel')}</Button>
              {result && <Button variant="default" loading={preview.isPending} onClick={() => preview.mutate({ deleteMissing: runDelete })}>{t('imports.saved.previewAgain')}</Button>}
              <Button disabled={!result || (Boolean(result.sync.refused) && result.sync.refused?.code === 'imports.sync.tooManyDeletions' && !confirm)} loading={run.isPending} onClick={() => run.mutate(undefined)}>{t('imports.saved.runNow')}</Button>
            </Group>
          </Stack>
        </Modal>
        <ConfirmDialog
          opened={removing}
          onClose={() => setRemoving(false)}
          title={t('imports.saved.removeTitle')}
          description={t('imports.saved.removeText')}
          confirmLabel={t('imports.saved.remove')}
          loading={remove.isPending}
          onConfirm={() => remove.mutate(undefined, { onSettled: () => setRemoving(false) })}
        />
        <Stack gap="xs">
          <Group gap="xs">
            <Text fw={700} size="sm">{t('imports.saved.lastRun')}</Text>
            {last?.status && <StatusBadge tone={TONES[last.status]}>{t(`imports.saved.status.${last.status}`)}</StatusBadge>}
          </Group>
          {!last && <Text size="sm" c="dimmed">{t('imports.saved.neverRun')}</Text>}
          {last && (
            <>
              <Text size="sm" c="dimmed">{t(`imports.saved.trigger.${last.trigger ?? 'schedule'}`, { time: formatTime(last.at, i18n.language) })}</Text>
              {last.status !== 'failed' && (
                <SimpleGrid cols={{ base: 2, md: item.supportsDeletion ? 5 : 4 }}>
                  {(['create', 'update', 'unchanged', 'error', ...(item.supportsDeletion ? ['delete'] : [])] as const).map((action) => (
                    <KpiTile key={action} value={last.counts[action] ?? 0} label={t(`imports.actions.${action}`)} attention={action === 'error' && (last.counts[action] ?? 0) > 0} />
                  ))}
                </SimpleGrid>
              )}
              {last.errors.length > 0 && (
                <DataTable
                  rows={last.errors}
                  rowKey={(e) => `${e.row ?? ''}-${e.code}-${e.label ?? ''}`}
                  empty=""
                  columns={[
                    { key: 'row', header: t('imports.row'), width: 80, align: 'right', render: (e) => e.row ?? '' },
                    { key: 'label', header: t('imports.record'), render: (e) => e.label ?? '' },
                    { key: 'message', header: t('imports.messages'), render: (e) => translateCode(e.code, e.params ?? {}) },
                  ]}
                />
              )}
              {(last.counts['error'] ?? 0) > last.errors.length && <Text size="sm" c="dimmed">{t('imports.truncated', { count: last.counts['error'] })}</Text>}
            </>
          )}
        </Stack>
      </Stack>
    </Panel>
  );
}

/** Tab of the import page: saved calendar imports with mapping, schedule, preview and optional deletion. */
export function SavedImportsTab({ data, profiles }: { data: SavedImportsResponse; profiles: ImportProfileInfo[] }) {
  const { t } = useTranslation('shell');
  return (
    <Stack gap="md">
      <Group gap="xs" wrap="nowrap" align="flex-start">
        <IconBookmark size={20} />
        <Text size="sm">{t('imports.saved.intro')}</Text>
      </Group>
      {data.items.length === 0 && <Notice kind="info">{t('imports.saved.empty')}</Notice>}
      {data.items.map((item) => (
        <SavedImportCard key={`${item.id}:${item.updatedAt}`} item={item} profile={profiles.find((p) => p.id === item.profile)} calendarColumns={data.calendarColumns} canStore={data.canStore} />
      ))}
    </Stack>
  );
}

/** Step of the wizard: keep the import (profile, mapping, options and address) under a name, to schedule or run it again. */
export function SaveImportPanel({ profileId, mapping, options, source, canStore }: { profileId: string; mapping: ImportMapping; options: Record<string, boolean>; source: { url?: string }; canStore: boolean }) {
  const { t } = useTranslation('shell');
  const [name, setName] = useState('');
  const [saved, setSaved] = useState(false);
  const save = useAction(
    () => send<SavedImportItem>('POST', 'core/imports/saved', {
      name, profile: profileId, mapping, options,
      ...(source.url ? { url: source.url } : { rememberedAddress: true }),
    } satisfies SavedImportRequest),
    { invalidate: [SAVED_KEY], success: t('imports.saved.created'), onSuccess: () => setSaved(true) },
  );
  if (!canStore) return null;
  return (
    <Panel title={t('imports.saved.saveTitle')} maw={720}>
      <Stack gap="sm">
        <Text size="sm">{t('imports.saved.saveHint')}</Text>
        <Group align="flex-end" gap="xs" wrap="nowrap">
          <TextInput flex={1} label={t('imports.saved.name')} value={name} onChange={(e) => setName(e.currentTarget.value)} maxLength={120} disabled={saved} />
          <Button disabled={!name.trim() || saved} loading={save.isPending} onClick={() => save.mutate(undefined)}>{t('imports.saved.save')}</Button>
        </Group>
        {saved && <Text size="sm" c="dimmed">{t('imports.saved.createdHint')}</Text>}
      </Stack>
    </Panel>
  );
}
