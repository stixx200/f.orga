import { ActionIcon, Button, FileButton, Group, Loader, Stack, Text, Tooltip } from '@mantine/core';
import { IconArrowsMaximize, IconDownload, IconFileExport, IconPrinter, IconZoomIn, IconZoomOut } from '@tabler/icons-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  type ChartBinding,
  ChartDefinition,
  type ChartImportResult,
  chartPalette,
  chartText,
  exportDefinition,
  type GeneratorOffice,
  indexAssignments,
  sceneOf,
  starterChart,
} from '@forga/masterdata-contracts';
import { can, send, useSession, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, EmptyState, Notice, notifyError, PageHeader, Panel, useAction } from '@forga/web-ui';
import { MANAGE, useCatalog, useDepartments } from '../api';
import { CHART_KEY, deleteChart, saveChart, useOrganizationChart } from './api';
import { ChartEditor, GeneratorDialog } from './ChartEditor';
import { ImportDialog } from './ImportDialog';
import { ImportedEditor } from './ImportedEditor';
import { ChartSvg } from './ChartSvg';

const MIN_FIT_WIDTH = 720;

function download(name: string, type: string, content: string) {
  const url = URL.createObjectURL(new Blob([content], { type }));
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  URL.revokeObjectURL(url);
}

export function OrganizationChartPage() {
  const { t, i18n } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const language = i18n.language;
  const session = useSession().data;
  const chartQuery = useOrganizationChart();
  const offices = useCatalog('office');
  const departments = useDepartments();
  const [draft, setDraft] = useState<ChartDefinition | null>(null);
  const [importing, setImporting] = useState<ChartImportResult | null>(null);
  const [generating, setGenerating] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [zoom, setZoom] = useState<number | null>(null);
  const [containerWidth, setContainerWidth] = useState(1000);
  const [importError, setImportError] = useState(false);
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
  const holders = useMemo(() => indexAssignments(data?.assignments ?? []), [data?.assignments]);
  const stored = data?.definition ?? null;
  const shown: ChartDefinition | null = draft ?? stored;
  const officeNames = useMemo(() => Object.fromEntries(officeEntries.map((o) => [o.key, { de: o.name.de, en: o.name.en }])), [officeEntries]);
  const scene = useMemo(
    () =>
      shown
        ? sceneOf(shown, {
            officeNames,
            language,
            holderLines: (binding: ChartBinding) => Math.min(6, Math.max(1, holders.get(`${binding.office}@${binding.departmentId ?? '*'}`)?.length ?? 1)),
          })
        : null,
    [shown, officeNames, holders, language],
  );

  const save = useAction((definition: ChartDefinition) => saveChart(definition), {
    success: t('orgChart.saved'),
    invalidate: [CHART_KEY],
    onSuccess: () => setDraft(null),
  });
  const remove = useAction(() => deleteChart(), { success: t('orgChart.deleted'), invalidate: [CHART_KEY], onSuccess: () => setDeleting(false) });

  const startStarter = () => {
    const names: GeneratorOffice[] = officeEntries.map((o) => ({ key: o.key, name: { de: o.name.de, en: o.name.en } }));
    setDraft(starterChart(names, (departments.data ?? []).map((d) => ({ id: d.id, name: d.name, type: d.type, parentId: d.parentId ?? null }))));
  };

  const importDrawio = async (file: File | null) => {
    if (!file) return;
    setImportError(false);
    try {
      setImporting(await send<ChartImportResult>('POST', 'masterdata/organization-chart/import', { xml: await file.text(), fileName: file.name }));
    } catch (error) {
      notifyError(error);
    }
  };

  const importJson = async (file: File | null) => {
    if (!file) return;
    setImportError(false);
    try {
      const parsed = ChartDefinition.safeParse(JSON.parse(await file.text()));
      if (!parsed.success) throw new Error('invalid');
      if (parsed.data.kind === 'structured') setDraft(parsed.data);
      else save.mutate(parsed.data);
    } catch {
      setImportError(true);
    }
  };

  const width = zoom ? Math.round((scene?.width ?? 1) * zoom) : Math.max(MIN_FIT_WIDTH, containerWidth);
  const changeZoom = (factor: number) => {
    const current = zoom ?? width / (scene?.width ?? 1);
    setZoom(Math.min(3, Math.max(0.2, current * factor)));
  };

  const header = (
    <PageHeader
      breadcrumbs={[{ label: t('organization.title'), to: '/masterdata/organization' }, { label: t('orgChart.title') }]}
      title={t('orgChart.title')}
      subtitle={t('orgChart.subtitle')}
      actions={
        canManage && shown ? (
          <Group gap="xs">
            {draft ? (
              <>
                <Button variant="default" onClick={() => setDraft(null)}>{common('actions.cancel')}</Button>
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
      }
    />
  );

  if (chartQuery.isLoading || offices.isLoading) return <><PageHeader title={t('orgChart.title')} /><Loader /></>;

  return (
    <>
      {header}
      <style>{`@media print { @page { size: landscape; margin: 8mm } body * { visibility: hidden } .orgchart-print, .orgchart-print * { visibility: visible } .orgchart-print { position: absolute; left: 0; top: 0; width: 100%; overflow: visible } .orgchart-print svg { width: 100% !important; height: auto !important } }`}</style>
      <Stack gap="md">
        {importError && <Notice kind="error">{t('orgChart.importInvalid')}</Notice>}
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
                    <FileButton accept=".drawio,.xml,application/xml,text/xml" onChange={importDrawio}>{(props) => <Button variant="default" {...props}>{t('orgChart.importDrawio')}</Button>}</FileButton>
                    <FileButton accept="application/json,.json" onChange={importJson}>{(props) => <Button variant="default" {...props}>{t('orgChart.importJson')}</Button>}</FileButton>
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
                    <Button variant="default" size="xs" leftSection={<IconFileExport size={14} />} onClick={() => download('organization-chart.json', 'application/json', exportDefinition(shown))}>{t('orgChart.exportJson')}</Button>
                    <FileButton accept=".drawio,.xml,application/xml,text/xml" onChange={importDrawio}>{(props) => <Button variant="default" size="xs" {...props}>{t('orgChart.importDrawio')}</Button>}</FileButton>
                    <FileButton accept="application/json,.json" onChange={importJson}>{(props) => <Button variant="default" size="xs" {...props}>{t('orgChart.importJson')}</Button>}</FileButton>
                  </>
                )}
              </Group>
            </Group>
            <div ref={setHolder} className="orgchart-print" style={{ overflow: 'auto', border: '1px solid var(--mantine-color-gray-3)', borderRadius: 6, maxHeight: '75vh', background: '#fff' }}>
              <ChartSvg ref={svg} scene={scene} language={language} holders={holders} namesVisible={data?.namesVisible ?? false} width={width} />
            </div>
            {scene.legend.length > 0 && (
              <Group gap="md" aria-label={t('orgChart.legend')}>
                {scene.legend.map((entry, index) => (
                  <Group key={index} gap={6}>
                    <span aria-hidden style={{ width: 14, height: 14, background: chartPalette(entry.color).title, display: 'inline-block', border: '1px solid #666' }} />
                    <Text size="sm">{chartText(entry.title, language)}</Text>
                  </Group>
                ))}
              </Group>
            )}
            {draft && (
              <Panel title={t('orgChart.editor.title')}>
                {draft.kind === 'structured' ? (
                  <ChartEditor chart={draft} offices={officeEntries} departments={departments.data ?? []} onChange={setDraft} />
                ) : (
                  <ImportedEditor chart={draft} offices={officeEntries} departments={departments.data ?? []} onChange={setDraft} />
                )}
              </Panel>
            )}
          </>
        )}
      </Stack>
      {importing && (
        <ImportDialog
          result={importing}
          onClose={() => setImporting(null)}
          onDone={(chart) => {
            setImporting(null);
            setDraft(chart);
          }}
        />
      )}
      {generating && (
        <GeneratorDialog
          offices={officeEntries}
          departments={departments.data ?? []}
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
