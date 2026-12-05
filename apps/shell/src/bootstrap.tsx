import '@mantine/core/styles.css';
import '@mantine/notifications/styles.css';
import '@mantine/dates/styles.css';
import 'dayjs/locale/de';
import '@forga/web-ui/forga.css';
import { type ReactNode, StrictMode, useMemo } from 'react';
import { createRoot } from 'react-dom/client';
import { createTheme, MantineProvider, mergeThemeOverrides, NumberInput } from '@mantine/core';
import { DatesProvider } from '@mantine/dates';
import { Notifications } from '@mantine/notifications';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { addTranslations, useTranslation } from '@forga/web-sdk';
import { forgaTheme } from '@forga/web-ui';
import { App } from './App';
import { shellTranslations } from './i18n';

addTranslations('shell', shellTranslations);

/** Date pickers follow the UI language (month names, first weekday). */
function LocalizedDates({ children }: { children: ReactNode }) {
  const { i18n } = useTranslation();
  return <DatesProvider settings={{ locale: i18n.language, firstDayOfWeek: 1 }}>{children}</DatesProvider>;
}

/**
 * Decimal numbers are typed the way the language writes them: with German as language, `120,50` is 120.50 (the
 * default decimal separator of the number fields is the dot, which swallowed the comma: 12050).
 */
function LocalizedTheme({ children }: { children: ReactNode }) {
  const { i18n } = useTranslation();
  const theme = useMemo(
    () => mergeThemeOverrides(forgaTheme, createTheme({ components: { NumberInput: NumberInput.extend({ defaultProps: { decimalSeparator: i18n.language.startsWith('de') ? ',' : '.' } }) } })),
    [i18n.language],
  );
  return <MantineProvider theme={theme}>{children}</MantineProvider>;
}

const container = document.getElementById('root');
if (!container) throw new Error('#root element not found');

const queryClient = new QueryClient({ defaultOptions: { queries: { retry: 1 } } });

createRoot(container).render(
  <StrictMode>
    <LocalizedTheme>
      <Notifications position="top-right" />
      <QueryClientProvider client={queryClient}>
        <LocalizedDates>
          <App />
        </LocalizedDates>
      </QueryClientProvider>
    </LocalizedTheme>
  </StrictMode>,
);
