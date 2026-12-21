-- Signing people in through a browser: which identity-provider claims grant which role, the
-- signed-in sessions both instances share, and the sign-ins in progress.
--
-- Only tables are added and one check is widened, so a companion of the previous release still
-- running against this database keeps working: it reads none of the new tables and writes none of
-- the new kind of change.

-- Which claim values grant which role in the admin interface. Written once from the settings
-- (`sign_in.admin_claims`) at the first start with an admin interface; after that, changed only
-- through the admin interface. Every change raises the `role_mappings` row of `data_revisions`,
-- and each instance reads the table again when it moves.
CREATE TABLE role_mappings (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- The issuer, exactly as in the token's `iss` claim.
    issuer text NOT NULL CHECK (issuer <> '' AND length(issuer) <= 512),
    -- The claim's name, and the value that grants the role: the claim's text, or one entry of
    -- its list.
    claim text NOT NULL CHECK (claim <> '' AND length(claim) <= 512),
    value text NOT NULL CHECK (value <> '' AND length(value) <= 512),
    role text NOT NULL CHECK (role IN ('admin', 'viewer')),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (issuer, claim, value, role)
);

-- One row per signed-in browser session. The browser holds a random value in a cookie; only its
-- SHA-256 digest is stored, so a copy of this table signs nobody in. No token from the identity
-- provider is kept: only the claims of the verified ID token, from which roles are worked out on
-- each request with the current role mappings.
CREATE TABLE sessions (
    id_digest bytea PRIMARY KEY CHECK (length(id_digest) = 32),
    issuer text NOT NULL,
    -- The user claim's value; the person is `issuer#subject`.
    subject text NOT NULL,
    claims jsonb NOT NULL,
    -- Sent back by the page with every change, so another site cannot make changes with the
    -- cookie alone.
    csrf_token text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz NOT NULL DEFAULT now(),
    -- The session ends at the earlier of the two: after a time without use, which every use
    -- pushes back, and at a fixed time after it began.
    idle_expires_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX sessions_by_idle_expiry ON sessions (idle_expires_at);

-- One row per sign-in in progress, between sending the browser to the identity provider and its
-- return. Only the SHA-256 digest of the `state` value the browser carries is stored. A row is
-- deleted when the browser returns with it, so it is used at most once, and is no longer accepted
-- after its expiry.
CREATE TABLE oidc_logins (
    state_digest bytea PRIMARY KEY CHECK (length(state_digest) = 32),
    -- The PKCE verifier, sent with the code to prove the same server started the sign-in.
    code_verifier text NOT NULL,
    nonce text NOT NULL,
    -- Where to go once signed in: a path on the admin interface.
    return_path text NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX oidc_logins_by_expiry ON oidc_logins (expires_at);

-- Admin changes may now record changes to role mappings.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_target_kind_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_target_kind_check
    CHECK (target_kind IN ('budget', 'default_budget', 'user', 'team', 'organization', 'mcp_tool',
                           'unpriced_model', 'role_mapping'));
