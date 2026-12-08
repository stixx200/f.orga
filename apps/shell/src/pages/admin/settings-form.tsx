import { Button, Group, Stack } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { type ReactNode, useState } from 'react';
import { api, send, useTranslation } from '@forga/web-sdk';
import { useAction } from '@forga/web-ui';

export const key = (section: string) => ['core', 'settings', section] as const;

export function useSection<T>(section: string) {
  return useQuery({ queryKey: key(section), queryFn: () => api<T | null>(`core/settings/${section}`) });
}

/** A form for one settings section; the stored value is loaded before the form is shown. */
export function SectionForm<T extends object>({ section, defaults, children }: { section: string; defaults: T; children: (value: T, set: <K extends keyof T>(k: K, v: T[K]) => void) => ReactNode }) {
  const { data, isLoading } = useSection<T>(section);
  if (isLoading) return null;
  return <SectionFormLoaded section={section} initial={{ ...defaults, ...data }}>{children}</SectionFormLoaded>;
}

function SectionFormLoaded<T extends object>({ section, initial, children }: { section: string; initial: T; children: (value: T, set: <K extends keyof T>(k: K, v: T[K]) => void) => ReactNode }) {
  const { t } = useTranslation('shell');
  const { t: common } = useTranslation('common');
  const [value, setValue] = useState<T>(initial);
  const save = useAction((input: T) => send('PUT', `core/settings/${section}`, input), { success: t('settings.saved'), invalidate: [key(section)] });
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        save.mutate(value);
      }}
    >
      <Stack gap="md">
        {children(value, (k, v) => setValue((current) => ({ ...current, [k]: v })))}
        <Group justify="flex-end">
          <Button type="submit" loading={save.isPending}>{common('actions.save')}</Button>
        </Group>
      </Stack>
    </form>
  );
}
