-- Price proposals: a price for a provider route that waits for someone other than its proposer
-- to approve or reject it. Approval saves it as a price version, in the same transaction, and
-- the version records who approved it and which proposal it came from.
--
-- Only a table and columns are added and check constraints widened, so a companion of the
-- previous release still running against this database keeps working: it reads none of the new
-- columns and saves versions without them.

CREATE TABLE price_proposals (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    route_id bigint NOT NULL REFERENCES provider_routes (id),
    -- The complete price proposed: a JSON array of `{"kind", "condition", "rate"}`, each kind
    -- and condition once, checked as a version's rates are.
    rates jsonb NOT NULL CHECK (jsonb_typeof(rates) = 'array'),
    -- When it is to take effect; empty means when it is approved.
    effective_at timestamptz,
    -- The id of the route's latest version when it was proposed, which it is compared with;
    -- empty if the route had none.
    based_on bigint REFERENCES price_versions (id),
    -- Who or what proposed it: `issuer#subject` of a person or agent, or the name of a source.
    proposed_by text NOT NULL,
    proposed_by_kind text NOT NULL CHECK (proposed_by_kind IN ('person', 'agent', 'source')),
    proposed_at timestamptz NOT NULL DEFAULT now(),
    -- Where the price came from, as for a version, with the evidence's text as shown to the
    -- reviewer (plain text, never interpreted).
    source_kind text NOT NULL CHECK (source_kind IN ('person', 'pricing_page', 'provider_list',
                                                     'gateway_catalog')),
    source_url text,
    source_read_at timestamptz,
    evidence_sha256 text CHECK (evidence_sha256 ~ '^[0-9a-f]{64}$'),
    evidence text,
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'rejected', 'superseded')),
    -- Who approved or rejected it, and when; a superseded proposal has a time but no decider.
    decided_by text,
    decided_by_kind text CHECK (decided_by_kind IN ('person', 'agent')),
    decided_at timestamptz,
    -- The version its approval saved.
    price_version_id bigint REFERENCES price_versions (id),
    -- Counts changes; a decision must give the version it read.
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    -- Nobody approves or rejects their own proposal.
    CHECK (decided_by IS NULL OR decided_by <> proposed_by),
    CHECK ((status = 'pending') = (decided_at IS NULL)),
    CHECK ((status IN ('approved', 'rejected')) = (decided_by IS NOT NULL)),
    CHECK ((status = 'approved') = (price_version_id IS NOT NULL))
);
CREATE INDEX price_proposals_by_route ON price_proposals (route_id, status);
CREATE INDEX price_proposals_by_status ON price_proposals (status, id);

-- A version saved by approving a proposal names who approved it and the proposal, never the
-- proposer as its approver.
ALTER TABLE price_versions ADD COLUMN approved_by text;
ALTER TABLE price_versions ADD COLUMN proposal_id bigint REFERENCES price_proposals (id);
ALTER TABLE price_versions ADD CONSTRAINT price_versions_approved_by_another
    CHECK (approved_by IS NULL OR approved_by <> set_by);
ALTER TABLE price_versions ADD CONSTRAINT price_versions_approved_with_proposal
    CHECK ((approved_by IS NULL) = (proposal_id IS NULL));

-- A version may now come from agentgateway's price list, imported as a proposal.
ALTER TABLE price_versions DROP CONSTRAINT price_versions_source_kind_check;
ALTER TABLE price_versions ADD CONSTRAINT price_versions_source_kind_check
    CHECK (source_kind IN ('person', 'pricing_page', 'provider_list', 'gateway_catalog'));

ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model', 'role_mapping', 'model', 'model_group',
                           'provider_route', 'price_version', 'agent', 'price_proposal'));
