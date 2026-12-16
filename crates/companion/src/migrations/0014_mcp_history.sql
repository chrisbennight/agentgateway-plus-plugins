CREATE INDEX audit_log_history_by_user ON audit_log (user_id, id)
    WHERE point IN ('gateway', 'mcp', 'mcp_list');
CREATE INDEX audit_log_history_by_team ON audit_log (team_id, id)
    WHERE point IN ('gateway', 'mcp', 'mcp_list');

DROP INDEX audit_log_gateway_by_user;
DROP INDEX audit_log_gateway_by_team;
