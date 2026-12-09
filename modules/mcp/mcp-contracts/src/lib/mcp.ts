import { z } from 'zod';
import { LocalizedText } from '@forga/core-contracts';

/** Path of the MCP endpoint (Streamable HTTP, JSON-RPC 2.0 over `POST`). */
export const MCP_ENDPOINT_PATH = '/api/mcp';
/** Calls of tools per minute and token. */
export const MCP_CALLS_PER_MINUTE = 60;
/** At most this many entries of a list in an answer; the tool says when more exist. */
export const MCP_MAX_LIST_ITEMS = 100;

/** A tool of the curated list (`GET /api/mcp/info`). */
export const McpToolInfo = z.object({
  name: z.string(),
  description: LocalizedText,
  /** Permissions of which the token needs one (`[]`: no further permission). */
  scopes: z.array(z.string()),
  readOnly: z.boolean(),
});
export type McpToolInfo = z.infer<typeof McpToolInfo>;

export const McpCall = z.object({ at: z.string(), tool: z.string(), ok: z.boolean(), userId: z.string().nullable() });
export type McpCall = z.infer<typeof McpCall>;

export const McpInfo = z.object({
  /** Address MCP clients connect to (`FORGA_PUBLIC_URL` / `brigade.publicUrl` + path), `null` when unknown. */
  url: z.string().nullable(),
  protocolVersions: z.array(z.string()),
  tools: z.array(McpToolInfo),
  /** Scopes a personal access token for MCP needs (the module permission and the read scopes of the tools). */
  readScopes: z.array(z.string()),
  usage: z.object({ callsLast24Hours: z.number(), lastCalls: z.array(McpCall) }),
});
export type McpInfo = z.infer<typeof McpInfo>;
