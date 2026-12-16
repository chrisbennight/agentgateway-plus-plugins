CREATE TABLE mcp_tool_reviews (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    server text NOT NULL,
    tool text NOT NULL,
    UNIQUE (server, tool),
    fingerprint text NOT NULL,
    definition text NOT NULL,
    last_approved text,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'approved', 'rejected'))
);

ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool'));
