import { Select, Text } from '@mantine/core';
import {
  COST_EXPORT_KINDS,
  COST_EXPORT_LOOKUP_KEYS,
  COST_EXPORT_PLACEHOLDERS,
  COST_EXPORT_SOURCES,
  type CostExportOptions,
  type CostExportPreview,
  type CostExportProfile,
  DEFAULT_COST_EXPORT_PROFILES,
} from '@forga/cost-recovery-contracts';
import { send, useTranslation } from '@forga/web-sdk';
import { ExportProfileEditor, Panel } from '@forga/web-ui';

/** Settings: the handover profiles to the treasury (shared editor of the shell with the option of this module). */
export function ExportProfilesPanel({ profiles, onChange }: { profiles: CostExportProfile[]; onChange: (profiles: CostExportProfile[]) => void }) {
  const { t } = useTranslation('cost-recovery');
  const sources = COST_EXPORT_SOURCES.map((s) => ({ key: s.key, kind: s.kind, label: t(`exportProfiles.sources.${s.key}`) }));
  const lookups = COST_EXPORT_LOOKUP_KEYS.map((key) => ({
    key,
    label: t(`exportProfiles.lookupKinds.${key}`),
    values: COST_EXPORT_KINDS.map((k) => ({ value: k, label: t(`exportProfiles.kinds.${k}`) })),
  }));
  return (
    <Panel title={t('exportProfiles.title')} mt="md">
      <Text size="sm" c="dimmed" mb="sm">{t('exportProfiles.hint')}</Text>
      <ExportProfileEditor<CostExportProfile>
        profiles={profiles}
        onChange={onChange}
        sources={sources}
        placeholders={[...COST_EXPORT_PLACEHOLDERS]}
        lookups={lookups}
        defaults={DEFAULT_COST_EXPORT_PROFILES}
        previewKey="cost-recovery.handover"
        preview={(profile) => send<CostExportPreview>('POST', 'cost-recovery/export-profiles/preview', { profile })}
        renderOptions={(profile, setOptions) => (
          <Select
            label={t('exportProfiles.language')}
            data={[{ value: 'de', label: 'Deutsch' }, { value: 'en', label: 'English' }]}
            value={profile.options.language}
            onChange={(v) => v && setOptions({ ...profile.options, language: v as CostExportOptions['language'] })}
            allowDeselect={false}
            w={200}
          />
        )}
      />
    </Panel>
  );
}
