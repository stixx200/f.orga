import { Button, Checkbox, Code, CopyButton, Group, Stack, Text, Textarea, TextInput } from '@mantine/core';
import { DateInput } from '@mantine/dates';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import {
  type ApiToken,
  isReadOnlyScope,
  PERSONAL_TOKEN_DEFAULT_DAYS,
  PERSONAL_TOKEN_LIMIT,
  PERSONAL_TOKEN_MAX_DAYS,
  PERSONAL_TOKENS_PERMISSION,
  type PersonalTokenInput,
  type PersonalTokenScope,
  type Session,
} from '@forga/core-contracts';
import { api, can, formatDate, formatDateTime, send, useLocalized, useTranslation } from '@forga/web-sdk';
import { ConfirmDialog, DataTable, EmptyState, Notice, PageHeader, Panel, StatusBadge, useAction } from '@forga/web-ui';

const TOKENS_KEY = ['core', 'me', 'tokens'] as const;
const SCOPES_KEY = ['core', 'me', 'tokens', 'scopes'] as const;

type CreatedToken = ApiToken & { token: string };

function tokenState(token: ApiToken): 'revoked' | 'expired' | 'valid' {
  if (token.revokedAt) return 'revoked';
  if (token.expiresAt && new Date(token.expiresAt) < new Date()) return 'expired';
  return 'valid';
}

/** A day `days` after today as `YYYY-MM-DD` (local date). */
function dayAfter(days: number): string {
  const date = new Date();
  date.setDate(date.getDate() + days);
  return `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`;
}

interface Draft {
  name: string;
  scopes: string[] | null;
  expiresOn: string | null;
  addresses: string;
}

const emptyDraft = (): Draft => ({ name: '', scopes: null, expiresOn: dayAfter(PERSONAL_TOKEN_DEFAULT_DAYS), addresses: '' });

/**
 * Personal access tokens of the signed-in user ("Profile"): a program (e.g. an AI assistant) works on his behalf with
 * his rights, reduced to the chosen scopes. Creating asks for the second factor only if the brigade requires it (then the step-up dialog opens by itself);
 * the plain token is shown exactly once.
 */
