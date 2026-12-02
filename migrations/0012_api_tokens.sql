-- Rotating API tokens, stored as hashes.
--
-- The bearer secret is shown once, when the token is created, and only its
-- SHA-256 hash is kept here. A database read therefore cannot hand an attacker
-- a usable credential, and a backup bundle carries hashes rather than secrets.
--
-- `id` is an opaque public identifier for listing and revocation; it is not
-- part of the bearer token and is not a secret. `revoked_at` is a tombstone so
-- a rotation leaves an audit trail instead of deleting the row. `expires_at`
-- is nullable because a token may be valid until it is revoked.
--
-- Additive only: one new table and its lookup index.

CREATE TABLE IF NOT EXISTS api_tokens (
    id TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    name TEXT,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at INTEGER,
    revoked_at INTEGER
);

CREATE INDEX IF NOT EXISTS api_tokens_active
    ON api_tokens (token_hash, revoked_at, expires_at);
