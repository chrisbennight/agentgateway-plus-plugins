-- The price catalog: the kinds of usage a price can have a rate for, and each provider route's
-- price versions with their rates. Every instance holds the catalog in memory and reads it again
-- when the `prices` data revision moves.
--
-- Only tables are added and a check constraint widened, so a companion of the previous release
-- still running against this database keeps working.

-- Each kind of usage a rate can be for, and the unit its rate is per. A new kind is a new row.
CREATE TABLE rate_kinds (
    name text PRIMARY KEY,
    unit text NOT NULL CHECK (unit IN ('per_million_tokens', 'per_image', 'per_request',
                                       'per_character', 'per_second', 'per_search')),
    description text NOT NULL
);
INSERT INTO rate_kinds (name, unit, description) VALUES
    ('input_text', 'per_million_tokens',
     'Input tokens, not counting cache reads, cache writes, audio or images'),
    ('cache_read', 'per_million_tokens', 'Input tokens read from the provider''s cache'),
    ('cache_write', 'per_million_tokens', 'Input tokens written to the provider''s cache'),
    ('input_image', 'per_million_tokens', 'Image input tokens'),
    ('input_audio', 'per_million_tokens', 'Audio input tokens'),
    ('output', 'per_million_tokens',
     'Output tokens, not counting audio, nor reasoning when the price has a reasoning rate'),
    ('reasoning', 'per_million_tokens', 'Reasoning tokens'),
    ('output_image', 'per_million_tokens', 'Image output tokens'),
    ('output_audio', 'per_million_tokens', 'Audio output tokens'),
    ('images', 'per_image', 'Each image generated'),
    ('requests', 'per_request', 'Each request'),
    ('characters', 'per_character', 'Each character of text turned into speech'),
    ('audio_seconds', 'per_second', 'Each second of audio transcribed'),
    ('web_searches', 'per_search', 'Each web search');

-- Each price version of a provider route: a complete price from its effective time until the
-- route's next version takes effect. Of versions with the same effective time, the one saved
-- last applies. A version takes effect at least two seconds after it is saved, so every instance
-- has read it before it applies. A route with versions cannot be removed, so its history stays.
CREATE TABLE price_versions (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    route_id bigint NOT NULL REFERENCES provider_routes (id),
    effective_at timestamptz NOT NULL,
    saved_at timestamptz NOT NULL,
    CHECK (effective_at >= saved_at + interval '2 seconds'),
    -- Who or what set it: `issuer#subject` of a person or agent, or the name of a source.
    set_by text NOT NULL,
    set_by_kind text NOT NULL CHECK (set_by_kind IN ('person', 'agent', 'source', 'settings')),
    -- Where the price came from: a person's own knowledge, a provider's pricing page, or a
    -- provider's published price list; its address, when it was read, and the SHA-256 digest of
    -- the evidence, when known.
    source_kind text NOT NULL CHECK (source_kind IN ('person', 'pricing_page', 'provider_list')),
    source_url text,
    source_read_at timestamptz,
    evidence_sha256 text CHECK (evidence_sha256 ~ '^[0-9a-f]{64}$')
);
CREATE INDEX price_versions_by_route ON price_versions (route_id, effective_at);

-- The rates of each version, in US dollars per the rate kind's unit. A condition narrows a rate
-- to requests that match it: `{}` for every request, `{"service_tier": "priority"}`, or
-- `{"min_input_tokens": 272000}`.
CREATE TABLE price_rates (
    version_id bigint NOT NULL REFERENCES price_versions (id),
    rate_kind text NOT NULL REFERENCES rate_kinds (name),
    condition jsonb NOT NULL DEFAULT '{}',
    rate numeric NOT NULL CHECK (rate >= 0),
    PRIMARY KEY (version_id, rate_kind, condition)
);

-- Versions and their rates are never changed or removed. Like the triggers on the audit log, this
-- guards against mistakes and against the service's own code, not against the tables' owner.
CREATE FUNCTION price_catalog_refuse_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'price versions and their rates are never changed or removed: % is refused',
        TG_OP
        USING ERRCODE = 'insufficient_privilege';
END;
$$;
CREATE TRIGGER price_versions_insert_only
    BEFORE UPDATE OR DELETE ON price_versions
    FOR EACH ROW EXECUTE FUNCTION price_catalog_refuse_change();
CREATE TRIGGER price_versions_no_truncate
    BEFORE TRUNCATE ON price_versions
    FOR EACH STATEMENT EXECUTE FUNCTION price_catalog_refuse_change();
CREATE TRIGGER price_rates_insert_only
    BEFORE UPDATE OR DELETE ON price_rates
    FOR EACH ROW EXECUTE FUNCTION price_catalog_refuse_change();
CREATE TRIGGER price_rates_no_truncate
    BEFORE TRUNCATE ON price_rates
    FOR EACH STATEMENT EXECUTE FUNCTION price_catalog_refuse_change();
-- A rate kind's unit gives every earlier rate of the kind its meaning, so kinds are only added.
CREATE TRIGGER rate_kinds_insert_only
    BEFORE UPDATE OR DELETE ON rate_kinds
    FOR EACH ROW EXECUTE FUNCTION price_catalog_refuse_change();
CREATE TRIGGER rate_kinds_no_truncate
    BEFORE TRUNCATE ON rate_kinds
    FOR EACH STATEMENT EXECUTE FUNCTION price_catalog_refuse_change();

-- A version's rates are written in the transaction that saves the version, never added later:
-- the version row must have been inserted by the current transaction.
CREATE FUNCTION price_rates_with_their_version() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM price_versions
        WHERE id = NEW.version_id
          AND xmin::text = (pg_current_xact_id()::text::numeric % 4294967296)::text
    ) THEN
        RAISE EXCEPTION 'a price version''s rates are saved with it and never added later'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER price_rates_saved_with_their_version
    BEFORE INSERT ON price_rates
    FOR EACH ROW EXECUTE FUNCTION price_rates_with_their_version();

ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model', 'role_mapping', 'model', 'model_group',
                           'provider_route', 'price_version'));
