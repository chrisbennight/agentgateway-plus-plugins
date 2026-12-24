-- Signing in to the dashboard with an API key, beside signing in at the identity provider.
--
-- A session started with a key names the key and the digest of the secret that started it, so it
-- ends when that secret does. Whether the key may still be used, and its role and team, are read
-- on every request and not kept here. Nothing of the secret itself is stored.
--
-- Columns are added and three are no longer required, so a companion of the previous release
-- still running against this database keeps working: it looks for sessions by their issuer,
-- which a key's session has not.
ALTER TABLE sessions
    ALTER COLUMN issuer DROP NOT NULL,
    ALTER COLUMN subject DROP NOT NULL,
    ALTER COLUMN claims DROP NOT NULL,
    ADD COLUMN key_id text,
    ADD COLUMN key_secret bytea CHECK (octet_length(key_secret) = 32),
    ADD CONSTRAINT sessions_one_sign_in CHECK (
        CASE WHEN key_id IS NULL
            THEN issuer IS NOT NULL AND subject IS NOT NULL AND claims IS NOT NULL
                AND key_secret IS NULL
            ELSE issuer IS NULL AND subject IS NULL AND claims IS NULL
                AND key_secret IS NOT NULL
        END);
CREATE INDEX sessions_by_key ON sessions (key_id) WHERE key_id IS NOT NULL;

-- The command that makes an admin key records it as made from the command line. The check only
-- widens, so every record already there passes it and the history is not read again: it is
-- added as not validated, and still applies to every record written from now on.
ALTER TABLE admin_changes DROP CONSTRAINT admin_changes_interface_check;
ALTER TABLE admin_changes ADD CONSTRAINT admin_changes_interface_check
    CHECK (interface IN ('dashboard', 'api', 'mcp', 'source_job', 'settings', 'command'))
    NOT VALID;
