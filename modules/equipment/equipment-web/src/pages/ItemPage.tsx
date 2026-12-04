import { Button, Grid, Group, Loader, Menu, SimpleGrid, Stack, Tabs, Text, Textarea, TextInput } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { QRCodeSVG } from 'qrcode.react';
import { useState } from 'react';
import { useNavigate, useParams, useSearchParams } from 'react-router';
import type { Defect, Item, ItemIncident, ItemSummary } from '@forga/equipment-contracts';
import { can, formatDate, formatMoney, localDate, send, useSession, useTranslation } from '@forga/web-sdk';
import { Attachments, DataTable, EmptyState, HistoryTimeline, Notice, PageHeader, Panel, ResponsiveDialog, StatusBadge, useAction } from '@forga/web-ui';
import { keys, READ, useCategoryName, useDepartments, useItem, useItemAccess, useItemIncidents, useLabelBase, usePlace } from '../api';
import { DefectPhotoInput, ItemPhoto, itemImageQuery, ItemStatusBadge, uploadDefectPhoto } from '../parts';
import { InspectionDialog } from './InspectionDialog';
import { InspectionStart } from './InspectionStart';
import { ItemDialog } from './ItemDialog';
import { DefectsTab, InspectionsTab } from './ItemTabs';

const TABS = ['data', 'inspections', 'defects', 'incidents', 'history'] as const;

export function DefectDialog({ item, onClose }: { item: Pick<Item, 'id' | 'inventoryNumber' | 'name'>; onClose: () => void }) {
  const { t } = useTranslation('equipment');
  const { t: common } = useTranslation('common');
  const [description, setDescription] = useState('');
  const [photo, setPhoto] = useState<File | null>(null);
  const save = useAction(
    async () => {
      const defect = await send<Defect>('POST', `equipment/items/${item.id}/defects`, { description });
      await uploadDefectPhoto(defect.id, photo);
    },
    { success: t('defect.reported'), invalidate: [keys.all], onSuccess: onClose },
  );
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('defect.report')}
      actions={
        <Group justify="flex-end">
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button loading={save.isPending} disabled={description.trim().length < 3} onClick={() => save.mutate(undefined)}>{t('defect.send')}</Button>
        </Group>
      }
    >
      <Text size="sm">{item.inventoryNumber} · {item.name}</Text>
      <Textarea label={t('defect.description')} value={description} onChange={(e) => setDescription(e.currentTarget.value)} autosize minRows={3} data-autofocus />
      <DefectPhotoInput value={photo} onChange={setPhoto} />
    </ResponsiveDialog>
  );
}

function RetireDialog({ item, onClose }: { item: Item; onClose: () => void }) {
  const { t } = useTranslation('equipment');
  const { t: common } = useTranslation('common');
  const [form, setForm] = useState(() => ({ date: localDate(), reason: '', disposition: '' }));
  const save = useAction(() => send('POST', `equipment/items/${item.id}/retire`, form), { success: t('item.retired'), invalidate: [keys.all], onSuccess: onClose });
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('item.retire')}
      actions={
        <Group justify="flex-end">
          <Button variant="default" onClick={onClose}>{common('actions.cancel')}</Button>
          <Button color="red" loading={save.isPending} disabled={!form.reason.trim()} onClick={() => save.mutate(undefined)}>{t('item.retire')}</Button>
        </Group>
      }
    >
      <Text size="sm" c="dimmed">{t('item.retireHint')}</Text>
      <DateInput label={t('item.retireDate')} value={form.date} onChange={(v) => v && setForm({ ...form, date: v })} valueFormat="DD.MM.YYYY" maxDate={localDate()} />
      <TextInput label={t('item.retireReason')} value={form.reason} onChange={(e) => setForm({ ...form, reason: e.currentTarget.value })} required />
      <TextInput label={t('item.disposition')} value={form.disposition} onChange={(e) => setForm({ ...form, disposition: e.currentTarget.value })} />
    </ResponsiveDialog>
  );
}

/** Incident reports the item was used in; a click opens the report. */
function IncidentsTab({ item }: { item: Item }) {
  const { t, i18n } = useTranslation('equipment');
  const navigate = useNavigate();
  const { data = [], isLoading } = useItemIncidents(item.id);
  return (
    <DataTable<ItemIncident>
      rows={data}
      rowKey={(u) => u.reportId}
      onRowClick={(u) => navigate(`/incidents/reports/${u.reportId}`)}
      empty={isLoading ? t('loading') : t('incident.none')}
      columns={[
        { key: 'date', header: t('incident.date'), render: (u) => formatDate(u.alarmedAt, i18n.language) },
        { key: 'keyword', header: t('incident.keyword'), render: (u) => <><Text size="sm" fw={700}>{u.alarmKeyword}</Text><Text size="xs" c="dimmed">{u.dispatchNumber} · {u.reportNumber}</Text></> },
        { key: 'location', header: t('incident.location'), render: (u) => u.location },
        { key: 'quantity', header: t('incident.quantity'), align: 'right', render: (u) => u.quantity },
        { key: 'inspect', header: '', render: (u) => u.inspectAfter && <StatusBadge tone="warning">{t('incident.inspectAfter')}</StatusBadge> },
      ]}
    />
  );
}

