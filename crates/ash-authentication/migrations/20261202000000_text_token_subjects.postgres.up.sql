-- Token subjects hold the subject's primary key as canonical text, so subjects with
-- integer and string keys can sign in. A UUID's text is the spelling JWTs already carry,
-- so existing sessions stay valid. SQLite already stores subjects as text.
-- Rewrites ash_tokens under an ACCESS EXCLUSIVE lock; plan a maintenance window for
-- large token tables.
ALTER TABLE ash_tokens ALTER COLUMN subject TYPE TEXT USING subject::text;
