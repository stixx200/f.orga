import { Badge, Group, Select, Switch, Table, Text } from '@mantine/core';
import { useMemo, useState } from 'react';
import { type CatalogEntry, chartText, type ImportedChart, importedFunctionGroups, setNodesOffice } from '@forga/masterdata-contracts';
import { useTranslation } from '@forga/web-sdk';

/**
 * Binding table of an imported chart: one row per function (title and area), not per box. A chart has hundreds of boxes
 * but a few dozen functions; the department of every box follows from its column in the file.
 */
export function ImportedEditor({ chart, offices, onChange }: { chart: ImportedChart; offices: CatalogEntry[]; onChange: (chart: ImportedChart) => void }) {
  const { t, i18n } = useTranslation('masterdata');
  const language = i18n.language === 'en' ? 'en' : 'de';
  const [onlyOpen, setOnlyOpen] = useState(false);
  const groups = useMemo(() => importedFunctionGroups(chart, language), [chart, language]);
  const officeOptions = useMemo(() => offices.filter((o) => o.active).map((o) => ({ value: o.key, label: o.name[language] })), [offices, language]);
  const shown = onlyOpen ? groups.filter((g) => g.office !== undefined && g.office === null) : groups;
  const open = groups.filter((g) => g.office === null).length;
  return (
    <div style={{ overflowX: 'auto' }}>
      <Text size="sm" c="dimmed" mb="xs">{t('orgChart.imported.hint')}</Text>
      <Group justify="space-between" mb="xs">
        <Badge variant="light" color={open > 0 ? 'orange' : 'green'}>{t('orgChart.imported.open', { count: open })}</Badge>
        <Switch size="xs" checked={onlyOpen} onChange={(e) => setOnlyOpen(e.currentTarget.checked)} label={t('orgChart.imported.onlyOpen')} />
      </Group>
      <Table withRowBorders>
        <Table.Thead>
          <Table.Tr>
            <Table.Th>{t('orgChart.imported.box')}</Table.Th>
            <Table.Th>{t('orgChart.imported.area')}</Table.Th>
            <Table.Th>{t('orgChart.imported.count')}</Table.Th>
            <Table.Th>{t('orgChart.editor.office')}</Table.Th>
          </Table.Tr>
        </Table.Thead>
        <Table.Tbody>
          {shown.map((group) => {
            const title = chartText(group.title, language);
            return (
              <Table.Tr key={group.key}>
                <Table.Td>{title}</Table.Td>
                <Table.Td>{group.area ?? '–'}</Table.Td>
                <Table.Td>{group.nodeIds.length}</Table.Td>
                <Table.Td>
                  <Select
                    size="xs"
                    clearable
                    searchable
                    aria-label={t('orgChart.imported.officeFor', { name: group.area ? `${title} (${group.area})` : title })}
                    placeholder={group.office === undefined ? t('orgChart.imported.mixed') : undefined}
                    data={officeOptions}
                    value={group.office ?? null}
                    w={260}
                    onChange={(v) => onChange(setNodesOffice(chart, group.nodeIds, v))}
                  />
                </Table.Td>
              </Table.Tr>
            );
          })}
        </Table.Tbody>
      </Table>
    </div>
  );
}
