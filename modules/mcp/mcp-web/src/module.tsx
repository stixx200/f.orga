import type { ReactNode } from 'react';
import { defineWebModule, useCan, useTranslation } from '@forga/web-sdk';
import { EmptyState } from '@forga/web-ui';
import { VIEW } from './api';
import { translations } from './i18n';
import { OverviewPage } from './pages/OverviewPage';

function NotFound() {
  const { t } = useTranslation('mcp');
  return <EmptyState title={t('notFound')} />;
}

/** The page needs `mcp.settings`. */
function Guard({ children }: { children: ReactNode }) {
  const { t } = useTranslation('common');
  return useCan(VIEW) ? children : <EmptyState title={t('errors.auth.forbidden')} />;
}

export default defineWebModule({
  translations,
  routes: [
    { index: true, element: <Guard><OverviewPage /></Guard> },
    { path: '*', element: <NotFound /> },
  ],
});
