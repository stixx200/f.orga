import { Button, Group, MultiSelect, NumberInput, PasswordInput, Select, SimpleGrid, Stack, Switch, Text, Textarea, TextInput } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { ApiError, api, currentLanguage, send, translateCode, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, Notice, notifyError, useAction } from '@forga/web-ui';
import { DIRECTORY_STATUS_KEY, USERS_KEY, useDirectoryStatus, useUsers } from './data';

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
      <Stack gap="sm">
        <Notice kind={missing ? 'info' : 'error'}>{t(missing ? 'settings.directory.unavailable' : 'settings.directory.loadFailed')}</Notice>
      </Stack>
    );
  }
  return <DirectoryForm initial={section.data!} />;
}

/** What the last connection test said, kept next to the button. */
interface TestOutcome {
  ok: boolean;
  text: string;
  at: string;
}

/** Fields of the form the server can refuse (path of a validation issue, without the index of a list entry). */
const FIELD_ERRORS = ['urls', 'baseDn', 'domain', 'allowInsecure', 'userFilter', 'timeoutSeconds', 'caPem', 'mode'] as const;

const stamp = () => new Date().toLocaleTimeString(currentLanguage(), { hour: '2-digit', minute: '2-digit' });

function DirectoryForm({ initial }: { initial: DirectoryValue }) {
  const { t } = useTranslation('shell');
  const { t: common } = useTranslation('common');
  const { data: users = [] } = useUsers();
  const { data: status } = useDirectoryStatus();
  const [value, setValue] = useState<DirectoryValue>({ ...initial, bindPassword: '' });
  const [urlsText, setUrlsText] = useState(initial.urls.join('\n'));
  const [errors, setErrors] = useState<string[]>([]);
  const [outcome, setOutcome] = useState<TestOutcome | null>(null);
  const [confirmAll, setConfirmAll] = useState(false);
  const set = <K extends keyof DirectoryValue>(k: K, v: DirectoryValue[K]) => setValue((current) => ({ ...current, [k]: v }));
  const urls = urlsText.split('\n').map((line) => line.trim()).filter(Boolean);
  const body = () => {
    const { bindPassword, ...rest } = value;
    // An empty password keeps the stored one.
    return { ...rest, urls, ...(bindPassword ? { bindPassword } : {}) };
  };
  // The test checks what is saved: unsaved changes are not part of it.
  const dirty = JSON.stringify({ ...value, bindPassword: '', urls }) !== JSON.stringify({ ...initial, bindPassword: '' }) || Boolean(value.bindPassword);
  const save = useAction(() => send('PUT', 'core/settings/directory', body()), {
    success: t('settings.saved'),
    invalidate: [key, USERS_KEY, DIRECTORY_STATUS_KEY],
    onSuccess: () => {
      setErrors([]);
      setOutcome(null);
    },
    onError: (error) => {
      if (error instanceof ApiError && error.code === 'validation.failed') setErrors(error.fields.map((f) => f.split('.')[0] ?? f));
      else notifyError(error);
    },
  });
  const test = useAction(() => send<{ server: string; secure: boolean; serviceAccount: boolean; usersFound: number | null }>('POST', 'core/settings/directory/test'), {
    onSuccess: (r) => setOutcome({ ok: true, text: t(r.secure ? 'settings.directory.testOk' : 'settings.directory.testOkPlain', { server: r.server }), at: stamp() }),
    onError: (error) => setOutcome({ ok: false, text: error instanceof ApiError ? error.translated() : translateCode('generic'), at: stamp() }),
  });
  const plain = urls.some((u) => u.toLowerCase().startsWith('ldap://')) && !value.startTls;
  const userOptions = users.filter((u) => u.active).map((u) => ({ value: u.id, label: `${u.displayName} (${u.username})` }));
  const error = (field: (typeof FIELD_ERRORS)[number]) => (errors.includes(field) ? t(`settings.directory.fieldErrors.${field}`) : undefined);
  const example = (text: string) => t('settings.directory.example', { value: text });
  // What the saved settings lack, when the directory is switched on but cannot be used.
  const missing = status && status.enabled && !status.usable ? status.problems : [];
  // Accounts the mode "all" would take over (those without administrative rights; shown as an upper bound).
  const affected = users.filter((u) => u.active && !u.technical && u.directoryAllowed !== false).length;
  const modeAllNew = value.mode === 'all' && (initial.mode !== 'all' || !initial.enabled) && value.enabled;
  return (
    <Stack gap="sm">
      <Text size="sm" c="dimmed" mb="md">{t('settings.directory.intro')}</Text>
      {missing.length > 0 && (
        <Notice kind="warning">
          {t('settings.directory.missing')}{' '}
          {missing.map((code) => translateCode(code)).join(' ')}
        </Notice>
      )}
      {errors.length > 0 && <Notice kind="error">{t('settings.directory.notSaved')}</Notice>}
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (modeAllNew) setConfirmAll(true);
          else save.mutate(undefined);
        }}
      >
        <Stack gap="md">
          <Switch label={t('settings.directory.enabled')} checked={value.enabled} onChange={(e) => set('enabled', e.currentTarget.checked)} />
          <Textarea label={t('settings.directory.urls')} description={t('settings.directory.urlsHint')} placeholder={example('ldaps://dc1.example.local:636')} error={error('urls')} autosize minRows={2} value={urlsText} onChange={(e) => setUrlsText(e.currentTarget.value)} />
          <Switch label={t('settings.directory.startTls')} description={t('settings.directory.startTlsHint')} checked={value.startTls} onChange={(e) => set('startTls', e.currentTarget.checked)} />
          <Switch label={t('settings.directory.allowInsecure')} description={t('settings.directory.allowInsecureHint')} error={error('allowInsecure')} checked={value.allowInsecure} onChange={(e) => set('allowInsecure', e.currentTarget.checked)} />
          {plain && <Notice kind="warning">{t('settings.directory.plainWarning')}</Notice>}
          <Textarea label={t('settings.directory.caPem')} description={t('settings.directory.caPemHint')} placeholder="-----BEGIN CERTIFICATE-----" error={error('caPem')} autosize minRows={2} maxRows={8} value={value.caPem} onChange={(e) => set('caPem', e.currentTarget.value)} styles={{ input: { fontFamily: 'monospace', fontSize: 12 } }} />
          <SimpleGrid cols={{ base: 1, sm: 2 }}>
            <TextInput label={t('settings.directory.domain')} description={t('settings.directory.domainHint')} placeholder={example('EXAMPLE')} error={error('domain')} value={value.domain} onChange={(e) => set('domain', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.upnSuffix')} description={t('settings.directory.upnSuffixHint')} placeholder={example('example.local')} value={value.upnSuffix} onChange={(e) => set('upnSuffix', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.baseDn')} description={t('settings.directory.baseDnHint')} placeholder={example('DC=example,DC=local')} error={error('baseDn')} value={value.baseDn} onChange={(e) => set('baseDn', e.currentTarget.value)} />
            <TextInput label={t('settings.directory.userFilter')} description={t('settings.directory.userFilterHint')} error={error('userFilter')} value={value.userFilter} onChange={(e) => set('userFilter', e.currentTarget.value)} styles={{ input: { fontFamily: 'monospace', fontSize: 12 } }} />
            <TextInput label={t('settings.directory.bindDn')} description={t('settings.directory.bindDnHint')} placeholder={example('CN=svc-forga,OU=Dienstkonten,DC=example,DC=local')} value={value.bindDn} onChange={(e) => set('bindDn', e.currentTarget.value)} autoComplete="off" />
            <PasswordInput label={t('settings.directory.bindPassword')} description={t('settings.directory.bindPasswordHint')} value={value.bindPassword ?? ''} onChange={(e) => set('bindPassword', e.currentTarget.value)} autoComplete="new-password" />
            <TextInput label={t('settings.directory.groupDn')} description={t('settings.directory.groupDnHint')} placeholder={example('CN=f.orga,OU=Gruppen,DC=example,DC=local')} value={value.groupDn} onChange={(e) => set('groupDn', e.currentTarget.value)} disabled={!value.bindDn} />
            <NumberInput label={t('settings.directory.timeout')} error={error('timeoutSeconds')} value={value.timeoutSeconds} onChange={(v) => set('timeoutSeconds', Number(v) || 10)} min={2} max={60} />
          </SimpleGrid>
          <Switch label={t('settings.directory.nestedGroups')} description={t('settings.directory.nestedGroupsHint')} checked={value.nestedGroups} onChange={(e) => set('nestedGroups', e.currentTarget.checked)} disabled={!value.groupDn} />
          <Select
            label={t('settings.directory.mode')}
            description={t('settings.directory.modeHint')}
            data={(['listed', 'all'] as const).map((m) => ({ value: m, label: t(`settings.directory.modes.${m}`) }))}
            value={value.mode}
            onChange={(m) => m && set('mode', m as DirectoryValue['mode'])}
            allowDeselect={false}
          />
          {value.mode === 'listed' ? (
            <MultiSelect label={t('settings.directory.users')} description={t('settings.directory.usersHint')} data={userOptions} value={value.users} onChange={(v) => set('users', v)} searchable clearable />
          ) : (
            <Notice kind="warning">{t('settings.directory.allHint', { number: affected })} {t('settings.directory.adminRights')} {t('settings.directory.testFirst')}</Notice>
          )}
          <Notice kind="info">{t('settings.directory.localAccounts')}</Notice>
          <Group justify="space-between" align="flex-start">
            <Stack gap={4} style={{ flex: 1, minWidth: 220 }}>
              <Group gap="sm">
                <Button variant="default" loading={test.isPending} disabled={dirty} onClick={() => test.mutate(undefined)}>{t('settings.directory.test')}</Button>
                <Text size="xs" c="dimmed">{t(dirty ? 'settings.directory.testSaveFirst' : 'settings.directory.testHint')}</Text>
              </Group>
              {outcome && (
                <Text size="sm" c={outcome.ok ? 'green' : 'red'} role="status">
                  {t(outcome.ok ? 'settings.directory.lastOk' : 'settings.directory.lastFailed', { time: outcome.at })} {outcome.text}
                </Text>
              )}
            </Stack>
            <Button type="submit" loading={save.isPending}>{common('actions.save')}</Button>
          </Group>
        </Stack>
      </form>
      <ConfirmDialog
        opened={confirmAll}
        onClose={() => setConfirmAll(false)}
        title={t('settings.directory.confirmAllTitle')}
        description={`${t('settings.directory.allHint', { number: affected })} ${t('settings.directory.adminRights')}`}
        confirmLabel={t('settings.directory.confirmAll')}
        loading={save.isPending}
        onConfirm={() => {
          setConfirmAll(false);
          save.mutate(undefined);
        }}
      >
        <Text size="sm" mt="sm">{t('settings.directory.testFirst')}</Text>
      </ConfirmDialog>
    </Stack>
  );
}
