import { ActionIcon, Button, Code, Group, Modal, ScrollArea, Select, SimpleGrid, Stack, Switch, Table, Tabs, Text, TextInput } from '@mantine/core';
import { useDebouncedValue } from '@mantine/hooks';
import { IconArrowDown, IconArrowUp, IconListDetails, IconTrash } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { useState, type ReactNode } from 'react';
import { EXPORT_SOURCE_CONSTANT, EXPORT_SOURCE_EMPTY, type ExportColumn, type ExportPreview, type ExportProfile } from '@forga/core-contracts';
import { useTranslation } from '@forga/web-sdk';
import { ConfirmDialog } from './Dialogs';
import { Notice } from './Notice';

/** A source (column content) a consumer offers; `label` is the translated name. */
export interface ExportSourceOption {
  key: string;
  kind: 'data' | 'verbatim' | 'template';
  label: string;
}

/** A key a mapping table can depend on (e.g. the kind or the department); `values` are the known keys with their names. */
export interface ExportLookupOption {
  key: string;
  label: string;
  values?: { value: string; label: string }[];
}

export interface ExportProfileEditorProps<P extends ExportProfile> {
  profiles: P[];
  onChange: (profiles: P[]) => void;
  sources: ExportSourceOption[];
  /** Placeholders of the templates, shown as help. */
  placeholders: string[];
  lookups: ExportLookupOption[];
  /** Built-in profiles ("reset to default"). */
  defaults: P[];
  /** Fields for the options of the consumer, below the format options. */
  renderOptions?: (profile: P, setOptions: (options: P['options']) => void) => ReactNode;
  /** Renders the (unsaved) profile with the consumer's endpoint; the result is shown as table. */
  preview: (profile: P) => Promise<ExportPreview>;
  /** Extra info below the preview table (e.g. persons left out). */
  previewNotice?: (preview: ExportPreview) => ReactNode;
  /** Identifies the consumer in the query key of the preview. */
  previewKey: string;
}

const clone = <T,>(value: T): T => JSON.parse(JSON.stringify(value)) as T;
const newKey = () => `profile-${Date.now().toString(36)}`;

/**
 * Shared editor for export profiles of any consumer (see `export_profiles.rs` in forga-core): profile list, file
 * format, columns with up/down/add/remove, source, text or template with placeholder help, mapping tables and a live
 * preview. The consumer supplies sources, placeholders, mapping keys, the preview endpoint and its own options.
 */
