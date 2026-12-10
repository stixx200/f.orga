import { Autocomplete, Group } from '@mantine/core';
import type { NoticeStatus } from '@forga/cost-recovery-contracts';
import { useLocalized, useTranslation } from '@forga/web-sdk';
import { StatusBadge, type Tone } from '@forga/web-ui';
import { useCostSettings } from './api';

const TONES: Record<NoticeStatus, Tone> = {
  draft: 'neutral', review: 'warning', issued: 'primary', 'handed-over': 'primary', paid: 'done', objection: 'error', cancelled: 'neutral', amended: 'neutral', discarded: 'neutral',
};

/** Status of a notice, with "überfällig" when it is past due and not paid in full, and "Erstattung" when overpaid. */
export function NoticeStatusBadge({ status, overdue = false, refund = false }: { status: NoticeStatus; overdue?: boolean; refund?: boolean }) {
  const { t } = useTranslation('cost-recovery');
  return (
    <Group gap={4} wrap="nowrap">
      <StatusBadge tone={TONES[status]}>{t(`status.${status}`)}</StatusBadge>
      {overdue && <StatusBadge tone="error">{t('notices.overdue')}</StatusBadge>}
      {refund && <StatusBadge tone="warning">{t('notices.refund')}</StatusBadge>}
    </Group>
  );
}

/** Reason why an incident is chargeable: ready-made reasons of the settings in the UI language, free text stays possible. */
export function ReasonField({ value, onChange, autoFocus }: { value: string; onChange: (value: string) => void; autoFocus?: boolean }) {
  const { t } = useTranslation('cost-recovery');
  const localized = useLocalized();
  const { data: settings } = useCostSettings();
  const presets = (settings?.chargeableReasons ?? []).map((reason) => localized(reason));
  return (
    <Autocomplete
      label={t('candidates.dialog.reason')}
      description={presets.length ? t('candidates.dialog.reasonHint') : undefined}
      data={presets}
      limit={30}
      maxDropdownHeight={240}
      required
      data-autofocus={autoFocus ? true : undefined}
      error={!value.trim() ? t('candidates.dialog.reasonRequired') : undefined}
      value={value}
      onChange={onChange}
    />
  );
}
