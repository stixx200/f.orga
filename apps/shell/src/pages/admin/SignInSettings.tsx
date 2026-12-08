import { Accordion, Anchor, Group, PasswordInput, Select, SimpleGrid, Stack, Switch, Table, Text, TextInput } from '@mantine/core';
import { Button } from '@mantine/core';
import { useEffect, useState } from 'react';
import type { BrigadeSettings, OidcSettings } from '@forga/core-contracts';
import { send, useTranslation } from '@forga/web-sdk';
import { Notice, notifySuccess, Panel, StatusBadge, useAction } from '@forga/web-ui';
import { useDirectoryStatus } from './data';
import { DirectorySettings } from './DirectorySettings';
import { SectionForm, useSection } from './settings-form';

const OIDC_DEFAULTS: OidcSettings = { enabled: false, issuer: '', clientId: '', clientSecret: '', scopes: 'openid email profile', matchBy: 'email', buttonLabel: { de: 'Mit Konto der Gemeinde anmelden', en: 'Sign in with the municipal account' }, stepUpViaProvider: false };

/** Warnings and the connection test of the OIDC settings. */
function OidcChecks({ matchBy }: { matchBy: OidcSettings['matchBy'] }) {
  const { t } = useTranslation('shell');
  const { data: brigade } = useSection<BrigadeSettings>('brigade');
  const test = useAction(() => send<{ issuer: string }>('POST', 'core/settings/oidc/test'), { onSuccess: (r) => notifySuccess(t('settings.oidc.testOk', { issuer: r.issuer })) });
  return (
    <Stack gap="sm">
      {matchBy === 'username' && <Notice kind="warning">{t('settings.oidc.usernameWarning')}</Notice>}
      {brigade && !brigade.publicUrl && <Notice kind="warning">{t('settings.oidc.noPublicUrl')}</Notice>}
      <Text size="xs" c="dimmed">{t('settings.oidc.adminHint')}</Text>
      <Group>
        <Button variant="default" loading={test.isPending} onClick={() => test.mutate(undefined)}>{t('settings.oidc.test')}</Button>
      </Group>
    </Stack>
  );
}

/** Sections scrolled to by a link stop below the sticky bar. */
const SCROLL = { scrollMarginTop: 96 } as const;

type State = 'always' | 'on' | 'off' | 'incomplete' | 'unavailable' | 'error';
const TONE = { always: 'done', on: 'done', off: 'neutral', incomplete: 'warning', unavailable: 'neutral', error: 'warning' } as const;

/** One way of signing in: its name and state in the header of the section. */
function WayHeader({ title, state }: { title: string; state: State }) {
  const { t } = useTranslation('shell');
  return (
    <Group gap="sm" wrap="wrap">
      <Text fw={700}>{title}</Text>
      <StatusBadge tone={TONE[state]}>{t(`settings.signin.state.${state}`)}</StatusBadge>
    </Group>
  );
}

/** Puts the tab (and, for a section, the former tab name that opens it) into the address without a new history entry. */
export function shareable(tab: string) {
  try {
    const url = new URL(window.location.href);
    url.searchParams.set('tab', tab);
    window.history.replaceState(window.history.state, '', url);
  } catch {
    // The address stays as it is.
  }
}

/**
 * The ways of signing in on one page: user name and password (always), the municipal account (OIDC) and the
 * classic Active Directory (only the Rust backend). Each has its own section with its state; the old addresses
 * `?tab=oidc` and `?tab=directory` open the page with that section.
 */
