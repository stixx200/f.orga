import { ActionIcon, Button, Checkbox, ColorInput, Group, NativeSelect, Select, Stack, Table, Tabs, Text, TextInput } from '@mantine/core';
import { IconArrowDown, IconArrowUp, IconPlus, IconTrash } from '@tabler/icons-react';
import { useState } from 'react';
import {
  addBox,
  addColumn,
  addGroup,
  addRow,
  CHART_PALETTE_KEYS,
  type ChartText,
  chartText,
  columnDepartments,
  type Department,
  generateChart,
  type GeneratorOffice,
  moveItem,
  removeBox,
  removeColumn,
  removeGroup,
  removeRow,
  STARTER_GROUPS,
  type StructuredChart,
  updateBox,
  updateColumn,
  updateGroup,
  updateRow,
  type CatalogEntry,
} from '@forga/masterdata-contracts';
import { useTranslation } from '@forga/web-sdk';
import { ResponsiveDialog } from '@forga/web-ui';

type Props = { chart: StructuredChart; offices: CatalogEntry[]; departments: Department[]; onChange: (chart: StructuredChart) => void };

/** Title in both languages; one is enough, the other falls back. */
function TextFields({ value, onChange, label }: { value: ChartText; onChange: (text: ChartText) => void; label: string }) {
  const { t } = useTranslation('masterdata');
  return (
    <Group gap="xs" wrap="nowrap" grow>
      <TextInput size="xs" aria-label={`${label} (de)`} placeholder={t('orgChart.editor.titleDe')} value={value.de ?? ''} onChange={(e) => onChange({ ...value, de: e.currentTarget.value })} />
      <TextInput size="xs" aria-label={`${label} (en)`} placeholder={t('orgChart.editor.titleEn')} value={value.en ?? ''} onChange={(e) => onChange({ ...value, en: e.currentTarget.value })} />
    </Group>
  );
}

function Order({ index, count, onMove, onRemove, label }: { index: number; count: number; onMove: (delta: number) => void; onRemove: () => void; label: string }) {
  const { t } = useTranslation('masterdata');
  return (
    <Group gap={2} wrap="nowrap">
      <ActionIcon variant="subtle" aria-label={t('orgChart.editor.up', { name: label })} disabled={index === 0} onClick={() => onMove(-1)}><IconArrowUp size={16} /></ActionIcon>
      <ActionIcon variant="subtle" aria-label={t('orgChart.editor.down', { name: label })} disabled={index === count - 1} onClick={() => onMove(1)}><IconArrowDown size={16} /></ActionIcon>
      <ActionIcon variant="subtle" color="red" aria-label={t('orgChart.editor.remove', { name: label })} onClick={onRemove}><IconTrash size={16} /></ActionIcon>
    </Group>
  );
}

function useOfficeOptions(offices: CatalogEntry[]) {
  const { i18n } = useTranslation('masterdata');
  const language = i18n.language === 'en' ? 'en' : 'de';
  return offices.filter((o) => o.active).map((o) => ({ value: o.key, label: o.name[language] }));
}

