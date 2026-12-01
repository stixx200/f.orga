import { Badge, Button, Group, Paper, Stack, Text } from '@mantine/core';
import type { Item } from '@forga/equipment-contracts';
import { apiUrl, useLocalized, useTranslation } from '@forga/web-sdk';
import { Notice, ResponsiveDialog } from '@forga/web-ui';
import { RoutineDocumentButton } from '../forms';
import { DueDate } from '../parts';

/**
 * First step of an inspection started from an item: choose which inspection of the item to carry out. Each inspection
 * shows what it asks for (check points, form, approval, PDF routine) and offers the procedure as a printable sheet to
 * take along; "Carry out" opens the recording dialog for it.
 */
export function InspectionStart({ item, onChoose, onClose }: { item: Item; onChoose: (inspectionKey: string) => void; onClose: () => void }) {
  const { t, i18n } = useTranslation('equipment');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const dueOf = (key: string) => item.dues.find((d) => d.key === key);
  // Overdue and soon due first, then the others by name.
  const types = item.inspections.toSorted((a, b) => String(dueOf(a.key)?.dueOn ?? '9999').localeCompare(String(dueOf(b.key)?.dueOn ?? '9999')) || localized(a.name).localeCompare(localized(b.name)));
  return (
    <ResponsiveDialog opened onClose={onClose} title={t('inspection.chooseTitle')} size="lg" actions={<Group justify="flex-end"><Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button></Group>}>
      <Stack gap="sm">
        <Text size="sm" c="dimmed">{t('inspection.chooseHint', { item: `${item.inventoryNumber} · ${item.name}` })}</Text>
        {types.length === 0 && <Notice kind="warning">{t('inspection.noTypes')}</Notice>}
        {types.map((type) => {
          const due = dueOf(type.key);
          return (
            <Paper key={type.key} withBorder p="sm" radius="md">
              <Group justify="space-between" align="flex-start" wrap="wrap">
                <Stack gap={4} style={{ flex: '1 1 220px' }}>
                  <Text fw={700} size="sm">{localized(type.name)}</Text>
                  <Group gap={6}>
                    {type.checklist.length > 0 && <Badge variant="light" color="gray">{t('inspection.points', { count: type.checklist.length })}</Badge>}
                    {type.form.kind === 'fillable' && <Badge variant="light" color="blue">{t('inspection.kindFillable')}</Badge>}
                    {type.form.kind === 'approval' && <Badge variant="light" color="teal">{t('inspection.kindApproval')}</Badge>}
                    {type.form.kind === 'document' && <Badge variant="light" color="grape">{t('inspection.kindDocument')}</Badge>}
                    {type.intervalMonths ? <Badge variant="outline" color="gray">{t('inspection.months', { count: type.intervalMonths })}</Badge> : null}
                  </Group>
                  <Group gap="xs"><Text size="xs" c="dimmed">{t('inspection.due')}:</Text><DueDate dueOn={due?.dueOn ?? null} notRecorded={due?.notRecorded} /></Group>
                </Stack>
                <Group gap="xs" wrap="wrap">
                  <RoutineDocumentButton inspectionKey={type.key} />
                  <Button size="compact-sm" variant="default" component="a" target="_blank" rel="noopener" href={apiUrl('core/lists/equipment.inspection-sheet/export/pdf', { itemId: item.id, inspectionKey: type.key, lang: i18n.language })}>
                    {t('inspection.sheet')}
                  </Button>
                  <Button size="compact-sm" onClick={() => onChoose(type.key)}>{t('inspection.carryOut')}</Button>
                </Group>
              </Group>
            </Paper>
          );
        })}
      </Stack>
    </ResponsiveDialog>
  );
}
