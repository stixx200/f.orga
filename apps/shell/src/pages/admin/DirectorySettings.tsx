import { Button, Group, MultiSelect, NumberInput, PasswordInput, Select, SimpleGrid, Stack, Switch, Text, Textarea, TextInput } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { ApiError, api, send, useTranslation } from '@forga/web-sdk';
import { Notice, notifySuccess, Panel, useAction } from '@forga/web-ui';
import { useUsers } from './data';

/** The section `directory` (sign-in with Active Directory); the password of the service account is write-only. */
interface DirectoryValue {
  enabled: boolean;
  urls: string[];
  startTls: boolean;
  allowInsecure: boolean;
  caPem: string;
  baseDn: string;
  bindDn: string;
  bindPassword?: string;
  userFilter: string;
  domain: string;
  upnSuffix: string;
  groupDn: string;
  nestedGroups: boolean;
  timeoutSeconds: number;
  mode: 'listed' | 'all';
  users: string[];
}

const key = ['core', 'settings', 'directory'] as const;

/**
 * Sign-in with a classic Active Directory (user name and password are checked against the domain controller by
 * LDAP). Only the Rust backend has this section: another backend answers 404 and the page says so.
 */
export function DirectorySettings() {
  const { t } = useTranslation('shell');
  const section = useQuery({ queryKey: key, queryFn: () => api<DirectoryValue>('core/settings/directory'), retry: false });
  if (section.isLoading) return null;
  if (section.error) {
    const missing = section.error instanceof ApiError && section.error.status === 404;
    return (
      <Panel title={t('settings.directory.title')} maw={880}>
        <Notice kind={missing ? 'info' : 'error'}>{t(missing ? 'settings.directory.unavailable' : 'settings.directory.loadFailed')}</Notice>
      </Panel>
    );
  }
  return <DirectoryForm initial={section.data!} />;
}

