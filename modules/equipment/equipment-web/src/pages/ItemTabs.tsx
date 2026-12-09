import { Button, Group, Menu, Stack, Text, TextInput } from '@mantine/core';
import { useState } from 'react';
import type { Defect, Inspection, Item } from '@forga/equipment-contracts';
import { apiUrl, formatDate, send, useLocalized, useTranslation } from '@forga/web-sdk';
import { DataTable, Panel, ResponsiveDialog, StatusBadge, useAction } from '@forga/web-ui';
import { keys, useDefects, useInspections, usePersons } from '../api';
import { RecordedFormText, RoutineDocumentButton } from '../forms';
import { AttachmentsDialog, DueDate, useDefectText } from '../parts';
import { InspectionDialog } from './InspectionDialog';

/** Inspections and defects of an item: shared by the item page and the vehicle page (tabs of the vehicle item). */

/** Cancels an inspection recorded by mistake; it stays in the history with the reason. */
function CancelInspectionDialog({ inspection, title, onClose }: { inspection: Inspection; title: string; onClose: () => void }) {
  const { t } = useTranslation('equipment');
  const { t: common } = useTranslation('common');
  const [reason, setReason] = useState('');
  const save = useAction(() => send('POST', `equipment/inspections/${inspection.id}/cancel`, { reason }), { success: t('inspection.cancelled'), invalidate: [keys.all], onSuccess: onClose });
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('inspection.cancel')}
      actions={
        <Group justify="flex-end">
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button color="red" loading={save.isPending} disabled={reason.trim().length < 3} onClick={() => save.mutate(undefined)}>{t('inspection.cancel')}</Button>
        </Group>
      }
    >
      <Text size="sm">{title}</Text>
      <Text size="sm" c="dimmed">{t('inspection.cancelHint')}</Text>
      <TextInput label={t('inspection.reason')} value={reason} onChange={(e) => setReason(e.currentTarget.value)} required data-autofocus />
    </ResponsiveDialog>
  );
}