export function ExportProfileEditor<P extends ExportProfile>(props: ExportProfileEditorProps<P>) {
  const { profiles, onChange, sources, placeholders, lookups, defaults, renderOptions, preview, previewNotice, previewKey } = props;
  const { t } = useTranslation('common');
  const [active, setActive] = useState<string | null>(profiles[0]?.key ?? null);
  const [confirm, setConfirm] = useState<'remove' | 'reset' | null>(null);
  const [lookupColumn, setLookupColumn] = useState<number | null>(null);
  const current = profiles.find((p) => p.key === active) ?? profiles[0];
  const allSources: ExportSourceOption[] = [
    ...sources,
    { key: EXPORT_SOURCE_CONSTANT, kind: 'template', label: t('exportProfile.sources.constant') },
    { key: EXPORT_SOURCE_EMPTY, kind: 'data', label: t('exportProfile.sources.empty') },
  ];
  const update = (change: (p: P) => P) => current && onChange(profiles.map((p) => (p.key === current.key ? change(p) : p)));
  const setColumns = (columns: ExportColumn[]) => update((p) => ({ ...p, columns }));
  const setColumn = (index: number, change: Partial<ExportColumn>) => setColumns(current!.columns.map((c, i) => (i === index ? { ...c, ...change } : c)));
  const move = (index: number, by: number) => {
    const columns = [...current!.columns];
    const [item] = columns.splice(index, 1);
    columns.splice(index + by, 0, item!);
    setColumns(columns);
  };
  const setFormat = <K extends keyof P['format']>(key: K, value: P['format'][K]) => update((p) => ({ ...p, format: { ...p.format, [key]: value } }));

  const add = () => {
    const base = defaults[0] ?? current;
    if (!base) return;
    const profile = { ...clone(base), key: newKey(), name: t('exportProfile.newName') } as P;
    onChange([...profiles, profile]);
    setActive(profile.key);
  };
  const duplicate = () => {
    if (!current) return;
    const profile = { ...clone(current), key: newKey(), name: `${current.name} ${t('exportProfile.copySuffix')}`.slice(0, 80) } as P;
    onChange([...profiles, profile]);
    setActive(profile.key);
  };

  const [debounced] = useDebouncedValue(current ? JSON.stringify(current) : '', 600);
  const previewQuery = useQuery({
    queryKey: ['export-profile-preview', previewKey, debounced],
    queryFn: () => preview(JSON.parse(debounced) as P),
    enabled: Boolean(debounced),
    retry: false,
  });
  const data = previewQuery.data;

  const source = (key: string) => allSources.find((s) => s.key === key);
  // Translation keys must not contain the key separator "."; the values `;`, `,` and `.` get a word as key.
  const KEY_OF: Record<string, string> = { ';': 'semicolon', ',': 'comma', '.': 'point' };
  const optionLabel = (o: { value: string }, prefix: string) => ({ value: o.value, label: t(`${prefix}.${KEY_OF[o.value] ?? o.value}`) });
  const select = (label: string, value: string, options: string[], prefix: string, on: (v: string) => void) => (
    <Select label={label} data={options.map((v) => optionLabel({ value: v }, prefix))} value={value} onChange={(v) => v && on(v)} allowDeselect={false} />
  );

  return (
    <Stack gap="md">
      {profiles.length > 0 && (
        <Tabs value={current?.key ?? null} onChange={setActive}>
          <Tabs.List>
            {profiles.map((p) => <Tabs.Tab key={p.key} value={p.key}>{p.name || p.key}</Tabs.Tab>)}
          </Tabs.List>
        </Tabs>
      )}
      <Group gap="xs">
        <Button size="xs" variant="default" onClick={add}>{t('exportProfile.add')}</Button>
        <Button size="xs" variant="default" onClick={duplicate} disabled={!current}>{t('exportProfile.duplicate')}</Button>
        <Button size="xs" variant="default" color="red" onClick={() => setConfirm('remove')} disabled={!current}>{t('exportProfile.remove')}</Button>
        <Button size="xs" variant="subtle" onClick={() => setConfirm('reset')}>{t('exportProfile.reset')}</Button>
      </Group>
      <ConfirmDialog
        opened={confirm === 'remove'}
        onClose={() => setConfirm(null)}
        title={t('exportProfile.remove')}
        description={t('exportProfile.removeAsk', { name: current?.name ?? '' })}
        confirmLabel={t('exportProfile.remove')}
        onConfirm={() => {
          const rest = profiles.filter((p) => p.key !== current?.key);
          onChange(rest);
          setActive(rest[0]?.key ?? null);
          setConfirm(null);
        }}
      />
      <ConfirmDialog
        opened={confirm === 'reset'}
        onClose={() => setConfirm(null)}
        title={t('exportProfile.reset')}
        description={t('exportProfile.resetAsk')}
        confirmLabel={t('exportProfile.reset')}
        onConfirm={() => {
          const fresh = clone(defaults);
          onChange(fresh);
          setActive(fresh[0]?.key ?? null);
          setConfirm(null);
        }}
      />
      {!current && <Notice kind="info">{t('exportProfile.none')}</Notice>}
      {current && (
        <>
          <SimpleGrid cols={{ base: 1, sm: 3 }}>
            <TextInput label={t('exportProfile.name')} value={current.name} maxLength={80} onChange={(e) => update((p) => ({ ...p, name: e.currentTarget.value }))} error={current.name.trim() ? undefined : ' '} />
            {select(t('exportProfile.kind'), current.format.kind, ['csv', 'xlsx'], 'exportProfile.kinds', (v) => setFormat('kind', v as never))}
            <Select label={t('exportProfile.dateFormat')} data={['DD.MM.YYYY', 'YYYY-MM-DD', 'DD.MM.YY']} value={current.format.dateFormat} onChange={(v) => v && setFormat('dateFormat', v as never)} allowDeselect={false} />
            {select(t('exportProfile.decimalSeparator'), current.format.decimalSeparator, [',', '.'], 'exportProfile.decimalSeparators', (v) => setFormat('decimalSeparator', v as never))}
            {current.format.kind === 'csv' && select(t('exportProfile.delimiter'), current.format.delimiter, ['tab', ';', ','], 'exportProfile.delimiters', (v) => setFormat('delimiter', v as never))}
            {current.format.kind === 'csv' && select(t('exportProfile.encoding'), current.format.encoding, ['utf-8', 'windows-1252'], 'exportProfile.encodings', (v) => setFormat('encoding', v as never))}
            {current.format.kind === 'csv' && select(t('exportProfile.lineEnding'), current.format.lineEnding, ['crlf', 'lf'], 'exportProfile.lineEndings', (v) => setFormat('lineEnding', v as never))}
            <Switch mt="lg" label={t('exportProfile.header')} checked={current.format.header} onChange={(e) => setFormat('header', e.currentTarget.checked as never)} />
            {current.format.kind === 'csv' && current.format.encoding === 'utf-8' && <Switch mt="lg" label={t('exportProfile.bom')} checked={current.format.bom} onChange={(e) => setFormat('bom', e.currentTarget.checked as never)} />}
          </SimpleGrid>
          {renderOptions?.(current, (options) => update((p) => ({ ...p, options })))}
          <Text fw={600} size="sm">{t('exportProfile.columns')}</Text>
          <ScrollArea>
            <Table>
              <Table.Thead>
                <Table.Tr>
                  <Table.Th>{t('exportProfile.columnHeader')}</Table.Th>
                  <Table.Th>{t('exportProfile.source')}</Table.Th>
                  <Table.Th>{t('exportProfile.value')}</Table.Th>
                  <Table.Th />
                </Table.Tr>
              </Table.Thead>
              <Table.Tbody>
                {current.columns.map((c, index) => {
                  const kind = source(c.source)?.kind;
                  const takesValue = kind === 'template';
                  return (
                    <Table.Tr key={index}>
                      <Table.Td><TextInput aria-label={t('exportProfile.columnHeader')} value={c.header} maxLength={80} onChange={(e) => setColumn(index, { header: e.currentTarget.value })} /></Table.Td>
                      <Table.Td>
                        <Select
                          aria-label={t('exportProfile.source')}
                          data={allSources.map((s) => ({ value: s.key, label: s.label }))}
                          value={c.source}
                          onChange={(v) => v && setColumn(index, { source: v, lookup: source(v)?.kind === 'template' ? c.lookup : null })}
                          allowDeselect={false}
                          searchable
                          w={220}
                        />
                      </Table.Td>
                      <Table.Td><TextInput aria-label={t('exportProfile.value')} value={takesValue ? c.value : ''} disabled={!takesValue} maxLength={500} onChange={(e) => setColumn(index, { value: e.currentTarget.value })} /></Table.Td>
                      <Table.Td>
                        <Group gap={2} wrap="nowrap">
                          {takesValue && lookups.length > 0 && (
                            <ActionIcon variant={c.lookup?.entries.length ? 'light' : 'subtle'} aria-label={t('exportProfile.lookup')} title={t('exportProfile.lookup')} onClick={() => setLookupColumn(index)}><IconListDetails size={16} /></ActionIcon>
                          )}
                          <ActionIcon variant="subtle" aria-label={t('exportProfile.up')} disabled={index === 0} onClick={() => move(index, -1)}><IconArrowUp size={16} /></ActionIcon>
                          <ActionIcon variant="subtle" aria-label={t('exportProfile.down')} disabled={index === current.columns.length - 1} onClick={() => move(index, 1)}><IconArrowDown size={16} /></ActionIcon>
                          <ActionIcon variant="subtle" color="red" aria-label={t('exportProfile.removeColumn')} disabled={current.columns.length <= 1} onClick={() => setColumns(current.columns.filter((_, i) => i !== index))}><IconTrash size={16} /></ActionIcon>
                        </Group>
                      </Table.Td>
                    </Table.Tr>
                  );
                })}
              </Table.Tbody>
            </Table>
          </ScrollArea>
          <Group justify="space-between" align="flex-start">
            <Button size="xs" variant="default" onClick={() => setColumns([...current.columns, { header: '', source: sources[0]?.key ?? EXPORT_SOURCE_EMPTY, value: '', lookup: null }])}>{t('exportProfile.addColumn')}</Button>
            <Text size="xs" c="dimmed">{t('exportProfile.valueHint')} {t('exportProfile.placeholders')}: {placeholders.map((p) => <Code key={p} mr={4}>{`{${p}}`}</Code>)}</Text>
          </Group>
          <Text fw={600} size="sm">{t('exportProfile.preview')}</Text>
          {previewQuery.isError && <Notice kind="warning">{t('exportProfile.previewError')}</Notice>}
          {data && (
            <Stack gap="xs">
              <Text size="xs" c="dimmed">{data.sample === 'run' ? t('exportProfile.previewRun') : t('exportProfile.previewSynthetic')} · {t('exportProfile.previewRows', { shown: data.rows.length, count: data.rowCount })}</Text>
              {data.rows.length === 0 ? (
                <Text size="sm" c="dimmed">{t('exportProfile.previewEmpty')}</Text>
              ) : (
                <ScrollArea>
                  <Table withTableBorder withColumnBorders fz="xs">
                    <Table.Thead><Table.Tr>{data.columns.map((h, i) => <Table.Th key={i}>{h}</Table.Th>)}</Table.Tr></Table.Thead>
                    <Table.Tbody>{data.rows.map((r, i) => <Table.Tr key={i}>{r.map((cell, j) => <Table.Td key={j}>{cell}</Table.Td>)}</Table.Tr>)}</Table.Tbody>
                  </Table>
                </ScrollArea>
              )}
              {data.unsupportedCharacters && data.unsupportedCharacters.length > 0 && (
                <Notice kind="warning">{t('exportProfile.unsupported', { characters: [...new Set(data.unsupportedCharacters.map((u) => u.character))].join(' ') })}</Notice>
              )}
              {previewNotice?.(data)}
            </Stack>
          )}
          <LookupDialog
            column={lookupColumn === null ? null : current.columns[lookupColumn] ?? null}
            lookups={lookups}
            onClose={() => setLookupColumn(null)}
            onChange={(lookup) => lookupColumn !== null && setColumn(lookupColumn, { lookup })}
          />
        </>
      )}
    </Stack>
  );
}

