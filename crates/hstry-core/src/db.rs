//! Database operations for hstry.

use crate::error::{Error, Result};
use crate::models::{
    Conversation, ConversationSnapshot, Message, MessageEvent, MessageRole, SearchHit, Source,
};
use crate::schema::SCHEMA;
use chrono::Utc;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::fmt::Write;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

/// Per-source purge counts returned by [`Database::purge_source`].
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct PurgeStats {
    pub conversations: i64,
    pub messages: i64,
    pub message_events: i64,
    pub snapshots: i64,
    pub summaries: i64,
    pub indexer_outbox: i64,
}

/// A pending indexer job drained from the outbox.
#[derive(Debug, Clone)]
pub struct IndexerOutboxJob {
    pub id: i64,
    pub conversation_id: Uuid,
    pub message_id: Option<Uuid>,
    pub op: String,
    pub enqueued_at: i64,
    pub attempts: i32,
}

/// Database handle for hstry.
pub struct Database {
    pub(crate) pool: SqlitePool,
    /// Whether to append to `message_events` on every insert. See
    /// `StorageConfig::message_events::enabled` (trx-aa3m).
    message_events_enabled: AtomicBool,
    /// Whether to enqueue indexer jobs on message upsert (trx-z42c.5).
    indexer_outbox_enabled: AtomicBool,
    /// SQLite permits only one writer at a time. Serializing bulk ingestion
    /// transactions avoids wasting the busy timeout on writer contention while
    /// retaining the pool's concurrent WAL readers.
    ingest_writer: Mutex<()>,
}

/// Normalize a source path for consistent comparison.
/// Trims trailing slashes and handles path normalization.
fn normalize_source_path(path: Option<&String>) -> Option<String> {
    path.map(|p| p.trim_end_matches('/').to_string())
}

impl Database {
    pub(crate) fn read_pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Open or create a database at the given path.
    pub async fn open(path: &Path) -> Result<Self> {
        let parent = path.parent().unwrap_or(Path::new("."));
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }

