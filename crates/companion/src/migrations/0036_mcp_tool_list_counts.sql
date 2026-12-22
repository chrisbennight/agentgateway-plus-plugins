-- For a tool list ('mcp_list'), what the caller was shown: an array with one object per server the
-- list came from, holding the numbers of tools offered, shown, hidden by policy, awaiting review
-- and rejected. One record now covers the whole list. Older records have one row per tool and no
-- counts.

-- Instances that go on running write an audit record for every request, and a report may read the
-- table for some seconds. A request would wait behind this change for as long as this waits for the
-- report, so each attempt is short and lets the requests go first.
DO $$
BEGIN
    LOOP
        BEGIN
            SET LOCAL lock_timeout = '50ms';
            ALTER TABLE audit_log ADD COLUMN tool_counts jsonb;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            PERFORM pg_sleep(0.2);
        END;
    END LOOP;
END;
$$;
SET LOCAL lock_timeout TO DEFAULT;
