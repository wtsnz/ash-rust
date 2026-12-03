-- Rolling back deletes every persisted session and token before narrowing `subject`
-- back to UUID: a row cannot prove its subject came from a UUID-key resource, so
-- keeping any row is unsafe. Users must sign in again.
DELETE FROM ash_tokens;
ALTER TABLE ash_tokens ALTER COLUMN subject TYPE UUID USING subject::uuid;
