-- Store epoch milliseconds instead of truncated seconds. Values below 1e11 are
-- unambiguously seconds (seconds overflows ms range only after year 33658).
UPDATE conversations SET created_at = created_at * 1000 WHERE created_at < 100000000000;
UPDATE conversations SET updated_at = updated_at * 1000 WHERE updated_at IS NOT NULL AND updated_at < 100000000000;
UPDATE messages SET created_at = created_at * 1000 WHERE created_at IS NOT NULL AND created_at < 100000000000;
UPDATE sources SET last_sync_at = last_sync_at * 1000 WHERE last_sync_at IS NOT NULL AND last_sync_at < 100000000000;
UPDATE message_events SET created_at = created_at * 1000 WHERE created_at IS NOT NULL AND created_at < 100000000000;
