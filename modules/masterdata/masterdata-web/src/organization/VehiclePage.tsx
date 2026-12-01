import { Button, Group, Loader, Stack, Tabs } from '@mantine/core';
import { useEffect, useState } from 'react';
import { useNavigate, useParams, useSearchParams } from 'react-router';
import { VEHICLE_TAB_POINTS, type Vehicle, vehicleLabel } from '@forga/masterdata-contracts';
import { can, extensionsOf, localDate, send, useLocalized, useSession, useTranslation, type Extension } from '@forga/web-sdk';
import { ActionBar, ConfirmDialog, EmptyState, EntityPhoto, HistoryTimeline, imageSearchText, Notice, PageHeader, Panel, StatusBadge, useAction } from '@forga/web-ui';
import { keys, MANAGE, useCatalog, useDepartments, useVehicles } from '../api';
import { DeleteConfirm } from './dialogs';
import { toVehicleForm, VehicleFields, type VehicleForm } from './vehicle-fields';

type Contribution = Extension & { module: string };
type Tab = { name: 'inspections' | 'defects' | 'documents'; extension: Contribution };

/** Tabs other modules contribute (inspections, defects, documents of the equipment module), by extension point. */
function useTabs(session: ReturnType<typeof useSession>['data']): Tab[] {
  return (['inspections', 'defects', 'documents'] as const).flatMap((name) =>
    extensionsOf(VEHICLE_TAB_POINTS[name])
      .filter((e) => (!e.permission || can(session, e.permission)) && (!e.anyPermission || e.anyPermission.some((p) => can(session, p))))
      .map((extension) => ({ name, extension })),
  );
}