function LookupDialog({ column, lookups, onClose, onChange }: { column: ExportColumn | null; lookups: ExportLookupOption[]; onClose: () => void; onChange: (lookup: ExportColumn['lookup']) => void }) {
  const { t } = useTranslation('common');
  const lookup = column?.lookup ?? null;
  const option = lookups.find((l) => l.key === lookup?.by);
  const entries = lookup?.entries ?? [];
  const setEntries = (next: { key: string; value: string }[]) => lookup && onChange({ ...lookup, entries: next });
  return (
    <Modal opened={column !== null} onClose={onClose} title={t('exportProfile.lookupTitle', { header: column?.header ?? '' })} size="lg">
      <Stack gap="sm">
        <Text size="sm" c="dimmed">{t('exportProfile.lookupHint')}</Text>
        <Select
          label={t('exportProfile.lookupBy')}
          data={lookups.map((l) => ({ value: l.key, label: l.label }))}
          value={lookup?.by ?? null}
          placeholder={t('exportProfile.lookupOff')}
          clearable
          onChange={(v) => onChange(v ? { by: v, entries: v === lookup?.by ? entries : [] } : null)}
        />
        {lookup && (
          <>
            <Table>
              <Table.Thead><Table.Tr><Table.Th>{t('exportProfile.lookupKey')}</Table.Th><Table.Th>{t('exportProfile.lookupValue')}</Table.Th><Table.Th /></Table.Tr></Table.Thead>
              <Table.Tbody>
                {entries.map((e, i) => (
                  <Table.Tr key={i}>
                    <Table.Td>
                      {option?.values ? (
                        <Select aria-label={t('exportProfile.lookupKey')} data={option.values} value={e.key || null} searchable onChange={(v) => setEntries(entries.map((x, j) => (j === i ? { ...x, key: v ?? '' } : x)))} />
                      ) : (
                        <TextInput aria-label={t('exportProfile.lookupKey')} value={e.key} maxLength={80} onChange={(ev) => setEntries(entries.map((x, j) => (j === i ? { ...x, key: ev.currentTarget.value } : x)))} />
                      )}
                    </Table.Td>
                    <Table.Td><TextInput aria-label={t('exportProfile.lookupValue')} value={e.value} maxLength={500} onChange={(ev) => setEntries(entries.map((x, j) => (j === i ? { ...x, value: ev.currentTarget.value } : x)))} /></Table.Td>
                    <Table.Td><ActionIcon variant="subtle" color="red" aria-label={t('exportProfile.removeColumn')} onClick={() => setEntries(entries.filter((_, j) => j !== i))}><IconTrash size={16} /></ActionIcon></Table.Td>
                  </Table.Tr>
                ))}
              </Table.Tbody>
            </Table>
            <Group><Button size="xs" variant="default" onClick={() => setEntries([...entries, { key: option?.values?.find((v) => !entries.some((e) => e.key === v.value))?.value ?? '', value: '' }])}>{t('exportProfile.lookupAdd')}</Button></Group>
          </>
        )}
      </Stack>
    </Modal>
  );
}
