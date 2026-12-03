-- Migration: 20261202234750_text_token_subjects.postgres.down.sql
-- Generated automatically by ash-rust.

ALTER TABLE "ash_tokens" ALTER COLUMN "subject" TYPE UUID USING "subject"::UUID;
