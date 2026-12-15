-- MCP decisions in the audit log, and the caller each MCP session belongs to.

-- 'mcp': a request the MCP hook decided, such as a tool call; server_label names the MCP server
-- and tool the tool, for a tool call. 'mcp_list': whether one tool was shown in a tool list, one
-- record per tool, sharing a request id of their own (agentgateway checks the list request and
-- its result in two separate calls, so they cannot share one id).
ALTER TABLE audit_log ADD COLUMN tool text;
ALTER TABLE audit_log DROP CONSTRAINT audit_log_point_check;
ALTER TABLE audit_log ADD CONSTRAINT audit_log_point_check
    CHECK (point IN ('gateway', 'server', 'list', 'mcp', 'mcp_list'));

-- Each MCP session belongs to the first caller who uses it, and a request from anyone else on it
-- is refused. The session id is kept only as its SHA-256 digest. The service never deletes a
-- binding: agentgateway accepts an id for as long as its session key is unchanged.
CREATE TABLE mcp_sessions (
    session_digest bytea PRIMARY KEY,
    user_id text NOT NULL,
    bound_at timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX mcp_sessions_by_last_seen ON mcp_sessions (last_seen_at);
