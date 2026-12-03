-- Migration: 20261202234750_text_token_subjects.postgres.up.sql
-- Generated automatically by ash-rust.

ALTER TABLE "ash_tokens" ALTER COLUMN "subject" TYPE TEXT USING "subject"::TEXT;