/** Members who may only report defects: name, number, status (also "blocked") and "report a defect" (from a scanned label). */
function ReportOnlyPage({ item, reporting, setReporting }: { item: ItemSummary; reporting: boolean; setReporting: (on: boolean) => void }) {
  const { t } = useTranslation('equipment');
  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: item.inventoryNumber }]}
        title={item.name}
        badges={<Group gap={4}><ItemStatusBadge status={item.status} blocked={item.blocked} /><StatusBadge>{item.inventoryNumber}</StatusBadge></Group>}
        actions={item.status !== 'retired' && <Button onClick={() => setReporting(true)}>{t('defect.report')}</Button>}
      />
      {(item.blocked || item.status === 'defective' || item.status === 'in-repair') && item.status !== 'retired' && <Notice kind="error">{t('item.notReady')}</Notice>}
      <Panel title={t('item.photo')}><ItemPhoto id={item.id} editable={false} /></Panel>
      <Notice kind="info">{t('item.reportOnly')}</Notice>
      {reporting && <DefectDialog item={item} onClose={() => setReporting(false)} />}
    </Stack>
  );
}

/** Equipment file: master data, inspections, defects, history; QR code for mobile use. `?tab=` opens a tab, `?report=defect` the defect dialog. */
export function ItemPage() {
  const { id = '' } = useParams();
  const [params, setParams] = useSearchParams();
  const { t, i18n } = useTranslation('equipment');
  const { t: common } = useTranslation('common');
  const navigate = useNavigate();
  const session = useSession().data;
  const category = useCategoryName();
  const place = usePlace();
  const access = useItemAccess();
  const { base } = useLabelBase();
  const { data: departments = [] } = useDepartments();
  const { data: item, isLoading } = useItem(id);
  const [dialog, setDialog] = useState<'edit' | 'inspect' | 'defect' | 'retire' | null>(() => (params.get('report') === 'defect' ? 'defect' : null));
  // The inspection chosen in the start dialog, opened for recording.
  const [carryOut, setCarryOut] = useState<string | null>(null);
  const status = useAction((next: string) => send('PUT', `equipment/items/${id}/status`, { status: next }), { invalidate: [keys.all] });
  const tab = TABS.find((x) => x === params.get('tab')) ?? 'data';
  if (!item) return isLoading ? <Loader m="xl" /> : <EmptyState title={t('item.notFound')} />;
  if ('reportOnly' in item) return <ReportOnlyPage item={item} reporting={dialog === 'defect'} setReporting={(on) => setDialog(on ? 'defect' : null)} />;

  const may = (permission: string) => can(session, permission, item.departmentId);
  const canWrite = access.canWrite(item);
  const canInspect = access.canInspect(item);
  // The server accepts a defect from members with "report defects" or with write access (`ItemsService.reportDefect`).
  const canReport = canWrite || may('equipment.defects.report');
  const retired = item.status === 'retired';
  const link = `${base}/equipment/items/${item.id}`;
  const fields: [string, string][] = [
    [t('fields.category'), category(item.categoryKey)],
    [t('fields.department'), departments.find((d) => d.id === item.departmentId)?.name ?? ''],
    [t('fields.place'), place(item)],
    [t('fields.serialNumber'), item.serialNumber],
    [common('codes.barcode'), item.barcode ?? ''],
    [common('codes.rfid'), item.rfid ?? ''],
    [t('fields.manufacturer'), item.manufacturer],
    [t('fields.yearBuilt'), item.yearBuilt ? String(item.yearBuilt) : ''],
    [t('fields.purchasedOn'), formatDate(item.purchasedOn, i18n.language)],
    [t('fields.price'), item.price !== null ? formatMoney(item.price, i18n.language) : ''],
    [t('fields.quantity'), item.quantity > 1 ? String(item.quantity) : ''],
    [t('fields.expiresOn'), formatDate(item.expiresOn, i18n.language)],
    ...Object.entries(item.properties),
    [t('fields.notes'), item.notes],
  ];

  return (
    <Stack gap="lg">
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('items.title'), to: '/equipment/items' }, { label: item.inventoryNumber }]}
        title={item.name}
        badges={<Group gap={4}><ItemStatusBadge status={item.status} blocked={item.blocked} /><StatusBadge>{item.inventoryNumber}</StatusBadge></Group>}
        subtitle={place(item)}
        actions={
          !retired && (
            <Group gap="sm">
              {item.forVehicleId && <Button variant="default" onClick={() => navigate(`/masterdata/vehicles/${item.forVehicleId}`)}>{t('vehicle.open')}</Button>}
              {canReport && <Button variant="default" onClick={() => setDialog('defect')}>{t('defect.report')}</Button>}
              {canInspect && <Button onClick={() => setDialog('inspect')}>{t('inspection.start')}</Button>}
              {canWrite && <Button variant="default" onClick={() => setDialog('edit')}>{t('item.edit')}</Button>}
              {canWrite && (
                <Menu position="bottom-end">
                  <Menu.Target><Button variant="default">{t('item.more')}</Button></Menu.Target>
                  <Menu.Dropdown>
                    {(['ready', 'in-inspection', 'defective', 'in-repair'] as const).filter((s) => s !== item.status).map((s) => (
                      <Menu.Item key={s} onClick={() => status.mutate(s)}>{t('item.setStatus', { status: t(`status.${s}`) })}</Menu.Item>
                    ))}
                    <Menu.Item color="red" onClick={() => setDialog('retire')}>{t('item.retire')}</Menu.Item>
                  </Menu.Dropdown>
                </Menu>
              )}
            </Group>
          )
        }
      />
      {retired && item.retirement && <Notice kind="info">{t('item.retiredOn', { date: formatDate(item.retirement.date, i18n.language), reason: i18n.exists(`equipment:vehicle.retiredReason.${item.retirement.reason}`) ? t(`vehicle.retiredReason.${item.retirement.reason}`) : item.retirement.reason })}</Notice>}
      {item.blocked && !retired && <Notice kind="warning">{t('item.blocked')}</Notice>}
      {item.status === 'in-inspection' && <Notice kind="warning">{t('item.awaitingInspection')}</Notice>}
      {item.openDefects > 0 && <Notice kind="error">{t('item.openDefects', { count: item.openDefects })}</Notice>}
      {may(READ) ? (
        <Tabs value={tab} onChange={(v) => setParams((p) => { p.set('tab', v ?? 'data'); p.delete('report'); return p; }, { replace: true })} keepMounted={false}>
          <Tabs.List mb="md">
            {TABS.map((x) => <Tabs.Tab key={x} value={x}>{t(`item.tabs.${x}`)}</Tabs.Tab>)}
          </Tabs.List>
          <Tabs.Panel value="data">
            <Grid>
              <Grid.Col span={{ base: 12, md: 8 }}>
              <Panel>
                <SimpleGrid cols={{ base: 1, sm: 2 }} spacing="xs">
                  {fields.filter(([, v]) => v).map(([label, value]) => (
                    <div key={label}><Text size="xs" c="dimmed">{label}</Text><Text size="sm">{value}</Text></div>
                  ))}
                </SimpleGrid>
              </Panel>
              </Grid.Col>
              <Grid.Col span={{ base: 12, md: 4 }}>
              <Stack gap="lg">
                <Panel title={t('item.photo')}>
                  <ItemPhoto id={item.id} editable={canWrite && !retired} searchQuery={itemImageQuery(item)} />
                  <Text size="xs" c="dimmed" ta="center">{t('item.sharedFiles')}</Text>
                </Panel>
                <Panel title={t('item.documents')}>
                  {/* Vehicles keep their own files; other equipment shares them per category, type and name. */}
                  <Attachments type={item.forVehicleId ? 'equipment.vehicle-document' : 'equipment.item-document'} id={item.id} editable={canWrite && !retired} hint={item.forVehicleId ? t('vehicle.documentsHint') : t('item.sharedFiles')} />
                </Panel>
                <Panel title={t('item.qr')}>
                <Stack align="center" gap={4}>
                  <QRCodeSVG value={link} size={140} />
                  <Text size="xs" fw={700}>{item.inventoryNumber}</Text>
                  <Text size="xs" c="dimmed" ta="center">{t('item.qrHint')}</Text>
                  {item.labelPrintedAt && <Text size="xs" c="dimmed">{t('labels.printedOn', { date: formatDate(item.labelPrintedAt, i18n.language) })}</Text>}
                  <Button size="xs" variant="default" onClick={() => navigate(`/equipment/labels?ids=${item.id}`)}>{t('labels.single')}</Button>
                </Stack>
              </Panel>
              </Stack>
              </Grid.Col>
            </Grid>
          </Tabs.Panel>
          <Tabs.Panel value="inspections"><InspectionsTab item={item} canInspect={canInspect && !retired} /></Tabs.Panel>
          <Tabs.Panel value="defects"><DefectsTab item={item} canWrite={canWrite} /></Tabs.Panel>
          <Tabs.Panel value="incidents"><IncidentsTab item={item} /></Tabs.Panel>
          <Tabs.Panel value="history"><HistoryTimeline entity="equipment.item" id={item.id} fieldLabels={t('historyFields', { returnObjects: true }) as Record<string, string>} /></Tabs.Panel>
        </Tabs>
      ) : (
        <Notice kind="info">{t('item.reportOnly')}</Notice>
      )}
      {dialog === 'edit' && <ItemDialog item={item} onClose={() => setDialog(null)} />}
      {dialog === 'inspect' && <InspectionStart item={item} onChoose={(key) => { setDialog(null); setCarryOut(key); }} onClose={() => setDialog(null)} />}
      {carryOut && <InspectionDialog item={item} inspectionKey={carryOut} onClose={() => setCarryOut(null)} />}
      {dialog === 'defect' && canReport && <DefectDialog item={item} onClose={() => setDialog(null)} />}
      {dialog === 'retire' && <RetireDialog item={item} onClose={() => setDialog(null)} />}
    </Stack>
  );
}
