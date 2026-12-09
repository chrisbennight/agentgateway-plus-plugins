-- Which policies decided each check, as the Cedar policy service reported them. Both are empty
-- when the policy service was not asked: the check was refused before the policy step, the
-- request names no model, or the settings chose the allow-signed-in policy.
ALTER TABLE audit_log
    -- The version of the loaded policies, such as 'sha256:...', so a decision can be traced to
    -- the exact policy files that made it.
    ADD COLUMN policy_version text,
    -- The policy service's reason, such as 'permitted', 'no_permitting_policy', or 'forbidden'.
    ADD COLUMN policy_reason text;
