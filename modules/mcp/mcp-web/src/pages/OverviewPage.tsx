import { Code, Group, Stack, Text } from '@mantine/core';
import { formatDateTime, useLocalized, useTranslation } from '@forga/web-sdk';
import { DataTable, EmptyState, KpiTile, Notice, PageHeader, Panel, StatusBadge } from '@forga/web-ui';
import { useInfo } from '../api';

/** Administration of the MCP server: address, example configuration, tools, usage. */
export function OverviewPage() {
  const { t, i18n } = useTranslation('mcp');
  const localized = useLocalized();
  const { data } = useInfo();
  if (!data) return null;
  const url = data.url ?? 'https://…/api/mcp';
  const config = JSON.stringify({ mcpServers: { 'f-orga': { url, headers: { Authorization: `Bearer ${t('tokenPlaceholder')}` } } } }, null, 2);
  return (
    <Stack gap="lg">
      <PageHeader breadcrumbs={[{ label: t('administration') }, { label: t('module') }]} title={t('title')} />
      <Notice kind="info">{t('intro')}</Notice>
      <Notice kind="warning">{t('privacy')}</Notice>
      <Text size="sm">{t('activation')}</Text>
      <Panel title={t('connection')}>
        <Stack gap="sm">
          <Text size="sm" fw={700}>{t('url')}</Text>
          {data.url ? <Code>{data.url}</Code> : <Text size="sm" c="dimmed">{t('urlUnknown')}</Text>}
          <Text size="sm" fw={700}>{t('protocol')}</Text>
          <Text size="sm">{data.protocolVersions.join(', ')}</Text>
          <Text size="sm" fw={700}>{t('config')}</Text>
          <Text size="xs" c="dimmed">{t('configHint')}</Text>
          <Code block translate="no">{config}</Code>
          <Text size="sm" fw={700}>{t('scopes')}</Text>
          <Group gap={4}>{data.readScopes.map((s) => <Code key={s}>{s}</Code>)}</Group>
        </Stack>
      </Panel>
      <Panel title={t('tools')}>
        <DataTable
          exportable={false}
          rows={data.tools}
          rowKey={(tool) => tool.name}
          columns={[
            { key: 'name', header: t('toolName'), render: (tool) => <><Code>{tool.name}</Code> {tool.readOnly && <StatusBadge tone="neutral">{t('readOnly')}</StatusBadge>}</> },
            { key: 'description', header: t('toolDescription'), render: (tool) => localized(tool.description) },
            { key: 'scopes', header: t('toolScope'), render: (tool) => (tool.scopes.length ? tool.scopes.map((s) => <Code key={s} mr={4}>{s}</Code>) : t('toolNone')) },
          ]}
        />
      </Panel>
      <Panel title={t('usage')}>
        <Stack gap="md">
          <KpiTile label={t('calls24')} value={data.usage.callsLast24Hours} />
          <Text size="sm" fw={700}>{t('lastCalls')}</Text>
          {data.usage.lastCalls.length === 0 ? (
            <EmptyState title={t('noCalls')} />
          ) : (
            <DataTable
              exportable={false}
              rows={data.usage.lastCalls}
              rowKey={(call) => `${call.at}${call.tool}`}
              columns={[
                { key: 'time', header: t('time'), render: (call) => formatDateTime(call.at, i18n.language) },
                { key: 'tool', header: t('toolName'), render: (call) => <Code>{call.tool}</Code> },
                { key: 'ok', header: t('result'), render: (call) => <StatusBadge tone={call.ok ? 'done' : 'warning'}>{t(call.ok ? 'ok' : 'failed')}</StatusBadge> },
              ]}
            />
          )}
        </Stack>
      </Panel>
    </Stack>
  );
}