export function InspectionsTab({ item, canInspect }: { item: Item; canInspect: boolean }) {
  const { t, i18n } = useTranslation('equipment');
  const localized = useLocalized();
  const { data = [] } = useInspections(item.id);
  const { data: persons = [] } = usePersons();
  const [recording, setRecording] = useState<string | null>(null);
  const [correcting, setCorrecting] = useState<Inspection | null>(null);
  const [cancelling, setCancelling] = useState<Inspection | null>(null);
  const [files, setFiles] = useState<Inspection | null>(null);
  const trigger = useAction((inspectionKey: string) => send('POST', `equipment/items/${item.id}/trigger`, { inspectionKey }), { invalidate: [keys.all] });
  const name = (key: string) => {
    const type = item.inspections.find((x) => x.key === key);
    return type ? localized(type.name) : key;
  };
  const inspector = (i: Inspection) => i.inspectorCompany || persons.find((p) => p.id === i.inspectorPersonId)?.lastName || i.recordedBy;
  return (
    <Stack gap="md">
      <Panel title={t('inspection.dues')}>
        <DataTable
          rows={item.dues}
          rowKey={(d) => d.key}
          empty={t('inspection.none')}
          columns={[
            { key: 'name', header: t('inspection.type'), render: (d) => <Text size="sm" fw={700}>{localized(d.name)}</Text> },
            { key: 'trigger', header: t('inspection.trigger'), render: (d) => d.expiry ? '–' : t(`trigger.${item.inspections.find((x) => x.key === d.key)?.trigger ?? 'periodic'}`) },
            {
              key: 'interval',
              header: t('inspection.interval'),
              render: (d) => {
                const months = d.expiry ? undefined : item.inspections.find((x) => x.key === d.key)?.intervalMonths;
                return months ? `${t('inspection.months', { count: months })}${item.intervalOverrides[d.key] ? ` (${t('inspection.overridden')})` : ''}` : '–';
              },
            },
            { key: 'last', header: t('inspection.last'), render: (d) => formatDate(d.lastDate, i18n.language) },
            { key: 'due', header: t('inspection.due'), render: (d) => <DueDate dueOn={d.dueOn} notRecorded={d.notRecorded} /> },
            {
              key: 'actions',
              header: '',
              align: 'right',
              render: (d) =>
                canInspect &&
                !d.expiry && (
                  <Group gap={4} justify="flex-end">
                    {item.inspections.find((x) => x.key === d.key)?.trigger !== 'periodic' && !d.dueOn && (
                      <Button size="compact-xs" variant="default" onClick={() => trigger.mutate(d.key)}>{t('inspection.makeDue')}</Button>
                    )}
                    <Button size="compact-xs" onClick={() => setRecording(d.key)}>{t('inspection.inspect')}</Button>
                  </Group>
                ),
            },
          ]}
        />
      </Panel>
      <Panel title={t('inspection.history')}>
        <DataTable<Inspection>
          rows={data}
          rowKey={(i) => i.id}
          empty={t('inspection.noHistory')}
          columns={[
            { key: 'date', header: t('inspection.date'), render: (i) => <Text size="sm" td={i.cancelled ? 'line-through' : undefined}>{formatDate(i.date, i18n.language)}</Text> },
            { key: 'type', header: t('inspection.type'), render: (i) => name(i.inspectionKey) },
            {
              key: 'result',
              header: t('inspection.result'),
              render: (i) =>
                i.cancelled ? <StatusBadge tone="neutral">{t('inspection.cancelledBadge')}</StatusBadge> : <StatusBadge tone={i.result === 'passed' ? 'done' : i.result === 'failed' ? 'error' : 'warning'}>{t(`result.${i.result}`)}</StatusBadge>,
            },
            { key: 'by', header: t('inspection.inspector'), render: (i) => <>{inspector(i)}{i.qualificationWarning && <Text size="xs" c="orange.8">{t('inspection.qualificationWarning')}</Text>}</> },
            {
              key: 'notes',
              header: t('inspection.notes'),
              render: (i) => (
                <>
                  {[i.measurements, i.notes].filter(Boolean).join(' · ')}
                  <RecordedFormText form={i.form} />
                  {i.changeReason &&<Text size="xs" c="dimmed">{t(i.cancelled ? 'inspection.cancelReason' : 'inspection.correctionReason', { reason: i.changeReason })}</Text>}
                </>
              ),
            },
            { key: 'next', header: t('inspection.nextDue'), render: (i) => formatDate(i.nextDueOn, i18n.language) },
            {
              key: 'report',
              header: '',
              align: 'right',
              render: (i) => (
                <Group gap={4} justify="flex-end">
                  <RoutineDocumentButton inspectionKey={i.inspectionKey} />
                  <Button size="compact-xs" variant="subtle" onClick={() => setFiles(i)}>{t('attachmentsButton')}</Button>
                  <Button size="compact-xs" variant="subtle" component="a" href={apiUrl('core/lists/equipment.inspection-report/export/pdf', { inspectionId: i.id, lang: i18n.language })} target="_blank">{t('protocol.single')}</Button>
                  {canInspect && !i.cancelled && (
                    <Menu position="bottom-end">
                      <Menu.Target><Button size="compact-xs" variant="subtle">{t('item.more')}</Button></Menu.Target>
                      <Menu.Dropdown>
                        <Menu.Item onClick={() => setCorrecting(i)}>{t('inspection.correct')}</Menu.Item>
                        <Menu.Item color="red" onClick={() => setCancelling(i)}>{t('inspection.cancel')}</Menu.Item>
                      </Menu.Dropdown>
                    </Menu>
                  )}
                </Group>
              ),
            },
          ]}
        />
      </Panel>
      {recording && <InspectionDialog item={item} inspectionKey={recording} onClose={() => setRecording(null)} />}
      {correcting && <InspectionDialog item={item} inspection={correcting} onClose={() => setCorrecting(null)} />}
      {cancelling && <CancelInspectionDialog inspection={cancelling} title={`${name(cancelling.inspectionKey)} · ${formatDate(cancelling.date, i18n.language)}`} onClose={() => setCancelling(null)} />}
      {files && <AttachmentsDialog title={`${name(files.inspectionKey)} · ${formatDate(files.date, i18n.language)}`} type="equipment.inspection" id={files.id} editable={canInspect} onClose={() => setFiles(null)} />}
    </Stack>
  );
}

export function DefectsTab({ item, canWrite }: { item: Item; canWrite: boolean }) {
  const { t, i18n } = useTranslation('equipment');
  const { data = [] } = useDefects({ itemId: item.id });
  const text = useDefectText();
  const [files, setFiles] = useState<Defect | null>(null);
  return (
    <>
      <DataTable<Defect>
        rows={data}
        rowKey={(d) => d.id}
        empty={t('defect.none')}
        columns={[
          { key: 'date', header: t('defect.reportedAt'), render: (d) => formatDate(d.reportedAt, i18n.language) },
          { key: 'description', header: t('defect.description'), render: (d) => <><Text size="sm">{text(d)}</Text>{d.resolution && <Text size="xs" c="dimmed">{d.resolution}</Text>}</> },
          { key: 'by', header: t('defect.by'), render: (d) => d.reportedBy },
          { key: 'status', header: t('fields.status'), render: (d) => <StatusBadge tone={d.status === 'fixed' ? 'done' : d.status === 'retired' || d.status === 'withdrawn' ? 'neutral' : 'error'}>{t(`defectStatus.${d.status}`)}</StatusBadge> },
          { key: 'files', header: '', align: 'right', render: (d) => <Button size="compact-xs" variant="subtle" onClick={() => setFiles(d)}>{t('attachmentsButton')}</Button> },
        ]}
      />
      {files && <AttachmentsDialog title={text(files)} type="equipment.defect" id={files.id} editable={canWrite} onClose={() => setFiles(null)} />}
    </>
  );
}