export function ChartEditor({ chart, offices, departments, onChange }: Props) {
  const { t, i18n } = useTranslation('masterdata');
  const officeOptions = useOfficeOptions(offices);
  const groupOptions = chart.groups.map((g) => ({ value: g.id, label: chartText(g.title, i18n.language) || g.id }));
  const departmentOptions = [{ value: '', label: t('orgChart.editor.noDepartment') }, ...departments.map((d) => ({ value: d.id, label: d.name }))];
  const boxOptions = [{ value: '', label: t('orgChart.editor.noParent') }, ...chart.boxes.map((b) => ({ value: b.id, label: chartText(b.title, i18n.language) || b.id }))];
  const officeName = (key: string) => officeOptions.find((o) => o.value === key)?.label ?? key;
  const palette = CHART_PALETTE_KEYS;

  return (
    <Tabs defaultValue="rows" keepMounted={false}>
      <Tabs.List>
        <Tabs.Tab value="rows">{t('orgChart.editor.rows')}</Tabs.Tab>
        <Tabs.Tab value="columns">{t('orgChart.editor.columns')}</Tabs.Tab>
        <Tabs.Tab value="boxes">{t('orgChart.editor.boxes')}</Tabs.Tab>
        <Tabs.Tab value="groups">{t('orgChart.editor.groups')}</Tabs.Tab>
      </Tabs.List>

      <Tabs.Panel value="rows" pt="sm">
        <Stack gap="xs">
          <Text size="sm" c="dimmed">{t('orgChart.editor.rowsHint')}</Text>
          {chart.rows.map((row, index) => (
            <Group key={row.id} gap="xs" wrap="wrap" align="end">
              <Select size="xs" label={t('orgChart.editor.office')} searchable data={officeOptions} value={row.office} onChange={(v) => v && onChange(updateRow(chart, row.id, { office: v }))} w={200} />
              <Select size="xs" label={t('orgChart.editor.group')} data={groupOptions} value={row.group} onChange={(v) => v && onChange(updateRow(chart, row.id, { group: v }))} w={170} allowDeselect={false} />
              <Select
                size="xs"
                label={t('orgChart.editor.scope')}
                data={(['department', 'brigade', 'all'] as const).map((s) => ({ value: s, label: t(`orgChart.editor.scopes.${s}`) }))}
                value={row.scope}
                onChange={(v) => v && onChange(updateRow(chart, row.id, { scope: v as typeof row.scope }))}
                w={190}
                allowDeselect={false}
              />
              <Order index={index} count={chart.rows.length} label={officeName(row.office)} onMove={(d) => onChange({ ...chart, rows: moveItem(chart.rows, row.id, d) })} onRemove={() => onChange(removeRow(chart, row.id))} />
            </Group>
          ))}
          <Button size="xs" variant="light" leftSection={<IconPlus size={14} />} disabled={chart.groups.length === 0 || officeOptions.length === 0} onClick={() => onChange(addRow(chart, { office: officeOptions[0]?.value ?? '', group: chart.groups[0]?.id ?? '', scope: 'department' }))} style={{ alignSelf: 'start' }}>
            {t('orgChart.editor.addRow')}
          </Button>
        </Stack>
      </Tabs.Panel>

      <Tabs.Panel value="columns" pt="sm">
        <Stack gap="xs">
          <Text size="sm" c="dimmed">{t('orgChart.editor.columnsHint')}</Text>
          <TextFields label={t('orgChart.editor.brigadeColumn')} value={chart.brigadeColumn ?? { de: 'Gesamtwehr', en: 'Whole brigade' }} onChange={(text) => onChange({ ...chart, brigadeColumn: text })} />
          {chart.columns.map((column, index) => (
            <Group key={column.id} gap="xs" wrap="wrap" align="end">
              <Select size="xs" label={t('orgChart.editor.department')} data={departmentOptions} value={column.departmentId ?? ''} onChange={(v) => onChange(updateColumn(chart, column.id, { departmentId: v || null }))} w={200} allowDeselect={false} />
              <div style={{ flex: 1, minWidth: 260 }}>
                <TextFields label={t('orgChart.editor.title_')} value={column.title} onChange={(text) => onChange(updateColumn(chart, column.id, { title: text }))} />
              </div>
              <Order index={index} count={chart.columns.length} label={chartText(column.title, i18n.language)} onMove={(d) => onChange({ ...chart, columns: moveItem(chart.columns, column.id, d) })} onRemove={() => onChange(removeColumn(chart, column.id))} />
            </Group>
          ))}
          <Group gap="xs">
            <Button size="xs" variant="light" leftSection={<IconPlus size={14} />} onClick={() => onChange(addColumn(chart, { de: '' }, null))}>{t('orgChart.editor.addColumn')}</Button>
            <Button size="xs" variant="subtle" onClick={() => onChange({ ...chart, columns: columnDepartments(departments).map((d, i) => ({ id: `c${i + 1}`, title: { de: d.name, en: d.name }, departmentId: d.id })) })}>{t('orgChart.editor.columnsFromDepartments')}</Button>
          </Group>
        </Stack>
      </Tabs.Panel>

      <Tabs.Panel value="boxes" pt="sm">
        <Stack gap="xs">
          <Text size="sm" c="dimmed">{t('orgChart.editor.boxesHint')}</Text>
          {chart.boxes.map((box, index) => (
            <Group key={box.id} gap="xs" wrap="wrap" align="end">
              <div style={{ flex: 1, minWidth: 260 }}>
                <TextFields label={t('orgChart.editor.title_')} value={box.title} onChange={(text) => onChange(updateBox(chart, box.id, { title: text }))} />
              </div>
              <Select size="xs" label={t('orgChart.editor.office')} clearable searchable data={officeOptions} value={box.binding?.office ?? null} onChange={(v) => onChange(updateBox(chart, box.id, { binding: v ? { office: v, departmentId: box.binding?.departmentId ?? null } : null }))} w={190} />
              <Select size="xs" label={t('orgChart.editor.department')} data={departmentOptions} disabled={!box.binding} value={box.binding?.departmentId ?? ''} onChange={(v) => box.binding && onChange(updateBox(chart, box.id, { binding: { office: box.binding.office, departmentId: v || null } }))} w={170} allowDeselect={false} />
              <Select size="xs" label={t('orgChart.editor.group')} data={groupOptions} value={box.group} onChange={(v) => v && onChange(updateBox(chart, box.id, { group: v }))} w={150} allowDeselect={false} />
              <Select size="xs" label={t('orgChart.editor.parent')} data={boxOptions.filter((o) => o.value !== box.id)} value={box.parent ?? ''} onChange={(v) => onChange(updateBox(chart, box.id, { parent: v || null }))} w={170} allowDeselect={false} />
              <Order index={index} count={chart.boxes.length} label={chartText(box.title, i18n.language)} onMove={(d) => onChange({ ...chart, boxes: moveItem(chart.boxes, box.id, d) })} onRemove={() => onChange(removeBox(chart, box.id))} />
            </Group>
          ))}
          <Button size="xs" variant="light" leftSection={<IconPlus size={14} />} disabled={chart.groups.length === 0} onClick={() => onChange(addBox(chart, { title: { de: '' }, group: chart.groups[0]?.id ?? '', parent: chart.boxes[0]?.id ?? null, binding: null }))} style={{ alignSelf: 'start' }}>
            {t('orgChart.editor.addBox')}
          </Button>
          {chart.boxes.length > 0 && (
            <Select size="xs" label={t('orgChart.editor.columnsParent')} data={boxOptions} value={chart.columnsParent ?? ''} onChange={(v) => onChange({ ...chart, columnsParent: v || null })} w={260} allowDeselect={false} />
          )}
        </Stack>
      </Tabs.Panel>

      <Tabs.Panel value="groups" pt="sm">
        <Stack gap="xs">
          <Text size="sm" c="dimmed">{t('orgChart.editor.groupsHint')}</Text>
          {chart.groups.map((group, index) => (
            <Group key={group.id} gap="xs" wrap="wrap" align="end">
              <div style={{ flex: 1, minWidth: 260 }}>
                <TextFields label={t('orgChart.editor.title_')} value={group.title} onChange={(text) => onChange(updateGroup(chart, group.id, { title: text }))} />
              </div>
              <ColorInput size="xs" label={t('orgChart.editor.color')} format="hex" swatches={palette.map((p) => PALETTE_HEX[p] ?? '#647687')} value={PALETTE_HEX[group.color] ?? group.color} onChange={(hex) => /^#[0-9a-fA-F]{6}$/.test(hex) && onChange(updateGroup(chart, group.id, { color: paletteKeyOf(hex) }))} w={170} />
              <Order index={index} count={chart.groups.length} label={chartText(group.title, i18n.language)} onMove={(d) => onChange({ ...chart, groups: moveItem(chart.groups, group.id, d) })} onRemove={() => onChange(removeGroup(chart, group.id))} />
            </Group>
          ))}
          <Button size="xs" variant="light" leftSection={<IconPlus size={14} />} onClick={() => onChange(addGroup(chart, { de: '' }, 'grey'))} style={{ alignSelf: 'start' }}>{t('orgChart.editor.addGroup')}</Button>
        </Stack>
      </Tabs.Panel>
    </Tabs>
  );
}

// The title colours of the palette keys, for the colour picker.
const PALETTE_HEX: Record<string, string> = { blue: '#1ba1e2', green: '#60a917', red: '#a20025', orange: '#f0a30a', purple: '#76608a', teal: '#0e8088', grey: '#647687' };
const paletteKeyOf = (hex: string) => Object.entries(PALETTE_HEX).find(([, v]) => v.toLowerCase() === hex.toLowerCase())?.[0] ?? hex.toLowerCase();

// ---------------------------------------------------------------------------------------------------------------
// Generator
// ---------------------------------------------------------------------------------------------------------------

type Choice = { top: boolean; scope: 'none' | 'department' | 'brigade' | 'all'; group: string };

/** Wizard: ticks offices and areas, the layout follows from it. */
export function GeneratorDialog({ offices, departments, onGenerate, onClose }: { offices: CatalogEntry[]; departments: Department[]; onGenerate: (chart: StructuredChart) => void; onClose: () => void }) {
  const { t, i18n } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const language = i18n.language === 'en' ? 'en' : 'de';
  const candidates = offices.filter((o) => o.active);
  const [filter, setFilter] = useState('');
  const visible = candidates.filter((o) => !filter.trim() || o.name[language].toLowerCase().includes(filter.trim().toLowerCase()));
  const [choices, setChoices] = useState<Record<string, Choice>>(() => Object.fromEntries(candidates.map((o) => [o.key, { top: false, scope: 'none', group: STARTER_GROUPS[0]?.id ?? '' } as Choice])));
  const columnCandidates = columnDepartments(departments.map((d) => ({ id: d.id, name: d.name, type: d.type, parentId: d.parentId ?? null })));
  const [selectedDepartments, setSelectedDepartments] = useState<Set<string>>(() => new Set(columnCandidates.map((d) => d.id)));
  const set = (key: string, patch: Partial<Choice>) => setChoices((c) => ({ ...c, [key]: { ...(c[key] as Choice), ...patch } }));
  const generate = () => {
    const names: GeneratorOffice[] = candidates.map((o) => ({ key: o.key, name: { de: o.name.de, en: o.name.en } }));
    const picked = candidates.filter((o) => choices[o.key]);
    const chart = generateChart({
      groups: STARTER_GROUPS,
      departments: columnCandidates.filter((d) => selectedDepartments.has(d.id)),
      offices: names,
      leadership: picked.filter((o) => choices[o.key]?.top).map((o) => ({ office: o.key, group: choices[o.key]?.group ?? '' })),
      rows: picked.filter((o) => choices[o.key]?.scope !== 'none').map((o) => ({ office: o.key, group: choices[o.key]?.group ?? '', scope: (choices[o.key]?.scope ?? 'department') as 'department' | 'brigade' | 'all' })),
    });
    onGenerate(chart);
  };
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('orgChart.generator.title')}
      size="xl"
      actions={
        <>
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button onClick={generate}>{t('orgChart.generator.submit')}</Button>
        </>
      }
    >
      <Stack gap="md">
        <Text size="sm">{t('orgChart.generator.hint')}</Text>
        <div>
          <Text fw={600} size="sm" mb={4}>{t('orgChart.generator.departments')}</Text>
          <Group gap="md">
            {columnCandidates.map((d) => (
              <Checkbox key={d.id} label={d.name} checked={selectedDepartments.has(d.id)} onChange={(e) => { const checked = e.currentTarget.checked; setSelectedDepartments((s) => { const n = new Set(s); if (checked) n.add(d.id); else n.delete(d.id); return n; }); }} />
            ))}
          </Group>
        </div>
        <TextInput size="xs" aria-label={t('orgChart.generator.filter')} placeholder={t('orgChart.generator.filter')} value={filter} onChange={(e) => setFilter(e.currentTarget.value)} />
        <div style={{ overflowX: 'auto' }}>
          <Table withRowBorders>
            <Table.Thead>
              <Table.Tr>
                <Table.Th>{t('orgChart.editor.office')}</Table.Th>
                <Table.Th>{t('orgChart.generator.top')}</Table.Th>
                <Table.Th>{t('orgChart.editor.scope')}</Table.Th>
                <Table.Th>{t('orgChart.editor.group')}</Table.Th>
              </Table.Tr>
            </Table.Thead>
            <Table.Tbody>
              {visible.map((o) => (
                <Table.Tr key={o.key}>
                  <Table.Td>{o.name[language]}</Table.Td>
                  <Table.Td><Checkbox aria-label={t('orgChart.generator.topFor', { name: o.name[language] })} checked={choices[o.key]?.top ?? false} onChange={(e) => set(o.key, { top: e.currentTarget.checked })} /></Table.Td>
                  <Table.Td>
                    <NativeSelect size="xs" aria-label={t('orgChart.generator.scopeFor', { name: o.name[language] })} w={190} value={choices[o.key]?.scope ?? 'none'} onChange={(e) => set(o.key, { scope: e.currentTarget.value as Choice['scope'] })} data={(['none', 'department', 'brigade', 'all'] as const).map((s) => ({ value: s, label: s === 'none' ? t('orgChart.generator.noRow') : t(`orgChart.editor.scopes.${s}`) }))} />
                  </Table.Td>
                  <Table.Td>
                    <NativeSelect size="xs" aria-label={t('orgChart.generator.groupFor', { name: o.name[language] })} w={190} value={choices[o.key]?.group ?? ''} onChange={(e) => set(o.key, { group: e.currentTarget.value })} data={STARTER_GROUPS.map((g) => ({ value: g.id, label: chartText(g.title, language) }))} />
                  </Table.Td>
                </Table.Tr>
              ))}
            </Table.Tbody>
          </Table>
        </div>
      </Stack>
    </ResponsiveDialog>
  );
}
