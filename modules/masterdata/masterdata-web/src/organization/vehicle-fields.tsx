import { NumberInput, Select, SimpleGrid, Textarea, TextInput } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import type { Dispatch, SetStateAction } from 'react';
import { VEHICLE_STATISTICS_CATEGORIES, type Vehicle, type VehicleInput, VehicleStatus } from '@forga/masterdata-contracts';
import { useLocalized, useTranslation } from '@forga/web-sdk';
import { useCatalog, useDepartments, useStations } from '../api';

/** Form values of a vehicle (without the version, which the page adds when saving). */
export type VehicleForm = Required<Omit<VehicleInput, 'version'>>;

export function toVehicleForm(vehicle: Vehicle | undefined, departmentId: string): VehicleForm {
  return {
    designation: vehicle?.designation ?? '',
    radioCallSign: vehicle?.radioCallSign ?? '',
    licensePlate: vehicle?.licensePlate ?? '',
    vehicleType: vehicle?.vehicleType ?? '',
    departmentId: vehicle?.departmentId ?? departmentId,
    stationId: vehicle?.stationId ?? null,
    seats: vehicle?.seats ?? null,
    yearBuilt: vehicle?.yearBuilt ?? null,
    commissionedOn: vehicle?.commissionedOn ?? null,
    decommissionedOn: vehicle?.decommissionedOn ?? null,
    costRecoveryCategory: vehicle?.costRecoveryCategory ?? null,
    statisticsCategory: vehicle?.statisticsCategory ?? null,
    status: vehicle?.status ?? 'in-service',
    notes: vehicle?.notes ?? '',
  };
}

/** Master data fields of a vehicle: the create dialog and the vehicle page share them. */
export function VehicleFields({ form, setForm, disabled = false }: { form: VehicleForm; setForm: Dispatch<SetStateAction<VehicleForm>>; disabled?: boolean }) {
  const { t } = useTranslation('masterdata');
  const localized = useLocalized();
  const { data: departments = [] } = useDepartments();
  const { data: stations = [] } = useStations();
  const { data: types = [] } = useCatalog('vehicle-type');
  const set = <K extends keyof VehicleForm>(key: K, value: VehicleForm[K]) => setForm((f) => ({ ...f, [key]: value }));
  const type = types.find((x) => x.key === form.vehicleType);
  return (
    <>
      <SimpleGrid cols={{ base: 1, sm: 2 }}>
        <TextInput label={t('vehicle.designation')} value={form.designation} onChange={(e) => set('designation', e.currentTarget.value)} required disabled={disabled} />
        <TextInput label={t('vehicle.radioCallSign')} value={form.radioCallSign} onChange={(e) => set('radioCallSign', e.currentTarget.value)} disabled={disabled} />
        <Select
          label={t('vehicle.type')}
          description={type ? t('vehicle.typeHint', { crew: String(type.attributes['crew'] ?? ''), seats: Number(type.attributes['seats'] ?? 0) }) : undefined}
          data={types.filter((x) => x.active || x.key === form.vehicleType).map((x) => ({ value: x.key, label: localized(x.name) }))}
          value={form.vehicleType || null}
          onChange={(v) => set('vehicleType', v ?? '')}
          searchable
          required
          disabled={disabled}
        />
        <TextInput label={t('vehicle.licensePlate')} value={form.licensePlate} onChange={(e) => set('licensePlate', e.currentTarget.value)} disabled={disabled} />
        <Select label={t('vehicle.department')} data={departments.map((d) => ({ value: d.id, label: d.name }))} value={form.departmentId} onChange={(v) => v && setForm((f) => ({ ...f, departmentId: v, stationId: null }))} allowDeselect={false} disabled={disabled} />
        <Select label={t('vehicle.station')} data={stations.filter((s) => s.departmentId === form.departmentId).map((s) => ({ value: s.id, label: s.name }))} value={form.stationId} onChange={(v) => set('stationId', v)} clearable disabled={disabled} />
        <NumberInput label={t('vehicle.seats')} description={t('vehicle.seatsHint')} value={form.seats ?? ''} onChange={(v) => set('seats', v === '' ? null : Number(v))} min={0} disabled={disabled} />
        <Select
          label={t('vehicle.statisticsCategory')}
          description={t('vehicle.statisticsHint')}
          data={VEHICLE_STATISTICS_CATEGORIES.map((c) => ({ value: c.id, label: `${c.id} · ${localized(c.name)}` }))}
          value={form.statisticsCategory}
          onChange={(v) => set('statisticsCategory', v)}
          searchable
          clearable
          disabled={disabled}
        />
        <NumberInput label={t('vehicle.yearBuilt')} value={form.yearBuilt ?? ''} onChange={(v) => set('yearBuilt', v === '' ? null : Number(v))} min={1900} max={2200} disabled={disabled} />
        <DateInput label={t('vehicle.commissionedOn')} value={form.commissionedOn} onChange={(v) => set('commissionedOn', v)} valueFormat="DD.MM.YYYY" clearable disabled={disabled} />
        <Select label={t('vehicle.status')} data={VehicleStatus.options.map((v) => ({ value: v, label: t(`vehicleStatus.${v}`) }))} value={form.status} onChange={(v) => v && set('status', v as Vehicle['status'])} allowDeselect={false} disabled={disabled} />
        <DateInput label={t('vehicle.decommissionedOn')} value={form.decommissionedOn} onChange={(v) => set('decommissionedOn', v)} valueFormat="DD.MM.YYYY" clearable disabled={disabled} />
      </SimpleGrid>
      <Textarea label={t('vehicle.notes')} value={form.notes} onChange={(e) => set('notes', e.currentTarget.value)} autosize minRows={2} mt="sm" disabled={disabled} />
    </>
  );
}
