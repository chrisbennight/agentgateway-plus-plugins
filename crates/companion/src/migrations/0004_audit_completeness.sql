-- The rest of what each audit record says, the model list's own records, and the rule that the
-- audit log only grows.

ALTER TABLE audit_log
    -- A random id for each record, so one decision can be named outside this database (in a
    -- support ticket or an export) without relying on the order rows were numbered in. Records
    -- written before this column existed receive one now.
    ADD COLUMN decision_id uuid NOT NULL DEFAULT gen_random_uuid(),
    -- What the request asked to do: the policy action for a request naming a model (`chat`,
    -- `embeddings`, `messages`, `infer`, or `list`), `list_models` for the model list paths,
    -- `server_status` for KServe's server-level paths, and empty for any other path. A model
    -- list record (point `list`) is `list`, the action asked about each model.
    ADD COLUMN action text,
    -- The caller's roles as the policy service saw them, a JSON array of texts; empty when no
    -- caller was identified.
    ADD COLUMN roles jsonb CHECK (jsonb_typeof(roles) = 'array'),
    -- The version of the price list that priced the request. Empty for now: the companion
    -- service has no price list of its own yet. agentgateway prices chat and embedding requests
    -- from its own configuration, which this service does not read, and KServe calls are not
    -- priced yet.
    ADD COLUMN price_version text;
CREATE UNIQUE INDEX audit_log_decision_id ON audit_log (decision_id);

-- 'list': the model list's decisions, made when the companion service serves a model list to a
-- request the gateway check allowed, under that request's id. A list served has one record per
-- model asked about, saying whether it was shown and the policy service's reason; a list refused
-- has one record saying why.
ALTER TABLE audit_log DROP CONSTRAINT audit_log_point_check;
ALTER TABLE audit_log ADD CONSTRAINT audit_log_point_check
    CHECK (point IN ('gateway', 'server', 'list'));

-- The model list request ids already used. A model list claims its request id here before it
-- decides anything, in one statement, so an id serves at most one attempt, whatever its outcome,
-- and an id seen in a log cannot be used to read the caller's list again. Rows are needed only
-- for a few seconds after their gateway check (an older id is refused anyway), so a retention job
-- may delete old ones.
CREATE TABLE model_list_claims (
    request_id text PRIMARY KEY,
    claimed_at timestamptz NOT NULL DEFAULT now()
);

-- The audit log only grows: no record may be changed, and none younger than six months may be
-- removed. Six months is the shortest time the EU AI Act (Articles 19 and 26) asks logs of
-- high-risk AI systems to be kept; a gateway on its own is not such a system, but it is a
-- reasonable floor. Older records may be deleted by a retention job (see the companion service's
-- README, "Audit log retention"). The table's owner can still disable this trigger, so it guards
-- against mistakes and against the service's own code, not against the database's owner.
CREATE FUNCTION audit_log_refuse_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND OLD.recorded_at < now() - interval '6 months' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'the audit log is append-only: % is refused', TG_OP
        USING ERRCODE = 'insufficient_privilege';
END;
$$;
CREATE TRIGGER audit_log_append_only
    BEFORE UPDATE OR DELETE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION audit_log_refuse_change();
CREATE TRIGGER audit_log_no_truncate
    BEFORE TRUNCATE ON audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION audit_log_refuse_change();
