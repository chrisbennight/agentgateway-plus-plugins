-- Trusted price sources: upstream price lists read on a schedule, whose prices are saved as new
-- versions of their own provider's routes without review, and a record of every run.
--
-- Only tables and a trigger are added, so a companion of the previous release still running
-- against this database keeps working: it reads none of them, and the trigger only concerns
-- versions saved by a source, which it never saves.

-- Each trusted list, as the settings file names it. Version 1 has one kind: OpenRouter's model
-- listing, trusted only for routes whose upstream provider is `openrouter`.
CREATE TABLE price_sources (
    name text PRIMARY KEY,
    kind text NOT NULL CHECK (kind IN ('openrouter')),
    -- The upstream provider whose routes the list prices; fixed by the kind.
    provider text NOT NULL,
    CHECK (kind = 'openrouter' AND provider = 'openrouter'),
    url text NOT NULL,
    interval_seconds integer NOT NULL CHECK (interval_seconds >= 1),
    -- When the next run is due. An instance claims a run by moving it forward in the same
    -- statement that finds it due, so exactly one instance runs each; while a run is under way
    -- it is the end of the run's lease, after which another instance may take the run over.
    next_run_at timestamptz NOT NULL,
    -- Whether the settings name it; one they no longer name is kept with its runs, but not run.
    active boolean NOT NULL DEFAULT true,
    -- The run under way, if any.
    current_run bigint,
    last_success_at timestamptz,
    last_failure_at timestamptz,
    last_error text
);

-- Each run of a source: what it read, the versions it saved, the routes it could not price from
-- the list, and the routes of approved models the list no longer has.
CREATE TABLE price_source_runs (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    source text NOT NULL REFERENCES price_sources (name),
    -- The due time the run was claimed for: one run per due time.
    scheduled_for timestamptz NOT NULL,
    UNIQUE (source, scheduled_for),
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    status text NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'succeeded', 'failed', 'abandoned')),
    CHECK ((status = 'running') = (finished_at IS NULL)),
    url text NOT NULL,
    read_at timestamptz,
    listing_sha256 text CHECK (listing_sha256 ~ '^[0-9a-f]{64}$'),
    models_listed integer,
    changed jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(changed) = 'array'),
    unchanged integer NOT NULL DEFAULT 0,
    not_mapped jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(not_mapped) = 'array'),
    dropped jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(dropped) = 'array'),
    error text
);
CREATE INDEX price_source_runs_by_source ON price_source_runs (source, id);

ALTER TABLE price_sources ADD CONSTRAINT price_sources_current_run_fkey
    FOREIGN KEY (current_run) REFERENCES price_source_runs (id);

-- A version a source saved without review must be of a route of the source's own provider:
-- OpenRouter's prices never set the price of a model served by anyone else. Versions saved by
-- approving a proposal, whatever proposed them, are not concerned.
CREATE FUNCTION price_versions_source_owns_route() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.set_by_kind = 'source' AND NEW.approved_by IS NULL AND NOT EXISTS (
        SELECT 1 FROM price_sources s JOIN provider_routes r ON r.upstream_provider = s.provider
        WHERE s.name = NEW.set_by AND r.id = NEW.route_id
    ) THEN
        RAISE EXCEPTION 'a price source sets prices only of its own provider''s routes'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER price_versions_source_owns_route
    BEFORE INSERT ON price_versions
    FOR EACH ROW EXECUTE FUNCTION price_versions_source_owns_route();
