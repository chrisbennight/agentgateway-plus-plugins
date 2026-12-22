-- Tool definition review in three modes, and what `require` and a lasting rejection need to know.

-- Instances that go on running read the reviews for every request, and an import of budgets or a
-- price update may hold the history of changes for a while. So this waits for both tables without
-- keeping either: an attempt that takes too long lets go of both, and a request waits for one
-- attempt at most. A change that holds one table while it waits for the other gets its turn too.
DO $$
BEGIN
    LOOP
        BEGIN
            SET LOCAL lock_timeout = '50ms';
            LOCK TABLE admin_changes, mcp_tool_reviews IN ACCESS EXCLUSIVE MODE;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            PERFORM pg_sleep(0.2);
        END;
    END LOOP;
END;
$$;
SET LOCAL lock_timeout TO DEFAULT;

-- The review modes an admin chose while the service runs. They come before those in the settings
-- file, which apply where there is no row. The row with an empty server name is the mode of every
-- server without one of its own.
CREATE TABLE mcp_review_modes (
    server text PRIMARY KEY,
    mode text NOT NULL CHECK (mode IN ('off', 'record', 'require'))
);

-- Whether the current definition differs from `last_approved` in wording only. It counts only
-- while `compared` is the row's fingerprint: the service compares again when it is not, as after
-- this migration, or when an instance of an earlier release recorded another definition.
ALTER TABLE mcp_tool_reviews ADD COLUMN compared text;
ALTER TABLE mcp_tool_reviews ADD COLUMN wording_only boolean NOT NULL DEFAULT false;

-- A fingerprint of the current definition without its name, which counts under the same condition.
-- Routes may list one tool under different names, and that is no change to it.
ALTER TABLE mcp_tool_reviews ADD COLUMN content text;

-- A rejected tool stays unusable when its server changes the definition: the new one is pending
-- with this set, until an admin approves it.
ALTER TABLE mcp_tool_reviews ADD COLUMN rejected_before boolean NOT NULL DEFAULT false;

-- Rises with every decision, so that one can be reversed only by an admin who has seen it.
ALTER TABLE mcp_tool_reviews ADD COLUMN version bigint NOT NULL DEFAULT 1;

-- Set when a tool list showed a change of behaviour that is not recorded, because the database
-- refused it or the list held several definitions of the name. Where approval is required, no
-- approval counts then, until a recorded list shows one behaviour.
ALTER TABLE mcp_tool_reviews ADD COLUMN change_not_recorded boolean NOT NULL DEFAULT false;

-- Until now a changed definition replaced a rejection, and stayed hidden because it was pending.
-- Pending tools become usable by default, so the last decision about each is restored.
UPDATE mcp_tool_reviews AS review SET rejected_before = true
FROM (
    SELECT DISTINCT ON (after->>'server', after->>'tool')
        after->>'server' AS server, after->>'tool' AS tool, action
    FROM admin_changes WHERE target_kind = 'mcp_tool'
    ORDER BY after->>'server', after->>'tool', id DESC
) AS decision
WHERE review.state = 'pending' AND decision.action = 'mcp_tool.reject'
  AND review.server = decision.server AND review.tool = decision.tool;

-- An instance of the earlier release may run beside this one for a while and does not know these
-- columns, so the database keeps three of them right itself. It carries a rejection through later
-- definitions; an approval by either release ends it. It raises the version with every decision.
-- And when a definition is recorded without being compared, it forgets the earlier comparison, or
-- that would count again if the definition it was made for came back after another was approved.
CREATE FUNCTION mcp_tool_reviews_keep_consistent() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.rejected_before := NEW.state = 'pending'
        AND (OLD.state = 'rejected' OR (OLD.state = 'pending' AND OLD.rejected_before));
    IF NEW.state <> OLD.state THEN
        NEW.version := OLD.version + 1;
    END IF;
    IF NEW.fingerprint <> OLD.fingerprint AND NEW.compared IS NOT DISTINCT FROM OLD.compared THEN
        NEW.compared := NULL;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER mcp_tool_reviews_keep_consistent
    BEFORE UPDATE OF state, fingerprint ON mcp_tool_reviews
    FOR EACH ROW EXECUTE FUNCTION mcp_tool_reviews_keep_consistent();

-- The rows already there have one of the kinds allowed before, so they are not read again: that
-- would hold up requests for as long as it takes.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'mcp_review_mode', 'unpriced_model', 'role_mapping', 'model',
                           'model_group', 'provider_route', 'price_version', 'agent',
                           'price_proposal')) NOT VALID;
