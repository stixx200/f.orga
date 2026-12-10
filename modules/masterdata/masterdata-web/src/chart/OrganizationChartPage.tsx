import { ActionIcon, Button, FileButton, Group, List, Loader, Stack, Text, Tooltip } from '@mantine/core';
import { IconArrowsMaximize, IconDownload, IconFileExport, IconPrinter, IconZoomIn, IconZoomOut } from '@tabler/icons-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  type ChartBinding,
  ChartDefinition,
  ChartExport,
  ChartImportResult,
  chartPalette,
  chartText,
  exportDefinition,
  type GeneratorOffice,
  indexAssignments,
  rebindDefinition,
  type RebindReport,
  sceneOf,
  starterChart,
} from '@forga/masterdata-contracts';
import { can, send, useSession, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, EmptyState, Notice, notifyError, PageHeader, Panel, useAction } from '@forga/web-ui';
import { MANAGE, useCatalog, useDepartments } from '../api';
import { CHART_KEY, deleteChart, saveChart, useOrganizationChart } from './api';
import { ChartEditor, GeneratorDialog } from './ChartEditor';
import { ChartSvg, ChartTextAlternative } from './ChartSvg';
import { ImportDialog } from './ImportDialog';
import { ImportedEditor } from './ImportedEditor';

const MIN_FIT_WIDTH = 720;
const CATALOGS_MANAGE = 'masterdata.catalogs.manage';

function download(name: string, type: string, content: string) {
  const url = URL.createObjectURL(new Blob([content], { type }));
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  URL.revokeObjectURL(url);
}

/** Print: only the chart (with legend) on landscape pages, without the scroll frame. */
const PRINT_CSS = `@media print { @page { size: landscape; margin: 8mm } html, body { height: auto !important; overflow: visible !important } body * { visibility: hidden } .orgchart-print, .orgchart-print * { visibility: visible } .orgchart-print { position: absolute; left: 0; top: 0; width: 100%; max-height: none !important; overflow: visible !important; border: 0 !important } .orgchart-print svg { width: 100% !important; height: auto !important } }`;

