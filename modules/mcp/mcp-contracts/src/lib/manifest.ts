import type { ModuleManifest } from '@forga/core-contracts';

/** Use the MCP server with a personal access token (the token also names this permission as a scope). */
export const MCP_USE = 'mcp.use';
/** See the connection address, the tools and the usage of the MCP server. */
export const MCP_SETTINGS = 'mcp.settings';

export const MCP_MANIFEST = {
  id: 'mcp',
  name: { de: 'MCP-Server (KI-Assistenten)', en: 'MCP server (AI assistants)' },
  version: '0.1.0',
  permissions: [
    {
      id: MCP_USE,
      name: { de: 'Mit einem KI-Assistenten über MCP arbeiten (nur mit persönlichem Zugriffstoken)', en: 'Work with an AI assistant through MCP (personal access token only)' },
      scope: 'brigade',
    },
    { id: MCP_SETTINGS, name: { de: 'MCP-Server einsehen (Adresse, Werkzeuge, Nutzung)', en: 'View the MCP server (address, tools, usage)' }, scope: 'brigade' },
  ],
  navigation: [{ label: { de: 'MCP-Server', en: 'MCP server' }, path: '', permission: MCP_SETTINGS, icon: 'settings', section: 'administration' }],
  frontend: { remote: 'mcp_web', exposed: './Module' },
} satisfies ModuleManifest;
