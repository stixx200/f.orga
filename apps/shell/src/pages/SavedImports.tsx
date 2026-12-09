import { Button, Group, NumberInput, PasswordInput, Select, SimpleGrid, Stack, Switch, Text } from '@mantine/core';
import { IconCalendarRepeat } from '@tabler/icons-react';
import { useState } from 'react';
import type { ImportScheduleItem, ImportScheduleRequest, ImportSchedules as ImportSchedulesResponse } from '@forga/core-contracts';
import { send, translateCode, useLocalized, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, DataTable, KpiTile, Notice, notifyError, notifySuccess, Panel, StatusBadge, type Tone, useAction } from '@forga/web-ui';

const KEY = ['core', 'imports', 'schedules'];
const TONES: Record<string, Tone> = { ok: 'done', partial: 'warning', failed: 'error' };
// The server schedules in Europe/Berlin, so times are shown there.
const formatTime = (iso: string, language: string) => new Date(iso).toLocaleString(language, { dateStyle: 'medium', timeStyle: 'short', timeZone: 'Europe/Berlin' });

/** Schedule of one import profile: address (never shown, only replaced), rhythm, last run with its problems. */
function ScheduleCard({ item, canStore }: { item: ImportScheduleItem; canStore: boolean }) {
  const { t, i18n } = useTranslation('shell');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const stored = item.schedule;
  const [url, setUrl] = useState('');
  const [enabled, setEnabled] = useState(stored?.enabled ?? true);
  const [rhythm, setRhythm] = useState<string>(stored?.rhythm ?? 'weekly');
  const [weekday, setWeekday] = useState<string>(String(stored?.weekday ?? 1));
  const [hour, setHour] = useState<number | string>(stored?.hour ?? 6);
  const save = useAction(
    (body: ImportScheduleRequest) => send<ImportScheduleItem>('PUT', `core/imports/schedules/${item.profile}`, body),
    { invalidate: [KEY], success: t('imports.schedule.saved'), onSuccess: () => setUrl('') },
  );
  const run = useAction(() => send<ImportScheduleItem>('POST', `core/imports/schedules/${item.profile}/run`), {
    invalidate: [KEY],
    onSuccess: (result) => {
      if (result.lastRun?.status === 'ok') notifySuccess(t('imports.schedule.runDone'));
      else notifyError(new Error(t(`imports.schedule.status.${result.lastRun?.status ?? 'failed'}`)));
    },
  });
  const [removing, setRemoving] = useState(false);
  const remove = useAction(() => send<void>('DELETE', `core/imports/schedules/${item.profile}`), { invalidate: [KEY], success: t('imports.schedule.removed') });
  const last = item.lastRun;
  const locked = item.lockedInTestStage;
  const needsAddress = !stored && !url.trim();
  const weekdays = [1, 2, 3, 4, 5, 6, 7].map((d) => ({ value: String(d), label: t(`settings.weekdays.${d}`) }));

  return (
    <Panel title={localized(item.name)} maw={880}>
      <Stack gap="md">
        {!canStore && <Notice kind="warning">{t('imports.schedule.cannotStore')}</Notice>}
        {locked && <Notice kind="warning">{t('imports.lockedInTestStage')}</Notice>}
        <form
          onSubmit={(e) => {
            e.preventDefault();
            save.mutate({ url: url.trim() || undefined, enabled, rhythm: rhythm as 'weekly' | 'daily', weekday: Number(weekday), hour: Number(hour) });
          }}
        >
          <Stack gap="sm">
            <PasswordInput
              label={t('imports.schedule.address')}
              description={stored ? t('imports.schedule.addressStored', { address: stored.display }) : t('imports.schedule.addressHint')}
              placeholder={stored ? t('imports.schedule.addressKeep') : 'webcal://…'}
              value={url}
              onChange={(e) => setUrl(e.currentTarget.value)}
              disabled={!canStore}
                            autoComplete="new-password"
              name="calendar-address"
              data-1p-ignore
              data-lpignore="true"
              required={!stored}
            />
            <SimpleGrid cols={{ base: 1, sm: 3 }}>
              <Select label={t('imports.schedule.rhythm')} data={[{ value: 'weekly', label: t('imports.schedule.weekly') }, { value: 'daily', label: t('imports.schedule.daily') }]} value={rhythm} onChange={(v) => v && setRhythm(v)} allowDeselect={false} />
              {rhythm === 'weekly' && <Select label={t('imports.schedule.weekday')} data={weekdays} value={weekday} onChange={(v) => v && setWeekday(v)} allowDeselect={false} />}
              <NumberInput label={t('imports.schedule.hour')} description={t('imports.schedule.hourHint')} min={0} max={23} step={1} allowDecimal={false} clampBehavior="strict" required value={hour} onChange={setHour} error={hour === '' ? t('imports.schedule.invalidHour') : undefined} />
            </SimpleGrid>
            <Switch label={t('imports.schedule.enabled')} description={t('imports.schedule.enabledHint')} checked={enabled} onChange={(e) => setEnabled(e.currentTarget.checked)} />
            {stored?.nextRunAt && <Text size="sm" c="dimmed">{t('imports.schedule.next', { time: formatTime(stored.nextRunAt, i18n.language) })}</Text>}
            {stored?.configuredBy && <Text size="sm" c="dimmed">{t('imports.schedule.actsAs', { user: stored.configuredBy })}</Text>}
            <Text size="sm" c="dimmed">{t('imports.schedule.noDeletion')}</Text>
            <Group justify="space-between">
              <Button variant="subtle" color="red" disabled={!stored} loading={remove.isPending} onClick={() => setRemoving(true)}>{t('imports.schedule.remove')}</Button>
              <Group gap="xs">
                <Button variant="light" disabled={!stored || locked} loading={run.isPending} onClick={() => run.mutate(undefined)}>{t('imports.schedule.runNow')}</Button>
                <Button type="submit" disabled={needsAddress || !canStore || hour === ''} loading={save.isPending}>{common('actions.save')}</Button>
              </Group>
            </Group>
          </Stack>
        </form>
        <ConfirmDialog
          opened={removing}
          onClose={() => setRemoving(false)}
          title={t('imports.schedule.removeTitle')}
          description={t('imports.schedule.removeText')}
          confirmLabel={t('imports.schedule.remove')}
          loading={remove.isPending}
          onConfirm={() => remove.mutate(undefined, { onSettled: () => setRemoving(false) })}
        />
        <Stack gap="xs">
          <Group gap="xs">
            <Text fw={700} size="sm">{t('imports.schedule.lastRun')}</Text>
            {last?.status && <StatusBadge tone={TONES[last.status]}>{t(`imports.schedule.status.${last.status}`)}</StatusBadge>}
          </Group>
          {!last && <Text size="sm" c="dimmed">{t('imports.schedule.neverRun')}</Text>}
          {last && (
            <>
              <Text size="sm" c="dimmed">{t(`imports.schedule.trigger.${last.trigger ?? 'schedule'}`, { time: formatTime(last.at, i18n.language) })}</Text>
              {last.status !== 'failed' && (
                <SimpleGrid cols={{ base: 2, md: 4 }}>
                  {(['create', 'update', 'unchanged', 'error'] as const).map((action) => (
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

/** Third tab of the import page: regular automatic import of calendars from an address. */
export function ImportSchedulesTab({ data }: { data: ImportSchedulesResponse }) {
  const { t } = useTranslation('shell');
  return (
    <Stack gap="md">
      <Group gap="xs" wrap="nowrap" align="flex-start">
        <IconCalendarRepeat size={20} />
        <Text size="sm">{t('imports.schedule.intro')}</Text>
      </Group>
      {data.items.map((item) => <ScheduleCard key={`${item.profile}:${item.schedule?.updatedAt ?? 'new'}`} item={item} canStore={data.canStore} />)}
    </Stack>
  );
}