/** `embedded`: the chart is a tab of the organization page, so the page header is replaced by a toolbar with its actions. */
export function OrganizationChartPage({ embedded = false }: { embedded?: boolean } = {}) {
  const { t, i18n } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const language = i18n.language;
  const session = useSession().data;
  const chartQuery = useOrganizationChart();
  const offices = useCatalog('office');
  const departments = useDepartments();
  const [draft, setDraft] = useState<ChartDefinition | null>(null);
  const [importing, setImporting] = useState<ChartImportResult | null>(null);
  const [rebind, setRebind] = useState<RebindReport | null>(null);
  const [generating, setGenerating] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [zoom, setZoom] = useState<number | null>(null);
  const [containerWidth, setContainerWidth] = useState(1000);
  const [importError, setImportError] = useState<string | null>(null);
  const [holder, setHolder] = useState<HTMLDivElement | null>(null);
  const svg = useRef<SVGSVGElement>(null);

  useEffect(() => {
    if (!holder) return;
    const observer = new ResizeObserver(() => setContainerWidth(holder.clientWidth));
    observer.observe(holder);
    return () => observer.disconnect();
  }, [holder]);

  const data = chartQuery.data;
  const canManage = (data?.canManage ?? false) && can(session, MANAGE);
  const officeEntries = useMemo(() => offices.data ?? [], [offices.data]);
  const departmentEntries = useMemo(() => departments.data ?? [], [departments.data]);
  const holders = useMemo(() => indexAssignments(data?.assignments ?? []), [data?.assignments]);
  // One bad document must never lock everybody out: it is parsed here and shown as an error with the way out.
  const storedRaw = data?.definition;
  const stored = useMemo(() => {
    if (storedRaw == null) return { definition: null as ChartDefinition | null, invalid: false };
    const parsed = ChartDefinition.safeParse(storedRaw);
    return parsed.success ? { definition: parsed.data, invalid: false } : { definition: null, invalid: true };
  }, [storedRaw]);
  const shown: ChartDefinition | null = draft ?? stored.definition;
  const officeNames = useMemo(() => Object.fromEntries(officeEntries.map((o) => [o.key, { de: o.name.de, en: o.name.en }])), [officeEntries]);
  const scene = useMemo(
    () =>
      shown
        ? sceneOf(shown, {
            officeNames,
            language,
            holderLines: (binding: ChartBinding) => Math.min(40, Math.max(1, holders.get(`${binding.office}@${binding.departmentId ?? '*'}`)?.length ?? 1)),
          })
        : null,
    [shown, officeNames, holders, language],
  );
  const labels = { chart: t('orgChart.title'), hidden: t('orgChart.hiddenHolder'), vacant: '–' };

  const save = useAction((definition: ChartDefinition) => saveChart(definition, data?.version ?? 0), {
    success: t('orgChart.saved'),
    invalidate: [CHART_KEY],
    onSuccess: () => {
      setDraft(null);
      setRebind(null);
    },
  });
  const remove = useAction(() => deleteChart(), { success: t('orgChart.deleted'), invalidate: [CHART_KEY], onSuccess: () => setDeleting(false) });

  const startStarter = () => {
    const names: GeneratorOffice[] = officeEntries.map((o) => ({ key: o.key, name: { de: o.name.de, en: o.name.en } }));
    setDraft(starterChart(names, departmentEntries.map((d) => ({ id: d.id, name: d.name, type: d.type, parentId: d.parentId ?? null }))));
  };

  const importDrawio = async (file: File | null) => {
    if (!file) return;
    setImportError(null);
    try {
      const answer = await send<unknown>('POST', 'masterdata/organization-chart/import', { xml: await file.text(), fileName: file.name });
      const parsed = ChartImportResult.safeParse(answer);
      if (!parsed.success) throw new Error('invalid');
      setImporting(parsed.data);
    } catch (error) {
      if (error instanceof Error && error.message === 'invalid') setImportError(t('orgChart.importInvalidAnswer'));
      else notifyError(error);
    }
  };

  /** JSON of another installation: offices and departments are re-bound by key/name, the result is a draft to confirm. */
  const importJson = async (file: File | null) => {
    if (!file) return;
    setImportError(null);
    try {
      const raw: unknown = JSON.parse(await file.text());
      const envelope = ChartExport.safeParse(raw);
      const bare = ChartDefinition.safeParse(raw);
      if (!envelope.success && !bare.success) throw new Error('invalid');
      const source = envelope.success ? envelope.data : { definition: bare.data as ChartDefinition, offices: {}, departments: {} };
      const { definition, report } = rebindDefinition(source, { offices: officeEntries, departments: departmentEntries });
      setDraft(definition);
      setRebind(report);
    } catch {
      setImportError(t('orgChart.importInvalid'));
    }
  };

  const width = zoom ? Math.round((scene?.width ?? 1) * zoom) : Math.max(MIN_FIT_WIDTH, containerWidth);
  const changeZoom = (factor: number) => {
    const current = zoom ?? width / (scene?.width ?? 1);
    setZoom(Math.min(3, Math.max(0.2, current * factor)));
  };

  const actions = (
        canManage && shown ? (
          <Group gap="xs">
            {draft ? (
              <>
                <Button variant="default" onClick={() => { setDraft(null); setRebind(null); }}>{common('actions.cancel')}</Button>
                <Button loading={save.isPending} onClick={() => save.mutate(draft)}>{common('actions.save')}</Button>
              </>
            ) : (
              <>
                <Button variant="default" onClick={() => setDraft(shown)}>{t('orgChart.edit')}</Button>
                <Button variant="default" onClick={() => setGenerating(true)}>{t('orgChart.generate')}</Button>
                <Button variant="subtle" color="red" onClick={() => setDeleting(true)}>{t('orgChart.delete')}</Button>
              </>
            )}
          </Group>
        ) : undefined
  );
  const header = embedded ? (
    actions ? <Group justify="flex-end">{actions}</Group> : null
  ) : (
    <PageHeader
      breadcrumbs={[{ label: t('organization.title'), to: '/masterdata/organization' }, { label: t('orgChart.title') }]}
      title={t('orgChart.title')}
      subtitle={t('orgChart.subtitle')}
      actions={actions}
    />
  );

  if (chartQuery.isLoading || offices.isLoading) return <><PageHeader title={t('orgChart.title')} /><Loader /></>;

  const importButtons = (size?: 'xs') => (
    <>
      <FileButton accept=".drawio,.xml,application/xml,text/xml" onChange={importDrawio}>{(props) => <Button variant="default" size={size} {...props}>{t('orgChart.importDrawio')}</Button>}</FileButton>
      <FileButton accept="application/json,.json" onChange={importJson}>{(props) => <Button variant="default" size={size} {...props}>{t('orgChart.importJson')}</Button>}</FileButton>
    </>
  );

  return (
    <>
      {header}
      <style>{PRINT_CSS}</style>
      <Stack gap="md">
        {importError && <Notice kind="error">{importError}</Notice>}
        {stored.invalid && (
          <Notice kind="error" action={canManage ? <Button size="xs" color="red" onClick={() => setDeleting(true)}>{t('orgChart.delete')}</Button> : undefined}>
            {t('orgChart.storedInvalid')}
          </Notice>
        )}
        {rebind && (
          <Notice kind={rebind.officesCleared.length + rebind.departmentsCleared.length + rebind.rowsRemoved > 0 ? 'warning' : 'info'}>
            <Text size="sm" fw={600}>{t('orgChart.rebind.title')}</Text>
            <List size="sm">
              <List.Item>{t('orgChart.rebind.rebound', { offices: rebind.officesRebound, departments: rebind.departmentsRebound })}</List.Item>
              {rebind.officesCleared.length > 0 && <List.Item>{t('orgChart.rebind.officesCleared', { list: rebind.officesCleared.join(', ') })}</List.Item>}
              {rebind.departmentsCleared.length > 0 && <List.Item>{t('orgChart.rebind.departmentsCleared', { count: rebind.departmentsCleared.length })}</List.Item>}
              {rebind.rowsRemoved > 0 && <List.Item>{t('orgChart.rebind.rowsRemoved', { count: rebind.rowsRemoved })}</List.Item>}
            </List>
          </Notice>
        )}
        {!shown || !scene ? (
          <Panel>
            <EmptyState
              title={t('orgChart.empty')}
              text={canManage ? t('orgChart.emptyAdmin') : t('orgChart.emptyUser')}
              action={
                canManage ? (
                  <Group gap="xs" justify="center">
                    <Button onClick={startStarter}>{t('orgChart.starter')}</Button>
                    <Button variant="default" onClick={() => setGenerating(true)}>{t('orgChart.generate')}</Button>
                    {importButtons()}
                  </Group>
                ) : undefined
              }
            />
          </Panel>
        ) : (
          <>
            {!data?.namesVisible && <Notice kind="info">{t('orgChart.namesHidden')}</Notice>}
            {draft && <Notice kind="info">{t('orgChart.draftHint')}</Notice>}
            <Group gap="xs" justify="space-between" wrap="wrap">
              <Group gap={4}>
                <Tooltip label={t('orgChart.zoomOut')}><ActionIcon variant="default" aria-label={t('orgChart.zoomOut')} onClick={() => changeZoom(1 / 1.25)}><IconZoomOut size={18} /></ActionIcon></Tooltip>
                <Tooltip label={t('orgChart.zoomIn')}><ActionIcon variant="default" aria-label={t('orgChart.zoomIn')} onClick={() => changeZoom(1.25)}><IconZoomIn size={18} /></ActionIcon></Tooltip>
                <Tooltip label={t('orgChart.fit')}><ActionIcon variant="default" aria-label={t('orgChart.fit')} onClick={() => setZoom(null)}><IconArrowsMaximize size={18} /></ActionIcon></Tooltip>
              </Group>
              <Group gap="xs">
                <Button variant="default" size="xs" leftSection={<IconPrinter size={14} />} onClick={() => window.print()}>{t('orgChart.print')}</Button>
                <Button variant="default" size="xs" leftSection={<IconDownload size={14} />} onClick={() => svg.current && download('organization-chart.svg', 'image/svg+xml', new XMLSerializer().serializeToString(svg.current))}>{t('orgChart.downloadSvg')}</Button>
                {canManage && (
                  <>
                    <Button variant="default" size="xs" leftSection={<IconFileExport size={14} />} onClick={() => download('organization-chart.json', 'application/json', exportDefinition(shown, officeEntries, departmentEntries))}>{t('orgChart.exportJson')}</Button>
                    {importButtons('xs')}
                  </>
                )}
              </Group>
            </Group>
            <div className="orgchart-print">
              <div ref={setHolder} style={{ overflow: 'auto', border: '1px solid var(--mantine-color-gray-3)', borderRadius: 6, maxHeight: '75vh', background: '#fff' }}>
                <ChartSvg ref={svg} scene={scene} language={language} holders={holders} namesVisible={data?.namesVisible ?? false} labels={labels} width={width} />
              </div>
              {scene.legend.length > 0 && (
                <Group gap="md" mt="xs" aria-label={t('orgChart.legend')}>
                  {scene.legend.map((entry, index) => (
                    <Group key={index} gap={6}>
                      <span aria-hidden style={{ width: 14, height: 14, background: chartPalette(entry.color).title, display: 'inline-block', border: '1px solid #666' }} />
                      <Text size="sm">{chartText(entry.title, language)}</Text>
                    </Group>
                  ))}
                </Group>
              )}
            </div>
            <ChartTextAlternative scene={scene} language={language} holders={holders} namesVisible={data?.namesVisible ?? false} labels={labels} />
            {draft && (
              <Panel title={t('orgChart.editor.title')}>
                {draft.kind === 'structured' ? (
                  <ChartEditor chart={draft} offices={officeEntries} departments={departmentEntries} onChange={setDraft} />
                ) : (
                  <ImportedEditor chart={draft} offices={officeEntries} departments={departmentEntries} onChange={setDraft} />
                )}
              </Panel>
            )}
          </>
        )}
      </Stack>
      {importing && (
        <ImportDialog
          result={importing}
          canCreate={can(session, CATALOGS_MANAGE)}
          onClose={() => setImporting(null)}
          onDone={(chart) => {
            setImporting(null);
            setDraft(chart);
            setRebind(null);
          }}
        />
      )}
      {generating && (
        <GeneratorDialog
          offices={officeEntries}
          departments={departmentEntries}
          onClose={() => setGenerating(false)}
          onGenerate={(chart) => {
            setGenerating(false);
            setDraft(chart);
          }}
        />
      )}
      <ConfirmDialog opened={deleting} onClose={() => setDeleting(false)} title={t('orgChart.delete')} description={t('orgChart.deleteText')} confirmLabel={t('orgChart.delete')} loading={remove.isPending} onConfirm={() => remove.mutate(undefined)} />
    </>
  );
}
