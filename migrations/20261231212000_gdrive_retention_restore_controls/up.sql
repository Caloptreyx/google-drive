ALTER TABLE "gdrive_connections" ADD COLUMN IF NOT EXISTS "keep_age_days" bigint DEFAULT NULL;
ALTER TABLE "gdrive_connections" ADD COLUMN IF NOT EXISTS "keep_max_gb" bigint DEFAULT NULL;

ALTER TABLE "gdrive_restore_tokens" ADD COLUMN IF NOT EXISTS "paths" text[] DEFAULT NULL;
