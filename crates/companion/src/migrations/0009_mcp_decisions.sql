-- MCP decisions in the audit log, and the caller each MCP session belongs to.

-- 'mcp': a request the MCP hook decided, such as a tool call; server_label names the MCP server
-- and tool the tool, for a tool call. 'mcp_list': whether one tool was shown in a tool list, one
-- record per tool, all under the list's request id.
ALTER TABLE audit_log ADD COLUMN tool text;
ALTER TABLE audit_log DROP CONSTRAINT audit_log_point_check;
ALTER TABLE audit_log ADD CONSTRAINT audit_log_point_check
    CHECK (point IN ('gateway', 'server', 'list', 'mcp', 'mcp_list'));

-- Each MCP session belongs to the first caller who uses it, and a request from anyone else on it
-- is refused. The session id is kept only as its SHA-256 digest. A session unused for the
-- retention time the service applies is deleted; if its id is used again, the next caller to use
-- it owns it.
CREATE TABLE mcp_sessions (
    session_digest bytea PRIMARY KEY,
    user_id text NOT NULL,
    bound_at timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX mcp_sessions_by_last_seen ON mcp_sessions (last_seen_at);
