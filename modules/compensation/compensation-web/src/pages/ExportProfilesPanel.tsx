import { NumberInput, Select, SimpleGrid, Text } from '@mantine/core';
import {
  DEFAULT_PAYOUT_EXPORT_PROFILES,
  PAYOUT_EXPORT_LOOKUP_KEYS,
  PAYOUT_EXPORT_PLACEHOLDERS,
  PAYOUT_EXPORT_SOURCES,
  PAYOUT_ITEM_KINDS,
  type PayoutExportOptions,
  type PayoutExportPreview,
  type PayoutExportProfile,
} from '@forga/compensation-contracts';
import { send, useTranslation } from '@forga/web-sdk';
import { ExportProfileEditor, Panel } from '@forga/web-ui';
import { useDepartments } from '../api';

/** Settings: the payout export profiles (shared editor of the shell with the options of this module). */
export function ExportProfilesPanel({ profiles, onChange }: { profiles: PayoutExportProfile[]; onChange: (profiles: PayoutExportProfile[]) => void }) {
  const { t } = useTranslation('compensation');
  const { data: departments = [] } = useDepartments();
  const sources = PAYOUT_EXPORT_SOURCES.map((s) => ({ key: s.key, kind: s.kind, label: t(`exportProfiles.sources.${s.key}`) }));
  const lookups = PAYOUT_EXPORT_LOOKUP_KEYS.map((key) => ({
    key,
    label: t(`exportProfiles.lookupKinds.${key}`),
    values: key === 'kind' ? PAYOUT_ITEM_KINDS.map((k) => ({ value: k, label: t(`exportProfiles.kinds.${k}`) })) : departments.map((d) => ({ value: d.id, label: d.shortName || d.name })),
  }));
  const select = (label: string, value: string, values: string[], prefix: string | null, on: (v: string) => void) => (
    <Select label={label} data={values.map((v) => ({ value: v, label: prefix ? t(`exportProfiles.${prefix}.${v}`) : v === 'de' ? 'Deutsch' : 'English' }))} value={value} onChange={(v) => v && on(v)} allowDeselect={false} />
  );
  return (
    <Panel title={t('exportProfiles.title')}>
      <Text size="sm" c="dimmed" mb="sm">{t('exportProfiles.hint')}</Text>
      <ExportProfileEditor<PayoutExportProfile>
        profiles={profiles}
        onChange={onChange}
        sources={sources}
        placeholders={[...PAYOUT_EXPORT_PLACEHOLDERS]}
        lookups={lookups}
        defaults={DEFAULT_PAYOUT_EXPORT_PROFILES}
        previewKey="compensation.payout"
        preview={(profile) => send<PayoutExportPreview>('POST', 'compensation/export-profiles/preview', { profile })}
        renderOptions={(profile, setOptions) => {
          const o = profile.options;
          const set = (change: Partial<PayoutExportOptions>) => setOptions({ ...o, ...change });
          return (
            <SimpleGrid cols={{ base: 1, sm: 4 }}>
              {select(t('exportProfiles.grouping'), o.grouping, ['per-person', 'per-person-and-kind', 'per-item'], 'groupings', (v) => set({ grouping: v as PayoutExportOptions['grouping'] }))}
              {select(t('exportProfiles.accountKind'), o.accountKind, ['business-partner', 'bank', 'any'], 'accountKinds', (v) => set({ accountKind: v as PayoutExportOptions['accountKind'] }))}
              <NumberInput label={t('exportProfiles.dueDays')} description={t('exportProfiles.dueDaysHint')} value={o.dueDays ?? ''} min={0} max={365} allowDecimal={false} onChange={(v) => set({ dueDays: v === '' ? null : Number(v) })} />
              {select(t('exportProfiles.language'), o.language, ['de', 'en'], null, (v) => set({ language: v as PayoutExportOptions['language'] }))}
            </SimpleGrid>
          );
        }}
      />
    </Panel>
  );
}
