import { useQuery } from '@tanstack/react-query';
import type { McpInfo } from '@forga/mcp-contracts';
import { api } from '@forga/web-sdk';

export { MCP_SETTINGS as VIEW } from '@forga/mcp-contracts';

export function useInfo() {
  return useQuery({ queryKey: ['mcp', 'info'], queryFn: () => api<McpInfo>('mcp/info') });
}
