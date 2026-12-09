import { Select, Table, Text } from '@mantine/core';
import { type CatalogEntry, type ChartText, chartText, type Department, type ImportedChart, setNodeBinding } from '@forga/masterdata-contracts';
import { useTranslation } from '@forga/web-sdk';

/** Binding table of an imported chart: every function box with its function and department (or whole brigade). */
export function ImportedEditor({ chart, offices, departments, onChange }: { chart: ImportedChart; offices: CatalogEntry[]; departments: Department[]; onChange: (chart: ImportedChart) => void }) {
  const { t, i18n } = useTranslation('masterdata');
  const language = i18n.language === 'en' ? 'en' : 'de';
  const holders = new Set(chart.scene.nodes.map((n) => n.holderOf).filter(Boolean));
  const rows = chart.scene.nodes.filter((n) => n.kind === 'title' && holders.has(n.id));
  const officeOptions = offices.filter((o) => o.active).map((o) => ({ value: o.key, label: o.name[language] }));
  const departmentOptions = [{ value: '', label: t('orgChart.editor.noDepartment') }, ...departments.map((d) => ({ value: d.id, label: d.name }))];
  return (
    <div style={{ overflowX: 'auto' }}>
      <Text size="sm" c="dimmed" mb="xs">{t('orgChart.imported.hint')}</Text>
      <Table withRowBorders>
        <Table.Thead>
          <Table.Tr>
            <Table.Th>{t('orgChart.imported.box')}</Table.Th>
            <Table.Th>{t('orgChart.imported.column')}</Table.Th>
            <Table.Th>{t('orgChart.editor.office')}</Table.Th>
            <Table.Th>{t('orgChart.editor.department')}</Table.Th>
          </Table.Tr>
        </Table.Thead>
        <Table.Tbody>
          {rows.map((node) => {
            const title = chartText(node.text as ChartText | undefined, language);
            return (
              <Table.Tr key={node.id}>
                <Table.Td>{title}</Table.Td>
                <Table.Td>{node.column ?? '–'}</Table.Td>
                <Table.Td>
                  <Select size="xs" clearable searchable aria-label={t('orgChart.imported.officeFor', { name: title })} data={officeOptions} value={node.binding?.office ?? null} w={220} onChange={(v) => onChange(setNodeBinding(chart, node.id, v ? { office: v, departmentId: node.binding?.departmentId ?? null } : null))} />
                </Table.Td>
                <Table.Td>
                  <Select size="xs" aria-label={t('orgChart.imported.departmentFor', { name: title })} data={departmentOptions} disabled={!node.binding} allowDeselect={false} value={node.binding?.departmentId ?? ''} w={200} onChange={(v) => node.binding && onChange(setNodeBinding(chart, node.id, { office: node.binding.office, departmentId: v || null }))} />
                </Table.Td>
              </Table.Tr>
            );
          })}
        </Table.Tbody>
      </Table>
    </div>
  );
}
