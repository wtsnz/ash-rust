-- Sessions of subjects without UUID keys cannot be kept; UUID subjects' sessions stay.
DELETE FROM ash_tokens
WHERE subject !~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$';
ALTER TABLE ash_tokens ALTER COLUMN subject TYPE UUID USING subject::uuid;
