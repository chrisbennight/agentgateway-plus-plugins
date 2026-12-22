-- For a tool list ('mcp_list'), what the caller was shown: an array with one object per server the
-- list came from, holding the numbers of tools offered, shown, hidden by policy, awaiting review
-- and rejected. One record now covers the whole list. Older records have one row per tool and no
-- counts.
ALTER TABLE audit_log ADD COLUMN tool_counts jsonb;