export function PersonalTokensPage({ session }: { session: Session }) {
  const { t, i18n } = useTranslation('shell');
  const localized = useLocalized();
  const allowed = can(session, PERSONAL_TOKENS_PERMISSION);
  const { data: tokens = [] } = useQuery({ queryKey: TOKENS_KEY, queryFn: () => api<ApiToken[]>('core/me/tokens') });
  const { data: available = [] } = useQuery({ queryKey: SCOPES_KEY, queryFn: () => api<PersonalTokenScope[]>('core/me/tokens/scopes'), enabled: allowed });
  const [draft, setDraft] = useState<Draft>(emptyDraft);
  const [limits] = useState(() => ({ min: dayAfter(0), max: dayAfter(PERSONAL_TOKEN_MAX_DAYS) }));
  const [created, setCreated] = useState<CreatedToken | null>(null);
  const [revoking, setRevoking] = useState<ApiToken | null>(null);
  // Reading scopes are preselected until the user chooses.
  const scopes = draft.scopes ?? available.filter((p) => isReadOnlyScope(p.id)).map((p) => p.id);
  const active = tokens.filter((token) => tokenState(token) === 'valid').length;

  const create = useAction((input: PersonalTokenInput) => send<CreatedToken>('POST', 'core/me/tokens', input), {
    invalidate: [TOKENS_KEY],
    onSuccess: (token) => {
      setCreated(token);
      setDraft(emptyDraft());
    },
  });
  const revoke = useAction((token: ApiToken) => send('DELETE', `core/me/tokens/${token.id}`), { invalidate: [TOKENS_KEY], success: t('personalTokens.revokedDone') });

  return (
    <Stack gap="lg">
      <PageHeader breadcrumbs={[{ label: t('profile.title'), to: '/profile' }, { label: t('personalTokens.title') }]} title={t('personalTokens.title')} />
      <Notice kind="info">{t('personalTokens.intro')}</Notice>
      <Notice kind="warning">{t('personalTokens.warning')}</Notice>
      {created && (
        <Notice kind="done" action={<CopyButton value={created.token}>{({ copied, copy }) => <Button size="xs" variant="outline" onClick={copy}>{t(copied ? 'personalTokens.copied' : 'personalTokens.copy')}</Button>}</CopyButton>}>
          <strong>{t('personalTokens.created')}</strong> {t('personalTokens.createdText')}
          <Code block mt={6} style={{ wordBreak: 'break-all' }} translate="no">{created.token}</Code>
        </Notice>
      )}
      {tokens.length === 0 ? (
        <EmptyState title={t('personalTokens.empty')} />
      ) : (
        <DataTable
          exportable={false}
          rows={tokens}
          rowKey={(token) => token.id}
          highlight={(token) => tokenState(token) !== 'valid'}
          columns={[
            { key: 'name', header: t('personalTokens.name'), render: (token) => <Text fw={700} size="sm">{token.name}<Text span c="dimmed" size="xs"> · {token.prefix}…</Text></Text> },
            {
              key: 'scopes',
              header: t('personalTokens.scopes'),
              render: (token) => (
                <>
                  {token.scopes.map((s) =>
                    token.inactiveScopes.includes(s) ? (
                      <Code key={s} mr={4} title={t('personalTokens.inactiveScope')}><s>{s}</s></Code>
                    ) : (
                      <Code key={s} mr={4}>{s}</Code>
                    ),
                  )}
                  <Text size="xs" c="dimmed" mt={4}>{token.allowedAddresses.length ? t('personalTokens.onlyFrom', { addresses: token.allowedAddresses.join(', ') }) : t('personalTokens.anyAddress')}</Text>
                </>
              ),
            },
            {
              key: 'expires',
              header: t('personalTokens.expires'),
              render: (token) => {
                const state = tokenState(token);
                return state === 'valid' ? formatDate(token.expiresAt, i18n.language) : <StatusBadge tone="warning">{t(`personalTokens.${state}`)}</StatusBadge>;
              },
            },
            { key: 'lastUsed', header: t('personalTokens.lastUsed'), render: (token) => (token.lastUsedAt ? formatDateTime(token.lastUsedAt, i18n.language) : t('personalTokens.never')) },
            {
              key: 'actions',
              header: '',
              align: 'right',
              render: (token) => (tokenState(token) === 'valid' ? <Button size="xs" variant="default" onClick={() => setRevoking(token)}>{t('personalTokens.revoke')}</Button> : null),
            },
          ]}
        />
      )}
      {!allowed ? (
        <Notice kind="info">{t('personalTokens.noRight')}</Notice>
      ) : (
        <Panel title={t('personalTokens.new')} maw={720}>
          <form
            onSubmit={(event) => {
              event.preventDefault();
              if (!draft.expiresOn) return;
              create.mutate({
                name: draft.name,
                scopes,
                expiresOn: draft.expiresOn,
                allowedAddresses: draft.addresses.split(/[\s,;]+/).map((a) => a.trim()).filter(Boolean),
              });
            }}
          >
            <Stack gap="md">
              <TextInput label={t('personalTokens.name')} placeholder={t('personalTokens.namePlaceholder')} value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.currentTarget.value })} required maxLength={100} />
              <DateInput label={t('personalTokens.validUntil')} description={t('personalTokens.validUntilHint', { default: PERSONAL_TOKEN_DEFAULT_DAYS, max: PERSONAL_TOKEN_MAX_DAYS })} value={draft.expiresOn} onChange={(value) => setDraft({ ...draft, expiresOn: value })} valueFormat="DD.MM.YYYY" required minDate={limits.min} maxDate={limits.max} />
              <Textarea label={t('personalTokens.addresses')} description={t('personalTokens.addressesHint')} value={draft.addresses} onChange={(e) => setDraft({ ...draft, addresses: e.currentTarget.value })} autosize minRows={1} placeholder="192.0.2.10, 10.0.0.0/8" />
              {available.some((p) => p.id === 'mcp.use') && (
                <Group justify="space-between" align="center">
                  <Text size="xs" c="dimmed" style={{ flex: 1 }}>{t('personalTokens.mcpHint')}</Text>
                  <Button size="xs" variant="default" onClick={() => setDraft({ ...draft, scopes: available.filter((p) => p.id === 'mcp.use' || isReadOnlyScope(p.id)).map((p) => p.id) })}>{t('personalTokens.mcpPreset')}</Button>
                </Group>
              )}
              <Checkbox.Group label={t('personalTokens.scopes')} description={t('personalTokens.scopesHint')} value={scopes} onChange={(next) => setDraft({ ...draft, scopes: next })}>
                <Stack gap={6} mt={6}>
                  {available.length === 0 && <Text size="sm" c="dimmed">{t('personalTokens.scopesNone')}</Text>}
                  {available.map((p) => (
                    <Checkbox
                      key={p.id}
                      value={p.id}
                      label={
                        <>
                          <Code>{p.id}</Code> {localized(p.name)}{' '}
                          <StatusBadge tone={isReadOnlyScope(p.id) ? 'neutral' : 'warning'}>{t(isReadOnlyScope(p.id) ? 'personalTokens.readOnly' : 'personalTokens.writing')}</StatusBadge>
                        </>
                      }
                    />
                  ))}
                </Stack>
              </Checkbox.Group>
              <Group justify="space-between">
                <Text size="xs" c="dimmed">{t('personalTokens.limit', { limit: PERSONAL_TOKEN_LIMIT })} {t('personalTokens.stepUpHint')}</Text>
                <Button type="submit" loading={create.isPending} disabled={!draft.name.trim() || !scopes.length || !draft.expiresOn || active >= PERSONAL_TOKEN_LIMIT}>{t('personalTokens.create')}</Button>
              </Group>
            </Stack>
          </form>
        </Panel>
      )}
      <ConfirmDialog
        opened={!!revoking}
        onClose={() => setRevoking(null)}
        title={t('personalTokens.revokeTitle')}
        description={t('personalTokens.revokeText', { name: revoking?.name })}
        confirmLabel={t('personalTokens.revoke')}
        onConfirm={() => {
          if (revoking) revoke.mutate(revoking);
          setRevoking(null);
        }}
      />
    </Stack>
  );
}
