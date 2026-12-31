ALTER TABLE "gdrive_restore_tokens" DROP COLUMN IF EXISTS "paths";

ALTER TABLE "gdrive_connections" DROP COLUMN IF EXISTS "keep_max_gb";
ALTER TABLE "gdrive_connections" DROP COLUMN IF EXISTS "keep_age_days";
