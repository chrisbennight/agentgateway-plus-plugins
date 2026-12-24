-- Signing in to the dashboard with an API key, beside signing in at the identity provider.
--
-- A session started with a key names the key and the digest of the secret that started it, so it
-- ends when that secret does, and the dashboard role the key had then, so it ends when the key has
-- another. Whether the key may still be used, and its role and team, are read on every request.
-- Nothing of the secret itself is stored.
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
    ADD COLUMN key_role text,
    ADD CONSTRAINT sessions_one_sign_in CHECK (
        CASE WHEN key_id IS NULL
            THEN issuer IS NOT NULL AND subject IS NOT NULL AND claims IS NOT NULL
                AND key_secret IS NULL AND key_role IS NULL
            ELSE issuer IS NULL AND subject IS NULL AND claims IS NULL
                AND key_secret IS NOT NULL AND key_role IS NOT NULL
        END);
CREATE INDEX sessions_by_key ON sessions (key_id) WHERE key_id IS NOT NULL;
