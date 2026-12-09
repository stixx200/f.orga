-- Module `mcp` (MCP server for AI assistants): switched off until an administrator activates it. The module keeps no
-- tables of its own: tool calls go to the audit log, there is no setting.
INSERT INTO core.module (id, active, updated_at) VALUES ('mcp', false, now()) ON CONFLICT (id) DO NOTHING;
