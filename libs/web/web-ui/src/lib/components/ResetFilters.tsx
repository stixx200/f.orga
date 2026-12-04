import { Button } from '@mantine/core';
import { IconFilterOff } from '@tabler/icons-react';
import { useTranslation } from '@forga/web-sdk';

/**
 * "Reset filters" for a list page whose filters are remembered (`useStoredFilters`): shown only while they differ
 * from the defaults, so a returning user sees why the list may be shorter than before.
 */
export function ResetFilters({ changed, onReset }: { changed: boolean; onReset: () => void }) {
  const { t } = useTranslation('common');
  if (!changed) return null;
  return (
    <Button variant="subtle" size="compact-sm" leftSection={<IconFilterOff size={14} />} onClick={onReset}>
      {t('filters.reset')}
    </Button>
  );
}