function VehicleFile({ vehicle }: { vehicle: Vehicle }) {
  const { t } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const localized = useLocalized();
  const navigate = useNavigate();
  const session = useSession().data;
  const [search, setSearch] = useSearchParams();
  const { data: departments = [] } = useDepartments();
  const { data: types = [] } = useCatalog('vehicle-type');
  const [form, setForm] = useState<VehicleForm>(() => toVehicleForm(vehicle, vehicle.departmentId));
  const [deleting, setDeleting] = useState(false);
  const [retiring, setRetiring] = useState(false);
  const editable = can(session, MANAGE, vehicle.departmentId);
  const tabs = useTabs(session);
  const histories = extensionsOf(VEHICLE_TAB_POINTS.history).filter((e) => !e.permission || can(session, e.permission));
  const dirty = JSON.stringify(form) !== JSON.stringify(toVehicleForm(vehicle, vehicle.departmentId));
  const retired = vehicle.status === 'retired';
  // Closing the tab or the browser with unsaved changes asks first.
  useEffect(() => {
    if (!dirty) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener('beforeunload', warn);
    return () => window.removeEventListener('beforeunload', warn);
  }, [dirty]);
  const save = useAction((input: VehicleForm) => send<Vehicle>('PUT', `masterdata/vehicles/${vehicle.id}`, { ...input, version: vehicle.version }), {
    success: t('organization.saved'),
    invalidate: [keys.vehicles],
    onSuccess: (saved) => setForm(toVehicleForm(saved, saved.departmentId)),
  });
  const requested = search.get('tab');
  const tab = requested === 'history' ? 'history' : tabs.some((x) => x.name === requested) ? requested! : 'master';
  const setTab = (value: string | null) => {
    const next = new URLSearchParams(search);
    if (!value || value === 'master') next.delete('tab');
    else next.set('tab', value);
    setSearch(next, { replace: true });
  };
  const typeName = localized(types.find((x) => x.key === vehicle.vehicleType)?.name ?? { de: vehicle.vehicleType, en: vehicle.vehicleType });
  const department = departments.find((d) => d.id === vehicle.departmentId);
  const props = { vehicleId: vehicle.id, departmentId: vehicle.departmentId, retired };

  return (
    <Stack gap="lg" pb={80}>
      <PageHeader
        breadcrumbs={[{ label: t('module') }, { label: t('vehicles.title'), to: '/masterdata/vehicles' }, { label: vehicle.designation }]}
        title={vehicleLabel(vehicle)}
        subtitle={[typeName, department?.shortName, vehicle.licensePlate].filter(Boolean).join(' · ')}
        badges={<StatusBadge tone={vehicle.status === 'in-service' ? 'done' : 'warning'}>{t(`vehicleStatus.${vehicle.status}`)}</StatusBadge>}
        actions={
          editable && (
            <Group gap="sm">
              {!retired && <Button variant="default" onClick={() => setRetiring(true)}>{t('vehiclePage.retire')} …</Button>}
              <Button variant="outline" color="red" onClick={() => setDeleting(true)}>{common('actions.delete')} …</Button>
            </Group>
          )
        }
      />
      <ConfirmDialog
        opened={retiring}
        onClose={() => setRetiring(false)}
        title={t('vehiclePage.retireTitle')}
        description={t('vehiclePage.retireConfirm', { name: vehicle.designation })}
        confirmLabel={t('vehiclePage.retire')}
        loading={save.isPending}
        onConfirm={() => {
          save.mutate({ ...form, status: 'retired', decommissionedOn: form.decommissionedOn ?? localDate() });
          setRetiring(false);
        }}
      />
      {retired && <Notice kind="info">{t('vehiclePage.retired')}</Notice>}
      {!editable && <Notice kind="info">{t('vehiclePage.readOnly')}</Notice>}
      <Tabs value={tab} onChange={setTab} keepMounted={false}>
        <Tabs.List mb="lg">
          <Tabs.Tab value="master">{t('vehiclePage.tabs.master')}</Tabs.Tab>
          {tabs.map((x) => <Tabs.Tab key={x.name} value={x.name}>{localized(x.extension.label)}</Tabs.Tab>)}
          <Tabs.Tab value="history">{t('vehiclePage.tabs.history')}</Tabs.Tab>
        </Tabs.List>
        <Tabs.Panel value="master">
          <Panel>
            <Stack align="center" mb="md">
              <EntityPhoto type="masterdata.vehicle" id={vehicle.id} editable={editable} size={160} label={vehicle.designation} searchQuery={imageSearchText(typeName, vehicle.designation)} />
            </Stack>
            <VehicleFields form={form} setForm={setForm} disabled={!editable} />
          </Panel>
        </Tabs.Panel>
        {tabs.map((x) => (
          <Tabs.Panel key={x.name} value={x.name}><x.extension.component {...props} /></Tabs.Panel>
        ))}
        <Tabs.Panel value="history">
          <Stack gap="lg">
            <Panel title={t('vehiclePage.historyVehicle')}>
              <HistoryTimeline entity="masterdata.vehicle" id={vehicle.id} fieldLabels={t('vehicle', { returnObjects: true }) as Record<string, string>} />
            </Panel>
            {histories.map((e) => (
              <Panel key={e.module} title={localized(e.label)}><e.component {...props} /></Panel>
            ))}
          </Stack>
        </Tabs.Panel>
      </Tabs>
      {editable && tab === 'master' && (
        <ActionBar info={t(dirty ? 'vehiclePage.unsaved' : 'vehiclePage.allSaved')}>
          <Button variant="default" disabled={!dirty} onClick={() => setForm(toVehicleForm(vehicle, vehicle.departmentId))}>{common('actions.cancel')}</Button>
          <Button disabled={!dirty || !form.designation.trim() || !form.vehicleType} loading={save.isPending} onClick={() => save.mutate(form)}>{common('actions.save')}</Button>
        </ActionBar>
      )}
      {editable && tab !== 'master' && dirty && (
        <Notice kind="warning" action={<Button size="xs" variant="default" onClick={() => setTab('master')}>{t('vehiclePage.tabs.master')}</Button>}>
          {t('vehiclePage.unsaved')}
        </Notice>
      )}
      {deleting && (
        <DeleteConfirm
          opened
          title={t('organization.deleteVehicleTitle', { name: vehicle.designation })}
          text={t('organization.deleteVehicleText')}
          path={`masterdata/vehicles/${vehicle.id}`}
          invalidate={[keys.vehicles]}
          onClose={() => setDeleting(false)}
          onDeleted={() => navigate('/masterdata/vehicles')}
        />
      )}
    </Stack>
  );
}

/** Vehicle page: master data, tabs of other modules (inspections, defects, documents) and history. `?tab=` opens a tab. */
export function VehiclePage() {
  const { id = '' } = useParams();
  const { t } = useTranslation('masterdata');
  const { data: vehicles, isLoading } = useVehicles();
  const vehicle = vehicles?.find((v) => v.id === id);
  if (isLoading) return <Loader m="xl" />;
  if (!vehicle) return <EmptyState title={t('vehiclePage.notFound')} />;
  return <VehicleFile key={vehicle.id} vehicle={vehicle} />;
}
