import { Button, Group, Loader, Stack, Text } from '@mantine/core';
import { useState } from 'react';
import { useNavigate } from 'react-router';
import type { Item } from '@forga/equipment-contracts';
import type { VehicleTabProps } from '@forga/masterdata-contracts';
import { can, send, useSession, useTranslation } from '@forga/web-sdk';
import { Attachments, HistoryTimeline, Notice, Panel, useAction } from '@forga/web-ui';
import { keys, useItemAccess, useVehicleItem, WRITE } from '../api';
import { DefectsTab, InspectionsTab } from './ItemTabs';
import { DefectDialog } from './ItemPage';

/**
 * Loads the equipment item of the vehicle for a tab of the vehicle page (extension points `masterdata.vehicle.tab.*`).
 * Without an item, users with `equipment.write` can create it (the master data events normally do it).
 */
function WithItem({ vehicleId, retired, silent = false, children }: VehicleTabProps & { silent?: boolean; children: (item: Item) => React.ReactNode }) {
  const { t } = useTranslation('equipment');
  const { data: item, isLoading } = useVehicleItem(vehicleId);
  const session = useSession().data;
  const create = useAction(() => send<Item>('POST', `equipment/vehicles/${vehicleId}/item`), { invalidate: [keys.all] });
  if (isLoading) return <Loader m="md" size="sm" />;
  if (!item && silent) return null;
  if (!item) {
    return (
      <Notice kind="info" action={!retired && can(session, WRITE) && <Button size="xs" loading={create.isPending} onClick={() => create.mutate(undefined)}>{t('vehicle.createItem')}</Button>}>
        {t(retired ? 'vehicle.noItemRetired' : can(session, WRITE) ? 'vehicle.noItem' : 'vehicle.noPermission')}
      </Notice>
    );
  }
  return <>{children(item)}</>;
}

function ItemLink({ item }: { item: Item }) {
  const { t } = useTranslation('equipment');
  const navigate = useNavigate();
  return (
    <Group justify="space-between" mb="sm">
      <Text size="sm" c="dimmed">{item.inventoryNumber}</Text>
      <Button size="compact-sm" variant="subtle" onClick={() => navigate(`/equipment/items/${item.id}`)}>{t('vehicle.openItem')}</Button>
    </Group>
  );
}

/** Tab "Prüfungen" of the vehicle page: due inspections (HU, UVV, check) with recording, and the history. */
export function VehicleInspections(raw: Record<string, unknown>) {
  const props = raw as VehicleTabProps;
  const access = useItemAccess();
  return (
    <WithItem {...props}>
      {(item) => (
        <>
          <ItemLink item={item} />
          <InspectionsTab item={item} canInspect={access.canInspect(item) && item.status !== 'retired'} />
        </>
      )}
    </WithItem>
  );
}

/** Tab "Mängel" of the vehicle page. */
export function VehicleDefects(raw: Record<string, unknown>) {
  const props = raw as VehicleTabProps;
  const { t } = useTranslation('equipment');
  const access = useItemAccess();
  const [reporting, setReporting] = useState(false);
  return (
    <WithItem {...props}>
      {(item) => (
        <Stack gap="sm">
          <Group justify="space-between">
            <Text size="sm" c="dimmed">{item.inventoryNumber}</Text>
            {item.status !== 'retired' && <Button size="compact-sm" variant="default" onClick={() => setReporting(true)}>{t('vehicle.reportDefect')}</Button>}
          </Group>
          <DefectsTab item={item} canWrite={access.canWrite(item)} />
          {reporting && <DefectDialog item={item} onClose={() => setReporting(false)} />}
        </Stack>
      )}
    </WithItem>
  );
}

/** Tab "Dokumente" of the vehicle page: files of this vehicle only (`equipment.vehicle-document`). */
export function VehicleDocuments(raw: Record<string, unknown>) {
  const props = raw as VehicleTabProps;
  const { t } = useTranslation('equipment');
  const access = useItemAccess();
  return (
    <WithItem {...props}>
      {(item) => (
        <Panel title={t('item.documents')}>
          <Attachments type="equipment.vehicle-document" id={item.id} editable={access.canWrite(item) && item.status !== 'retired'} hint={t('vehicle.documentsHint')} />
        </Panel>
      )}
    </WithItem>
  );
}

/** Section "Gerätedatei" in the history tab of the vehicle page: changes of the vehicle item, its inspections and defects. */
export function VehicleHistory(raw: Record<string, unknown>) {
  const props = raw as VehicleTabProps;
  return <WithItem {...props} silent>{(item) => <HistoryTimeline entity="equipment.item" id={item.id} />}</WithItem>;
}