        let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(30))
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        let db = Self {
            pool,
            // Default off to preserve the trx-aa3m contract: non-event consumers
            // pay no overhead unless the operator opts in.
            message_events_enabled: AtomicBool::new(false),
            indexer_outbox_enabled: AtomicBool::new(false),
            ingest_writer: Mutex::new(()),
        };
        db.init().await?;
        Ok(db)
    }

    /// Acquire the single-writer gate used by bulk ingestion transactions.
    pub(crate) async fn lock_ingest_writer(&self) -> MutexGuard<'_, ()> {
        self.ingest_writer.lock().await
    }

    /// Toggle the `message_events` append-only log at runtime (trx-aa3m).
    pub fn set_message_events_enabled(&self, enabled: bool) {
        self.message_events_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Toggle indexer-outbox enqueueing at runtime (trx-z42c.5).
    pub fn set_indexer_outbox_enabled(&self, enabled: bool) {
        self.indexer_outbox_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Initialize schema and run migrations.
    async fn init(&self) -> Result<()> {
        sqlx::raw_sql(SCHEMA).execute(&self.pool).await?;
        self.run_migrations().await?;
        self.ensure_conversations_readable_id_column().await?;
        self.ensure_conversations_provider_column().await?;
        self.ensure_messages_parts_column().await?;
        self.ensure_fts_schema_optimized().await?;
        Ok(())
    }

    /// Run all pending migrations from the migrations directory.
    async fn run_migrations(&self) -> Result<()> {
        // Try to find migrations directory:
        // 1. HSTRY_MIGRATIONS_DIR environment variable
        // 2. CARGO_MANIFEST_DIR/migrations (when running from source)
        // 3. XDG_DATA_HOME/hstry/migrations (user data directory)
        // 4. ./migrations (fallback for development)

        let migrations_dir = if let Ok(dir) = std::env::var("HSTRY_MIGRATIONS_DIR") {
            std::path::PathBuf::from(dir)
        } else if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
            let path = std::path::PathBuf::from(manifest_dir).join("migrations");
            if path.exists() {
                path
            } else {
                // Fallback to embedded migrations for production builds
                return self.run_embedded_migrations().await;
            }
        } else if let Some(data_dir) = dirs::data_dir() {
            let path = data_dir.join("hstry").join("migrations");
            if path.exists() {
                path
            } else {
                return self.run_embedded_migrations().await;
            }
        } else {
            std::path::PathBuf::from("migrations")
        };

        if !migrations_dir.exists() {
            return self.run_embedded_migrations().await;
        }

        let mut entries: Vec<_> = std::fs::read_dir(&migrations_dir)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(std::fs::DirEntry::path);

        for entry in entries {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("sql") {
                continue;
            }

            let filename = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| Error::Other("Invalid migration filename".to_string()))?;

            // Parse version from filename (e.g., "001_initial_schema.sql" -> 1)
            let version = filename
                .split('_')
                .next()
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or_else(|| Error::Other(format!("Invalid migration filename: {filename}")))?;

            // Check if already applied
            let applied = sqlx::query("SELECT 1 FROM schema_migrations WHERE version = ?")
                .bind(version)
                .fetch_optional(&self.pool)
                .await?;

            if applied.is_some() {
                continue; // Already applied
            }

            // Read and execute migration
            let migration_sql = std::fs::read_to_string(&path)?;
            tracing::info!("Running migration: {filename}");

            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(&migration_sql).execute(&mut *tx).await?;

            // Record migration
            sqlx::query(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?, ?, ?)",
            )
            .bind(version)
            .bind(filename)
            .bind(Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            tracing::info!("Applied migration: {filename}");
        }

        Ok(())
    }

    /// Run embedded migrations (compiled into the binary).
    async fn run_embedded_migrations(&self) -> Result<()> {
        // Embedded migrations - update this list when adding new migrations
        let migrations: &[(&str, &str)] = &[
            (
                "001_initial_schema.sql",
                include_str!("../migrations/001_initial_schema.sql"),
            ),
            (
                "002_add_provider_column.sql",
                include_str!("../migrations/002_add_provider_column.sql"),
            ),
            (
                "003_add_provider_index.sql",
                include_str!("../migrations/003_add_provider_index.sql"),
            ),
            (
                "004_add_events_and_snapshots.sql",
                include_str!("../migrations/004_add_events_and_snapshots.sql"),
            ),
            (
                "005_add_conversation_summary_cache.sql",
                include_str!("../migrations/005_add_conversation_summary_cache.sql"),
            ),
            (
                "006_add_sender_and_provider_to_messages.sql",
                include_str!("../migrations/006_add_sender_and_provider_to_messages.sql"),
            ),
            (
                "007_add_harness_column.sql",
                include_str!("../migrations/007_add_harness_column.sql"),
            ),
            (
                "008_add_client_id_to_messages.sql",
                include_str!("../migrations/008_add_client_id_to_messages.sql"),
            ),
            (
                "009_performance_indexes.sql",
                include_str!("../migrations/009_performance_indexes.sql"),
            ),
            (
                "010_add_platform_id.sql",
                include_str!("../migrations/010_add_platform_id.sql"),
            ),
            (
                "011_add_version_and_message_count.sql",
                include_str!("../migrations/011_add_version_and_message_count.sql"),
            ),
            (
                "012_add_conversation_tree.sql",
                include_str!("../migrations/012_add_conversation_tree.sql"),
            ),
            (
                "013_indexer_outbox_and_events_retention.sql",
                include_str!("../migrations/013_indexer_outbox_and_events_retention.sql"),
            ),
            (
                "014_add_message_source_content.sql",
                include_str!("../migrations/014_add_message_source_content.sql"),
            ),
            (
                "015_millisecond_timestamps.sql",
                include_str!("../migrations/015_millisecond_timestamps.sql"),
            ),
        ];

        for (filename, sql) in migrations {
            // Parse version from filename
            let version = filename
                .split('_')
                .next()
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or_else(|| Error::Other(format!("Invalid migration filename: {filename}")))?;

            // Check if already applied
            let applied = sqlx::query("SELECT 1 FROM schema_migrations WHERE version = ?")
                .bind(version)
                .fetch_optional(&self.pool)
                .await?;

            if applied.is_some() {
                continue; // Already applied
            }

            // Execute migration
            tracing::info!("Running embedded migration: {filename}");

            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(sql).execute(&mut *tx).await?;

            // Record migration
            sqlx::query(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?, ?, ?)",
            )
            .bind(version)
            .bind(*filename)
            .bind(Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            tracing::info!("Applied embedded migration: {filename}");
        }

        Ok(())
    }

    async fn ensure_conversations_readable_id_column(&self) -> Result<()> {
        let rows = sqlx::query("PRAGMA table_info(conversations)")
            .fetch_all(&self.pool)
            .await?;

        let has_readable_id = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .any(|name| name == "readable_id");

        if !has_readable_id {
            sqlx::query("ALTER TABLE conversations ADD COLUMN readable_id TEXT")
                .execute(&self.pool)
                .await?;
        }

        // Backfill missing readable IDs deterministically.
        let rows = sqlx::query(
            "SELECT id, source_id, external_id, title, metadata FROM conversations WHERE readable_id IS NULL OR readable_id = ''",
        )
        .fetch_all(&self.pool)
        .await?;

        for row in rows {
            let id = Uuid::parse_str(row.get::<&str, _>("id")).unwrap_or_default();
            let metadata = row
                .get::<Option<String>, _>("metadata")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();

            let readable_id = readable_id_from_metadata(&metadata).filter(|s| !s.is_empty());

            // Prefer a source-provided readable_id; otherwise generate a
            // human-readable adjective-noun id deterministically from the
            // conversation UUID (collision-checked globally).
            let readable_id = match readable_id {
                Some(provided) => Some(provided),
                None => Some(self.assign_readable_id(id).await?),
            };

            if let Some(readable_id) = readable_id {
                sqlx::query("UPDATE conversations SET readable_id = ? WHERE id = ?")
                    .bind(readable_id)
                    .bind(id.to_string())
                    .execute(&self.pool)
                    .await?;
            }
        }

        Ok(())
    }

    async fn ensure_conversations_provider_column(&self) -> Result<()> {
        let rows = sqlx::query("PRAGMA table_info(conversations)")
            .fetch_all(&self.pool)
            .await?;

        let has_provider = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .any(|name| name == "provider");

        if !has_provider {
            sqlx::query("ALTER TABLE conversations ADD COLUMN provider TEXT")
                .execute(&self.pool)
                .await?;
        }

        Ok(())
    }

    async fn ensure_messages_parts_column(&self) -> Result<()> {
        let rows = sqlx::query("PRAGMA table_info(messages)")
            .fetch_all(&self.pool)
            .await?;

        let has_parts_json = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .any(|name| name == "parts_json");

        if !has_parts_json {
            sqlx::query("ALTER TABLE messages ADD COLUMN parts_json JSON NOT NULL DEFAULT '[]'")
                .execute(&self.pool)
                .await?;
        }

        Ok(())
    }

    /// Close the database.
    pub async fn close(self) {
        self.pool.close().await;
    }

    // =========================================================================
    // Sources
    // =========================================================================

    /// Upsert a source.
    pub async fn upsert_source(&self, source: &Source) -> Result<()> {
        let last_sync = source.last_sync_at.map(|dt| dt.timestamp_millis());
        let normalized_path = normalize_source_path(source.path.as_ref());
        sqlx::query(
            r"
            INSERT INTO sources (id, adapter, path, last_sync_at, config)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                adapter = excluded.adapter,
                path = excluded.path,
                last_sync_at = excluded.last_sync_at,
                config = excluded.config
            ",
        )
        .bind(&source.id)
        .bind(&source.adapter)
        .bind(&normalized_path)
        .bind(last_sync)
        .bind(source.config.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// List all sources.
    pub async fn list_sources(&self) -> Result<Vec<Source>> {
        let rows = sqlx::query("SELECT * FROM sources ORDER BY adapter, id")
            .fetch_all(&self.pool)
            .await?;

        let mut sources = Vec::new();
        for row in rows {
            sources.push(Source {
                id: row.get("id"),
                adapter: row.get("adapter"),
                path: row.get("path"),
                last_sync_at: row.get::<Option<i64>, _>("last_sync_at").map(|ts| {
                    chrono::DateTime::from_timestamp_millis(ts)
                        .unwrap_or_default()
                        .with_timezone(&Utc)
                }),
                config: row
                    .get::<Option<String>, _>("config")
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default(),
            });
        }
        Ok(sources)
    }

    /// Get a source by ID.
    pub async fn get_source(&self, id: &str) -> Result<Option<Source>> {
        let row = sqlx::query("SELECT * FROM sources WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.map(|row| Source {
            id: row.get("id"),
            adapter: row.get("adapter"),
            path: row.get("path"),
            last_sync_at: row.get::<Option<i64>, _>("last_sync_at").map(|ts| {
                chrono::DateTime::from_timestamp_millis(ts)
                    .unwrap_or_default()
                    .with_timezone(&Utc)
            }),
            config: row
                .get::<Option<String>, _>("config")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
        }))
    }

    /// Get a source by adapter and path.
    pub async fn get_source_by_adapter_path(
        &self,
        adapter: &str,
        path: &str,
    ) -> Result<Option<Source>> {
        let normalized_path = path.trim_end_matches('/');
        let row = sqlx::query("SELECT * FROM sources WHERE adapter = ? AND path = ?")
            .bind(adapter)
            .bind(normalized_path)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.map(|row| Source {
            id: row.get("id"),
            adapter: row.get("adapter"),
            path: row.get("path"),
            last_sync_at: row.get::<Option<i64>, _>("last_sync_at").map(|ts| {
                chrono::DateTime::from_timestamp_millis(ts)
                    .unwrap_or_default()
                    .with_timezone(&Utc)
            }),
            config: row
                .get::<Option<String>, _>("config")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
        }))
    }

    /// Remove a source and all associated data.
    pub async fn remove_source(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;

        sqlx::query("DELETE FROM conversations WHERE source_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        let result = sqlx::query("DELETE FROM sources WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        if result.rows_affected() == 0 {
            tx.rollback().await?;
            return Err(Error::NotFound(format!("source '{id}'")));
        }

        tx.commit().await?;
        Ok(())
    }

    // =========================================================================
    // Conversations
    // =========================================================================

    /// Insert a conversation (upsert by source_id + external_id).
    ///
    /// NOTE: workspace uses COALESCE(NULLIF(...), existing) to prevent adapter
    /// syncs from overwriting a correct workspace with an empty value.  The Pi
    /// adapter's `decodeWorkspaceFromPath` fallback is lossy (replaces all
    /// hyphens with slashes) and sometimes yields empty/corrupt workspace
    /// strings.  The runner writes the correct workspace first via gRPC, so we
    /// must not clobber it.
    pub async fn upsert_conversation(&self, conv: &Conversation) -> Result<()> {
        // Auto-create the source if it doesn't exist. Without this row the
        // FK constraint on conversations.source_id fails.
        sqlx::query(
            "INSERT OR IGNORE INTO sources (id, adapter, path, config) VALUES (?, ?, NULL, '{}')",
        )
        .bind(&conv.source_id)
        .bind(&conv.source_id)
        .execute(&self.pool)
        .await?;

        // Use the readable_id provided by the source/adapter, fall back to
        // metadata, preserve any existing value, or finally generate a
        // human-readable adjective-noun id deterministically from the UUID.
        let mut readable_id = conv
            .readable_id
            .clone()
            .or_else(|| readable_id_from_metadata(&conv.metadata));
        if readable_id.is_none() {
            readable_id = match conv.external_id.as_deref() {
                Some(external_id) => {
                    self.get_conversation_readable_id(&conv.source_id, external_id)
                        .await?
                }
                None => None,
            };
        }
        if readable_id.is_none() {
            readable_id = Some(self.assign_readable_id(conv.id).await?);
        }

        sqlx::query(
            r"
            INSERT INTO conversations (id, source_id, external_id, readable_id, platform_id, title, created_at, updated_at, model, provider, workspace, tokens_in, tokens_out, cost_usd, metadata, harness, version, message_count, parent_conversation_id, parent_message_idx, fork_type)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?, ?)
            ON CONFLICT(source_id, external_id) DO UPDATE SET
                readable_id = COALESCE(excluded.readable_id, conversations.readable_id),
                platform_id = COALESCE(NULLIF(excluded.platform_id, ''), NULLIF(conversations.platform_id, '')),
                title = excluded.title,
                updated_at = excluded.updated_at,
                model = excluded.model,
                provider = excluded.provider,
                workspace = COALESCE(NULLIF(excluded.workspace, ''), conversations.workspace),
                tokens_in = excluded.tokens_in,
                tokens_out = excluded.tokens_out,
                cost_usd = excluded.cost_usd,
                metadata = excluded.metadata,
                harness = COALESCE(excluded.harness, conversations.harness),
                parent_conversation_id = COALESCE(excluded.parent_conversation_id, conversations.parent_conversation_id),
                parent_message_idx = COALESCE(excluded.parent_message_idx, conversations.parent_message_idx),
                fork_type = COALESCE(excluded.fork_type, conversations.fork_type),
                version = conversations.version + 1
            ",
        )
        .bind(conv.id.to_string())
        .bind(&conv.source_id)
        .bind(&conv.external_id)
        .bind(&readable_id)
        .bind(&conv.platform_id)
        .bind(&conv.title)
        .bind(conv.created_at.timestamp_millis())
        .bind(conv.updated_at.map(|dt| dt.timestamp_millis()))
        .bind(&conv.model)
        .bind(&conv.provider)
        .bind(&conv.workspace)
        .bind(conv.tokens_in)
        .bind(conv.tokens_out)
        .bind(conv.cost_usd)
        .bind(conv.metadata.to_string())
        .bind(&conv.harness)
        .bind(&conv.parent_conversation_id)
        .bind(conv.parent_message_idx)
        .bind(&conv.fork_type)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// List conversations with optional filters.
    pub async fn list_conversations(
        &self,
        opts: ListConversationsOptions,
    ) -> Result<Vec<Conversation>> {
        let mut sql = String::from("SELECT * FROM conversations WHERE 1=1");
        sql.push_str(&self.privacy_clause("id", None).await?);

        if opts.source_id.is_some() {
            sql.push_str(" AND (source_id = ? OR source_id LIKE ?)");
        }
        if let Some(ref workspace) = opts.workspace {
            if is_like_pattern(workspace) {
                sql.push_str(" AND workspace LIKE ?");
            } else {
                sql.push_str(" AND workspace = ?");
            }
        }
        if opts.after.is_some() {
            sql.push_str(" AND created_at > ?");
        }
        if opts.before.is_some() {
            sql.push_str(" AND created_at < ?");
        }

        sql.push_str(" ORDER BY COALESCE(updated_at, created_at) DESC");

        if let Some(limit) = opts.limit {
            let _ = write!(sql, " LIMIT {limit}");
        }

        let mut query = sqlx::query(&sql);

        if let Some(ref source_id) = opts.source_id {
            query = query.bind(source_id).bind(format!("{source_id}-%"));
        }
        if let Some(ref workspace) = opts.workspace {
            query = query.bind(workspace);
        }
        if let Some(after) = opts.after {
            query = query.bind(after.timestamp_millis());
        }
        if let Some(before) = opts.before {
            query = query.bind(before.timestamp_millis());
        }

        let rows = query.fetch_all(&self.pool).await?;

        let mut convs = Vec::new();
        for row in rows {
            convs.push(conversation_from_row(&row));
        }
        Ok(convs)
    }

    /// List conversations with optional filters and include first user message.
    pub async fn list_conversation_previews(
        &self,
        opts: ListConversationsOptions,
    ) -> Result<Vec<ConversationPreview>> {
        let mut sql = String::from(
            "SELECT c.*, (SELECT content FROM messages m WHERE m.conversation_id = c.id AND m.role = 'user' ORDER BY m.idx ASC LIMIT 1) AS first_user_message FROM conversations c WHERE 1=1",
        );
        sql.push_str(&self.privacy_clause("c.id", None).await?);

        if opts.source_id.is_some() {
            sql.push_str(" AND (c.source_id = ? OR c.source_id LIKE ?)");
        }
        if let Some(ref workspace) = opts.workspace {
            if is_like_pattern(workspace) {
                sql.push_str(" AND c.workspace LIKE ?");
            } else {
                sql.push_str(" AND c.workspace = ?");
            }
        }
        if opts.after.is_some() {
            sql.push_str(" AND c.created_at > ?");
        }
        if opts.before.is_some() {
            sql.push_str(" AND c.created_at < ?");
        }

        sql.push_str(" ORDER BY COALESCE(c.updated_at, c.created_at) DESC");

        if let Some(limit) = opts.limit {
            let _ = write!(sql, " LIMIT {limit}");
        }

        let mut query = sqlx::query(&sql);

        if let Some(ref source_id) = opts.source_id {
            query = query.bind(source_id).bind(format!("{source_id}-%"));
        }
        if let Some(ref workspace) = opts.workspace {
            query = query.bind(workspace);
        }
        if let Some(after) = opts.after {
            query = query.bind(after.timestamp_millis());
        }
        if let Some(before) = opts.before {
            query = query.bind(before.timestamp_millis());
        }

        let rows = query.fetch_all(&self.pool).await?;

        let mut previews = Vec::new();
        for row in rows {
            previews.push(ConversationPreview {
                conversation: conversation_from_row(&row),
                first_user_message: row.get("first_user_message"),
            });
        }

        Ok(previews)
    }

    /// List conversations with message counts and first user message.
    pub async fn list_conversation_summaries(
        &self,
        opts: ListConversationsOptions,
    ) -> Result<Vec<ConversationSummary>> {
        let mut sql = String::from(
            "SELECT c.*, \
             COALESCE(cs.message_count, (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id)) AS message_count, \
             COALESCE(cs.first_user_message, (SELECT content FROM messages m WHERE m.conversation_id = c.id AND m.role = 'user' ORDER BY m.idx ASC LIMIT 1)) AS first_user_message \
             FROM conversations c \
             LEFT JOIN conversation_summary_cache cs ON cs.conversation_id = c.id \
             WHERE 1=1",
        );
        sql.push_str(&self.privacy_clause("c.id", None).await?);

        if opts.source_id.is_some() {
            sql.push_str(" AND (c.source_id = ? OR c.source_id LIKE ?)");
        }
        if let Some(ref workspace) = opts.workspace {
            if is_like_pattern(workspace) {
                sql.push_str(" AND c.workspace LIKE ?");
            } else {
                sql.push_str(" AND c.workspace = ?");
            }
        }
        if opts.after.is_some() {
            sql.push_str(" AND c.created_at > ?");
        }
        if opts.before.is_some() {
            sql.push_str(" AND c.created_at < ?");
        }

        sql.push_str(" ORDER BY COALESCE(c.updated_at, c.created_at) DESC");

        if let Some(limit) = opts.limit {
            let _ = write!(sql, " LIMIT {limit}");
        }

        let mut query = sqlx::query(&sql);

        if let Some(ref source_id) = opts.source_id {
            query = query.bind(source_id).bind(format!("{source_id}-%"));
        }
        if let Some(ref workspace) = opts.workspace {
            query = query.bind(workspace);
        }
        if let Some(after) = opts.after {
            query = query.bind(after.timestamp_millis());
        }
        if let Some(before) = opts.before {
            query = query.bind(before.timestamp_millis());
        }

        let rows = query.fetch_all(&self.pool).await?;
        let mut summaries = Vec::with_capacity(rows.len());
        for row in rows {
            summaries.push(ConversationSummary {
                conversation: conversation_from_row(&row),
                message_count: row.get::<i64, _>("message_count"),
                first_user_message: row.get::<Option<String>, _>("first_user_message"),
            });
        }

        Ok(summaries)
    }

    /// Resolve a conversation using source_id and identifiers.
    pub async fn get_conversation_by_reference(
        &self,
        source_id: Option<&str>,
        external_id: Option<&str>,
        readable_id: Option<&str>,
        conversation_id: Option<&str>,
        workspace: Option<&str>,
    ) -> Result<Option<Conversation>> {
        let mut sql = String::from("SELECT * FROM conversations WHERE 1=1");
        sql.push_str(&self.privacy_clause("id", None).await?);

        if source_id.is_some() {
            sql.push_str(" AND source_id = ?");
        }
        if workspace.is_some() {
            sql.push_str(" AND workspace = ?");
        }

        if external_id.is_none() && readable_id.is_none() && conversation_id.is_none() {
            return Ok(None);
        }

        // Build OR clause matching any of: external_id, readable_id, id (UUID),
        // or platform_id.  The same value is tested against all applicable columns
        // so callers can pass a single identifier without knowing which column
        // it belongs to.
        sql.push_str(" AND (");
        let mut columns = Vec::new();

        if external_id.is_some() {
            columns.push("external_id");
            columns.push("platform_id"); // also try platform_id with the same value
        }
        if readable_id.is_some() {
            columns.push("readable_id");
        }
        if conversation_id.is_some() {
            columns.push("id");
        }

        let clause = columns
            .iter()
            .map(|col| format!("{col} = ?"))
            .collect::<Vec<_>>()
            .join(" OR ");
        sql.push_str(&clause);
        sql.push_str(") LIMIT 1");

        let mut query = sqlx::query(&sql);

        if let Some(source_id) = source_id {
            query = query.bind(source_id);
        }
        if let Some(workspace) = workspace {
            query = query.bind(workspace);
        }
        if let Some(external_id) = external_id {
            query = query.bind(external_id);
            query = query.bind(external_id); // bind for platform_id check too
        }
        if let Some(readable_id) = readable_id {
            query = query.bind(readable_id);
        }
        if let Some(conversation_id) = conversation_id {
            query = query.bind(conversation_id);
        }

        let row = query.fetch_optional(&self.pool).await?;
        Ok(row.map(|row| conversation_from_row(&row)))
    }

    /// Get a conversation by ID.
    pub async fn get_conversation(&self, id: Uuid) -> Result<Option<Conversation>> {
        let row = sqlx::query("SELECT * FROM conversations WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;

        match row {
            Some(row) => {
                let conversation = conversation_from_row(&row);
                Ok(crate::privacy::conversation_visible(&conversation).then_some(conversation))
            }
            None => Ok(None),
        }
    }

    /// Get conversation ID by source_id + external_id (or platform_id).
    pub async fn get_conversation_id(
        &self,
        source_id: &str,
        external_id: &str,
    ) -> Result<Option<Uuid>> {
        let row = sqlx::query(
            "SELECT id FROM conversations WHERE source_id = ? AND (external_id = ? OR platform_id = ?)",
        )
        .bind(source_id)
        .bind(external_id)
        .bind(external_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|row| Uuid::parse_str(row.get::<&str, _>("id")).unwrap_or_default()))
    }

    /// Check if a conversation already exists for a given adapter source.
    ///
    /// Checks `external_id` (primary key for dedup) and `readable_id` (which
    /// Octo uses to store its session UUID for reverse-lookup). This handles
    /// both new sessions (where Octo writes `external_id` = Pi native ID) and
    /// legacy sessions (where `external_id` was Octo's UUID and `readable_id`
    /// might not be set yet).
    pub async fn conversation_exists_for_session(
        &self,
        source_id: &str,
        external_id: &str,
    ) -> Result<bool> {
        let exists = sqlx::query(
            "SELECT 1 FROM conversations \
             WHERE source_id = ? \
             AND (external_id = ? OR readable_id = ?) \
             LIMIT 1",
        )
        .bind(source_id)
        .bind(external_id)
        .bind(external_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(exists.is_some())
    }

    async fn get_conversation_readable_id(
        &self,
        source_id: &str,
        external_id: &str,
    ) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT readable_id FROM conversations WHERE source_id = ? AND external_id = ?",
        )
        .bind(source_id)
        .bind(external_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.and_then(|row| row.get::<Option<String>, _>("readable_id")))
    }

    /// Assign a globally-unique human-readable id for `uuid`.
    ///
    /// Uses the deterministic `adjective-noun` base from [`readable_id`],
    /// appending a `-N` suffix if the base already exists. The suffix search
    /// starts at a UUID-derived offset so the final id is stable for a given
    /// UUID regardless of ingestion order.
    async fn assign_readable_id(&self, uuid: Uuid) -> Result<String> {
        let base = crate::readable_id::base_for(uuid);
        if self.readable_id_is_free(&base).await? {
            return Ok(base);
        }
        let start = crate::readable_id::suffix_for(uuid);
        for offset in 0..998 {
            let n = start + offset;
            let candidate = format!("{base}-{n}");
            if self.readable_id_is_free(&candidate).await? {
                return Ok(candidate);
            }
        }
        // Exhausted the suffix window (astronomically unlikely): fall back to
        // the base plus a short UUID fragment for guaranteed uniqueness.
        Ok(format!("{base}-{}", &uuid.to_string()[..4]))
    }

    async fn readable_id_is_free(&self, candidate: &str) -> Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM conversations WHERE readable_id = ? LIMIT 1")
                .bind(candidate)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_none())
    }

    /// Get the version and message_count for a conversation.
    pub async fn get_conversation_version(&self, id: Uuid) -> Result<Option<(i64, i64)>> {
        self.require_visible(id).await?;
        let row = sqlx::query("SELECT version, message_count FROM conversations WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| (r.get("version"), r.get("message_count"))))
    }

    /// Get conversation count.
    pub async fn count_conversations(&self) -> Result<i64> {
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM conversations")
            .fetch_one(&self.pool)
            .await?;
        Ok(count.0)
    }

    /// Count conversations and messages for a specific source.
    pub async fn count_source_data(&self, source_id: &str) -> Result<(i64, i64)> {
        let conv_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM conversations WHERE source_id = ?")
                .bind(source_id)
                .fetch_one(&self.pool)
                .await?;

        let msg_count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM messages m
             JOIN conversations c ON m.conversation_id = c.id
             WHERE c.source_id = ?",
        )
        .bind(source_id)
        .fetch_one(&self.pool)
        .await?;

        Ok((conv_count.0, msg_count.0))
    }

    /// Get detailed statistics per source.
    pub async fn get_source_stats(&self) -> Result<Vec<SourceStats>> {
        let rows = sqlx::query(
            r"
            SELECT
                s.id as source_id,
                s.adapter,
                COUNT(DISTINCT c.id) as conversations,
                COUNT(m.id) as messages,
                MIN(c.created_at) as oldest,
                MAX(c.created_at) as newest,
                s.last_sync_at
            FROM sources s
            LEFT JOIN conversations c ON c.source_id = s.id
            LEFT JOIN messages m ON m.conversation_id = c.id
            GROUP BY s.id, s.adapter, s.last_sync_at
            ORDER BY conversations DESC
            ",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut stats = Vec::new();
        for row in rows {
            stats.push(SourceStats {
                source_id: row.get("source_id"),
                adapter: row.get("adapter"),
                conversations: row.get::<i64, _>("conversations"),
                messages: row.get::<i64, _>("messages"),
                oldest: row
                    .get::<Option<i64>, _>("oldest")
                    .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                    .map(|dt| dt.with_timezone(&Utc)),
                newest: row
                    .get::<Option<i64>, _>("newest")
                    .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                    .map(|dt| dt.with_timezone(&Utc)),
                last_sync_at: row
                    .get::<Option<i64>, _>("last_sync_at")
                    .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                    .map(|dt| dt.with_timezone(&Utc)),
            });
        }
        Ok(stats)
    }

    /// Get activity stats (conversations per day/week/month).
    pub async fn get_activity_stats(&self, days: i64) -> Result<ActivityStats> {
        let cutoff = Utc::now() - chrono::Duration::days(days);
        let cutoff_ts = cutoff.timestamp_millis();

        let today_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM conversations WHERE created_at >= ?")
                .bind((Utc::now() - chrono::Duration::days(1)).timestamp_millis())
                .fetch_one(&self.pool)
                .await?;

        let week_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM conversations WHERE created_at >= ?")
                .bind((Utc::now() - chrono::Duration::days(7)).timestamp_millis())
                .fetch_one(&self.pool)
                .await?;

        let month_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM conversations WHERE created_at >= ?")
                .bind((Utc::now() - chrono::Duration::days(30)).timestamp_millis())
                .fetch_one(&self.pool)
                .await?;

        let period_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM conversations WHERE created_at >= ?")
                .bind(cutoff_ts)
                .fetch_one(&self.pool)
                .await?;

        Ok(ActivityStats {
            today: today_count.0,
            week: week_count.0,
            month: month_count.0,
            period: period_count.0,
            period_days: days,
        })
    }

    /// Delete a conversation and all its messages.
    pub async fn delete_conversation(&self, id: Uuid) -> Result<()> {
        let id_str = id.to_string();
        // Delete messages first (foreign key)
        sqlx::query("DELETE FROM messages WHERE conversation_id = ?")
            .bind(&id_str)
            .execute(&self.pool)
            .await?;
        // Delete conversation
        sqlx::query("DELETE FROM conversations WHERE id = ?")
            .bind(&id_str)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Delete multiple conversations and all their associated data in a single transaction.
    /// Much faster than calling `delete_conversation` in a loop because it avoids
    /// per-row transaction overhead.
    pub async fn delete_conversations_batch(&self, ids: &[Uuid]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        let mut tx = self.pool.begin().await?;

        // Process in chunks to stay within SQLite variable limits (max 999)
        for chunk in ids.chunks(500) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");

            // Delete related tables first (message_events, snapshots, summary cache, messages)
            let sql =
                format!("DELETE FROM message_events WHERE conversation_id IN ({placeholders})");
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.to_string());
            }
            query.execute(&mut *tx).await?;

            let sql = format!(
                "DELETE FROM conversation_snapshots WHERE conversation_id IN ({placeholders})"
            );
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.to_string());
            }
            query.execute(&mut *tx).await?;

            let sql = format!(
                "DELETE FROM conversation_summary_cache WHERE conversation_id IN ({placeholders})"
            );
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.to_string());
            }
            query.execute(&mut *tx).await?;

            let sql = format!("DELETE FROM messages WHERE conversation_id IN ({placeholders})");
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.to_string());
            }
            query.execute(&mut *tx).await?;

            let sql = format!("DELETE FROM conversations WHERE id IN ({placeholders})");
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.to_string());
            }
            query.execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(ids.len())
    }

    // =========================================================================
    // Tags
    // =========================================================================

    /// Add a tag to a conversation. Creates the tag if it doesn't exist.
    /// Returns true if the tag was newly added (false if already present).
    pub async fn add_conversation_tag(&self, conversation_id: Uuid, tag: &str) -> Result<bool> {
        let tag = tag.trim().to_lowercase();
        if tag.is_empty() {
            return Ok(false);
        }

        // Ensure tag exists
        sqlx::query("INSERT OR IGNORE INTO tags (name) VALUES (?)")
            .bind(&tag)
            .execute(&self.pool)
            .await?;

        // Get tag id
        let row = sqlx::query("SELECT id FROM tags WHERE name = ?")
            .bind(&tag)
            .fetch_one(&self.pool)
            .await?;
        let tag_id: i64 = row.get("id");

        // Link tag to conversation
        let result = sqlx::query(
            "INSERT OR IGNORE INTO conversation_tags (conversation_id, tag_id) VALUES (?, ?)",
        )
        .bind(conversation_id.to_string())
        .bind(tag_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Remove a tag from a conversation.
    pub async fn remove_conversation_tag(&self, conversation_id: Uuid, tag: &str) -> Result<bool> {
        let tag = tag.trim().to_lowercase();
        let result = sqlx::query(
            r"DELETE FROM conversation_tags
              WHERE conversation_id = ?
              AND tag_id = (SELECT id FROM tags WHERE name = ?)",
        )
        .bind(conversation_id.to_string())
        .bind(&tag)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Get all tags for a conversation.
    pub async fn get_conversation_tags(&self, conversation_id: Uuid) -> Result<Vec<String>> {
        self.require_visible(conversation_id).await?;
        let rows = sqlx::query(
            r"SELECT t.name FROM tags t
              JOIN conversation_tags ct ON ct.tag_id = t.id
              WHERE ct.conversation_id = ?
              ORDER BY t.name",
        )
        .bind(conversation_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(|r| r.get("name")).collect())
    }

    /// List all tags in use (with conversation counts).
    pub async fn list_tags(&self) -> Result<Vec<(String, i64)>> {
        let clause = self.privacy_clause("ct.conversation_id", None).await?;
        let sql = format!(
            r"SELECT t.name, COUNT(ct.conversation_id) AS count
              FROM tags t
              LEFT JOIN conversation_tags ct ON ct.tag_id = t.id
              WHERE 1=1{clause}
              GROUP BY t.id, t.name
              HAVING count > 0
              ORDER BY count DESC, t.name",
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("name"), r.get("count")))
            .collect())
    }

    /// Find conversations that have a specific tag.
    pub async fn find_conversations_by_tag(&self, tag: &str) -> Result<Vec<Conversation>> {
        let tag = tag.trim().to_lowercase();
        let clause = self.privacy_clause("c.id", None).await?;
        let sql = format!(
            r"SELECT c.* FROM conversations c
              JOIN conversation_tags ct ON ct.conversation_id = c.id
              JOIN tags t ON t.id = ct.tag_id
              WHERE t.name = ?{clause}
              ORDER BY COALESCE(c.updated_at, c.created_at) DESC",
        );
        let rows = sqlx::query(&sql).bind(&tag).fetch_all(&self.pool).await?;

        Ok(rows.iter().map(conversation_from_row).collect())
    }

    // =========================================================================
    // Session Tree Queries
    // =========================================================================

    /// List direct children of a conversation.
    pub async fn list_children(&self, parent_id: Uuid) -> Result<Vec<Conversation>> {
        self.require_visible(parent_id).await?;
        let clause = self.privacy_clause("id", None).await?;
        let sql = format!(
            "SELECT * FROM conversations WHERE parent_conversation_id = ?{clause} ORDER BY created_at ASC"
        );
        let rows = sqlx::query(&sql)
            .bind(parent_id.to_string())
            .fetch_all(&self.pool)
            .await?;

        Ok(rows.iter().map(conversation_from_row).collect())
    }

    /// Walk up the tree from a conversation to the root, returning ancestors
    /// in order from immediate parent to root. Returns an empty vec for root
    /// conversations.
    pub async fn get_ancestors(&self, id: Uuid) -> Result<Vec<Conversation>> {
        let mut ancestors = Vec::new();
        let mut current_id = id;
        let mut seen = std::collections::HashSet::new();

        loop {
            let conv = self.get_conversation(current_id).await?;
            let Some(conv) = conv else { break };

            let Some(ref parent_id_str) = conv.parent_conversation_id else {
                break;
            };
            let Ok(parent_id) = Uuid::parse_str(parent_id_str) else {
                break;
            };

            // Cycle detection
            if !seen.insert(parent_id) {
                break;
            }

            let Some(parent) = self.get_conversation(parent_id).await? else {
                break;
            };
            current_id = parent.id;
            ancestors.push(parent);
        }

        Ok(ancestors)
    }

    /// Get the full subtree rooted at a conversation (BFS, including the root).
    pub async fn get_subtree(&self, root_id: Uuid) -> Result<Vec<Conversation>> {
        let mut result = Vec::new();
        let mut queue = std::collections::VecDeque::new();

        if let Some(root) = self.get_conversation(root_id).await? {
            queue.push_back(root.id);
            result.push(root);
        }

        while let Some(current_id) = queue.pop_front() {
            let children = self.list_children(current_id).await?;
            for child in children {
                queue.push_back(child.id);
                result.push(child);
            }
        }

        Ok(result)
    }

    /// Update a conversation's updated_at timestamp.
    pub async fn update_conversation_updated_at(
        &self,
        id: Uuid,
        updated_at: chrono::DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query("UPDATE conversations SET updated_at = ?, version = version + 1 WHERE id = ?")
            .bind(updated_at.timestamp_millis())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Partial update of conversation metadata.
    /// Only fields that are `Some` will be updated; `None` fields are left unchanged.
    /// Always bumps `updated_at` to now.
    pub async fn update_conversation_metadata(
        &self,
        id: Uuid,
        title: Option<&str>,
        workspace: Option<&str>,
        model: Option<&str>,
        provider: Option<&str>,
        metadata_json: Option<&serde_json::Value>,
        readable_id: Option<&str>,
        harness: Option<&str>,
        platform_id: Option<&str>,
    ) -> Result<()> {
        self.update_conversation_metadata_full(
            id,
            title,
            workspace,
            model,
            provider,
            metadata_json,
            readable_id,
            harness,
            platform_id,
            None,
            None,
            None,
        )
        .await
    }

    /// Full metadata update including session tree fields.
    pub async fn update_conversation_metadata_full(
        &self,
        id: Uuid,
        title: Option<&str>,
        workspace: Option<&str>,
        model: Option<&str>,
        provider: Option<&str>,
        metadata_json: Option<&serde_json::Value>,
        readable_id: Option<&str>,
        harness: Option<&str>,
        platform_id: Option<&str>,
        parent_conversation_id: Option<&str>,
        parent_message_idx: Option<i32>,
        fork_type: Option<&str>,
    ) -> Result<()> {
        // Use COALESCE pattern: each field only updates if a non-NULL value is provided.
        // We pass NULL for fields that shouldn't change, and the COALESCE keeps the old value.
        let now = Utc::now().timestamp_millis();
        let id_str = id.to_string();
        let metadata_str = metadata_json.map(std::string::ToString::to_string);

        sqlx::query(
            r"UPDATE conversations SET
                title = COALESCE(?, title),
                workspace = COALESCE(?, workspace),
                model = COALESCE(?, model),
                provider = COALESCE(?, provider),
                metadata = COALESCE(?, metadata),
                readable_id = COALESCE(?, readable_id),
                harness = COALESCE(?, harness),
                platform_id = COALESCE(NULLIF(?, ''), NULLIF(platform_id, '')),
                parent_conversation_id = COALESCE(?, parent_conversation_id),
                parent_message_idx = COALESCE(?, parent_message_idx),
                fork_type = COALESCE(?, fork_type),
                updated_at = ?,
                version = version + 1
            WHERE id = ?",
        )
        .bind(title)
        .bind(workspace)
        .bind(model)
        .bind(provider)
        .bind(metadata_str.as_deref())
        .bind(readable_id)
        .bind(harness)
        .bind(platform_id)
        .bind(parent_conversation_id)
        .bind(parent_message_idx)
        .bind(fork_type)
        .bind(now)
        .bind(&id_str)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // =========================================================================
    // Messages
    // =========================================================================

    /// Insert a message (idempotent by conversation_id + idx).
    ///
    /// If a message with the same (conversation_id, idx) already exists and
    /// the content matches, the insert is skipped entirely (no unnecessary
    /// writes, no version bump). If the content differs, the existing message
    /// is updated. Returns `true` if a write actually occurred.
    async fn validate_native_identity(
        connection: &mut sqlx::SqliteConnection,
        msg: &Message,
    ) -> Result<()> {
        let Some(source_id) = msg
            .metadata
            .get("sourceMessageId")
            .and_then(serde_json::Value::as_str)
        else {
            return Ok(());
        };
        let existing: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, idx FROM messages WHERE conversation_id = ? AND (idx = ? OR client_id = ?)",
        )
        .bind(msg.conversation_id.to_string())
        .bind(msg.idx)
        .bind(source_id)
        .fetch_all(connection)
        .await?;
        if existing
            .iter()
            .any(|(id, idx)| id != &msg.id.to_string() || *idx != i64::from(msg.idx))
        {
            return Err(Error::Other("Native source identity/position changed; refusing index or content reconciliation. Import rewritten history into a fresh source namespace.".into()));
        }
        Ok(())
    }

    pub async fn insert_message(&self, msg: &Message) -> Result<bool> {
        Self::validate_native_identity(&mut *self.pool.acquire().await?, msg).await?;
        let parts_json = normalize_parts_json(&msg.parts_json);
        let content = project_content(&msg.content, &parts_json);
        let source_content = (msg.content != content).then(|| msg.content.clone());
        let sender_json = msg
            .sender
            .as_ref()
            .map(|s| serde_json::to_string(s).unwrap_or_default());

        // Check for existing message with same (conversation_id, idx)
        let existing = sqlx::query(
            "SELECT content, parts_json, metadata, source_content FROM messages WHERE conversation_id = ? AND idx = ?",
        )
        .bind(msg.conversation_id.to_string())
        .bind(msg.idx)
        .fetch_optional(&self.pool)
        .await?;

        let is_update = existing.is_some();
        let parts_json_str = parts_json.to_string();
        if let Some(ref row) = existing {
            let existing_content: String = row.get("content");
            let existing_parts: String = row
                .get::<Option<String>, _>("parts_json")
                .unwrap_or_default();
            // Content-hash idempotency: skip if content and parts match
            let native_metadata_matches = msg.metadata.get("sourceMessageId").is_none()
                || row.get::<Option<String>, _>("metadata").as_deref()
                    == Some(msg.metadata.to_string().as_str());
            let existing_source: Option<String> = row.get("source_content");
            if existing_content == content
                && existing_parts == parts_json_str
                && existing_source == source_content
                && native_metadata_matches
            {
                return Ok(false);
            }
        }

        sqlx::query(
            r"
            INSERT INTO messages (id, conversation_id, idx, role, content, source_content, parts_json, created_at, model, tokens, cost_usd, metadata, sender_json, provider, harness, client_id)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(conversation_id, idx) DO UPDATE SET
                role = excluded.role,
                content = excluded.content,
                source_content = excluded.source_content,
                parts_json = excluded.parts_json,
                created_at = excluded.created_at,
                model = excluded.model,
                tokens = excluded.tokens,
                cost_usd = excluded.cost_usd,
                metadata = excluded.metadata,
                sender_json = excluded.sender_json,
                provider = excluded.provider,
                harness = excluded.harness,
                client_id = COALESCE(excluded.client_id, messages.client_id)
            ",
        )
        .bind(msg.id.to_string())
        .bind(msg.conversation_id.to_string())
        .bind(msg.idx)
        .bind(msg.role.to_string())
        .bind(&content)
        .bind(&source_content)
        .bind(parts_json_str)
        .bind(msg.created_at.map(|dt| dt.timestamp_millis()))
        .bind(&msg.model)
        .bind(msg.tokens)
        .bind(msg.cost_usd)
        .bind(msg.metadata.to_string())
        .bind(&sender_json)
        .bind(&msg.provider)
        .bind(&msg.harness)
        .bind(&msg.client_id)
        .execute(&self.pool)
        .await?;

        // Bump version and message_count atomically on the conversation
        if is_update {
            // Update: bump version only (message_count unchanged)
            sqlx::query("UPDATE conversations SET version = version + 1 WHERE id = ?")
                .bind(msg.conversation_id.to_string())
                .execute(&self.pool)
                .await?;
        } else {
            // New message: bump both version and message_count
            sqlx::query(
                "UPDATE conversations SET version = version + 1, message_count = message_count + 1 WHERE id = ?",
            )
            .bind(msg.conversation_id.to_string())
            .execute(&self.pool)
            .await?;
        }

        if self.message_events_enabled.load(Ordering::Relaxed) {
            self.insert_message_event(msg).await?;
        }
        if self.indexer_outbox_enabled.load(Ordering::Relaxed) {
            self.enqueue_indexer_job(msg.conversation_id, Some(msg.id), "upsert")
                .await?;
        }
        self.invalidate_conversation_snapshot(msg.conversation_id)
            .await?;
        if is_update {
            self.rebuild_conversation_summary(msg.conversation_id)
                .await?;
        } else {
            self.bump_conversation_summary(msg, &content).await?;
        }
        Ok(true)
    }

    /// Begin an explicit transaction. The caller must call `commit()` or `rollback()`.
    /// Use this to wrap multiple operations (e.g., bulk sync) in a single transaction.
    pub async fn begin(&self) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>> {
        Ok(self.pool.begin().await?)
    }

    /// Insert a message within an existing transaction, skipping per-message
    /// event/snapshot/summary bookkeeping. Call `rebuild_conversation_summaries`
    /// after committing the transaction to reconcile caches.
    pub async fn insert_message_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        msg: &Message,
    ) -> Result<()> {
        Self::validate_native_identity(tx, msg).await?;
        let parts_json = normalize_parts_json(&msg.parts_json);
        let content = project_content(&msg.content, &parts_json);
        let source_content = (msg.content != content).then(|| msg.content.clone());
        let sender_json = msg
            .sender
            .as_ref()
            .map(|s| serde_json::to_string(s).unwrap_or_default());
        sqlx::query(
            r"
            INSERT INTO messages (id, conversation_id, idx, role, content, source_content, parts_json, created_at, model, tokens, cost_usd, metadata, sender_json, provider, harness, client_id)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(conversation_id, idx) DO UPDATE SET
                role = excluded.role,
                content = excluded.content,
                source_content = excluded.source_content,
                parts_json = excluded.parts_json,
                created_at = excluded.created_at,
                model = excluded.model,
                tokens = excluded.tokens,
                cost_usd = excluded.cost_usd,
                metadata = excluded.metadata,
                sender_json = excluded.sender_json,
                provider = excluded.provider,
                harness = excluded.harness,
                client_id = COALESCE(excluded.client_id, messages.client_id)
            ",
        )
        .bind(msg.id.to_string())
        .bind(msg.conversation_id.to_string())
        .bind(msg.idx)
        .bind(msg.role.to_string())
        .bind(&content)
        .bind(&source_content)
        .bind(parts_json.to_string())
        .bind(msg.created_at.map(|dt| dt.timestamp_millis()))
        .bind(&msg.model)
        .bind(msg.tokens)
        .bind(msg.cost_usd)
        .bind(msg.metadata.to_string())
        .bind(&sender_json)
        .bind(&msg.provider)
        .bind(&msg.harness)
        .bind(&msg.client_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Upsert a conversation within an existing transaction.
    ///
    /// See [`upsert_conversation`] for the workspace COALESCE rationale.
    pub async fn upsert_conversation_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        conv: &Conversation,
    ) -> Result<()> {
        // Auto-create the source if it doesn't exist.
        sqlx::query(
            "INSERT OR IGNORE INTO sources (id, adapter, path, config) VALUES (?, ?, NULL, '{}')",
        )
        .bind(&conv.source_id)
        .bind(&conv.source_id)
        .execute(&mut **tx)
        .await?;

        // Prefer source/metadata readable_id; otherwise derive the
        // deterministic base from the UUID. (No DB collision check here: this
        // path is the merge/import batch and runs inside a transaction whose
        // sibling rows aren't visible to the pool. Merged conversations almost
        // always carry an existing readable_id from their source DB.)
        let readable_id = conv
            .readable_id
            .clone()
            .or_else(|| readable_id_from_metadata(&conv.metadata))
            .or_else(|| Some(crate::readable_id::base_for(conv.id)));

        sqlx::query(
            r"
            INSERT INTO conversations (id, source_id, external_id, readable_id, platform_id, title, created_at, updated_at, model, provider, workspace, tokens_in, tokens_out, cost_usd, metadata, harness, version, message_count, parent_conversation_id, parent_message_idx, fork_type)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?, ?)
            ON CONFLICT(source_id, external_id) DO UPDATE SET
                readable_id = COALESCE(excluded.readable_id, conversations.readable_id),
                platform_id = COALESCE(NULLIF(excluded.platform_id, ''), NULLIF(conversations.platform_id, '')),
                title = excluded.title,
                updated_at = excluded.updated_at,
                model = excluded.model,
                provider = excluded.provider,
                workspace = COALESCE(NULLIF(excluded.workspace, ''), conversations.workspace),
                tokens_in = excluded.tokens_in,
                tokens_out = excluded.tokens_out,
                cost_usd = excluded.cost_usd,
                metadata = excluded.metadata,
                harness = COALESCE(excluded.harness, conversations.harness),
                parent_conversation_id = COALESCE(excluded.parent_conversation_id, conversations.parent_conversation_id),
                parent_message_idx = COALESCE(excluded.parent_message_idx, conversations.parent_message_idx),
                fork_type = COALESCE(excluded.fork_type, conversations.fork_type),
                version = conversations.version + 1
            ",
        )
        .bind(conv.id.to_string())
        .bind(&conv.source_id)
        .bind(&conv.external_id)
        .bind(&readable_id)
        .bind(&conv.platform_id)
        .bind(&conv.title)
        .bind(conv.created_at.timestamp_millis())
        .bind(conv.updated_at.map(|dt| dt.timestamp_millis()))
        .bind(&conv.model)
        .bind(&conv.provider)
        .bind(&conv.workspace)
        .bind(conv.tokens_in)
        .bind(conv.tokens_out)
        .bind(conv.cost_usd)
        .bind(conv.metadata.to_string())
        .bind(&conv.harness)
        .bind(&conv.parent_conversation_id)
        .bind(conv.parent_message_idx)
        .bind(&conv.fork_type)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Rebuild conversation summary caches for the given conversation IDs.
    /// Call this after bulk-inserting messages via `insert_message_in_tx`.
    /// Also reconciles the denormalized `message_count` and bumps `version`
    /// on the conversations table.
    pub async fn rebuild_conversation_summaries(&self, conversation_ids: &[Uuid]) -> Result<()> {
        if conversation_ids.is_empty() {
            return Ok(());
        }
        // Wrap the per-conversation reconciliation in a single transaction so
        // we don't pay autocommit fsync per id (3× statements × N convs).
        let mut tx = self.pool.begin().await?;
        for id in conversation_ids {
            let id_str = id.to_string();
            // Inline of rebuild_conversation_summary, but inside this tx.
            let updated_at = chrono::Utc::now().timestamp_millis();
            sqlx::query(
                r"
                INSERT INTO conversation_summary_cache (conversation_id, message_count, first_user_message, updated_at)
                SELECT
                    c.id,
                    COUNT(m.id) AS message_count,
                    (
                        SELECT content FROM messages m2
                        WHERE m2.conversation_id = c.id AND m2.role = 'user'
                        ORDER BY m2.idx ASC LIMIT 1
                    ) AS first_user_message,
                    ?
                FROM conversations c
                LEFT JOIN messages m ON m.conversation_id = c.id
                WHERE c.id = ?
                GROUP BY c.id
                ON CONFLICT(conversation_id) DO UPDATE SET
                    message_count = excluded.message_count,
                    first_user_message = excluded.first_user_message,
                    updated_at = excluded.updated_at
                ",
            )
            .bind(updated_at)
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;

            sqlx::query("DELETE FROM conversation_snapshots WHERE conversation_id = ?")
                .bind(&id_str)
                .execute(&mut *tx)
                .await?;

            sqlx::query(
                r"UPDATE conversations SET
                    message_count = (SELECT COUNT(*) FROM messages WHERE conversation_id = conversations.id),
                    version = version + 1
                  WHERE id = ?",
            )
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Get messages for a conversation.
    pub async fn get_messages(&self, conversation_id: Uuid) -> Result<Vec<Message>> {
        self.require_visible(conversation_id).await?;
        let rows = sqlx::query(
            "SELECT id, conversation_id, idx, role, COALESCE(source_content, content) AS content, parts_json, created_at, model, tokens, cost_usd, metadata, sender_json, provider, harness, client_id FROM messages WHERE conversation_id = ? ORDER BY idx",
        )
            .bind(conversation_id.to_string())
            .fetch_all(&self.pool)
            .await?;

        let mut messages = Vec::new();
        for row in rows {
            messages.push(message_from_row(&row));
        }
        Ok(messages)
    }

    /// Get messages with snapshot caching.
    pub async fn get_messages_cached(&self, conversation_id: Uuid) -> Result<Vec<Message>> {
        self.require_visible(conversation_id).await?;
        let message_count = self
            .count_messages_for_conversation(conversation_id)
            .await?;
        if let Some(snapshot) = self.get_conversation_snapshot(conversation_id).await?
            && snapshot.message_count == message_count
        {
            return Ok(snapshot.messages);
        }

        let messages = self.get_messages(conversation_id).await?;
        self.upsert_conversation_snapshot(conversation_id, message_count, &messages)
            .await?;
        Ok(messages)
    }

    /// Get message events for a conversation with optional cursor/limit.
    pub async fn get_message_events(
        &self,
        conversation_id: Uuid,
        after_idx: Option<i32>,
        after_created_at_ms: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Vec<MessageEvent>> {
        let mut sql = String::from(
            "SELECT id, conversation_id, idx, payload_json, created_at, metadata \
             FROM message_events WHERE conversation_id = ?",
        );

        if after_idx.is_some() {
            sql.push_str(" AND idx > ?");
        }
        if after_created_at_ms.is_some() {
            sql.push_str(" AND created_at > ?");
        }

        sql.push_str(" ORDER BY idx");

        if let Some(limit) = limit {
            let _ = write!(sql, " LIMIT {limit}");
        }

        let mut query = sqlx::query(&sql).bind(conversation_id.to_string());
        if let Some(after_idx) = after_idx {
            query = query.bind(after_idx);
        }
        if let Some(after_created_at_ms) = after_created_at_ms {
            query = query.bind(after_created_at_ms / 1000);
        }

        let rows = query.fetch_all(&self.pool).await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let created_at = row
                .get::<Option<i64>, _>("created_at")
                .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                .map(|dt| dt.with_timezone(&Utc));
            let metadata = row
                .get::<Option<String>, _>("metadata")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();

            events.push(MessageEvent {
                id: Uuid::parse_str(row.get::<String, _>("id").as_str()).unwrap_or_default(),
                conversation_id,
                idx: row.get("idx"),
                payload_json: row.get("payload_json"),
                created_at,
                metadata,
            });
        }
        Ok(events)
    }

    pub async fn count_messages_for_conversation(&self, conversation_id: Uuid) -> Result<i64> {
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM messages WHERE conversation_id = ?")
                .bind(conversation_id.to_string())
                .fetch_one(&self.pool)
                .await?;
        Ok(count.0)
    }

    /// Get message count.
    pub async fn count_messages(&self) -> Result<i64> {
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&self.pool)
            .await?;
        Ok(count.0)
    }

    // =========================================================================
    // Message Events + Snapshots
    // =========================================================================

    async fn insert_message_event(&self, msg: &Message) -> Result<()> {
        let payload = serde_json::to_string(msg)?;
        sqlx::query(
            r"
            INSERT INTO message_events (id, conversation_id, idx, payload_json, created_at, metadata)
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                conversation_id = excluded.conversation_id,
                idx = excluded.idx,
                payload_json = excluded.payload_json,
                created_at = excluded.created_at,
                metadata = excluded.metadata
            ",
        )
        .bind(msg.id.to_string())
        .bind(msg.conversation_id.to_string())
        .bind(msg.idx)
        .bind(payload)
        .bind(msg.created_at.map(|dt| dt.timestamp_millis()))
        .bind(msg.metadata.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn invalidate_conversation_snapshot(&self, conversation_id: Uuid) -> Result<()> {
        sqlx::query("DELETE FROM conversation_snapshots WHERE conversation_id = ?")
            .bind(conversation_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn get_conversation_snapshot(
        &self,
        conversation_id: Uuid,
    ) -> Result<Option<ConversationSnapshot>> {
        let row = sqlx::query(
            "SELECT conversation_id, message_count, payload_json, updated_at FROM conversation_snapshots WHERE conversation_id = ?",
        )
        .bind(conversation_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let payload: String = row.get("payload_json");
        let messages: Vec<Message> = serde_json::from_str(&payload).unwrap_or_default();
        Ok(Some(ConversationSnapshot {
            conversation_id,
            message_count: row.get::<i64, _>("message_count"),
            messages,
        }))
    }

    async fn upsert_conversation_snapshot(
        &self,
        conversation_id: Uuid,
        message_count: i64,
        messages: &[Message],
    ) -> Result<()> {
        let payload = serde_json::to_string(messages)?;
        let updated_at = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            r"
            INSERT INTO conversation_snapshots (conversation_id, message_count, payload_json, updated_at)
            VALUES (?, ?, ?, ?)
            ON CONFLICT(conversation_id) DO UPDATE SET
                message_count = excluded.message_count,
                payload_json = excluded.payload_json,
                updated_at = excluded.updated_at
            ",
        )
        .bind(conversation_id.to_string())
        .bind(message_count)
        .bind(payload)
        .bind(updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn bump_conversation_summary(&self, msg: &Message, content: &str) -> Result<()> {
        let updated_at = chrono::Utc::now().timestamp_millis();
        let first_user_message = if msg.role == MessageRole::User {
            Some(content.to_string())
        } else {
            None
        };

        sqlx::query(
            r"
            INSERT INTO conversation_summary_cache (conversation_id, message_count, first_user_message, updated_at)
            VALUES (?, 1, ?, ?)
            ON CONFLICT(conversation_id) DO UPDATE SET
                message_count = message_count + 1,
                first_user_message = COALESCE(first_user_message, excluded.first_user_message),
                updated_at = excluded.updated_at
            ",
        )
        .bind(msg.conversation_id.to_string())
        .bind(first_user_message)
        .bind(updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn rebuild_conversation_summary(&self, conversation_id: Uuid) -> Result<()> {
        let updated_at = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            r"
            INSERT INTO conversation_summary_cache (conversation_id, message_count, first_user_message, updated_at)
            SELECT
                c.id,
                COUNT(m.id) AS message_count,
                (
                    SELECT content
                    FROM messages m2
                    WHERE m2.conversation_id = c.id
                      AND m2.role = 'user'
                    ORDER BY m2.idx ASC
                    LIMIT 1
                ) AS first_user_message,
                ?
            FROM conversations c
            LEFT JOIN messages m ON m.conversation_id = c.id
            WHERE c.id = ?
            GROUP BY c.id
            ON CONFLICT(conversation_id) DO UPDATE SET
                message_count = excluded.message_count,
                first_user_message = excluded.first_user_message,
                updated_at = excluded.updated_at
            ",
        )
        .bind(updated_at)
        .bind(conversation_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // =========================================================================
    // Attachments
    // =========================================================================

    /// Insert a binary attachment for a message.
    pub async fn insert_attachment(
        &self,
        id: &str,
        message_id: Uuid,
        mime_type: &str,
        filename: Option<&str>,
        data: &[u8],
    ) -> Result<()> {
        // Determine type from mime_type
        let attachment_type = if mime_type.starts_with("image/") {
            "image"
        } else if mime_type.starts_with("audio/") {
            "audio"
        } else if mime_type.starts_with("video/") {
            "video"
        } else {
            "file"
        };

        sqlx::query(
            r"
            INSERT INTO attachments (id, message_id, type, name, mime_type, content)
            VALUES (?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(id)
        .bind(message_id.to_string())
        .bind(attachment_type)
        .bind(filename)
        .bind(mime_type)
        .bind(data)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Get attachment binary data by ID.
    pub async fn get_attachment(&self, id: &str) -> Result<Option<(String, Vec<u8>)>> {
        let row = sqlx::query("SELECT mime_type, content FROM attachments WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.map(|row| {
            let mime_type: String = row.get("mime_type");
            let content: Vec<u8> = row.get("content");
            (mime_type, content)
        }))
    }

    // =========================================================================
    // Search state
    // =========================================================================

    pub async fn get_search_state(&self, key: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM search_state WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.get::<String, _>("value")))
    }

    pub async fn set_search_state(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO search_state (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // =========================================================================
    // Search
    // =========================================================================

    /// Full-text search across messages with snippet and provenance.
    pub async fn search(&self, query: &str, opts: SearchOptions) -> Result<Vec<SearchHit>> {
        Ok(self.search_report(query, opts).await?.hits)
    }

    pub(crate) async fn search_pass(
        &self,
        query: &str,
        opts: SearchOptions,
    ) -> Result<Vec<SearchHit>> {
        self.search_in_conversations(query, opts, &[]).await
    }

    pub(crate) async fn search_in_conversations(
        &self,
        query: &str,
        opts: SearchOptions,
        conversations: &[Uuid],
    ) -> Result<Vec<SearchHit>> {
        use futures::TryStreamExt;
        let mode = opts.mode.resolve(query);
        let table = mode.table_name();
        let raw = matches!(
            mode,
            SearchMode::Exact | SearchMode::Regex | SearchMode::Recent
        );
        let regex = if mode == SearchMode::Regex {
            Some(
                regex::Regex::new(query)
                    .map_err(|e| crate::Error::Other(format!("Invalid regex: {e}")))?,
            )
        } else {
            None
        };
        let original_query = query;
        let evidence = crate::recall::EvidenceQuery::new(query);
        let query = if raw {
            query.to_string()
        } else if mode == SearchMode::Broad {
            query
                .split_whitespace()
                .map(sanitize_fts_query)
                .collect::<Vec<_>>()
                .join(" OR ")
        } else {
            sanitize_fts_query(query)
        };
        if query.is_empty() && mode != SearchMode::Recent {
            return Ok(Vec::new());
        }
        // FTS snippet() retokenizes large tool blobs. Select our evidence window
        // first and compute FTS snippets lazily only for stemming-only matches.
        let snippet_sql = "''";
        let score_sql = if raw {
            "0.0".to_string()
        } else {
            format!("bm25({table})")
        };
        let from_sql = if raw {
            "messages m".to_string()
        } else {
            format!("{table} JOIN messages m ON m.rowid = {table}.rowid")
        };
        let predicate = if mode == SearchMode::Exact {
            "instr(m.content, ?) > 0".to_string()
        } else if raw {
            "1=1".to_string()
        } else {
            format!("{table} MATCH ?")
        };

        let mut sql = format!(
            r"
            SELECT
                m.id AS message_id,
                m.conversation_id AS conversation_id,
                m.idx AS message_idx,
                m.role AS role,
                m.content AS content,
                COALESCE(m.source_content, m.content) AS source_content,
                m.created_at AS created_at,
                c.created_at AS conv_created_at,
                c.updated_at AS conv_updated_at,
                c.source_id AS source_id,
                c.external_id AS external_id,
                c.readable_id AS readable_id,
                c.title AS title,
                c.workspace AS workspace,
                s.adapter AS source_adapter,
                s.path AS source_path,
                COALESCE(c.metadata, '{{}}') AS conversation_metadata,
                c.message_count AS local_message_count,
                {snippet_sql} AS snippet,
                {score_sql} AS score
            FROM {from_sql}
            JOIN conversations c ON c.id = m.conversation_id
            JOIN sources s ON s.id = c.source_id
            WHERE {predicate}
            "
        );

        sql.push_str(
            &self
                .privacy_clause("c.id", opts.visibility.as_ref())
                .await?,
        );
        if !conversations.is_empty() {
            sql.push_str(" AND c.id IN (SELECT value FROM json_each(?))");
        }
        if opts.source_id.is_some() {
            sql.push_str(" AND (c.source_id = ? OR c.source_id LIKE ?)");
        }
        if opts.workspace.is_some() {
            sql.push_str(" AND c.workspace = ?");
        }
        if opts.after.is_some() {
            sql.push_str(" AND m.created_at > ?");
        }
        if opts.before.is_some() {
            sql.push_str(" AND m.created_at < ?");
        }
        if opts.role.is_some() {
            sql.push_str(" AND instr(',' || ? || ',', ',' || m.role || ',') > 0");
        }
        if opts.model.is_some() {
            sql.push_str(" AND c.model = ?");
        }
        if opts.harness.is_some() {
            sql.push_str(" AND c.harness = ?");
        }
        if opts.tag.is_some() {
            sql.push_str(" AND c.id IN (SELECT ct.conversation_id FROM conversation_tags ct JOIN tags t ON t.id = ct.tag_id WHERE t.name = ?)");
        }

        if mode == SearchMode::Recent {
            sql.push_str(" ORDER BY COALESCE(c.updated_at,c.created_at) DESC, c.id, m.idx");
        } else {
            sql.push_str(
                " ORDER BY score ASC, c.source_id, COALESCE(c.external_id,c.id), c.id, m.idx",
            );
        }

        if regex.is_none() {
            let _ = write!(
                sql,
                " LIMIT {} OFFSET {}",
                opts.limit.unwrap_or(20).max(0),
                opts.offset.unwrap_or(0).max(0)
            );
        }

        let mut query_builder = sqlx::query(&sql);
        if !raw || mode == SearchMode::Exact {
            query_builder = query_builder.bind(&query);
        }

        if !conversations.is_empty() {
            query_builder = query_builder.bind(serde_json::to_string(conversations)?);
        }
        if let Some(ref source_id) = opts.source_id {
            query_builder = query_builder.bind(source_id).bind(format!("{source_id}-%"));
        }
        if let Some(ref workspace) = opts.workspace {
            query_builder = query_builder.bind(workspace);
        }
        if let Some(after) = opts.after {
            query_builder = query_builder.bind(after.timestamp_millis());
        }
        if let Some(before) = opts.before {
            query_builder = query_builder.bind(before.timestamp_millis());
        }
        if let Some(ref role) = opts.role {
            query_builder = query_builder.bind(role);
        }
        if let Some(ref model) = opts.model {
            query_builder = query_builder.bind(model);
        }
        if let Some(ref harness) = opts.harness {
            query_builder = query_builder.bind(harness);
        }
        if let Some(ref tag) = opts.tag {
            query_builder = query_builder.bind(tag.trim().to_lowercase());
        }

        // Source config can contain a large file cursor. Decode it once per source,
        // not once per matching message.
        let sources: std::collections::HashMap<_, _> = self
            .list_sources()
            .await?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut rows = query_builder.fetch(&self.pool);
        let mut hits = Vec::new();
        let mut skipped = 0;
        while let Some(row) = rows.try_next().await? {
            let content: String = row.get("content");
            let source_content: String = row.get("source_content");
            let (evidence_position, field_evidence) = if raw {
                (None, false)
            } else {
                evidence.select(&content)
            };
            let position = if let Some(re) = &regex {
                let Some(found) = re.find(&content) else {
                    continue;
                };
                if skipped < opts.offset.unwrap_or(0).max(0) {
                    skipped += 1;
                    continue;
                }
                Some(content[..found.start()].chars().count())
            } else if mode == SearchMode::Exact {
                content
                    .find(original_query)
                    .map(|p| content[..p].chars().count())
            } else if !raw {
                evidence_position
            } else {
                Some(0)
            };
            let snippet: String = if let Some(pos) = position {
                crate::recall::window(&content, pos, 300)
            } else {
                row.get("snippet")
            };
            let metadata = serde_json::from_str(row.get::<&str, _>("conversation_metadata"))
                .unwrap_or_default();
            let source_id: &str = row.get("source_id");
            let mut provenance = sources
                .get(source_id)
                .map(|source| crate::recall::Provenance::from_source(source, &metadata))
                .unwrap_or_else(|| crate::recall::Provenance {
                    source: source_id.into(),
                    completeness: "unknown".into(),
                    ..Default::default()
                });
            provenance.apply_snapshot(&metadata, row.get("local_message_count"));
            hits.push(SearchHit {
                message_id: Uuid::parse_str(row.get::<&str, _>("message_id")).unwrap_or_default(),
                conversation_id: Uuid::parse_str(row.get::<&str, _>("conversation_id"))
                    .unwrap_or_default(),
                message_idx: row.get("message_idx"),
                role: MessageRole::from(row.get::<&str, _>("role")),
                content,
                source_content: row.get::<Option<String>, _>("source_content"),
                snippet,
                match_position: position,
                provenance,
                created_at: row
                    .get::<Option<i64>, _>("created_at")
                    .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                    .map(|dt| dt.with_timezone(&Utc)),
                conv_created_at: {
                    let ts = row.get::<i64, _>("conv_created_at");
                    chrono::DateTime::from_timestamp_millis(ts)
                        .map_or_else(Utc::now, |dt| dt.with_timezone(&Utc))
                },
                conv_updated_at: row
                    .get::<Option<i64>, _>("conv_updated_at")
                    .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
                    .map(|dt| dt.with_timezone(&Utc)),
                score: row.get::<f32, _>("score") * if field_evidence { 1.5 } else { 1.0 },
                source_id: row.get("source_id"),
                external_id: row.get("external_id"),
                readable_id: row.get("readable_id"),
                title: row.get("title"),
                workspace: row.get("workspace"),
                source_adapter: row.get("source_adapter"),
                source_path: row.get("source_path"),
                host: None,
                occurrences: None,
            });
            if regex.is_some() && hits.len() >= opts.limit.unwrap_or(20).max(0) as usize {
                break;
            }
        }

        drop(rows);
        if !raw {
            for hit in hits.iter_mut().filter(|h| h.match_position.is_none()) {
                let marked: String = sqlx::query_scalar(&format!("SELECT snippet({table}, 0, '[', ']', '…', 24) FROM {table} WHERE rowid=(SELECT rowid FROM messages WHERE id=?) AND {table} MATCH ?"))
                    .bind(hit.message_id.to_string()).bind(&query).fetch_one(&self.pool).await?;
                hit.snippet = marked.clone();
                if let Some(term) = marked
                    .split_once('[')
                    .and_then(|(_, s)| s.split_once(']'))
                    .map(|(term, _)| term)
                    && let Ok(re) = regex::RegexBuilder::new(&regex::escape(term))
                        .case_insensitive(true)
                        .build()
                    && let Some(found) = re.find(&hit.content)
                {
                    let position = hit.content[..found.start()].chars().count();
                    hit.match_position = Some(position);
                    hit.snippet = crate::recall::window(&hit.content, position, 300);
                }
            }
        }
        Ok(hits)
    }

    /// Rebuild both FTS5 search tables from `messages`.
    pub async fn rebuild_search_fts(&self) -> Result<usize> {
        self.ensure_fts_schema(false).await?;

        sqlx::raw_sql("INSERT INTO messages_fts(messages_fts) VALUES('rebuild')")
            .execute(&self.pool)
            .await?;
        sqlx::raw_sql("INSERT INTO messages_code_fts(messages_code_fts) VALUES('rebuild')")
            .execute(&self.pool)
            .await?;

        let (messages_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&self.pool)
            .await?;
        Ok(usize::try_from(messages_count.max(0)).unwrap_or(usize::MAX))
    }

    /// Optimized FTS schema initialization that checks integrity only when needed.
    async fn ensure_fts_schema_optimized(&self) -> Result<()> {
        let force_integrity_check = std::env::var("HSTRY_FTS_INTEGRITY_CHECK")
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));

        if !force_integrity_check {
            self.ensure_fts_schema(false).await?;
            return Ok(());
        }

        // Check if we've already validated this database version
        let fts_key = "fts_last_integrity_check_v1";
        let last_check = self.get_search_state(fts_key).await?;

        // Only run integrity check if: never checked, or DB was recently modified
        let should_check = match last_check {
            None => true,
            Some(ts) => match ts.parse::<i64>() {
                Ok(secs) => {
                    let now = Utc::now().timestamp();
                    (now - secs) > 3600 // Only check every hour
                }
                Err(_) => true,
            },
        };

        self.ensure_fts_schema(should_check).await?;

        if should_check {
            // Mark as checked
            self.set_search_state(fts_key, &Utc::now().timestamp().to_string())
                .await?;
        }

        Ok(())
    }

    async fn ensure_fts_schema(&self, run_integrity_check: bool) -> Result<()> {
        let messages_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&self.pool)
            .await?;

        self.ensure_fts_table(
            "messages_fts",
            r"
            CREATE VIRTUAL TABLE messages_fts USING fts5(
                content,
                content=messages,
                content_rowid=rowid,
                tokenize = 'porter',
                prefix = '2 3 4'
            );
            ",
            &[
                r"
                CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, content) VALUES (NEW.rowid, NEW.content);
                END;
                ",
                r"
                CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content)
                    VALUES('delete', OLD.rowid, OLD.content);
                END;
                ",
                r"
                CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content)
                    VALUES('delete', OLD.rowid, OLD.content);
                    INSERT INTO messages_fts(rowid, content) VALUES (NEW.rowid, NEW.content);
                END;
                ",
            ],
            &["messages_ai", "messages_ad", "messages_au"],
            run_integrity_check,
            messages_count.0,
            |sql| sql.contains("tokenize = 'porter'") && sql.contains("prefix = '2 3 4'"),
        )
        .await?;

        self.ensure_fts_table(
            "messages_code_fts",
            r#"
            CREATE VIRTUAL TABLE messages_code_fts USING fts5(
                content,
                content=messages,
                content_rowid=rowid,
                tokenize = "unicode61 tokenchars '_./:'",
                prefix = '2 3 4'
            );
            "#,
            &[
                r"
                CREATE TRIGGER messages_code_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_code_fts(rowid, content) VALUES (NEW.rowid, NEW.content);
                END;
                ",
                r"
                CREATE TRIGGER messages_code_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_code_fts(messages_code_fts, rowid, content)
                    VALUES('delete', OLD.rowid, OLD.content);
                END;
                ",
                r"
                CREATE TRIGGER messages_code_au AFTER UPDATE ON messages BEGIN
                    INSERT INTO messages_code_fts(messages_code_fts, rowid, content)
                    VALUES('delete', OLD.rowid, OLD.content);
                    INSERT INTO messages_code_fts(rowid, content)
                    VALUES (NEW.rowid, NEW.content);
                END;
                ",
            ],
            &["messages_code_ai", "messages_code_ad", "messages_code_au"],
            run_integrity_check,
            messages_count.0,
            |sql| sql.contains("unicode61") && sql.contains("tokenchars") && sql.contains("prefix"),
        )
        .await?;

        Ok(())
    }

    async fn ensure_fts_table<F>(
        &self,
        name: &str,
        create_sql: &str,
        trigger_sql: &[&str],
        trigger_names: &[&str],
        run_integrity_check: bool,
        messages_count: i64,
        schema_ok: F,
    ) -> Result<()>
    where
        F: Fn(&str) -> bool,
    {
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT sql FROM sqlite_master WHERE type='table' AND name = ?")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?;

        let mut should_recreate = match existing {
            Some((sql,)) => !schema_ok(&sql),
            None => true,
        };

        // If the table exists and schema is OK, run a thorough integrity check.
        // The basic integrity-check can miss corruption that the ranked version catches.
        if run_integrity_check && !should_recreate {
            match self.fts_integrity_check(name).await {
                Ok(true) => {} // Healthy
                Ok(false) => {
                    tracing::warn!("FTS table {name} is corrupted, will rebuild");
                    should_recreate = true;
                }
                Err(e) => {
                    tracing::warn!(
                        "FTS table {name} integrity check failed ({}), will rebuild",
                        e
                    );
                    should_recreate = true;
                }
            }
        }

        if should_recreate {
            self.rebuild_fts_table(name, create_sql, trigger_sql, trigger_names)
                .await?;
        }

        // Rebuild index if table is empty but messages exist.
        // Use a LIMIT 1 probe instead of COUNT(*): COUNT on large FTS5 tables
        // forces a full scan and can add multi-second startup latency.
        if messages_count > 0 {
            let has_rows: Option<i64> =
                sqlx::query_scalar(&format!("SELECT 1 FROM {name} LIMIT 1"))
                    .fetch_optional(&self.pool)
                    .await?;
            if has_rows.is_none() {
                let rebuild = format!("INSERT INTO {name}({name}) VALUES('rebuild')");
                sqlx::raw_sql(&rebuild).execute(&self.pool).await?;
            }
        }

        Ok(())
    }

    /// Run a thorough FTS5 integrity check.
    /// The `rank` parameter makes the check verify content matches the index.
    /// Returns Ok(true) if healthy, Ok(false) if corrupted.
    async fn fts_integrity_check(&self, name: &str) -> Result<bool> {
        // Use a dedicated connection to avoid transaction state issues
        let mut conn = self.pool.acquire().await?;

        let check_sql = format!("INSERT INTO {name}({name}, rank) VALUES('integrity-check', 1)");
        match sqlx::raw_sql(&check_sql).execute(&mut *conn).await {
            Ok(_) => Ok(true),
            Err(e) => {
                // Check if it's a corruption error (code 267 = SQLITE_CORRUPT)
                let err_str = e.to_string();
                if err_str.contains("malformed") || err_str.contains("corrupt") {
                    Ok(false)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    /// Drop and recreate an FTS table with its triggers.
    async fn rebuild_fts_table(
        &self,
        name: &str,
        create_sql: &str,
        trigger_sql: &[&str],
        trigger_names: &[&str],
    ) -> Result<()> {
        // Use a dedicated connection for the entire rebuild to avoid lock issues
        let mut conn = self.pool.acquire().await?;

        for trigger in trigger_names {
            let drop_sql = format!("DROP TRIGGER IF EXISTS {trigger}");
            sqlx::raw_sql(&drop_sql).execute(&mut *conn).await?;
        }

        let drop_table = format!("DROP TABLE IF EXISTS {name}");
        sqlx::raw_sql(&drop_table).execute(&mut *conn).await?;

        sqlx::raw_sql(create_sql).execute(&mut *conn).await?;

        for sql in trigger_sql {
            sqlx::raw_sql(sql).execute(&mut *conn).await?;
        }

        // Rebuild the index from the content table
        let rebuild = format!("INSERT INTO {name}({name}) VALUES('rebuild')");
        sqlx::raw_sql(&rebuild).execute(&mut *conn).await?;

        tracing::info!("Rebuilt FTS table {name}");
        Ok(())
    }

    // =========================================================================
    // Source-scoped purge primitives (trx-hjjw.2)
    // =========================================================================

    /// Remove every conversation, message, event, snapshot, summary, and
    /// outbox row associated with `source_id` in a single transaction.
    ///
    /// The `sources` row itself is preserved so the operator can re-import
    /// without having to re-register the source. Pass `also_drop_source=true`
    /// to delete the source row as well.
    ///
    /// This is the building block for `hstry reseed --source pi` and any
    /// future "safe rebuild" UX.
    pub async fn purge_source(
        &self,
        source_id: &str,
        also_drop_source: bool,
    ) -> Result<PurgeStats> {
        let mut tx = self.pool.begin().await?;

        // Pull the affected conversation ids first so we can scope deletes
        // through indices instead of doing N+1 cascades through every table.
        let rows = sqlx::query("SELECT id FROM conversations WHERE source_id = ?")
            .bind(source_id)
            .fetch_all(&mut *tx)
            .await?;
        let conv_ids: Vec<String> = rows.iter().map(|r| r.get::<String, _>("id")).collect();

        let mut stats = PurgeStats::default();
        if conv_ids.is_empty() {
            if also_drop_source {
                let res = sqlx::query("DELETE FROM sources WHERE id = ?")
                    .bind(source_id)
                    .execute(&mut *tx)
                    .await?;
                let _ = res;
            }
            tx.commit().await?;
            return Ok(stats);
        }

        for chunk in conv_ids.chunks(500) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");

            let sql =
                format!("DELETE FROM message_events WHERE conversation_id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.message_events += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);

            let sql = format!(
                "DELETE FROM conversation_snapshots WHERE conversation_id IN ({placeholders})"
            );
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.snapshots += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);

            let sql = format!(
                "DELETE FROM conversation_summary_cache WHERE conversation_id IN ({placeholders})"
            );
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.summaries += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);

            let sql =
                format!("DELETE FROM indexer_outbox WHERE conversation_id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.indexer_outbox += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);

            let sql = format!("DELETE FROM messages WHERE conversation_id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.messages += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);

            let sql = format!("DELETE FROM conversations WHERE id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let res = q.execute(&mut *tx).await?;
            stats.conversations += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);
        }

        if also_drop_source {
            sqlx::query("DELETE FROM sources WHERE id = ?")
                .bind(source_id)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(stats)
    }

    // =========================================================================
    // message_events retention / compaction (trx-jtxf)
    // =========================================================================

    /// Compact the `message_events` table by:
    ///
    /// 1. Deleting rows older than `max_age_days` (when > 0).
    /// 2. Keeping only the most recent `max_per_conversation` rows per
    ///    conversation (when > 0).
    ///
    /// Returns the total number of rows removed. The implementation is
    /// idempotent and safe to call repeatedly from a service loop.
    pub async fn compact_message_events(
        &self,
        max_age_days: u32,
        max_per_conversation: u32,
    ) -> Result<i64> {
        let mut total: i64 = 0;

        if max_age_days > 0 {
            let cutoff =
                chrono::Utc::now().timestamp_millis() - i64::from(max_age_days) * 86_400_000;
            let res = sqlx::query(
                "DELETE FROM message_events WHERE created_at IS NOT NULL AND created_at < ?",
            )
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
            total += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);
        }

        if max_per_conversation > 0 {
            // For each conversation that exceeds the cap, delete all but the
            // newest max_per_conversation rows. Use a single CTE to keep this
            // server-side; this is O(rows over cap), not O(all rows).
            let res = sqlx::query(
                r"
                DELETE FROM message_events
                WHERE id IN (
                    SELECT id FROM (
                        SELECT id,
                               ROW_NUMBER() OVER (
                                   PARTITION BY conversation_id
                                   ORDER BY COALESCE(created_at, 0) DESC, idx DESC
                               ) AS rn
                        FROM message_events
                    )
                    WHERE rn > ?
                )
                ",
            )
            .bind(i64::from(max_per_conversation))
            .execute(&self.pool)
            .await?;
            total += i64::try_from(res.rows_affected()).unwrap_or(i64::MAX);
        }

        Ok(total)
    }

    /// Count the number of `message_events` rows. Useful for diagnostics and
    /// `hstry stats` style commands.
    pub async fn count_message_events(&self) -> Result<i64> {
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM message_events")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.0)
    }

    // =========================================================================
    // Indexer outbox (trx-z42c.5/.6)
    // =========================================================================

    /// Enqueue a job for the dedicated indexer worker. The op is one of
    /// `"upsert"`, `"delete"`, `"rebuild"`. Duplicate enqueues for the same
    /// (conversation, message) are allowed; the worker is responsible for
    /// idempotent application.
    pub async fn enqueue_indexer_job(
        &self,
        conversation_id: Uuid,
        message_id: Option<Uuid>,
        op: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO indexer_outbox (conversation_id, message_id, op, enqueued_at) VALUES (?, ?, ?, ?)",
        )
        .bind(conversation_id.to_string())
        .bind(message_id.map(|id| id.to_string()))
        .bind(op)
        .bind(chrono::Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Drain up to `limit` jobs from the outbox in FIFO order. Jobs are
    /// returned but **not** removed; call [`Database::ack_indexer_jobs`] after
    /// successful application to delete them, or [`Database::nack_indexer_job`]
    /// to record a failure and bump the attempt counter.
    pub async fn fetch_indexer_jobs(&self, limit: i64) -> Result<Vec<IndexerOutboxJob>> {
        let rows = sqlx::query(
            "SELECT id, conversation_id, message_id, op, enqueued_at, attempts \
             FROM indexer_outbox ORDER BY id ASC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let conv: String = row.get("conversation_id");
            let msg: Option<String> = row.get("message_id");
            out.push(IndexerOutboxJob {
                id: row.get::<i64, _>("id"),
                conversation_id: Uuid::parse_str(&conv).unwrap_or_default(),
                message_id: msg.and_then(|s| Uuid::parse_str(&s).ok()),
                op: row.get("op"),
                enqueued_at: row.get("enqueued_at"),
                attempts: row.get("attempts"),
            });
        }
        Ok(out)
    }

    /// Acknowledge (delete) a batch of jobs once their effects have been
    /// committed to the search index.
    pub async fn ack_indexer_jobs(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for chunk in ids.chunks(500) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!("DELETE FROM indexer_outbox WHERE id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(*id);
            }
            q.execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Record a failed application attempt for one outbox job.
    pub async fn nack_indexer_job(&self, id: i64, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE indexer_outbox SET attempts = attempts + 1, last_error = ? WHERE id = ?",
        )
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Current depth of the indexer outbox queue (trx-z42c.8 observability).
    pub async fn indexer_outbox_depth(&self) -> Result<i64> {
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM indexer_outbox")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.0)
    }

    // =========================================================================
    // Conversation-local duplicate turn dedup (trx-hjjw.5)
    // =========================================================================

    /// Heuristic, conversation-local dedup: collapse **back-to-back** duplicate
    /// turns inside a single conversation. Two messages are considered
    /// duplicates iff:
    ///
    /// - they sit at adjacent positions (`idx` differs by exactly 1),
    /// - they share the same `role` and the same non-empty `content`,
    /// - their `created_at` timestamps fall within `time_window_secs` of one
    ///   another (when `time_window_secs > 0`; `0` disables the time check).
    ///
    /// Empty / whitespace-only content is **never** collapsed: those are
    /// usually structural boundary messages (system framing, tool wrappers,
    /// blank continuation turns) where two identical rows are not a bug.
    ///
    /// This intentionally avoids the older "hash everything by (role,
    /// content)" approach, which collapsed unrelated repeats like a `git
    /// status` running twice in a long session.
    ///
    /// With stable, content-addressable message ids in place (trx-hjjw.4),
    /// `ON CONFLICT(id)` already prevents the literal-replay duplicate path,
    /// so this method is primarily for cleaning up legacy data.
    ///
    /// Returns the number of rows removed. Pass `dry_run=true` to count
    /// without deleting.
    pub async fn dedup_conversation_messages(
        &self,
        conversation_id: Uuid,
        time_window_secs: i64,
        dry_run: bool,
    ) -> Result<i64> {
        let rows = sqlx::query(
            "SELECT id, idx, role, content, COALESCE(created_at, 0) AS created_at \
             FROM messages WHERE conversation_id = ? ORDER BY idx ASC",
        )
        .bind(conversation_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        let mut to_delete: Vec<String> = Vec::new();
        // Walk pairwise: only collapse two messages that are *adjacent*. This
        // is the only shape of duplicate the historical missed-event-replay
        // bug ever produced.
        let mut prev: Option<(String, i32, String, String, i64)> = None;
        for row in &rows {
            let id: String = row.get("id");
            let idx: i32 = row.get("idx");
            let role: String = row.get("role");
            let content: String = row.get("content");
            let created_at: i64 = row.get("created_at");

            if let Some((prev_id, prev_idx, prev_role, prev_content, prev_created)) = prev.clone() {
                let adjacent = idx == prev_idx + 1;
                let same_role = role == prev_role;
                let same_content = content == prev_content;
                let nonempty = !content.trim().is_empty();
                let in_window =
                    time_window_secs == 0 || (created_at - prev_created).abs() <= time_window_secs;

                if adjacent && same_role && same_content && nonempty && in_window {
                    // Drop the older, keep the newer (largest idx wins).
                    to_delete.push(prev_id);
                    prev = Some((id, idx, role, content, created_at));
                    continue;
                }
            }
            prev = Some((id, idx, role, content, created_at));
        }

        let removed = i64::try_from(to_delete.len()).unwrap_or(0);
        if dry_run || to_delete.is_empty() {
            return Ok(removed);
        }

        let mut tx = self.pool.begin().await?;
        for chunk in to_delete.chunks(500) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!("DELETE FROM messages WHERE id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            q.execute(&mut *tx).await?;
        }
        tx.commit().await?;

        // Reconcile counts and rebuild summaries since we mutated rows
        // outside of insert_message paths.
        self.rebuild_conversation_summaries(&[conversation_id])
            .await?;
        Ok(removed)
    }

    /// Run [`Database::dedup_conversation_messages`] across every conversation
    /// in `source_id` (or every conversation when `source_id` is `None`).
    pub async fn dedup_messages_for_source(
        &self,
        source_id: Option<&str>,
        time_window_secs: i64,
        dry_run: bool,
    ) -> Result<i64> {
        let rows = if let Some(sid) = source_id {
            sqlx::query("SELECT id FROM conversations WHERE source_id = ?")
                .bind(sid)
                .fetch_all(&self.pool)
                .await?
        } else {
            sqlx::query("SELECT id FROM conversations")
                .fetch_all(&self.pool)
                .await?
        };

        let mut total: i64 = 0;
        for row in rows {
            let id_str: String = row.get("id");
            if let Ok(id) = Uuid::parse_str(&id_str) {
                total += self
                    .dedup_conversation_messages(id, time_window_secs, dry_run)
                    .await?;
            }
        }
        Ok(total)
    }

    // =========================================================================
    // Per-source watermarks / checkpoints (trx-z42c.3)
    // =========================================================================

    /// Read the high-watermark for a source. Watermarks are stored in the
    /// existing `sources.config` JSON blob under the `watermark_at_ms` key,
    /// avoiding a new table for what is essentially a single integer.
    pub async fn get_source_watermark(&self, source_id: &str) -> Result<Option<i64>> {
        let Some(source) = self.get_source(source_id).await? else {
            return Ok(None);
        };
        Ok(source
            .config
            .get("watermark_at_ms")
            .and_then(serde_json::Value::as_i64))
    }

    /// Persist the new high-watermark for a source.
    pub async fn set_source_watermark(&self, source_id: &str, watermark_at_ms: i64) -> Result<()> {
        let Some(mut source) = self.get_source(source_id).await? else {
            return Ok(());
        };
        let mut config = match source.config {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::default(),
        };
        config.insert(
            "watermark_at_ms".to_string(),
            serde_json::Value::from(watermark_at_ms),
        );
        source.config = serde_json::Value::Object(config);
        self.upsert_source(&source).await?;
        Ok(())
    }

    // =========================================================================
    // Bulk reseed mode (trx-hjjw.6)
    // =========================================================================

    /// Disable expensive secondary indexes for the duration of a bulk reseed.
    /// The dropped indexes are recreated by
    /// [`Database::end_bulk_reseed`]. Callers must always pair these two
    /// methods (use a guard pattern in higher layers).
    ///
    /// Aggressive PRAGMA tweaks are applied: `synchronous=OFF` and a much
    /// larger page cache. These are *safe for a reseed* because the source
    /// of truth lives on disk in the adapter's JSONL files — if the process
    /// crashes mid-reseed the operator simply re-runs `hstry reseed`.
    pub async fn begin_bulk_reseed(&self) -> Result<()> {
        sqlx::raw_sql(
            "PRAGMA synchronous = OFF; \
             PRAGMA temp_store = MEMORY; \
             PRAGMA cache_size = -200000; \
             PRAGMA mmap_size = 268435456;",
        )
        .execute(&self.pool)
        .await?;
        // Drop the heavy non-unique indexes; they will be recreated below.
        let _ = sqlx::raw_sql(
            "DROP INDEX IF EXISTS idx_messages_conv_idx; \
             DROP INDEX IF EXISTS idx_msg_events_conv_idx; \
             DROP INDEX IF EXISTS idx_msg_events_created_at; \
             DROP INDEX IF EXISTS idx_msg_events_conv_created_at;",
        )
        .execute(&self.pool)
        .await;
        Ok(())
    }

    /// Recreate indexes dropped by [`Database::begin_bulk_reseed`] and
    /// restore production PRAGMA settings.
    pub async fn end_bulk_reseed(&self) -> Result<()> {
        sqlx::raw_sql(
            "CREATE INDEX IF NOT EXISTS idx_messages_conv_idx ON messages(conversation_id, idx); \
             CREATE INDEX IF NOT EXISTS idx_msg_events_conv_idx ON message_events(conversation_id, idx); \
             CREATE INDEX IF NOT EXISTS idx_msg_events_created_at ON message_events(created_at); \
             CREATE INDEX IF NOT EXISTS idx_msg_events_conv_created_at ON message_events(conversation_id, created_at DESC);",
        )
        .execute(&self.pool)
        .await?;
        sqlx::raw_sql("PRAGMA synchronous = NORMAL;")
            .execute(&self.pool)
            .await?;
        sqlx::raw_sql("ANALYZE;").execute(&self.pool).await?;
        Ok(())
    }

    /// Bulk-insert many messages into the same transaction using multi-row
    /// `INSERT ... VALUES (...), (...), ...` statements. Falls back to per-row
    /// inserts when a chunk would exceed SQLite's bound-parameter limit.
    ///
    /// This is the fast path used by `hstry reseed` and any future bulk
    /// importer. Compared to looping `insert_message_in_tx`, it cuts the
    /// number of round-trips by ~60× for a typical workload.
    pub async fn bulk_insert_messages_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        messages: &[Message],
    ) -> Result<()> {
        for message in messages {
            Self::validate_native_identity(tx, message).await?;
        }
        if messages.is_empty() {
            return Ok(());
        }
        // 15 columns per row; SQLite default SQLITE_MAX_VARIABLE_NUMBER is
        // 999 (250000 in newer builds, but stay conservative). 15 * 60 = 900.
        const COLS: usize = 15;
        const ROWS_PER_CHUNK: usize = 60;

        for chunk in messages.chunks(ROWS_PER_CHUNK) {
            let mut sql = String::from(
                "INSERT INTO messages (id, conversation_id, idx, role, content, source_content, parts_json, created_at, model, tokens, cost_usd, metadata, sender_json, provider, harness, client_id) VALUES ",
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str("(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)");
            }
            // Match the conflict resolution that insert_message_in_tx uses so
            // re-imports remain idempotent.
            sql.push_str(
                " ON CONFLICT(conversation_id, idx) DO UPDATE SET \
                  role = excluded.role, \
                  content = excluded.content, \
                  source_content = excluded.source_content, \
                  parts_json = excluded.parts_json, \
                  created_at = excluded.created_at, \
                  model = excluded.model, \
                  tokens = excluded.tokens, \
                  cost_usd = excluded.cost_usd, \
                  metadata = excluded.metadata, \
                  sender_json = excluded.sender_json, \
                  provider = excluded.provider, \
                  harness = excluded.harness, \
                  client_id = COALESCE(excluded.client_id, messages.client_id)",
            );

            let mut q = sqlx::query(&sql);
            for msg in chunk {
                let parts_json = normalize_parts_json(&msg.parts_json);
                let content = project_content(&msg.content, &parts_json);
                let source_content = (msg.content != content).then(|| msg.content.clone());
                let sender_json = msg
                    .sender
                    .as_ref()
                    .map(|s| serde_json::to_string(s).unwrap_or_default());
                q = q
                    .bind(msg.id.to_string())
                    .bind(msg.conversation_id.to_string())
                    .bind(msg.idx)
                    .bind(msg.role.to_string())
                    .bind(content)
                    .bind(source_content)
                    .bind(parts_json.to_string())
                    .bind(msg.created_at.map(|dt| dt.timestamp_millis()))
                    .bind(msg.model.clone())
                    .bind(msg.tokens)
                    .bind(msg.cost_usd)
                    .bind(msg.metadata.to_string())
                    .bind(sender_json)
                    .bind(msg.provider.clone())
                    .bind(msg.harness.clone())
                    .bind(msg.client_id.clone());
            }
            // Compile-time sanity check that we didn't drift COLS/ROWS
            // accidentally.
            const _: () = assert!(COLS * ROWS_PER_CHUNK <= 950);
            q.execute(&mut **tx).await?;
        }
        Ok(())
    }
}

/// Conversation preview with first user message.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConversationPreview {
    #[serde(flatten)]
    pub conversation: Conversation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_user_message: Option<String>,
}

/// Conversation summary with message counts.
#[derive(Debug, Clone)]
pub struct ConversationSummary {
    pub conversation: Conversation,
    pub message_count: i64,
    pub first_user_message: Option<String>,
}

/// Statistics for a single source.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceStats {
    pub source_id: String,
    pub adapter: String,
    pub conversations: i64,
    pub messages: i64,
    pub oldest: Option<chrono::DateTime<Utc>>,
    pub newest: Option<chrono::DateTime<Utc>>,
    pub last_sync_at: Option<chrono::DateTime<Utc>>,
}

/// Activity statistics over time periods.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActivityStats {
    pub today: i64,
    pub week: i64,
    pub month: i64,
    pub period: i64,
    pub period_days: i64,
}

/// Options for listing conversations.
#[derive(Debug, Default)]
pub struct ListConversationsOptions {
    pub source_id: Option<String>,
    pub workspace: Option<String>,
    pub after: Option<chrono::DateTime<Utc>>,
    pub before: Option<chrono::DateTime<Utc>>,
    pub limit: Option<i64>,
}

/// Options for search queries.
#[derive(Debug, Default, Clone)]
pub struct SearchOptions {
    /// Local caller context, separate from query filters; absent context hides protected data.
    pub visibility: Option<crate::privacy::Caller>,
    pub source_id: Option<String>,
    pub workspace: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub mode: SearchMode,
    /// Only include messages created after this timestamp.
    pub after: Option<chrono::DateTime<Utc>>,
    /// Only include messages created before this timestamp.
    pub before: Option<chrono::DateTime<Utc>>,
    /// Filter by message role (e.g. "user", "assistant").
    pub role: Option<String>,
    /// Filter by conversation model (e.g. "claude-sonnet-4").
    pub model: Option<String>,
    /// Filter by agent harness (e.g. "pi", "claude").
    pub harness: Option<String>,
    /// Filter by conversation tag.
    pub tag: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    #[default]
    Auto,
    NaturalLanguage,
    Code,
    Exact,
    Needle,
    Regex,
    Recent,
    Broad,
}

impl SearchMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::NaturalLanguage => "natural",
            Self::Code => "code",
            Self::Exact => "exact",
            Self::Needle => "needle",
            Self::Regex => "regex",
            Self::Recent => "recent",
            Self::Broad => "natural_or",
        }
    }

    fn resolve(self, query: &str) -> SearchMode {
        match self {
            SearchMode::Auto => detect_search_mode(query),
            other => other,
        }
    }

    fn table_name(self) -> &'static str {
        match self {
            SearchMode::Code => "messages_code_fts",
            _ => "messages_fts",
        }
    }
}

impl Database {
    /// Document frequency of one term, used to pick distinctive query terms.
    /// FTS applies the same tokenizer to the query term, so stemming is handled
    /// by the index rather than reimplemented here.
    pub async fn fts_document_frequency(&self, mode: SearchMode, term: &str) -> Result<i64> {
        let quoted = format!("\"{}\"", term.replace('"', ""));
        let sql = format!(
            "SELECT count(*) FROM {} WHERE {} MATCH ?",
            mode.table_name(),
            mode.table_name()
        );
        let count: i64 = sqlx::query_scalar(&sql)
            .bind(quoted)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }
}

fn detect_search_mode(query: &str) -> SearchMode {
    let has_path = query.contains('/') || query.contains('\\');
    let has_scope = query.contains("::") || query.contains("->");
    let has_snake = query.contains('_');
    let has_dot = query.contains('.');
    let has_camel = query
        .chars()
        .zip(query.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase());

    if has_path || has_scope || has_snake || has_dot || has_camel {
        SearchMode::Code
    } else {
        SearchMode::NaturalLanguage
    }
}

fn sanitize_fts_query(query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return String::new();
    }

    // Quote each whitespace-separated token as an FTS5 string literal. The
    // FTS5 query parser otherwise treats characters like `-`, `:`, `(`, `)`,
    // and `*` as operators, so a plain search such as `hp-z8` is parsed as
    // `hp NOT z8` / a column filter and fails with "no such column: z8".
    // Quoting neutralizes those characters while preserving the default
    // implicit-AND semantics between tokens. A trailing `*` is kept outside
    // the quotes so prefix searches (`work*`) still work.
    let mut terms = Vec::new();
    for token in query.split_whitespace() {
        let is_prefix = token.ends_with('*');
        let stem = token.trim_end_matches('*');
        if stem.is_empty() {
            continue;
        }
        let escaped = stem.replace('"', "\"\"");
        if is_prefix {
            terms.push(format!("\"{escaped}\"*"));
        } else {
            terms.push(format!("\"{escaped}\""));
        }
    }

    terms.join(" ")
}

fn is_like_pattern(value: &str) -> bool {
    value.contains('%') || value.contains('_')
}

fn conversation_from_row(row: &sqlx::sqlite::SqliteRow) -> Conversation {
    Conversation {
        id: Uuid::parse_str(row.get::<&str, _>("id")).unwrap_or_default(),
        source_id: row.get("source_id"),
        external_id: row.get("external_id"),
        readable_id: row.try_get("readable_id").ok(),
        platform_id: row.try_get("platform_id").ok().flatten(),
        title: row.get("title"),
        created_at: chrono::DateTime::from_timestamp_millis(row.get::<i64, _>("created_at"))
            .unwrap_or_default()
            .with_timezone(&Utc),
        updated_at: row
            .get::<Option<i64>, _>("updated_at")
            .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
            .map(|dt| dt.with_timezone(&Utc)),
        model: row.get("model"),
        provider: row.try_get("provider").ok(),
        workspace: row.get("workspace"),
        tokens_in: row.get("tokens_in"),
        tokens_out: row.get("tokens_out"),
        cost_usd: row.get("cost_usd"),
        metadata: row
            .get::<Option<String>, _>("metadata")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        harness: row.try_get("harness").ok().flatten(),
        version: row.try_get("version").unwrap_or(0),
        message_count: row.try_get("message_count").unwrap_or(0),
        parent_conversation_id: row.try_get("parent_conversation_id").ok().flatten(),
        parent_message_idx: row.try_get("parent_message_idx").ok().flatten(),
        fork_type: row.try_get("fork_type").ok().flatten(),
    }
}

fn message_from_row(row: &sqlx::sqlite::SqliteRow) -> Message {
    Message {
        id: Uuid::parse_str(row.get::<&str, _>("id")).unwrap_or_default(),
        conversation_id: Uuid::parse_str(row.get::<&str, _>("conversation_id")).unwrap_or_default(),
        idx: row.get("idx"),
        role: MessageRole::from(row.get::<&str, _>("role")),
        content: row.get("content"),
        parts_json: row
            .get::<Option<String>, _>("parts_json")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!([])),
        created_at: row
            .get::<Option<i64>, _>("created_at")
            .and_then(|ts| chrono::DateTime::from_timestamp_millis(ts))
            .map(|dt| dt.with_timezone(&Utc)),
        model: row.get("model"),
        tokens: row.get("tokens"),
        cost_usd: row.get("cost_usd"),
        metadata: row
            .get::<Option<String>, _>("metadata")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        sender: row
            .try_get::<Option<String>, _>("sender_json")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok()),
        provider: row.try_get("provider").ok().flatten(),
        harness: row.try_get("harness").ok().flatten(),
        client_id: row.try_get("client_id").ok().flatten(),
    }
}

fn normalize_parts_json(parts_json: &serde_json::Value) -> serde_json::Value {
    match parts_json {
        serde_json::Value::Array(_) => parts_json.clone(),
        _ => serde_json::json!([]),
    }
}

fn project_content(content: &str, parts_json: &serde_json::Value) -> String {
    let serde_json::Value::Array(parts) = parts_json else {
        return content.to_string();
    };

    let should_project = content.trim().is_empty() || should_project_from_parts(content, parts);
    if !should_project {
        return content.to_string();
    }

    let mut text_parts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut total_chars = 0usize;
    for part in parts {
        let serde_json::Value::Object(obj) = part else {
            continue;
        };
        let part_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or_default();
        let raw_text = match part_type {
            "text" | "thinking" => obj.get("text").and_then(|v| v.as_str()),
            "status" | "error" => obj
                .get("message")
                .or_else(|| obj.get("text"))
                .and_then(|v| v.as_str()),
            _ => None,
        };

        let Some(raw_text) = raw_text else { continue };
        let sanitized = sanitize_projection_text(raw_text);
        if sanitized.is_empty() {
            continue;
        }
        let key = sanitized.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        total_chars += sanitized.chars().count();
        if total_chars > 4000 {
            break;
        }
        text_parts.push(sanitized);
    }

    if text_parts.is_empty() {
        content.to_string()
    } else {
        text_parts.join("\n\n")
    }
}

fn should_project_from_parts(content: &str, parts: &[serde_json::Value]) -> bool {
    if parts.is_empty() {
        return false;
    }

    let line_count = content.lines().count();
    let char_count = content.chars().count();
    char_count > 2000 || line_count > 80
}

fn sanitize_projection_text(text: &str) -> String {
    const MAX_CHARS: usize = 500;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let truncated: String = trimmed.chars().take(MAX_CHARS).collect();
    truncated
}

fn readable_id_from_metadata(metadata: &serde_json::Value) -> Option<String> {
    let serde_json::Value::Object(map) = metadata else {
        return None;
    };
    map.get("readableId")
        .or_else(|| map.get("readable_id"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}

// Human-readable ids (`adjective-noun`) are generated on demand from a
// conversation's UUID via `crate::readable_id::base_for`, with collision
// resolution handled by `Database::assign_readable_id`. See the
// `ensure_conversations_readable_id_column` backfill scan and `upsert_*`.

#[cfg(test)]
mod fts_query_tests {
    use super::sanitize_fts_query;

    #[test]
    fn quotes_tokens_to_neutralize_operators() {
        // A bare hyphen previously caused FTS5 to parse `hp-z8` as a column
        // filter ("no such column: z8").
        assert_eq!(sanitize_fts_query("hp-z8"), "\"hp-z8\"");
        assert_eq!(sanitize_fts_query("hp z8"), "\"hp\" \"z8\"");
        assert_eq!(sanitize_fts_query("(weird:stuff)"), "\"(weird:stuff)\"");
    }

    #[test]
    fn preserves_trailing_prefix_star() {
        assert_eq!(sanitize_fts_query("work*"), "\"work\"*");
        assert_eq!(sanitize_fts_query("hp-z*"), "\"hp-z\"*");
    }

    #[test]
    fn escapes_embedded_quotes() {
        assert_eq!(sanitize_fts_query("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn empty_and_star_only_collapse() {
        assert_eq!(sanitize_fts_query("   "), "");
        assert_eq!(sanitize_fts_query("*"), "");
    }
}
