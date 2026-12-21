ALTER TABLE users ADD COLUMN block_version bigint NOT NULL DEFAULT 1;
ALTER TABLE teams ADD COLUMN block_version bigint NOT NULL DEFAULT 1;
-- Older definitions have no known observation time.
ALTER TABLE mcp_tool_reviews ADD COLUMN first_seen_at timestamptz;
ALTER TABLE mcp_tool_reviews ALTER COLUMN first_seen_at SET DEFAULT now();