function DirectoryForm({ initial }: { initial: DirectoryValue }) {
  const { t } = useTranslation('shell');
  const { t: common } = useTranslation('common');
  const { data: users = [] } = useUsers();
  const [value, setValue] = useState<DirectoryValue>({ ...initial, bindPassword: '' });
  const [urlsText, setUrlsText] = useState(initial.urls.join('\n'));
  const set = <K extends keyof DirectoryValue>(k: K, v: DirectoryValue[K]) => setValue((current) => ({ ...current, [k]: v }));
  const urls = urlsText.split('\n').map((line) => line.trim()).filter(Boolean);
  const body = () => {
    const { bindPassword, ...rest } = value;
    // An empty password keeps the stored one.
    return { ...rest, urls, ...(bindPassword ? { bindPassword } : {}) };
  };
  const save = useAction(() => send('PUT', 'core/settings/directory', body()), { success: t('settings.saved'), invalidate: [key] });
  const test = useAction(() => send<{ server: string; secure: boolean; serviceAccount: boolean; usersFound: number | null }>('POST', 'core/settings/directory/test'), {
    onSuccess: (r) => notifySuccess(t(r.secure ? 'settings.directory.testOk' : 'settings.directory.testOkPlain', { server: r.server })),
  });
  const plain = urls.some((u) => u.toLowerCase().startsWith('ldap://')) && !value.startTls;
  const userOptions = users.filter((u) => u.active).map((u) => ({ value: u.id, label: `${u.displayName} (${u.username})` }));
  return (
    <Panel title={t('settings.directory.title')} maw={880}>
      <Text size="sm" c="dimmed" mb="md">{t('settings.directory.intro')}</Text>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          save.mutate(undefined);
        }}
      >
        <Stack gap="md">
          <Switch label={t('settings.directory.enabled')} checked={value.enabled} onChange={(e) => set('enabled', e.currentTarget.checked)} />
          <Textarea label={t('settings.directory.urls')} description={t('settings.directory.urlsHint')} placeholder="ldaps://dc1.example.local:636" autosize minRows={2} value={urlsText} onChange={(e) => setUrlsText(e.currentTarget.value)} />
          <Switch label={t('settings.directory.startTls')} description={t('settings.directory.startTlsHint')} checked={value.startTls} onChange={(e) => set('startTls', e.currentTarget.checked)} />
          <Switch label={t('settings.directory.allowInsecure')} description={t('settings.directory.allowInsecureHint')} checked={value.allowInsecure} onChange={(e) => set('allowInsecure', e.currentTarget.checked)} />
          {plain && <Notice kind="warning">{t('settings.directory.plainWarning')}</Notice>}
          <Textarea label={t('settings.directory.caPem')} description={t('settings.directory.caPemHint')} placeholder="-----BEGIN CERTIFICATE-----" autosize minRows={2} maxRows={8} value={value.caPem} onChange={(e) => set('caPem', e.currentTarget.value)} styles={{ input: { fontFamily: 'monospace', fontSize: 12 } }} />
          <SimpleGrid cols={{ base: 1, sm: 2 }}>
            <TextInput label={t('settings.directory.domain')} description={t('settings.directory.domainHint')} placeholder="EXAMPLE" value={value.domain} onChange={(e) => set('domain', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.upnSuffix')} description={t('settings.directory.upnSuffixHint')} placeholder="example.local" value={value.upnSuffix} onChange={(e) => set('upnSuffix', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.baseDn')} description={t('settings.directory.baseDnHint')} placeholder="DC=example,DC=local" value={value.baseDn} onChange={(e) => set('baseDn', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.userFilter')} description={t('settings.directory.userFilterHint')} value={value.userFilter} onChange={(e) => set('userFilter', e.currentTarget.value)} styles={{ input: { fontFamily: 'monospace', fontSize: 12 } }} />
            <TextInput label={t('settings.directory.bindDn')} description={t('settings.directory.bindDnHint')} placeholder="CN=svc-forga,OU=Dienstkonten,DC=example,DC=local" value={value.bindDn} onChange={(e) => set('bindDn', e.currentTarget.value)} autoComplete="off" />
            <PasswordInput label={t('settings.directory.bindPassword')} description={t('settings.directory.bindPasswordHint')} value={value.bindPassword ?? ''} onChange={(e) => set('bindPassword', e.currentTarget.value)} autoComplete="new-password" />
            <TextInput label={t('settings.directory.groupDn')} description={t('settings.directory.groupDnHint')} placeholder="CN=f.orga,OU=Gruppen,DC=example,DC=local" value={value.groupDn} onChange={(e) => set('groupDn', e.currentTarget.value)} disabled={!value.bindDn} />
            <NumberInput label={t('settings.directory.timeout')} value={value.timeoutSeconds} onChange={(v) => set('timeoutSeconds', Number(v) || 10)} min={2} max={60} />
          </SimpleGrid>
          <Switch label={t('settings.directory.nestedGroups')} description={t('settings.directory.nestedGroupsHint')} checked={value.nestedGroups} onChange={(e) => set('nestedGroups', e.currentTarget.checked)} disabled={!value.groupDn} />
          <Select
            label={t('settings.directory.mode')}
            data={(['listed', 'all'] as const).map((m) => ({ value: m, label: t(`settings.directory.modes.${m}`) }))}
            value={value.mode}
            onChange={(m) => m && set('mode', m as DirectoryValue['mode'])}
            allowDeselect={false}
          />
          {value.mode === 'listed' ? (
            <MultiSelect label={t('settings.directory.users')} description={t('settings.directory.usersHint')} data={userOptions} value={value.users} onChange={(v) => set('users', v)} searchable clearable />
          ) : (
            <Notice kind="info">{t('settings.directory.allHint')}</Notice>
          )}
          <Notice kind="info">{t('settings.directory.localAccounts')}</Notice>
          <Group justify="space-between">
            <Group>
              <Button variant="default" loading={test.isPending} onClick={() => test.mutate(undefined)}>{t('settings.directory.test')}</Button>
              <Text size="xs" c="dimmed">{t('settings.directory.testHint')}</Text>
            </Group>
            <Button type="submit" loading={save.isPending}>{common('actions.save')}</Button>
          </Group>
        </Stack>
      </form>
    </Panel>
  );
}