export function SignInSettings({ focus, onOpenTab }: { focus: 'oidc' | 'directory' | null; onOpenTab: (tab: string) => void }) {
  const { t } = useTranslation('shell');
  const { data: oidc } = useSection<OidcSettings>('oidc');
  const { data: directory, isError: directoryError } = useDirectoryStatus();
  const [open, setOpen] = useState<string[]>(focus ? [focus] : []);
  useEffect(() => {
    if (focus) document.getElementById(`signin-${focus}`)?.scrollIntoView({ block: 'start' });
  }, [focus]);
  const oidcState: State = oidc?.enabled ? (oidc.issuer && oidc.clientId ? 'on' : 'incomplete') : 'off';
  const directoryState: State = directoryError ? 'error' : !directory ? 'unavailable' : directory.usable ? 'on' : directory.enabled ? 'incomplete' : 'off';
  const ways: { key: string; state: State }[] = [
    { key: 'local', state: 'always' },
    { key: 'oidc', state: oidcState },
    { key: 'directory', state: directoryState },
  ];
  return (
    <Stack gap="lg" maw={880}>
      <Panel title={t('settings.signin.title')}>
        <Text size="sm" c="dimmed" mb="md">{t('settings.signin.intro')}</Text>
        <Table withRowBorders visibleFrom="sm">
          <Table.Tbody>
            {ways.map((way) => (
              <Table.Tr key={way.key}>
                <Table.Th scope="row" w={220}>{t(`settings.signin.ways.${way.key}`)}</Table.Th>
                <Table.Td w={160}><StatusBadge tone={TONE[way.state]}>{t(`settings.signin.state.${way.state}`)}</StatusBadge></Table.Td>
                <Table.Td><Text size="sm">{t(`settings.signin.summary.${way.key}`)}</Text></Table.Td>
              </Table.Tr>
            ))}
          </Table.Tbody>
        </Table>
        {/* Narrow screens: one card per way instead of a squeezed table. */}
        <Stack gap="sm" hiddenFrom="sm">
          {ways.map((way) => (
            <Stack key={way.key} gap={4} pb="sm" style={{ borderBottom: '1px solid var(--mantine-color-gray-3)' }}>
              <Group justify="space-between" wrap="nowrap" align="flex-start">
                <Text fw={600}>{t(`settings.signin.ways.${way.key}`)}</Text>
                <StatusBadge tone={TONE[way.state]}>{t(`settings.signin.state.${way.state}`)}</StatusBadge>
              </Group>
              <Text size="sm" c="dimmed">{t(`settings.signin.summary.${way.key}`)}</Text>
            </Stack>
          ))}
        </Stack>
      </Panel>
      <Accordion
        multiple
        value={open}
        onChange={(values) => {
          // The address follows the opened section, so the link can be shared.
          const opened = values.find((v) => !open.includes(v));
          if (opened) shareable(opened === 'local' ? 'signin' : opened);
          setOpen(values);
        }}
        variant="separated"
        chevronPosition="left"
      >
        <Accordion.Item value="local" id="signin-local" style={SCROLL}>
          <Accordion.Control><WayHeader title={t('settings.signin.ways.local')} state="always" /></Accordion.Control>
          <Accordion.Panel>
            <Stack gap="sm">
              <Text size="sm">{t('settings.signin.localText')}</Text>
              <Group gap="md">
                <Anchor component="button" type="button" size="sm" onClick={() => onOpenTab('security')}>{t('settings.signin.openSecurity')}</Anchor>
              </Group>
            </Stack>
          </Accordion.Panel>
        </Accordion.Item>
        <Accordion.Item value="oidc" id="signin-oidc" style={SCROLL}>
          <Accordion.Control><WayHeader title={t('settings.signin.ways.oidc')} state={oidcState} /></Accordion.Control>
          <Accordion.Panel>
          <Text size="sm" c="dimmed" mb="md">{t('settings.oidc.intro')}</Text>
          <SectionForm section="oidc" defaults={OIDC_DEFAULTS}>
            {(v, set) => (
              <>
                <Switch label={t('settings.oidc.enabled')} checked={v.enabled} onChange={(e) => set('enabled', e.currentTarget.checked)} />
                <TextInput label={t('settings.oidc.issuer')} description={t('settings.oidc.issuerHint')} value={v.issuer} onChange={(e) => set('issuer', e.currentTarget.value)} />
                <SimpleGrid cols={{ base: 1, sm: 2 }}>
                  <TextInput label={t('settings.oidc.clientId')} value={v.clientId} onChange={(e) => set('clientId', e.currentTarget.value)} autoComplete="off" />
                  <PasswordInput label={t('settings.oidc.clientSecret')} description={t('settings.smtp.passwordHint')} value={v.clientSecret ?? ''} onChange={(e) => set('clientSecret', e.currentTarget.value)} autoComplete="new-password" />
                  <TextInput label={t('settings.oidc.scopes')} value={v.scopes} onChange={(e) => set('scopes', e.currentTarget.value)} />
                  <Select label={t('settings.oidc.matchBy')} data={(['email', 'username'] as const).map((m) => ({ value: m, label: t(`settings.oidc.match.${m}`) }))} value={v.matchBy} onChange={(m) => m && set('matchBy', m as OidcSettings['matchBy'])} allowDeselect={false} />
                  <TextInput label={t('settings.oidc.labelDe')} value={v.buttonLabel.de} onChange={(e) => set('buttonLabel', { ...v.buttonLabel, de: e.currentTarget.value })} />
                  <TextInput label={t('settings.oidc.labelEn')} value={v.buttonLabel.en} onChange={(e) => set('buttonLabel', { ...v.buttonLabel, en: e.currentTarget.value })} />
                </SimpleGrid>
                <Switch label={t('settings.oidc.stepUpViaProvider')} description={t('settings.oidc.stepUpViaProviderHint')} checked={v.stepUpViaProvider} onChange={(e) => set('stepUpViaProvider', e.currentTarget.checked)} />
                <Text size="xs" c="dimmed">{t('settings.oidc.redirect')}</Text>
                <OidcChecks matchBy={v.matchBy} />
              </>
            )}
          </SectionForm>
          </Accordion.Panel>
        </Accordion.Item>
        <Accordion.Item value="directory" id="signin-directory" style={SCROLL}>
          <Accordion.Control><WayHeader title={t('settings.signin.ways.directory')} state={directoryState} /></Accordion.Control>
          <Accordion.Panel>
            <DirectorySettings />
          </Accordion.Panel>
        </Accordion.Item>
      </Accordion>
    </Stack>
  );
}
