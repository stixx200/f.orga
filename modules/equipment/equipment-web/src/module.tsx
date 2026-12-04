import { Navigate } from 'react-router';
import { VEHICLE_TAB_POINTS } from '@forga/masterdata-contracts';
import { defineWebModule, useTranslation } from '@forga/web-sdk';
import { EmptyState } from '@forga/web-ui';
import { READ } from './api';
import { DefectsTile, DueTile } from './dashboard';
import { translations } from './i18n';
import { BulkPage } from './pages/BulkPage';
import { DefectsPage } from './pages/DefectsPage';
import { InspectionsPage } from './pages/InspectionsPage';
import { MyDefects } from './pages/MyDefects';
import { ItemPage } from './pages/ItemPage';
import { ItemsPage } from './pages/ItemsPage';
import { LabelsPage } from './pages/LabelsPage';
import { ReportSection, SessionSection } from './pages/ReportSection';
import { SettingsPage } from './pages/SettingsPage';
import { VehicleDefects, VehicleDocuments, VehicleHistory, VehicleInspections } from './pages/VehicleTabs';

function NotFound() {
  const { t } = useTranslation('equipment');
  return <EmptyState title={t('notFound')} />;
}

export default defineWebModule({
  translations,
  routes: [
    { index: true, element: <Navigate to="items" replace /> },
    { path: 'items', element: <ItemsPage /> },
    { path: 'items/:id', element: <ItemPage /> },
    { path: 'inspections', element: <InspectionsPage /> },
    { path: 'bulk', element: <BulkPage /> },
    { path: 'defects', element: <DefectsPage /> },
    { path: 'labels', element: <LabelsPage /> },
    { path: 'settings', element: <SettingsPage /> },
    { path: '*', element: <NotFound /> },
  ],
  dashboard: [
    { id: 'due', area: 'kpi', permission: READ, order: 60, component: DueTile },
    { id: 'defects', area: 'kpi', permission: READ, order: 61, component: DefectsTile },
  ],
  extensions: {
    'incidents.report.sections': { label: { de: 'Geräte', en: 'Equipment' }, permission: READ, component: ReportSection },
    'training.session.sections': { label: { de: 'Geräte', en: 'Equipment' }, permission: READ, component: SessionSection },
    // Tabs of the vehicle page of the master data: inspections, defects and documents of the vehicle item.
    [VEHICLE_TAB_POINTS.inspections]: { label: { de: 'Prüfungen', en: 'Inspections' }, order: 10, permission: READ, component: VehicleInspections },
    [VEHICLE_TAB_POINTS.defects]: { label: { de: 'Mängel', en: 'Defects' }, order: 20, permission: READ, component: VehicleDefects },
    [VEHICLE_TAB_POINTS.documents]: { label: { de: 'Dokumente', en: 'Documents' }, order: 30, permission: READ, component: VehicleDocuments },
    [VEHICLE_TAB_POINTS.history]: { label: { de: 'Gerätedatei (Prüfungen, Mängel)', en: 'Equipment file (inspections, defects)' }, permission: READ, component: VehicleHistory },
    'core.me.sections': { label: { de: 'Mängel melden', en: 'Report defects' }, order: 40, permission: 'equipment.defects.report', component: MyDefects },
  },
});
