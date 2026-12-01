#![allow(clippy::print_stdout, clippy::print_stderr)]
//! hstry CLI - Universal AI chat history

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use futures::stream::{self, StreamExt};
use hstry_core::config::{AdapterRepo, AdapterRepoSource};
use hstry_core::listing::is_continuation_fragment;
use hstry_core::models::{Conversation, Message, MessageRole, Source};
use hstry_core::{Config, Database};
use hstry_runtime::{AdapterRunner, ExportConversation, ExportOptions, ParsedMessage, Runtime};

/// Apply storage feature flags from `config` to a freshly opened `Database`.
/// Centralised so every entry point honours the trx-aa3m / trx-z42c contracts.
fn apply_storage_config(db: &Database, config: &Config) {
    db.set_message_events_enabled(config.storage.message_events.enabled);
    db.set_indexer_outbox_enabled(config.storage.indexer_outbox.enabled);
}

mod adapter_manifest;
use api::ApiCommand;
use serde::{Serialize, de::DeserializeOwned};

mod api;
mod find;
mod pick;
mod pretty;
mod read_cli;
mod resume;
mod service;
mod skill;
mod sync;

#[derive(Debug, serde::Deserialize)]
struct SyncInput {
    source: Option<String>,
    parallel: Option<usize>,
}

#[derive(Debug, serde::Deserialize)]
struct SearchInput {
    query: String,
    limit: Option<i64>,
    source: Option<String>,
    workspace: Option<String>,
    mode: Option<SearchModeArg>,
    scope: Option<SearchScopeArg>,
    remotes: Option<Vec<String>>,
    offset: Option<i64>,
    after: Option<String>,
    before: Option<String>,
    role: Option<Vec<SearchRoleArg>>,
    model: Option<String>,
    harness_filter: Option<String>,
    tag: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ListInput {
    source: Option<String>,
    workspace: Option<String>,
    limit: Option<i64>,
    after: Option<String>,
    before: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ShowInput {
    id: String,
}

#[derive(Debug, serde::Deserialize)]
struct SourceAddInput {
    path: String,
    adapter: Option<String>,
    id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct SourceRemoveInput {
    id: String,
}

#[derive(Debug, serde::Deserialize)]
struct AdapterAddInput {
    path: String,
}

#[derive(Debug, serde::Deserialize)]
struct AdapterToggleInput {
    name: String,
}

#[derive(Debug, serde::Serialize)]
struct JsonResponse<T> {
    ok: bool,
    result: Option<T>,
    error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct SyncSummary {
    sources: Vec<sync::SyncStats>,
    total_sources: usize,
    total_conversations: usize,
    total_messages: usize,
}

#[derive(Debug, serde::Serialize)]
struct StatsSummary {
    sources: i64,
    conversations: i64,
    messages: i64,
    per_source: Vec<hstry_core::db::SourceStats>,
    activity: hstry_core::db::ActivityStats,
}

#[derive(Debug, serde::Serialize)]
struct ScanHit {
    adapter: String,
    display_name: String,
    path: String,
    confidence: f32,
}

#[derive(Debug, serde::Serialize)]
struct AdapterStatus {
    name: String,
    enabled: bool,
}
#[derive(Debug, Parser)]
#[command(
    name = "hstry",
    author,
    version,
    about = "Universal AI chat history database",
    propagate_version = true
)]
struct Cli {
    /// Config file path
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Output JSON for programmatic use
    #[arg(long, global = true)]
    json: bool,

    /// Disable colored output (also honors NO_COLOR)
    #[arg(long, global = true)]
    no_color: bool,

    /// Increase verbosity
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Install, inspect, or update the bundled agent retrieval skill
    Skill {
        #[command(subcommand)]
        command: skill::Command,
    },
    /// Sync chat history from all sources
    Sync {
        /// Only sync a specific source
        #[arg(long)]
        source: Option<String>,

        /// Max number of sources to sync in parallel
        #[arg(long)]
        parallel: Option<usize>,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Import chat history from a file or directory with auto-detection
    Import {
        /// Path to file or directory to import
        path: PathBuf,

        /// Force a specific adapter (skip auto-detection)
        #[arg(short, long)]
        adapter: Option<String>,

        /// Custom source ID (defaults to adapter name)
        #[arg(long)]
        source_id: Option<String>,

        /// Only show what would be imported (don't write to database)
        #[arg(long)]
        dry_run: bool,
    },

    /// Find the session that matches a remembered description
    ///
    /// Lexical recall proposes candidate sessions, then a decision model
    /// (TypeSafe System One: hosted Jev or a local dcsnmkr engine) scores each
    /// one against the description. Requires `[decision] enabled = true` in
    /// config.toml or `--endpoint`.
    Find {
        /// Memory-style description, e.g. "the session where we fixed the launchd kill"
        query: String,

        /// Candidate sessions to score
        #[arg(long)]
        candidates: Option<usize>,

        /// Minimum match probability to report (0.0 reports everything)
        #[arg(long)]
        min_probability: Option<f32>,

        /// Skip the decision stage and rank lexically (baseline comparison)
        #[arg(long)]
        no_decide: bool,

        /// Decision endpoint override (implies the decision stage is on)
        #[arg(long)]
        endpoint: Option<String>,

        /// Model id override (default: discovered from GET /v1/models)
        #[arg(long)]
        model: Option<String>,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Filter by agent harness
        #[arg(long)]
        harness: Option<String>,

        /// Only sessions after this date/time (natural language or ISO)
        #[arg(long)]
        after: Option<String>,

        /// Only sessions before this date/time (natural language or ISO)
        #[arg(long)]
        before: Option<String>,
    },

    /// Search across chat history
    Search {
        /// Search query (empty lists recent evidence)
        #[arg(default_value = "")]
        query: String,

        /// Hard total JSON character budget
        #[arg(long, default_value_t = 3000)]
        max_chars: usize,

        /// Maximum characters per evidence snippet (up to 300)
        #[arg(long, default_value_t = 300)]
        snippet_chars: usize,

        /// Lossless JSON report including full message content (unbudgeted)
        #[arg(long)]
        raw: bool,

        /// Write content-free retrieval diagnostics to a new local file (never queries or IDs)
        #[arg(long)]
        trace_file: Option<PathBuf>,

        /// Skip this many ranked matches
        #[arg(long, default_value_t = 0)]
        offset: i64,

        /// Maximum results
        #[arg(short, long, default_value = "20")]
        limit: i64,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Search mode (auto, natural, code)
        #[arg(long, value_enum, default_value = "auto")]
        mode: SearchModeArg,

        /// Search scope (local, remote, all)
        #[arg(long, value_enum, default_value = "local")]
        scope: SearchScopeArg,

        /// Remote names to query (default: all enabled)
        #[arg(long)]
        remote: Vec<String>,

        /// Filter by message role (user, assistant, system, tool)
        #[arg(long, short = 'r', value_enum)]
        role: Vec<SearchRoleArg>,

        /// Exclude tool calls and tool results from results
        #[arg(long)]
        no_tools: bool,

        /// Deduplicate similar results (by content hash)
        #[arg(long)]
        dedup: bool,

        /// Include system context (AGENTS.md, etc.) in results
        #[arg(long)]
        include_system: bool,

        /// Only include messages after this date (ISO 8601 or relative: "2d", "1w", "2025-01-15")
        #[arg(long)]
        after: Option<String>,

        /// Only include messages before this date (ISO 8601 or relative)
        #[arg(long)]
        before: Option<String>,

        /// Filter by conversation model (e.g. "claude-sonnet-4")
        #[arg(long)]
        model: Option<String>,

        /// Filter by agent harness (e.g. "pi", "claude")
        #[arg(long)]
        harness_filter: Option<String>,

        /// Filter by conversation tag
        #[arg(long)]
        tag: Option<String>,

        /// Show each session only once with occurrence count
        #[arg(short, long)]
        compact: bool,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Build or refresh the search index
    Index {
        /// Rebuild the index from scratch
        #[arg(long)]
        rebuild: bool,
    },

    /// List conversations
    List {
        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Maximum results
        #[arg(short, long, default_value = "50")]
        limit: i64,

        /// Only include conversations created after this date (ISO 8601 or relative: "2d", "1w", "2025-01-15")
        #[arg(long)]
        after: Option<String>,

        /// Only include conversations created before this date (ISO 8601 or relative)
        #[arg(long)]
        before: Option<String>,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,

        /// Attach a token-efficient peek bundle to each result (files touched,
        /// tool counts, last messages). Implies --json.
        #[arg(long)]
        peek: bool,

        /// Truncate `last_assistant` to N chars in peek bundles (default 400).
        #[arg(long, requires = "peek")]
        peek_chars: Option<usize>,

        /// Include continuation fragments (resume/compaction sessions) that are
        /// hidden by default. Their content is always searchable regardless.
        #[arg(short, long)]
        all: bool,
    },

    /// Read budgeted evidence pages locally or from a named SSH source
    Read {
        /// Conversation ID (optional when --input supplies it)
        id: Option<String>,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        remote: Option<String>,
        #[command(flatten)]
        options: read_cli::ReadArgs,
    },

    /// Show a bounded conversation page; use read for continuation controls
    Show {
        /// Explicitly return the complete, unbounded legacy transcript
        #[arg(long)]
        full: bool,
        /// Read only the anchored message from search output
        #[arg(long)]
        message_idx: Option<i32>,

        /// Conversation ID, unique prefix, or external ID
        id: Option<String>,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Open the web UI (find, read and act on sessions in the browser)
    Ui {
        /// Port to serve on (defaults to the configured API port)
        #[arg(long)]
        port: Option<u16>,

        /// Print the URL instead of opening a browser
        #[arg(long)]
        no_open: bool,
    },

    /// Find a session and act on it (default: copy its transcript)
    Pick {
        /// Fuzzy query over title, first message, workspace and id
        query: Option<String>,

        /// Copy the transcript to the clipboard (default action)
        #[arg(long)]
        copy: bool,

        /// Print the transcript to stdout
        #[arg(long, conflicts_with = "copy")]
        print: bool,

        /// Print only the conversation id
        #[arg(long)]
        id_only: bool,

        /// Print only the on-disk source path
        #[arg(long)]
        path: bool,

        /// Open the session in an agent (e.g. pi, claude, codex)
        #[arg(long, value_name = "AGENT")]
        open: Option<String>,

        /// Export the transcript in a format (markdown, json, ...)
        #[arg(long, value_name = "FORMAT")]
        export: Option<String>,

        /// Skip the interactive picker and choose the best query match
        #[arg(long)]
        no_pick: bool,

        /// Restrict to one source/adapter
        #[arg(long)]
        source: Option<String>,

        /// Restrict to workspaces matching this substring
        #[arg(long)]
        workspace: Option<String>,

        /// Only sessions at or after this date/time
        #[arg(long)]
        after: Option<String>,

        /// Only sessions at or before this date/time
        #[arg(long)]
        before: Option<String>,

        /// Maximum number of candidate sessions to consider
        #[arg(short, long, default_value = "2000")]
        limit: i64,
    },

    /// Show a token-efficient peek bundle for a single conversation
    Peek {
        /// Conversation ID, unique prefix, or external ID
        id: String,

        /// Truncate `last_assistant` to N chars (default 400).
        #[arg(long)]
        chars: Option<usize>,
    },

    /// Remove one conversation and its related data
    Remove {
        /// Conversation UUID, unique prefix, or external ID
        id: String,

        /// Delete without prompting; otherwise only preview the removal
        #[arg(long)]
        yes: bool,

        /// Preview the removal without changing the database
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,
    },

    /// Manage sources
    Source {
        #[command(subcommand)]
        command: SourceCommand,
    },

    /// Manage adapters
    Adapters {
        #[command(subcommand)]
        command: Option<AdapterCommand>,
    },

    /// Manage background service
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },

    /// Manage the hstry-api HTTP ingest server
    Api {
        #[command(subcommand)]
        command: ApiCommand,
    },

    /// Scan for chat history sources
    Scan,

    /// Quickstart: scan, add sources, and sync
    Quickstart,

    /// Export conversations to another format
    Export {
        /// Target format (pi, opencode, codex, claude-code, markdown, json)
        #[arg(short, long)]
        format: String,

        /// Conversation IDs to export (comma-separated, or "all" for all)
        #[arg(short, long, default_value = "all")]
        conversations: String,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Filter by message role (user, assistant, system, tool)
        #[arg(long, short = 'r', value_enum)]
        role: Vec<SearchRoleArg>,

        /// Output path (file for single-output exports, directory for multi-file exports)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Export one file per conversation for markdown/json
        #[arg(long)]
        session_files: bool,

        /// Pretty print JSON output
        #[arg(long)]
        pretty: bool,
    },

    /// Resume a conversation in a coding agent
    ///
    /// Opens a past session in your preferred agent (pi, claude-code, codex, etc.).
    /// If the session is already from the target agent, opens it directly.
    /// Otherwise, converts to the target format and places it in the agent's
    /// native session directory.
    Resume {
        /// Conversation ID (UUID or partial match)
        #[arg(group = "target")]
        id: Option<String>,

        /// Search for a conversation instead of specifying an ID
        #[arg(short, long, group = "target")]
        search: Option<String>,

        /// Target agent to resume in (default: from config)
        #[arg(short, long)]
        agent: Option<String>,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Only show conversations after this date/time (natural language: "yesterday", "2 days ago", "2026-03-01")
        #[arg(long)]
        after: Option<String>,

        /// Only show conversations before this date/time (natural language)
        #[arg(long)]
        before: Option<String>,

        /// Maximum results when searching
        #[arg(short, long, default_value = "20")]
        limit: i64,

        /// Show what would happen without writing or launching
        #[arg(long)]
        dry_run: bool,

        /// Explicitly allow launching a converted transcript without verified native compatibility
        #[arg(long)]
        allow_unverified: bool,

        /// Interactive picker using fzf
        #[arg(short, long)]
        pick: bool,

        /// Rank search candidates with the decision model instead of a substring filter
        #[arg(long)]
        decide: bool,
    },

    /// Show database statistics
    Stats,

    /// Deduplicate conversations in the database
    Dedup {
        /// Only show what would be deleted (don't actually delete)
        #[arg(long)]
        dry_run: bool,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,
    },

    /// Integrate with mmry
    Mmry {
        #[command(subcommand)]
        command: MmryCommand,
    },

    /// Manage remote hosts for syncing history
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },

    /// Manage web-app automation
    Web {
        #[command(subcommand)]
        command: WebCommand,
    },

    /// Show or manage configuration
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },

    /// Rebuild a source from scratch (purge → import → [dedup] → index).
    ///
    /// Use this when a source's database state has drifted from its on-disk
    /// JSONL files (duplicate replays, partial imports, schema regressions).
    /// The default uses bulk-reseed mode for throughput; pass `--no-bulk` to
    /// keep indexes online.
    ///
    /// Dedup is *off* by default for reseed: with stable, content-addressable
    /// message ids in place (trx-hjjw.4), re-imports are naturally idempotent
    /// via ON CONFLICT and the conversation-local dedup heuristic is not
    /// needed. Pass `--dedup` to opt in for legacy cleanups.
    Reseed {
        /// Source ID to reseed (required — reseed never touches everything).
        #[arg(long)]
        source: String,
        /// Run conversation-local dedup after import (legacy cleanup).
        #[arg(long)]
        dedup: bool,
        /// Skip the post-import index rebuild.
        #[arg(long)]
        no_index: bool,
        /// Disable bulk reseed mode (keeps indexes online).
        #[arg(long)]
        no_bulk: bool,
        /// Don't actually purge / import, just print the plan.
        #[arg(long)]
        dry_run: bool,
        /// Also drop the source row itself when purging.
        #[arg(long)]
        drop_source: bool,
    },

    /// Verify that a source's DB state matches its on-disk artifacts.
    ///
    /// For Pi (and any adapter that exposes a stable per-conversation
    /// idempotency key) this re-parses the JSONL files, compares conversation
    /// counts and message counts to the database, and reports the drift.
    /// Pass `--repair` to run a `reseed` for any source that has drifted.
    Verify {
        /// Source ID to verify (defaults to all enabled sources).
        #[arg(long)]
        source: Option<String>,
        /// Reseed any drifted source automatically.
        #[arg(long)]
        repair: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Show current configuration
    Show,

    /// Show config file path
    Path,

    /// Open config in editor
    Edit,
}

#[derive(Debug, Subcommand)]
enum WebCommand {
    /// Install Playwright browsers for web automation
    Install {
        /// Browser to install (chromium, firefox, webkit)
        #[arg(long, default_value = "chromium")]
        browser: String,
    },

    /// Login to a web provider and store session state
    Login {
        /// Provider name (chatgpt, claude, gemini)
        provider: String,

        /// Run in headful mode
        #[arg(long)]
        headful: bool,

        /// Browser to use (chromium, firefox, webkit)
        #[arg(long)]
        browser: Option<String>,
    },

    /// Sync web providers and import chats
    Sync {
        /// Provider name (chatgpt, claude, gemini)
        #[arg(long)]
        provider: Option<String>,

        /// Run in headful mode
        #[arg(long)]
        headful: bool,

        /// Browser to use (chromium, firefox, webkit)
        #[arg(long)]
        browser: Option<String>,
    },

    /// Show web login and sync status
    Status,
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// List configured remotes
    List,

    /// Add a remote host
    Add {
        /// Unique name for this remote
        name: String,

        /// SSH host (e.g., "user@hostname" or SSH config alias)
        host: String,

        /// Path to hstry database on remote
        #[arg(long)]
        database_path: Option<String>,

        /// SSH port (default: 22)
        #[arg(short, long)]
        port: Option<u16>,

        /// Path to SSH identity file
        #[arg(short, long)]
        identity_file: Option<String>,
    },

    /// Remove a remote host
    Remove {
        /// Remote name
        name: String,
    },

    /// Test connection to a remote
    Test {
        /// Remote name
        name: String,
    },

    /// Fetch remote database to local cache
    Fetch {
        /// Remote name (fetches all enabled remotes if not specified)
        #[arg(short, long)]
        remote: Option<String>,
    },

    /// Sync history with remote (fetch + merge)
    Sync {
        /// Remote name (syncs all enabled remotes if not specified)
        #[arg(short, long)]
        remote: Option<String>,

        /// Sync direction
        #[arg(short, long, value_enum, default_value = "pull")]
        direction: SyncDirectionArg,
    },

    /// Show remote cache status
    Status,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum SyncDirectionArg {
    /// Pull from remote to local
    Pull,
    /// Push from local to remote
    Push,
    /// Bidirectional merge
    Bidirectional,
}

impl From<SyncDirectionArg> for hstry_core::remote::SyncDirection {
    fn from(value: SyncDirectionArg) -> Self {
        match value {
            SyncDirectionArg::Pull => hstry_core::remote::SyncDirection::Pull,
            SyncDirectionArg::Push => hstry_core::remote::SyncDirection::Push,
            SyncDirectionArg::Bidirectional => hstry_core::remote::SyncDirection::Bidirectional,
        }
    }
}

#[derive(Debug, Subcommand)]
enum SourceCommand {
    /// Add a new source
    Add {
        /// Path to source data
        path: PathBuf,

        /// Adapter to use (auto-detect if not specified)
        #[arg(long)]
        adapter: Option<String>,

        /// Custom source ID
        #[arg(long)]
        id: Option<String>,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// List configured sources
    List,

    /// Remove a source
    Remove {
        /// Source ID
        id: String,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Clean up duplicate sources (same adapter/path with different IDs)
    Cleanup {
        /// Remove duplicate sources automatically
        #[arg(long)]
        auto_remove: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AdapterCommand {
    /// List available adapters
    List,

    /// Add an adapter directory to the config
    Add {
        /// Path to the adapter directory
        path: PathBuf,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Enable an adapter for imports
    Enable {
        /// Adapter name
        name: String,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Disable an adapter for imports
    Disable {
        /// Adapter name
        name: String,

        /// Read JSON input from file or "-" for stdin
        #[arg(long)]
        input: Option<PathBuf>,
    },

    /// Update/download adapters from configured repositories
    Update {
        /// Specific adapter to update (updates all if not specified)
        #[arg(short, long)]
        adapter: Option<String>,

        /// Only update from specific repo
        #[arg(short, long)]
        repo: Option<String>,

        /// Force update even if already up to date
        #[arg(short, long)]
        force: bool,
    },

    /// Manage adapter repositories
    Repo {
        #[command(subcommand)]
        command: AdapterRepoCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AdapterRepoCommand {
    /// List configured adapter repositories
    List,

    /// Add a git repository (GitHub, GitLab, Gitea, self-hosted, etc.)
    AddGit {
        /// Repository name (e.g., "community")
        name: String,

        /// Git repository URL (HTTPS or SSH)
        url: String,

        /// Branch, tag, or commit to use
        #[arg(short = 'r', long, default_value = "main")]
        git_ref: String,

        /// Path within repo where adapters are located
        #[arg(short, long, default_value = "adapters")]
        path: String,
    },

    /// Add an archive URL (tarball or zip)
    AddArchive {
        /// Repository name
        name: String,

        /// URL to the archive (.tar.gz, .zip, .tgz)
        url: String,

        /// Path within archive where adapters are located
        #[arg(short, long, default_value = "adapters")]
        path: String,
    },

    /// Add a local filesystem path
    AddLocal {
        /// Repository name
        name: String,

        /// Path to adapters directory
        path: PathBuf,
    },

    /// Remove an adapter repository
    Remove {
        /// Repository name
        name: String,
    },

    /// Enable an adapter repository
    Enable {
        /// Repository name
        name: String,
    },

    /// Disable an adapter repository
    Disable {
        /// Repository name
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Enable the service in config
    Enable,

    /// Disable the service in config
    Disable,

    /// Start the background service
    Start,

    /// Run the service in the foreground
    Run,

    /// Restart the background service
    Restart,

    /// Stop the background service
    Stop,

    /// Show service status
    Status,
}

#[derive(Debug, Subcommand)]
enum MmryCommand {
    /// Extract memories into mmry
    Extract {
        /// mmry store name
        #[arg(long, default_value = "hstry")]
        store: String,

        /// Path to mmry binary
        #[arg(long, default_value = "mmry")]
        mmry_bin: String,

        /// mmry config file path
        #[arg(long, value_name = "PATH")]
        mmry_config: Option<PathBuf>,

        /// Filter by source
        #[arg(long)]
        source: Option<String>,

        /// Filter by workspace
        #[arg(long)]
        workspace: Option<String>,

        /// Only include conversations created after this RFC3339 timestamp
        #[arg(long)]
        after: Option<String>,

        /// Limit number of conversations
        #[arg(long)]
        limit: Option<i64>,

        /// Include only these message roles (defaults: user, assistant)
        #[arg(long, value_enum)]
        role: Vec<MmryRoleArg>,

        /// Override memory type for all entries
        #[arg(long, value_enum)]
        memory_type: Option<MmryMemoryTypeArg>,

        /// Print payload instead of invoking mmry
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum MmryRoleArg {
    User,
    Assistant,
    System,
    Tool,
    Other,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum MmryMemoryTypeArg {
    Episodic,
    Semantic,
    Procedural,
}

fn default_log_filter(verbose: u8) -> &'static str {
    match verbose {
        0 => "warn,hstry_cli=info,hstry_core=info,sqlx=error",
        1 => "warn,hstry_cli=debug,hstry_core=debug,sqlx=warn",
        _ => "trace",
    }
}

fn main() -> Result<()> {
    // The command dispatch future is large enough to overflow Windows' default
    // 1 MiB main-thread stack. Run the runtime on a thread with a generous
    // stack so `hstry` behaves the same on every platform.
    std::thread::Builder::new()
        .name("hstry".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .map_err(|error| anyhow::anyhow!("failed to spawn CLI thread: {error}"))?
        .join()
        .map_err(|_| anyhow::anyhow!("CLI thread panicked"))?
}

#[tokio::main]
async fn run() -> Result<()> {
    hstry_core::privacy::with_caller(
        hstry_core::privacy::Caller::from_process(),
        run_with_visibility(),
    )
    .await
}

async fn run_with_visibility() -> Result<()> {
    let cli = Cli::parse();

    if cli.no_color {
        console::set_colors_enabled(false);
    }

    // Initialize logging
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_log_filter(cli.verbose)));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    // Load config
    let config_path = cli.config.unwrap_or_else(Config::default_config_path);
    let config = Config::ensure_at(&config_path)?;

    match cli.command {
        Command::Find {
            query,
            candidates,
            min_probability,
            no_decide,
            endpoint,
            model,
            source,
            workspace,
            harness,
            after,
            before,
        } => {
            let db = Database::open(&config.database).await?;
            let decide = !no_decide && (config.decision.enabled || endpoint.is_some());
            find::run(
                &db,
                &config,
                find::FindOptions {
                    query,
                    candidates,
                    min_probability,
                    decide,
                    endpoint,
                    model,
                    source,
                    workspace,
                    harness,
                    after,
                    before,
                },
                cli.json,
            )
            .await
        }
        Command::Search {
            query,
            max_chars,
            snippet_chars,
            raw,
            trace_file,
            offset,
            limit,
            source,
            workspace,
            mode,
            scope,
            remote,
            role,
            no_tools,
            dedup,
            include_system,
            after,
            before,
            model,
            harness_filter,
            tag,
            compact,
            input,
        } => {
            skill::warn_if_stale();
            let input = read_input::<SearchInput>(input)?;
            let query = input.as_ref().map_or(query, |v| v.query.clone());
            let limit = input.as_ref().and_then(|v| v.limit).unwrap_or(limit);
            let source = input.as_ref().and_then(|v| v.source.clone()).or(source);
            let workspace = input
                .as_ref()
                .and_then(|v| v.workspace.clone())
                .or(workspace);
            let mode = input.as_ref().and_then(|v| v.mode).unwrap_or(mode);
            let scope = input.as_ref().and_then(|v| v.scope).unwrap_or(scope);
            let remotes = input
                .as_ref()
                .and_then(|v| v.remotes.clone())
                .unwrap_or(remote);
            let offset = input.as_ref().and_then(|v| v.offset).unwrap_or(offset);
            let after = input.as_ref().and_then(|v| v.after.clone()).or(after);
            let before = input.as_ref().and_then(|v| v.before.clone()).or(before);
            let role = input.as_ref().and_then(|v| v.role.clone()).unwrap_or(role);
            let model = input.as_ref().and_then(|v| v.model.clone()).or(model);
            let harness_filter = input
                .as_ref()
                .and_then(|v| v.harness_filter.clone())
                .or(harness_filter);
            let tag = input.as_ref().and_then(|v| v.tag.clone()).or(tag);
            cmd_search_fast(
                &config,
                &query,
                limit,
                source,
                workspace,
                mode,
                scope,
                remotes,
                role,
                no_tools,
                dedup,
                include_system,
                after,
                before,
                model,
                harness_filter,
                tag,
                compact,
                cli.json,
                hstry_core::recall::Budget {
                    total: max_chars,
                    snippet: snippet_chars,
                },
                raw,
                offset,
                trace_file,
            )
            .await
        }
        Command::Sync {
            source,
            parallel,
            input,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            let input = read_input::<SyncInput>(input)?;
            let source = input.as_ref().and_then(|v| v.source.clone()).or(source);
            let parallel = input.and_then(|v| v.parallel).or(parallel);
            cmd_sync(&db, &runner, &config, source, parallel, cli.json).await
        }
        Command::Import {
            path,
            adapter,
            source_id,
            dry_run,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_import(
                &db, &runner, &config, path, adapter, source_id, dry_run, cli.json,
            )
            .await
        }
        Command::Index { rebuild } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_index(&config, &db, rebuild, cli.json).await
        }
        Command::List {
            source,
            workspace,
            limit,
            after,
            before,
            input,
            peek,
            peek_chars,
            all,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let input = read_input::<ListInput>(input)?;
            let source = input.as_ref().and_then(|v| v.source.clone()).or(source);
            let workspace = input
                .as_ref()
                .and_then(|v| v.workspace.clone())
                .or(workspace);
            let limit = input.as_ref().and_then(|v| v.limit).unwrap_or(limit);
            let after = input.as_ref().and_then(|v| v.after.clone()).or(after);
            let before = input.as_ref().and_then(|v| v.before.clone()).or(before);
            let after_dt = after.as_deref().map(parse_date_filter).transpose()?;
            let before_dt = before.as_deref().map(parse_date_filter).transpose()?;
            if peek {
                cmd_list_peek(
                    &db, source, workspace, limit, after_dt, before_dt, peek_chars,
                )
                .await
            } else {
                cmd_list(
                    &db, source, workspace, limit, after_dt, before_dt, all, cli.json,
                )
                .await
            }
        }
        Command::Read {
            id,
            input,
            remote,
            options,
        } => {
            let request = read_input::<read_cli::ReadInput>(input)?;
            let (id, options) = if let Some(r) = request {
                (r.id, r.options)
            } else {
                (
                    id.ok_or_else(|| anyhow::anyhow!("Provide a conversation ID or --input"))?,
                    options.into(),
                )
            };
            let page = if let Some(name) = remote {
                let peer = config
                    .remotes
                    .iter()
                    .find(|r| r.name == name && r.enabled)
                    .ok_or_else(|| anyhow::anyhow!("Unknown remote {name}"))?;
                hstry_core::remote::read_remote(peer, &id, &options).await?
            } else {
                let db = Database::open(&config.database).await?;
                let conv = resolve_conversation_by_id(&db, &id).await?;
                db.read_page(conv.id, options).await?
            };
            println!("{}", page.to_wire()?);
            Ok(())
        }
        Command::Show {
            id,
            input,
            message_idx,
            full,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let input = read_input::<ShowInput>(input)?;
            let id = input
                .map(|v| v.id)
                .or(id)
                .ok_or_else(|| anyhow::anyhow!("Provide a conversation ID or --input"))?;
            if full {
                cmd_show(&db, &id, cli.json, message_idx).await
            } else {
                let conv = resolve_conversation_by_id(&db, &id).await?;
                let page = db
                    .read_page(
                        conv.id,
                        hstry_core::read::ReadOptions {
                            message_idx,
                            ..Default::default()
                        },
                    )
                    .await?;
                println!("{}", page.to_wire()?);
                Ok(())
            }
        }
        Command::Peek { id, chars } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_peek(&db, &id, chars, cli.json).await
        }
        Command::Ui { port, no_open } => api::cmd_ui(&config_path, port, !no_open),
        Command::Pick {
            query,
            copy,
            print,
            id_only,
            path,
            open,
            export,
            no_pick,
            source,
            workspace,
            after,
            before,
            limit,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runner = Runtime::parse(&config.js_runtime)
                .map(|runtime| AdapterRunner::new(runtime, config.adapter_paths.clone()));
            cmd_pick(
                &db,
                runner.as_ref(),
                &config,
                PickArgs {
                    query,
                    copy,
                    print,
                    id_only,
                    path,
                    open,
                    export,
                    no_pick,
                    source,
                    workspace,
                    after,
                    before,
                    limit,
                },
                cli.json,
            )
            .await
        }
        Command::Remove { id, yes, dry_run } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_remove(&db, &id, yes, dry_run, cli.json).await
        }
        Command::Source { command } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_source(&db, &runner, command, cli.json).await
        }
        Command::Adapters { command } => {
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_adapters(&runner, &config, &config_path, command, cli.json)
        }
        Command::Service { command } => match command {
            ServiceCommand::Status => {
                let status = service::get_service_status(&config_path)?;
                if cli.json {
                    emit_json(JsonResponse {
                        ok: true,
                        result: Some(status),
                        error: None,
                    })
                } else {
                    service::cmd_service(&config_path, ServiceCommand::Status).await
                }
            }
            ServiceCommand::Run => service::cmd_service(&config_path, ServiceCommand::Run).await,
            other => {
                service::cmd_service(&config_path, other).await?;
                if cli.json {
                    let status = service::get_service_status(&config_path)?;
                    emit_json(JsonResponse {
                        ok: true,
                        result: Some(status),
                        error: None,
                    })
                } else {
                    Ok(())
                }
            }
        },
        Command::Api { command } => match command {
            ApiCommand::Status => {
                let status = api::get_api_status(&config_path)?;
                if cli.json {
                    emit_json(JsonResponse {
                        ok: true,
                        result: Some(status),
                        error: None,
                    })
                } else {
                    api::cmd_api(&config_path, ApiCommand::Status).await
                }
            }
            ApiCommand::Run => api::cmd_api(&config_path, ApiCommand::Run).await,
            other => {
                api::cmd_api(&config_path, other).await?;
                if cli.json {
                    let status = api::get_api_status(&config_path)?;
                    emit_json(JsonResponse {
                        ok: true,
                        result: Some(status),
                        error: None,
                    })
                } else {
                    Ok(())
                }
            }
        },
        Command::Scan => {
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_scan(&runner, &config, cli.json).await
        }
        Command::Quickstart => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_quickstart(&db, &runner, &config, &config_path, cli.json).await
        }
        Command::Export {
            format,
            conversations,
            source,
            workspace,
            role,
            output,
            session_files,
            pretty,
        } => {
            adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_export(
                &db,
                &runner,
                &format,
                &conversations,
                source,
                workspace,
                role,
                output,
                session_files,
                pretty,
                cli.json,
            )
            .await
        }
        Command::Resume {
            id,
            search,
            agent,
            source,
            workspace,
            after,
            before,
            limit,
            dry_run,
            allow_unverified,
            pick,
            decide,
        } => {
            adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_resume(
                &db,
                &runner,
                &config,
                id,
                search,
                agent,
                source,
                workspace,
                after,
                before,
                limit,
                dry_run,
                allow_unverified,
                pick,
                decide,
                cli.json,
            )
            .await
        }
        Command::Stats => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_stats(&db, cli.json).await
        }
        Command::Dedup { dry_run, source } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_dedup(&db, dry_run, source, cli.json).await
        }
        Command::Mmry { command } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_mmry(&db, command, cli.json).await
        }
        Command::Remote { command } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_remote(&db, &config, &config_path, command, cli.json).await
        }
        Command::Web { command } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            cmd_web(&db, &config, &config_path, command, cli.json).await
        }
        Command::Skill { command } => skill::run(command),
        Command::Config { command } => cmd_config(&config, &config_path, command, cli.json),
        Command::Reseed {
            source,
            dedup,
            no_index,
            no_bulk,
            dry_run,
            drop_source,
        } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_reseed(
                &db,
                &runner,
                &source,
                dedup,
                !no_index,
                !no_bulk,
                dry_run,
                drop_source,
                cli.json,
            )
            .await
        }
        Command::Verify { source, repair } => {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, &config);
            let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
                anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
            })?;
            let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());
            cmd_verify(&db, &runner, source, repair, cli.json).await
        }
    }
}

/// Ensure sources from config file are in the database.
///
/// trx-gzfh: New sources declared in `config.toml` are validated through
/// the source-registration chokepoint before they hit the database, so a
/// hand-edited config can't introduce a duplicate / sub-path / cross-
/// harness source. Updates to *already-registered* sources (path or
/// adapter changes) are validated against the rest of the source set as
/// well. Bad rows in config cause `ensure_config_sources` to fail loudly
/// rather than silently registering a spurious source.
async fn ensure_config_sources(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
) -> Result<()> {
    let canonical_roots = resolve_canonical_roots(runner).await;

    for source in &config.sources {
        let existing = db.get_source(&source.id).await?;
        let expanded_path = hstry_core::Config::expand_path(&source.path);
        let normalized_path = expanded_path
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();

        // The validator inspects the *current* sources table excluding
        // any row we are about to update. Without this filter, every
        // legitimate update would trip Rule 1 (duplicate path).
        let others: Vec<Source> = db
            .list_sources()
            .await?
            .into_iter()
            .filter(|s| s.id != source.id)
            .collect();

        let entry = match existing {
            Some(mut entry) => {
                let existing_normalized = entry
                    .path
                    .as_deref()
                    .map(|p| p.trim_end_matches('/').to_string())
                    .unwrap_or_default();
                let adapter_changed = entry.adapter != source.adapter;
                let path_changed = existing_normalized != normalized_path;

                if adapter_changed || path_changed {
                    // Re-validate against the invariant before mutating.
                    let validated = hstry_core::source_registry::validate_new_source(
                        &source.adapter,
                        &normalized_path,
                        source.id.clone(),
                        entry.config.clone(),
                        &canonical_roots,
                        &others,
                        |p| p.is_dir(),
                    )
                    .map_err(|e| {
                        anyhow::anyhow!("config source '{id}' rejected: {e}", id = source.id)
                    })?;
                    entry.adapter = validated.adapter;
                    entry.path = validated.path;
                    entry.last_sync_at = None;
                    if let serde_json::Value::Object(mut cfg) = entry.config.clone() {
                        cfg.remove("cursor");
                        entry.config = serde_json::Value::Object(cfg);
                    }
                }
                entry
            }
            None => hstry_core::source_registry::validate_new_source(
                &source.adapter,
                &normalized_path,
                source.id.clone(),
                serde_json::Value::Object(serde_json::Map::default()),
                &canonical_roots,
                &others,
                |p| p.is_dir(),
            )
            .map_err(|e| anyhow::anyhow!("config source '{id}' rejected: {e}", id = source.id))?,
        };
        db.upsert_source(&entry).await?;
    }
    Ok(())
}

fn default_sync_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|value| value.get().min(4))
        .unwrap_or(4)
}

/// Per-source result captured during a concurrent sync so the final summary can
/// be rendered in a stable, grouped order instead of interleaved line-by-line.
enum SyncOutcome {
    Synced {
        id: String,
        adapter: String,
        conversations: usize,
        messages: usize,
    },
    UpToDate,
    Failed {
        id: String,
        adapter: String,
        message: String,
    },
}

async fn sync_sources(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    source_filter: Option<String>,
    parallel: Option<usize>,
    print: bool,
) -> Result<Vec<sync::SyncStats>> {
    adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;

    // Ensure sources from config are in the database
    ensure_config_sources(db, runner, config).await?;

    let sources = db.list_sources().await?;

    if sources.is_empty() {
        if print {
            println!("No sources configured. Use 'hstry source add <path>' to add a source.");
        }
        return Ok(Vec::new());
    }

    let mut sources_to_sync = Vec::new();
    let mut disabled = 0usize;
    for source in sources {
        if let Some(ref filter) = source_filter
            && &source.id != filter
        {
            continue;
        }

        if !config.adapter_enabled(&source.adapter) {
            disabled += 1;
            continue;
        }

        sources_to_sync.push(source);
    }

    if sources_to_sync.is_empty() {
        if print && disabled > 0 {
            println!(
                "{}",
                console::style(format!("{disabled} adapter(s) disabled in config")).dim()
            );
        }
        return Ok(Vec::new());
    }

    let total = sources_to_sync.len();
    let parallelism = parallel.unwrap_or_else(default_sync_parallelism).max(1);
    let parallelism = parallelism.min(total.max(1));
    let stats = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let outcomes = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let pb = if print {
        let bar = indicatif::ProgressBar::new_spinner();
        bar.set_style(
            indicatif::ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap_or_else(|_| indicatif::ProgressStyle::default_spinner()),
        );
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar.set_message(format!("Syncing 0/{total} sources..."));
        Some(bar)
    } else {
        None
    };

    stream::iter(sources_to_sync)
        .for_each_concurrent(parallelism, |mut source| {
            let stats = Arc::clone(&stats);
            let outcomes = Arc::clone(&outcomes);
            let done = Arc::clone(&done);
            let pb = pb.clone();
            async move {
                let outcome = sync_one_source(db, runner, &mut source, &stats).await;

                let mut outcomes = outcomes.lock().await;
                outcomes.push(outcome);
                if let Some(bar) = pb.as_ref() {
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    bar.set_message(format!("Syncing {n}/{total} sources..."));
                }
            }
        })
        .await;

    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    if print {
        let outcomes = outcomes.lock().await;
        print_sync_summary(&outcomes, disabled);
    }

    Ok(stats.lock().await.clone())
}

/// Sync a single source, resetting a stale cursor when the source has no
/// surviving conversations. Pushes successful stats onto the shared accumulator
/// and returns the outcome for the end-of-run summary.
async fn sync_one_source(
    db: &Database,
    runner: &AdapterRunner,
    source: &mut Source,
    stats: &Arc<tokio::sync::Mutex<Vec<sync::SyncStats>>>,
) -> SyncOutcome {
    if source.last_sync_at.is_some() {
        match db.count_source_data(&source.id).await {
            Ok((0, _)) => {
                source.last_sync_at = None;
                if let serde_json::Value::Object(mut config) = source.config.clone() {
                    config.remove("cursor");
                    source.config = serde_json::Value::Object(config);
                }
            }
            Ok(_) => {}
            Err(err) => {
                return SyncOutcome::Failed {
                    id: source.id.clone(),
                    adapter: source.adapter.clone(),
                    message: err.to_string(),
                };
            }
        }
    }

    match sync::sync_source(db, runner, source).await {
        Ok(result) => {
            if result.conversations > 0 {
                let outcome = SyncOutcome::Synced {
                    id: source.id.clone(),
                    adapter: source.adapter.clone(),
                    conversations: result.conversations,
                    messages: result.messages,
                };
                stats.lock().await.push(result);
                outcome
            } else {
                stats.lock().await.push(result);
                SyncOutcome::UpToDate
            }
        }
        Err(err) => SyncOutcome::Failed {
            id: source.id.clone(),
            adapter: source.adapter.clone(),
            message: err.to_string(),
        },
    }
}

/// Render the grouped, color-styled sync summary: failures first (so they're
/// not lost in scrollback), then newly synced sources, then a single collapsed
/// line for everything that was already up to date.
fn print_sync_summary(outcomes: &[SyncOutcome], disabled: usize) {
    let mut up_to_date = 0usize;
    let mut synced = 0usize;
    let mut total_conversations = 0usize;
    let mut failed = 0usize;

    for outcome in outcomes {
        if let SyncOutcome::Failed {
            id,
            adapter,
            message,
        } = outcome
        {
            failed += 1;
            eprintln!(
                "{} {} {}",
                console::style("✗").red().bold(),
                console::style(format!("{id} ({adapter})")).bold(),
                console::style(message).red()
            );
        }
    }

    for outcome in outcomes {
        if let SyncOutcome::Synced {
            id,
            adapter,
            conversations,
            messages,
        } = outcome
        {
            synced += 1;
            total_conversations += conversations;
            println!(
                "{} {} {}",
                console::style("✓").green().bold(),
                console::style(format!("{id} ({adapter})")).bold(),
                console::style(format!(
                    "{conversations} conversations, {messages} messages"
                ))
                .dim()
            );
        } else if matches!(outcome, SyncOutcome::UpToDate) {
            up_to_date += 1;
        }
    }

    let mut notes = Vec::new();
    if up_to_date > 0 {
        notes.push(format!("{up_to_date} up to date"));
    }
    if disabled > 0 {
        notes.push(format!("{disabled} disabled"));
    }
    if !notes.is_empty() {
        println!("{}", console::style(notes.join(", ")).dim());
    }

    let summary = if synced > 0 {
        format!("Synced {total_conversations} conversations across {synced} source(s)")
    } else if failed > 0 {
        "No conversations synced".to_string()
    } else {
        "Everything up to date".to_string()
    };
    println!("{}", console::style(summary).bold());
}

async fn cmd_sync(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    source_filter: Option<String>,
    parallel: Option<usize>,
    json: bool,
) -> Result<()> {
    let stats = sync_sources(db, runner, config, source_filter, parallel, !json).await?;

    if json {
        let total_sources = stats.len();
        let total_conversations = stats.iter().map(|s| s.conversations).sum();
        let total_messages = stats.iter().map(|s| s.messages).sum();
        return emit_json(JsonResponse {
            ok: true,
            result: Some(SyncSummary {
                sources: stats,
                total_sources,
                total_conversations,
                total_messages,
            }),
            error: None,
        });
    }

    Ok(())
}

#[derive(Debug, Serialize)]
struct ImportResult {
    adapter: String,
    confidence: f32,
    source_id: String,
    conversations: usize,
    messages: usize,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct DetectionResult {
    adapter: String,
    confidence: f32,
}

async fn cmd_import(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    path: PathBuf,
    adapter: Option<String>,
    source_id: Option<String>,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let path_str = path.to_string_lossy().to_string();
    let expanded = Config::expand_path(&path_str);

    if !expanded.exists() {
        if json {
            return emit_json(JsonResponse::<()> {
                ok: false,
                result: None,
                error: Some(format!("Path not found: {path}", path = expanded.display())),
            });
        }
        anyhow::bail!("Path not found: {path}", path = expanded.display());
    }

    // Detect or use specified adapter
    let (adapter_name, confidence) = if let Some(name) = adapter {
        // Verify adapter exists
        if runner.find_adapter(&name).is_none() {
            if json {
                return emit_json(JsonResponse::<()> {
                    ok: false,
                    result: None,
                    error: Some(format!("Adapter '{name}' not found")),
                });
            }
            anyhow::bail!("Adapter '{name}' not found");
        }
        (name, 1.0f32)
    } else {
        // Auto-detect adapter
        if !json {
            println!("Detecting format for {path}...", path = expanded.display());
        }

        let mut best_match: Option<(String, f32)> = None;
        let mut all_matches: Vec<DetectionResult> = Vec::new();

        for adapter_name in runner.list_adapters() {
            if !config.adapter_enabled(&adapter_name) {
                continue;
            }

            if let Some(adapter_path) = runner.find_adapter(&adapter_name)
                && let Ok(Some(conf)) = runner
                    .detect(&adapter_path, &expanded.to_string_lossy())
                    .await
                && conf > 0.3
            {
                all_matches.push(DetectionResult {
                    adapter: adapter_name.clone(),
                    confidence: conf,
                });

                if best_match
                    .as_ref()
                    .is_none_or(|(_, best_conf)| conf > *best_conf)
                {
                    best_match = Some((adapter_name, conf));
                }
            }
        }

        // Sort by confidence descending
        all_matches.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if !json && all_matches.len() > 1 {
            println!("Detected formats:");
            for m in &all_matches {
                println!(
                    "  {adapter} ({confidence:.0}%)",
                    adapter = m.adapter,
                    confidence = m.confidence * 100.0
                );
            }
        }

        if let Some((name, conf)) = best_match {
            if !json {
                println!(
                    "Using adapter: {name} (confidence: {confidence:.0}%)",
                    confidence = conf * 100.0
                );
            }
            (name, conf)
        } else {
            if json {
                return emit_json(JsonResponse::<()> {
                    ok: false,
                    result: None,
                    error: Some("Could not detect format. Use --adapter to specify.".to_string()),
                });
            }
            anyhow::bail!(
                "Could not detect format for {path}. Use --adapter to specify.",
                path = expanded.display()
            );
        }
    };

    let Some(adapter_path) = runner.find_adapter(&adapter_name) else {
        anyhow::bail!("Adapter '{adapter_name}' not found");
    };

    let normalized_source_path = expanded.to_string_lossy().trim_end_matches('/').to_string();
    let source_id = if let Some(source_id) = source_id {
        source_id
    } else if let Some(existing) = db
        .get_source_by_adapter_path(&adapter_name, &normalized_source_path)
        .await?
    {
        existing.id
    } else {
        adapter_name.clone()
    };

    // Parse conversations
    let parse_opts = hstry_runtime::runner::ParseOptions {
        since: None,
        limit: None,
        include_tools: true,
        include_attachments: true,
        cursor: None,
        batch_size: None,
    };

    let conversations = runner
        .parse(&adapter_path, &expanded.to_string_lossy(), parse_opts)
        .await?;

    if conversations.is_empty() {
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(ImportResult {
                    adapter: adapter_name,
                    confidence,
                    source_id,
                    conversations: 0,
                    messages: 0,
                    dry_run,
                }),
                error: None,
            });
        }
        println!("No conversations found.");
        return Ok(());
    }

    let conv_count = conversations.len();
    let msg_count: usize = conversations.iter().map(|c| c.messages.len()).sum();

    if dry_run {
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(ImportResult {
                    adapter: adapter_name,
                    confidence,
                    source_id,
                    conversations: conv_count,
                    messages: msg_count,
                    dry_run: true,
                }),
                error: None,
            });
        }
        println!("Dry run: would import {conv_count} conversations ({msg_count} messages)");
        for conv in &conversations {
            let title = conv.title.as_deref().unwrap_or("Untitled");
            let msg_cnt = conv.messages.len();
            println!("  - {title} ({msg_cnt} messages)");
        }
        return Ok(());
    }

    // trx-gzfh: route through the source-registration chokepoint so
    // import cannot create spurious sources (e.g. a path inside another
    // harness's tree, a duplicate of an existing source). Idempotent for an
    // already-registered source. An explicit import of a detected file
    // (chat export, harness database) uses content-import semantics: the
    // operator chose the path, so file and canonical-root rules do not apply.
    let canonical_roots = resolve_canonical_roots(runner).await;
    let existing_sources = db.list_sources().await?;
    let registration = |enforce_location: bool| {
        if enforce_location {
            hstry_core::source_registry::validate_new_source(
                &adapter_name,
                &normalized_source_path,
                source_id.clone(),
                serde_json::json!({}),
                &canonical_roots,
                &existing_sources,
                |p| p.is_dir(),
            )
        } else {
            hstry_core::source_registry::validate_content_import(
                &adapter_name,
                &normalized_source_path,
                source_id.clone(),
                serde_json::json!({}),
                &canonical_roots,
                &existing_sources,
                |p| p.is_dir(),
            )
        }
    };
    let source = match registration(expanded.is_dir()) {
        Ok(s) => s,
        Err(e) => {
            if json {
                return emit_json(JsonResponse::<()> {
                    ok: false,
                    result: None,
                    error: Some(e.to_string()),
                });
            }
            anyhow::bail!("{e}");
        }
    };
    db.upsert_source(&source).await?;

    // Import conversations
    if !json {
        println!("Importing {conv_count} conversations...");
    }

    let mut imported_convs = 0usize;
    let mut imported_msgs = 0usize;

    for conv in conversations {
        let mut conv_id = uuid::Uuid::new_v4();
        if let Some(external_id) = conv.external_id.as_deref()
            && let Some(existing) = db.get_conversation_id(&source_id, external_id).await?
        {
            conv_id = existing;
        }

        let hstry_conv = hstry_core::models::Conversation {
            id: conv_id,
            source_id: source_id.clone(),
            external_id: conv.external_id,
            readable_id: conv.readable_id,
            platform_id: None,
            title: conv.title,
            created_at: chrono::DateTime::from_timestamp_millis(conv.created_at)
                .unwrap_or_default()
                .with_timezone(&chrono::Utc),
            updated_at: conv.updated_at.and_then(|ts| {
                chrono::DateTime::from_timestamp_millis(ts).map(|dt| dt.with_timezone(&chrono::Utc))
            }),
            model: conv.model,
            provider: conv.provider,
            workspace: conv.workspace,
            tokens_in: conv.tokens_in,
            tokens_out: conv.tokens_out,
            cost_usd: conv.cost_usd,
            metadata: conv
                .metadata
                .map(|m| serde_json::to_value(m).unwrap_or_default())
                .unwrap_or_default(),
            harness: None,
            version: 0,
            message_count: 0,
            parent_conversation_id: None,
            parent_message_idx: conv.parent_message_idx,
            fork_type: conv.fork_type,
        };

        db.upsert_conversation(&hstry_conv).await?;

        for (idx, msg) in conv.messages.iter().enumerate() {
            let Ok(idx) = i32::try_from(idx) else {
                continue;
            };
            let parts_json = msg.parts.clone().unwrap_or_else(|| serde_json::json!([]));
            let role_str = msg.role.as_str();
            // Stable, content-addressable id (trx-hjjw.4) so re-imports of
            // the same source produce idempotent rows.
            let source_message_id = msg
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("sourceMessageId"))
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty());
            let stable_id = hstry_core::stable_message_id(
                &source_id,
                hstry_conv.external_id.as_deref(),
                idx,
                role_str,
                &msg.content,
                source_message_id,
            );
            let hstry_msg = hstry_core::models::Message {
                id: stable_id,
                conversation_id: hstry_conv.id,
                idx,
                role: hstry_core::models::MessageRole::from(role_str),
                content: msg.content.clone(),
                parts_json,
                created_at: msg.created_at.and_then(|ts| {
                    chrono::DateTime::from_timestamp_millis(ts)
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                }),
                model: msg.model.clone(),
                tokens: msg.tokens,
                cost_usd: msg.cost_usd,
                metadata: msg
                    .metadata
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
                sender: None,
                provider: None,
                harness: None,
                client_id: source_message_id.map(str::to_owned),
            };
            db.insert_message(&hstry_msg).await?;
            imported_msgs += 1;
        }

        imported_convs += 1;
    }

    // Update source last_sync_at
    let mut updated_source = source;
    updated_source.last_sync_at = Some(chrono::Utc::now());
    db.upsert_source(&updated_source).await?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(ImportResult {
                adapter: adapter_name,
                confidence,
                source_id,
                conversations: imported_convs,
                messages: imported_msgs,
                dry_run: false,
            }),
            error: None,
        });
    }

    println!(
        "Imported {imported_convs} conversations ({imported_msgs} messages) into source '{source_id}'"
    );
    Ok(())
}

async fn cmd_search_fast(
    config: &Config,
    query: &str,
    limit: i64,
    source: Option<String>,
    workspace: Option<String>,
    mode: SearchModeArg,
    scope: SearchScopeArg,
    remotes: Vec<String>,
    roles: Vec<SearchRoleArg>,
    no_tools: bool,
    dedup: bool,
    include_system: bool,
    after: Option<String>,
    before: Option<String>,
    model: Option<String>,
    harness_filter: Option<String>,
    tag: Option<String>,
    compact: bool,
    json: bool,
    budget: hstry_core::recall::Budget,
    raw: bool,
    offset: i64,
    trace_file: Option<PathBuf>,
) -> Result<()> {
    let started = std::time::Instant::now();
    budget.validate()?;
    if !(1..=1000).contains(&limit) || offset < 0 {
        anyhow::bail!("limit must be 1..1000 and offset nonnegative");
    }
    let scope = if !remotes.is_empty() && scope == SearchScopeArg::Local {
        SearchScopeArg::Remote
    } else {
        scope
    };
    if offset > 0
        && scope != SearchScopeArg::Local
        && !(scope == SearchScopeArg::Remote && remotes.len() == 1)
    {
        anyhow::bail!(
            "Pagination requires a local search or one named --remote; page each store separately"
        );
    }
    // Parse date strings into DateTime<Utc>
    let after_dt = after.as_deref().map(parse_date_filter).transpose()?;
    let before_dt = before.as_deref().map(parse_date_filter).transpose()?;

    let include_system = include_system || roles.iter().any(|r| matches!(r, SearchRoleArg::System));
    // Filter before retrieval limits and fallback decisions, including multiple requested roles.
    let db_role = if !roles.is_empty() {
        Some(
            roles
                .iter()
                .filter(|r| !no_tools || !matches!(r, SearchRoleArg::Tool))
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
    } else if no_tools || !include_system {
        Some(
            ["user", "assistant", "system", "tool", "other"]
                .into_iter()
                .filter(|r| (include_system || *r != "system") && (!no_tools || *r != "tool"))
                .collect::<Vec<_>>()
                .join(","),
        )
    } else {
        None
    };

    // Request more results than needed if we're filtering, to ensure we get enough after filtering
    let has_filters = !include_system || !roles.is_empty() || no_tools || dedup;
    let fetch_limit = if has_filters {
        (limit * 4).min(1000)
    } else {
        limit
    };
    let opts = hstry_core::db::SearchOptions {
        visibility: hstry_core::privacy::current_caller(),
        source_id: source,
        workspace,
        limit: Some(fetch_limit),
        offset: Some(offset),
        mode: mode.into(),
        after: after_dt,
        before: before_dt,
        role: db_role,
        model,
        harness: harness_filter,
        tag,
    };
    let mut report = hstry_core::recall::SearchReport::default();

    if scope != SearchScopeArg::Remote {
        let service_expected = std::env::var("HSTRY_NO_SERVICE").is_err()
            && config.service.enabled
            && config.service.search_api;

        let local = if service_expected {
            if let Some(results) =
                hstry_core::service::try_service_search_report(query, &opts).await?
            {
                results
            } else {
                let db = Database::open(&config.database).await?;
                apply_storage_config(&db, config);
                let mut results = db.search_report(query, opts.clone()).await?;
                results.warnings.push(
                    "Search service unavailable; fell back to local snapshot search. Run `hstry service start` for faster search."
                        .into(),
                );
                results
            }
        } else if let Some(results) = try_api_search(query, &opts, mode).await? {
            results
        } else {
            let db = Database::open(&config.database).await?;
            apply_storage_config(&db, config);
            db.search_report(query, opts.clone()).await?
        };
        report = local;
    }

    if scope != SearchScopeArg::Local {
        let remote_list = if remotes.is_empty() {
            config.remotes.clone()
        } else {
            config
                .remotes
                .iter()
                .filter(|remote| remotes.contains(&remote.name))
                .cloned()
                .collect()
        };

        for name in &remotes {
            if !remote_list.iter().any(|r| r.enabled && r.name == *name) {
                anyhow::bail!("Unknown or disabled remote: {name}");
            }
        }
        if !remote_list.iter().any(|r| r.enabled) {
            anyhow::bail!("No enabled remotes to search");
        }
        let remote = hstry_core::remote::search_remotes(&remote_list, query, &opts).await?;
        if scope == SearchScopeArg::Remote {
            report.filters = remote.filters;
        }
        report.hits.extend(remote.hits);
        report.stores.extend(remote.stores);
        report.attempts.extend(remote.attempts);
        report.warnings.extend(remote.warnings);
        report.has_more |= remote.has_more;
    }
    report.scope = match scope {
        SearchScopeArg::Local => "local_snapshot".into(),
        SearchScopeArg::Remote if remotes.len() == 1 => format!("remote:{}", remotes[0]),
        SearchScopeArg::Remote => "remote".into(),
        SearchScopeArg::All => "local_snapshot_and_remote".into(),
    };
    report.offset = offset;
    if scope != SearchScopeArg::Local && !(scope == SearchScopeArg::Remote && remotes.len() == 1) {
        report
            .warnings
            .push("Multi-store discovery: narrow to local or one named remote to paginate".into());
    }
    report.available_remotes = config
        .remotes
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.name.clone())
        .collect();
    let mut messages = std::mem::take(&mut report.hits);
    // Core results are best-first (BM25 is negative); preserve conversation-aware ranking.

    // Filter out system context (AGENTS.md, etc.) unless explicitly requested
    if !include_system {
        messages.retain(|hit| hit.role != MessageRole::System);
        report.filters["exclude_system"] = serde_json::json!(true);
    }

    // Filter out tool messages if requested
    if no_tools {
        messages.retain(|hit| hit.role != MessageRole::Tool);
    }

    // Filter by role if specified
    if !roles.is_empty() {
        messages.retain(|hit| {
            roles.iter().any(|r| match r {
                SearchRoleArg::User => hit.role == MessageRole::User,
                SearchRoleArg::Assistant => hit.role == MessageRole::Assistant,
                SearchRoleArg::System => hit.role == MessageRole::System,
                SearchRoleArg::Tool => hit.role == MessageRole::Tool,
            })
        });
    }

    // Deduplicate by external_id (real session identifier) if requested
    if dedup {
        let mut seen = std::collections::HashSet::new();
        messages.retain(|hit| {
            // Use external_id if available, otherwise conversation_id
            let key = hit
                .external_id
                .clone()
                .unwrap_or_else(|| hit.conversation_id.to_string());
            seen.insert(key)
        });
    }

    // Group by external_id if compact mode is enabled
    if compact {
        use std::collections::BTreeMap;

        // Group by a unique key: prefer external_id, fall back to conversation_id
        // This ensures sessions that exist in multiple sources are grouped together
        let mut grouped: BTreeMap<String, (usize, hstry_core::models::SearchHit)> = BTreeMap::new();

        for hit in &messages {
            // Use external_id if available, otherwise conversation_id
            let key = hit
                .external_id
                .clone()
                .unwrap_or_else(|| hit.conversation_id.to_string());

            let entry = grouped.entry(key).or_insert((0, hit.clone()));
            entry.0 += 1; // increment occurrence count
            // Lower BM25 is better.
            if hit.score < entry.1.score {
                entry.1 = hit.clone();
            }
        }

        // Convert back to vector with occurrence counts set
        messages = grouped
            .into_values()
            .map(|(count, mut hit)| {
                hit.occurrences = Some(count as i32);
                hit
            })
            .collect();

        // Re-sort by score after grouping
        messages.sort_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    // Apply the original limit after filtering
    let truncate_to = usize::try_from(limit.max(0)).unwrap_or(usize::MAX);
    report.has_more |= messages.len() > truncate_to;
    messages.truncate(truncate_to);
    if let Some(path) = trace_file {
        let value = serde_json::json!({"version":1,"elapsed_ms":started.elapsed().as_millis(),"attempts":report.attempts,"returned_hits":messages.len(),"store_count":report.stores.len(),"warning_count":report.warnings.len(),"has_more":report.has_more,"ranks":messages.iter().enumerate().map(|(i,h)|serde_json::json!({"rank":i+1,"score":h.score,"role":h.role})).collect::<Vec<_>>()});
        let mut file = tempfile::NamedTempFile::new_in(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        serde_json::to_writer(file.as_file_mut(), &value)?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
    }

    if json {
        report.hits = messages;
        let envelope = hstry_core::recall::project(&report, budget, raw)?;
        println!("{envelope}");
        return Ok(());
    }
    eprintln!(
        "Searched {} via {}; completeness is snapshot-only (not proof of global absence).",
        report.scope,
        report.attempts.join(" → ")
    );

    if compact {
        pretty::print_search_results_compact(&messages);
    } else {
        pretty::print_search_results(&messages);
    }
    Ok(())
}

/// Detect if content is system context (AGENTS.md, etc.) that should be hidden by default.
fn is_system_context(content: &str) -> bool {
    // Strong markers - if any of these are present, it's system context
    let strong_markers = [
        "# AGENTS.md",
        "# Agent Configuration",
        "<available_skills>",
        "Guidance for coding agents",
        "<SYSTEM_PROMPT>",
        "</SYSTEM_PROMPT>",
    ];

    for marker in &strong_markers {
        if content.contains(marker) {
            return true;
        }
    }

    // Check for AGENTS.md file path pattern
    if content.contains("AGENTS.md") && content.contains("instructions") {
        return true;
    }

    false
}

#[derive(Serialize)]
struct SearchApiQuery<'a> {
    query: &'a str,
    limit: Option<i64>,
    offset: Option<i64>,
    source: Option<&'a str>,
    workspace: Option<&'a str>,
    mode: SearchModeArg,
    raw: bool,
    after: Option<String>,
    before: Option<String>,
    role: Option<&'a str>,
    model: Option<&'a str>,
    harness: Option<&'a str>,
    tag: Option<&'a str>,
}

async fn try_api_search(
    query: &str,
    opts: &hstry_core::db::SearchOptions,
    mode: SearchModeArg,
) -> Result<Option<hstry_core::recall::SearchReport>> {
    if std::env::var("HSTRY_NO_API").is_ok() {
        return Ok(None);
    }

    let api_url =
        std::env::var("HSTRY_API_URL").unwrap_or_else(|_| "http://127.0.0.1:41770".to_string());
    let url = format!("{base}/search", base = api_url.trim_end_matches('/'));

    let query_params = SearchApiQuery {
        query,
        limit: opts.limit,
        offset: opts.offset,
        source: opts.source_id.as_deref(),
        workspace: opts.workspace.as_deref(),
        mode,
        raw: true,
        after: opts.after.map(|d| d.to_rfc3339()),
        before: opts.before.map(|d| d.to_rfc3339()),
        role: opts.role.as_deref(),
        model: opts.model.as_deref(),
        harness: opts.harness.as_deref(),
        tag: opts.tag.as_deref(),
    };

    let client = reqwest::Client::new();
    let Ok(response) = client.get(url).query(&query_params).send().await else {
        return Ok(None);
    };

    if !response.status().is_success() {
        return Ok(None);
    }

    // Port 3000 is a popular default (Vite, Next, Rails...). Anything that does not
    // answer with the hstry JSON envelope is some other program: fall back to local.
    let is_json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("json"));
    if !is_json {
        return Ok(None);
    }
    let body = response.text().await?;
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Ok(None);
    };
    if !envelope.is_object() || envelope.get("result").is_none() {
        return Ok(None);
    }
    let report = serde_json::from_value(envelope["result"].clone()).map_err(|_| {
        anyhow::anyhow!("Search API predates recall protocol; upgrade it or set HSTRY_NO_API=1")
    })?;
    Ok(Some(report))
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum SearchModeArg {
    Auto,
    Natural,
    Code,
    Exact,
    Needle,
    Regex,
    Recent,
}

impl From<SearchModeArg> for hstry_core::db::SearchMode {
    fn from(value: SearchModeArg) -> Self {
        match value {
            SearchModeArg::Auto => hstry_core::db::SearchMode::Auto,
            SearchModeArg::Natural => hstry_core::db::SearchMode::NaturalLanguage,
            SearchModeArg::Code => hstry_core::db::SearchMode::Code,
            SearchModeArg::Exact => hstry_core::db::SearchMode::Exact,
            SearchModeArg::Needle => hstry_core::db::SearchMode::Needle,
            SearchModeArg::Regex => hstry_core::db::SearchMode::Regex,
            SearchModeArg::Recent => hstry_core::db::SearchMode::Recent,
        }
    }
}

#[derive(
    Debug, Clone, Copy, clap::ValueEnum, serde::Deserialize, serde::Serialize, PartialEq, Eq,
)]
#[serde(rename_all = "lowercase")]
enum SearchScopeArg {
    Local,
    Remote,
    All,
}

#[derive(
    Debug, Clone, Copy, clap::ValueEnum, serde::Deserialize, serde::Serialize, PartialEq, Eq,
)]
#[serde(rename_all = "lowercase")]
enum SearchRoleArg {
    User,
    Assistant,
    System,
    Tool,
}

impl std::fmt::Display for SearchRoleArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SearchRoleArg::User => write!(f, "user"),
            SearchRoleArg::Assistant => write!(f, "assistant"),
            SearchRoleArg::System => write!(f, "system"),
            SearchRoleArg::Tool => write!(f, "tool"),
        }
    }
}

async fn cmd_list(
    db: &Database,
    source: Option<String>,
    workspace: Option<String>,
    limit: i64,
    after: Option<chrono::DateTime<chrono::Utc>>,
    before: Option<chrono::DateTime<chrono::Utc>>,
    include_all: bool,
    json: bool,
) -> Result<()> {
    let previews = hstry_core::listing::list_sessions(
        db,
        hstry_core::listing::ListSessionsOptions {
            list: hstry_core::db::ListConversationsOptions {
                source_id: source,
                workspace: workspace.map(|value| format!("%{value}%")),
                after,
                before,
                limit: Some(limit),
            },
            include_fragments: include_all,
        },
    )
    .await?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(previews),
            error: None,
        });
    }

    let display = previews
        .into_iter()
        .map(|preview| {
            let title = display_title_for_list(
                preview.conversation.title.as_deref(),
                preview.first_user_message.as_deref(),
            );
            pretty::ConversationDisplay {
                id: preview.conversation.id,
                source_id: preview.conversation.source_id,
                workspace: preview.conversation.workspace,
                created_at: preview.conversation.created_at,
                title,
                readable_id: preview.conversation.readable_id,
            }
        })
        .collect::<Vec<_>>();

    pretty::print_conversations(&display);

    Ok(())
}

async fn cmd_list_peek(
    db: &Database,
    source: Option<String>,
    workspace: Option<String>,
    limit: i64,
    after: Option<chrono::DateTime<chrono::Utc>>,
    before: Option<chrono::DateTime<chrono::Utc>>,
    last_assistant_chars: Option<usize>,
) -> Result<()> {
    // Peek bundles always included continuation fragments; keep that.
    let previews = hstry_core::listing::list_sessions(
        db,
        hstry_core::listing::ListSessionsOptions {
            list: hstry_core::db::ListConversationsOptions {
                source_id: source,
                workspace: workspace.map(|value| format!("%{value}%")),
                after,
                before,
                limit: Some(limit),
            },
            include_fragments: true,
        },
    )
    .await?;

    let mut cfg = hstry_core::peek::PeekConfig::default();
    if let Some(n) = last_assistant_chars {
        cfg.last_assistant_chars = n;
    }

    let mut bundles = Vec::with_capacity(previews.len());
    for preview in previews {
        let messages = db.get_messages(preview.conversation.id).await?;
        let bundle = hstry_core::peek::build_peek(&preview.conversation, &messages, &cfg);
        bundles.push(bundle);
    }

    emit_json(JsonResponse {
        ok: true,
        result: Some(bundles),
        error: None,
    })
}

async fn cmd_peek(db: &Database, id: &str, chars: Option<usize>, json: bool) -> Result<()> {
    let conv = resolve_conversation_by_id(db, id).await?;
    let messages = db.get_messages(conv.id).await?;

    let mut cfg = hstry_core::peek::PeekConfig::default();
    if let Some(n) = chars {
        cfg.last_assistant_chars = n;
    }
    let bundle = hstry_core::peek::build_peek(&conv, &messages, &cfg);

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(bundle),
            error: None,
        });
    }

    print_peek_text(&bundle);
    Ok(())
}

fn print_peek_text(b: &hstry_core::peek::PeekBundle) {
    println!("{} [{}]", b.id, b.source);
    if let Some(m) = &b.model {
        println!("Model: {m}");
    }
    println!(
        "Created: {} ({} min, {} msgs)",
        b.created_at.format("%Y-%m-%d %H:%M"),
        b.duration_min,
        b.message_count
    );
    println!(
        "Counts: user={}, assistant={}, tool_calls={}",
        b.counts.user, b.counts.assistant, b.counts.tool_calls
    );
    if !b.tools.is_empty() {
        let tools: Vec<String> = b
            .tools
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect();
        println!("Tools: {}", tools.join(", "));
    }
    if !b.files_touched.is_empty() {
        println!("Files touched:");
        for f in &b.files_touched {
            println!("  {f}");
        }
    }
    if !b.bash_sample.is_empty() {
        println!("Bash sample:");
        for c in &b.bash_sample {
            println!("  $ {c}");
        }
    }
    if let Some(s) = &b.first_user {
        println!("\nFirst user: {s}");
    }
    if let Some(s) = &b.last_user
        && Some(s) != b.first_user.as_ref()
    {
        println!("Last user:  {s}");
    }
    if let Some(s) = &b.last_assistant {
        println!("Last asst:  {s}");
    }
}

async fn cmd_show(db: &Database, id: &str, json: bool, message_idx: Option<i32>) -> Result<()> {
    let conv = resolve_conversation_by_id(db, id).await?;

    let mut messages = db.get_messages(conv.id).await?;
    if let Some(idx) = message_idx {
        messages.retain(|m| m.idx == idx);
        if messages.is_empty() {
            anyhow::bail!("Message index {idx} not found");
        }
    }
    if json {
        let details = hstry_core::models::ConversationWithMessages {
            conversation: conv,
            messages: messages
                .into_iter()
                .map(|message| hstry_core::models::MessageWithExtras {
                    message,
                    tool_calls: Vec::new(),
                    attachments: Vec::new(),
                })
                .collect(),
        };
        return emit_json(JsonResponse {
            ok: true,
            result: Some(details),
            error: None,
        });
    }

    let title = conv.title.as_deref().unwrap_or("(untitled)");
    println!("Title: {title}");
    println!("Created: {created}", created = conv.created_at);
    println!("Source: {source}", source = conv.source_id);
    if let Some(ws) = &conv.workspace {
        println!("Workspace: {ws}");
    }
    println!();

    for msg in messages {
        println!("--- {role} ---", role = msg.role);
        println!("{content}", content = msg.content);
        println!();
    }

    Ok(())
}

async fn cmd_source(
    db: &Database,
    runner: &AdapterRunner,
    command: SourceCommand,
    json: bool,
) -> Result<()> {
    match command {
        SourceCommand::Add {
            path,
            adapter,
            id,
            input,
        } => {
            let input = read_input::<SourceAddInput>(input)?;
            let path_str = input
                .as_ref()
                .map_or_else(|| path.to_string_lossy().to_string(), |v| v.path.clone());
            let (input_adapter, input_id) = input
                .as_ref()
                .map_or((None, None), |v| (v.adapter.clone(), v.id.clone()));
            let adapter = input_adapter.or(adapter);
            let id = input_id.or(id);

            // Auto-detect adapter if not specified
            let adapter_name = if let Some(a) = adapter {
                a
            } else {
                let mut best_adapter = None;
                let mut best_confidence = 0.0f32;

                for adapter_name in runner.list_adapters() {
                    if let Some(adapter_path) = runner.find_adapter(&adapter_name)
                        && let Ok(Some(confidence)) = runner.detect(&adapter_path, &path_str).await
                        && confidence > best_confidence
                    {
                        best_confidence = confidence;
                        best_adapter = Some(adapter_name);
                    }
                }

                best_adapter.ok_or_else(|| {
                    anyhow::anyhow!("Could not auto-detect adapter for path: {path_str}")
                })?
            };

            let source_id = id.unwrap_or_else(|| {
                let uuid = uuid::Uuid::new_v4().to_string();
                let short = uuid.split('-').next().unwrap_or(uuid.as_str());
                format!("{adapter_name}-{short}")
            });

            // trx-gzfh: route through the source-registration chokepoint.
            // This enforces the five invariant rules (no duplicate, no
            // sub-path, no super-path, no file paths, no cross-harness
            // territory) before any source row is created.
            let canonical_roots = resolve_canonical_roots(runner).await;
            let existing = db.list_sources().await?;
            let source = match hstry_core::source_registry::validate_new_source(
                &adapter_name,
                &path_str,
                source_id.clone(),
                serde_json::Value::Object(serde_json::Map::default()),
                &canonical_roots,
                &existing,
                |p| p.is_dir(),
            ) {
                Ok(s) => s,
                Err(e) => {
                    if json {
                        return emit_json(JsonResponse::<()> {
                            ok: false,
                            result: None,
                            error: Some(e.to_string()),
                        });
                    }
                    anyhow::bail!("{e}");
                }
            };

            db.upsert_source(&source).await?;
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(source),
                    error: None,
                });
            }
            println!("Added source: {source_id} ({adapter_name})");
        }
        SourceCommand::List => {
            let sources = db.list_sources().await?;
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(sources),
                    error: None,
                });
            }
            if sources.is_empty() {
                println!("No sources configured.");
            } else {
                for source in sources {
                    let path = source.path.as_deref().unwrap_or("-");
                    println!(
                        "{id} | {adapter} | {path}",
                        id = source.id,
                        adapter = source.adapter
                    );
                }
            }
        }
        SourceCommand::Remove { id, input } => {
            let input = read_input::<SourceRemoveInput>(input)?;
            let id = input.as_ref().map_or(id, |v| v.id.clone());
            db.remove_source(&id).await?;
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({ "id": id })),
                    error: None,
                });
            }
            println!("Removed source: {id}");
        }
        SourceCommand::Cleanup { auto_remove } => {
            let sources = db.list_sources().await?;

            // Group by (adapter, path_normalized)
            use std::collections::HashMap;
            let mut groups: HashMap<(String, String), Vec<hstry_core::models::Source>> =
                HashMap::new();

            for source in &sources {
                let path_normalized = source
                    .path
                    .as_deref()
                    .map(|p| p.trim_end_matches('/'))
                    .unwrap_or("")
                    .to_lowercase();

                groups
                    .entry((source.adapter.clone(), path_normalized))
                    .or_default()
                    .push(source.clone());
            }

            // Find duplicates
            let mut to_remove: Vec<String> = Vec::new();
            let mut total_duplicates = 0usize;

            for ((adapter, path), mut group) in groups {
                if group.len() > 1 {
                    total_duplicates += group.len() - 1;
                    if !json {
                        println!(
                            "Found {n} duplicate sources for {adapter}:{path}",
                            n = group.len(),
                            adapter = adapter,
                            path = path
                        );
                    }

                    // Sort: keep the shortest/most canonical ID (e.g., "pi" over "pi-558c036f")
                    group.sort_by(|a, b| {
                        // Prefer non-generated IDs (shorter, no dashes)
                        let a_score = if a.id.contains('-') { 2 } else { 0 };
                        let b_score = if b.id.contains('-') { 2 } else { 0 };
                        a_score.cmp(&b_score).then(a.id.len().cmp(&b.id.len()))
                    });

                    if !json {
                        println!("  Keeping: {id}", id = group[0].id);
                    }

                    // Keep first, mark rest for removal
                    for source in group.iter().skip(1) {
                        to_remove.push(source.id.clone());
                        if !json {
                            println!(
                                "  Would remove: {id} (path: {path})",
                                id = source.id,
                                path = source.path.as_deref().unwrap_or("-")
                            );
                        }
                    }
                }
            }

            if total_duplicates == 0 {
                if !json {
                    println!("No duplicate sources found.");
                }
                return Ok(());
            }

            if auto_remove {
                if !json {
                    println!(
                        "\nRemoving {count} duplicate sources...",
                        count = to_remove.len()
                    );
                }

                let mut conversations_removed = 0i64;
                let mut messages_removed = 0i64;

                for source_id in &to_remove {
                    // Get counts before removing
                    let (conv_count, msg_count) =
                        db.count_source_data(source_id).await.unwrap_or((0, 0));

                    conversations_removed += conv_count;
                    messages_removed += msg_count;

                    db.remove_source(source_id).await?;
                }

                if !json {
                    println!(
                        "Removed {sources} sources, {convs} conversations, {msgs} messages",
                        sources = to_remove.len(),
                        convs = conversations_removed,
                        msgs = messages_removed
                    );
                } else {
                    return emit_json(JsonResponse {
                        ok: true,
                        result: Some(serde_json::json!({
                            "removed_sources": to_remove.len(),
                            "removed_conversations": conversations_removed,
                            "removed_messages": messages_removed,
                            "source_ids": to_remove,
                        })),
                        error: None,
                    });
                }
            } else if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "duplicate_count": total_duplicates,
                        "source_ids": to_remove,
                    })),
                    error: None,
                });
            }
        }
    }
    Ok(())
}

fn cmd_adapters(
    runner: &AdapterRunner,
    config: &Config,
    config_path: &Path,
    command: Option<AdapterCommand>,
    json: bool,
) -> Result<()> {
    let mut config = config.clone();
    match command.unwrap_or(AdapterCommand::List) {
        AdapterCommand::List => {
            let adapters = runner.list_adapters();
            let statuses: Vec<AdapterStatus> = adapters
                .into_iter()
                .map(|adapter| AdapterStatus {
                    enabled: config.adapter_enabled(&adapter),
                    name: adapter,
                })
                .collect();
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(statuses),
                    error: None,
                });
            }
            if statuses.is_empty() {
                println!("No adapters found.");
            } else {
                println!("Available adapters:");
                for adapter in statuses {
                    let status = if adapter.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    println!("  {name} ({status})", name = adapter.name);
                }
            }
        }
        AdapterCommand::Add { path, input } => {
            let input = read_input::<AdapterAddInput>(input)?;
            let path = input
                .as_ref()
                .map(|v| PathBuf::from(&v.path))
                .unwrap_or(path);
            let expanded = Config::expand_path(&path.to_string_lossy());
            if !config.adapter_paths.contains(&expanded) {
                config.adapter_paths.push(expanded);
                config.save_to_path(config_path)?;
                if json {
                    return emit_json(JsonResponse {
                        ok: true,
                        result: Some(serde_json::json!({
                            "adapter_paths": config.adapter_paths,
                        })),
                        error: None,
                    });
                }
                println!("Added adapter path to config.");
            } else {
                if json {
                    return emit_json(JsonResponse {
                        ok: true,
                        result: Some(serde_json::json!({
                            "adapter_paths": config.adapter_paths,
                        })),
                        error: None,
                    });
                }
                println!("Adapter path already present in config.");
            }
        }
        AdapterCommand::Enable { name, input } => {
            let input = read_input::<AdapterToggleInput>(input)?;
            let name = input.as_ref().map_or(name, |v| v.name.clone());
            upsert_adapter_config(&mut config, &name, true);
            config.save_to_path(config_path)?;
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(AdapterStatus {
                        name,
                        enabled: true,
                    }),
                    error: None,
                });
            }
            println!("Enabled adapter: {name}");
        }
        AdapterCommand::Disable { name, input } => {
            let input = read_input::<AdapterToggleInput>(input)?;
            let name = input.as_ref().map_or(name, |v| v.name.clone());
            upsert_adapter_config(&mut config, &name, false);
            config.save_to_path(config_path)?;
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(AdapterStatus {
                        name,
                        enabled: false,
                    }),
                    error: None,
                });
            }
            println!("Disabled adapter: {name}");
        }
        AdapterCommand::Update {
            adapter,
            repo,
            force,
        } => {
            let expected_ref = format!("v{}", env!("CARGO_PKG_VERSION"));

            let mut repos_to_update: Vec<_> = config
                .adapter_repos
                .iter()
                .filter(|r| r.enabled)
                .filter(|r| repo.as_ref().is_none_or(|name| &r.name == name))
                .cloned()
                .collect();

            if repos_to_update.is_empty() {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some("No matching enabled repositories found".to_string()),
                    });
                }
                println!("No matching enabled repositories found.");
                return Ok(());
            }

            let mut config_changed = false;
            for repo in &mut repos_to_update {
                if let AdapterRepoSource::Git { url, git_ref, .. } = &mut repo.source
                    && official_adapter_ref_needs_update(url, git_ref, &expected_ref)
                {
                    *git_ref = expected_ref.clone();
                    config_changed = true;
                }
            }

            if config_changed {
                if let Some(repo_override) = repo.as_ref() {
                    config
                        .adapter_repos
                        .iter_mut()
                        .filter(|r| &r.name == repo_override)
                        .for_each(|r| {
                            if let AdapterRepoSource::Git { url, git_ref, .. } = &mut r.source
                                && official_adapter_ref_needs_update(url, git_ref, &expected_ref)
                            {
                                *git_ref = expected_ref.clone();
                            }
                        });
                } else {
                    for r in &mut config.adapter_repos {
                        if let AdapterRepoSource::Git { url, git_ref, .. } = &mut r.source
                            && official_adapter_ref_needs_update(url, git_ref, &expected_ref)
                        {
                            *git_ref = expected_ref.clone();
                        }
                    }
                }
                config.save_to_path(config_path)?;
            }

            let adapter_root = adapter_root_dir(&config)?;
            std::fs::create_dir_all(&adapter_root)?;

            let mut updated_repos = Vec::new();

            for repo in &repos_to_update {
                let repo_result =
                    update_repo_adapters(repo, &adapter_root, adapter.as_deref(), force)?;
                updated_repos.push(repo_result);
            }

            adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "adapter_root": adapter_root,
                        "repos": updated_repos,
                    })),
                    error: None,
                });
            }

            println!("Updated adapters in {}", adapter_root.display());
            for repo_result in &updated_repos {
                println!(
                    "  {name}: {count} adapters",
                    name = repo_result.name,
                    count = repo_result.adapters.len()
                );
            }
        }
        AdapterCommand::Repo { command } => {
            cmd_adapter_repo(&mut config, config_path, command, json)?;
        }
    }

    Ok(())
}

#[derive(Debug, Serialize)]
struct RepoUpdateResult {
    name: String,
    adapters: Vec<String>,
    source: String,
}

fn adapter_root_dir(config: &Config) -> Result<PathBuf> {
    if let Some(path) = config.adapter_paths.first() {
        return Ok(path.clone());
    }

    let config_dir = Config::default_config_path()
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Failed to resolve config directory"))?
        .to_path_buf();
    Ok(config_dir.join("adapters"))
}

fn official_adapter_ref_needs_update(url: &str, git_ref: &str, expected_ref: &str) -> bool {
    url == hstry_core::config::DEFAULT_ADAPTER_REPO && git_ref != expected_ref
}

fn update_repo_adapters(
    repo: &AdapterRepo,
    adapter_root: &Path,
    filter: Option<&str>,
    force: bool,
) -> Result<RepoUpdateResult> {
    match &repo.source {
        AdapterRepoSource::Git { url, git_ref, path } => {
            let temp_dir = tempfile::tempdir()?;
            let target = temp_dir.path();

            let mut cmd = ProcessCommand::new("git");
            cmd.arg("clone")
                .arg("--depth")
                .arg("1")
                .arg("--branch")
                .arg(git_ref)
                .arg(url)
                .arg(target);

            let output = cmd.output()?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("Failed to clone adapters repo: {stderr}");
            }

            let src_root = target.join(path);
            let source_label = format!("git:{url}@{git_ref}");
            let adapters = copy_adapters_from(&src_root, adapter_root, filter, force)?;

            Ok(RepoUpdateResult {
                name: repo.name.clone(),
                adapters,
                source: source_label,
            })
        }
        AdapterRepoSource::Local { path } => {
            let src_root = PathBuf::from(path);
            let source_label = format!("local:{path}");
            let adapters = copy_adapters_from(&src_root, adapter_root, filter, force)?;

            Ok(RepoUpdateResult {
                name: repo.name.clone(),
                adapters,
                source: source_label,
            })
        }
        AdapterRepoSource::Archive { url, .. } => {
            anyhow::bail!("Archive adapter repositories are not supported yet: {url}");
        }
    }
}

fn copy_adapters_from(
    src_root: &Path,
    dest_root: &Path,
    filter: Option<&str>,
    force: bool,
) -> Result<Vec<String>> {
    let mut adapters = Vec::new();

    if !src_root.exists() {
        anyhow::bail!("Adapter source path not found: {}", src_root.display());
    }

    let manifest_path = src_root.join(".hstry-adapters.json");
    if !manifest_path.exists() {
        anyhow::bail!(
            "Adapter manifest missing at {}. Ensure the repo matches the hstry version.",
            manifest_path.display()
        );
    }

    let mut items = Vec::new();
    if let Some(adapter) = filter {
        items.push(adapter.to_string());
    } else {
        for entry in std::fs::read_dir(src_root)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                items.push(name.to_string());
            }
        }
    }

    let mut entries_to_copy = Vec::new();
    if !items.iter().any(|item| item == "types") {
        entries_to_copy.push("types".to_string());
    }
    entries_to_copy.extend(items);

    for entry_name in entries_to_copy {
        let src_path = src_root.join(&entry_name);
        if !src_path.exists() {
            if filter.is_some() && !force {
                anyhow::bail!("Adapter not found: {entry_name}");
            }
            continue;
        }

        let dest_path = dest_root.join(&entry_name);
        if dest_path.exists() {
            std::fs::remove_dir_all(&dest_path)?;
        }
        copy_dir_recursive(&src_path, &dest_path)?;

        if entry_name != "types" {
            adapters.push(entry_name);
        }
    }

    let dest_manifest = dest_root.join(".hstry-adapters.json");
    let manifest = adapter_manifest::AdapterManifest {
        hstry_version: Some(adapter_manifest::expected_hstry_version()),
        protocol_version: adapter_manifest::ADAPTER_PROTOCOL_VERSION.to_string(),
    };
    std::fs::write(&dest_manifest, serde_json::to_string_pretty(&manifest)?)?;

    Ok(adapters)
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;

    for entry in walkdir::WalkDir::new(src) {
        let entry = entry?;
        let path = entry.path();
        let rel_path = path.strip_prefix(src)?;
        let target_path = dest.join(rel_path);

        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target_path)?;
        } else {
            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(path, &target_path)?;
        }
    }

    Ok(())
}

#[derive(Debug, Serialize)]
struct QuickstartSummary {
    sources_added: Vec<serde_json::Value>,
    sources_skipped: usize,
    sync: SyncSummary,
}

#[derive(Debug, Serialize)]
struct WebInstallResult {
    browser: String,
    command: String,
}

#[derive(Debug, Serialize)]
struct WebLoginResult {
    provider: String,
    storage_state: String,
}

#[derive(Debug, Serialize)]
struct WebSyncResult {
    provider: String,
    export_path: String,
    sources: SyncSummary,
}

#[derive(Debug, Serialize)]
struct WebStatusEntry {
    provider: String,
    logged_in: bool,
    last_sync: Option<String>,
    export_path: Option<String>,
}

async fn cmd_web(
    db: &Database,
    config: &Config,
    config_path: &Path,
    command: WebCommand,
    json: bool,
) -> Result<()> {
    match command {
        WebCommand::Install { browser } => cmd_web_install(&browser, json),
        WebCommand::Login {
            provider,
            headful,
            browser,
        } => cmd_web_login(&provider, headful, browser.as_deref(), json),
        WebCommand::Sync {
            provider,
            headful,
            browser,
        } => {
            cmd_web_sync(
                db,
                config,
                config_path,
                provider.as_deref(),
                headful,
                browser.as_deref(),
                json,
            )
            .await
        }
        WebCommand::Status => cmd_web_status(json),
    }
}

fn cmd_web_install(browser: &str, json: bool) -> Result<()> {
    let browser = browser.to_lowercase();
    let supported = ["chromium", "firefox", "webkit"];
    if !supported.contains(&browser.as_str()) {
        anyhow::bail!("Unsupported browser: {browser}");
    }

    let web_dir = web_runner_dir()?;
    ensure_web_runner(&web_dir)?;

    let bun_path = which::which("bun").map_err(|_| {
        anyhow::anyhow!("Bun is required to install Playwright. Install bun and retry.")
    })?;

    let mut install_cmd = ProcessCommand::new(bun_path);
    install_cmd.arg("install").current_dir(&web_dir);
    let output = install_cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Playwright install failed: {stderr}");
    }

    let (command, mut cmd) = if which::which("playwright").is_ok() {
        let mut cmd = ProcessCommand::new("playwright");
        cmd.arg("install").arg(&browser);
        ("playwright install".to_string(), cmd)
    } else if which::which("bunx").is_ok() {
        let mut cmd = ProcessCommand::new("bunx");
        cmd.arg("playwright").arg("install").arg(&browser);
        ("bunx playwright install".to_string(), cmd)
    } else if which::which("npx").is_ok() {
        let mut cmd = ProcessCommand::new("npx");
        cmd.arg("playwright").arg("install").arg(&browser);
        ("npx playwright install".to_string(), cmd)
    } else {
        anyhow::bail!("Playwright not found. Install bun or node, then retry.");
    };

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Playwright install failed: {stderr}");
    }

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(WebInstallResult {
                browser: browser.to_string(),
                command,
            }),
            error: None,
        });
    }

    println!("Playwright installed for {browser}.");
    Ok(())
}

fn cmd_web_login(provider: &str, headful: bool, browser: Option<&str>, json: bool) -> Result<()> {
    let provider = normalize_provider(provider)?;
    let web_dir = web_runner_dir()?;
    ensure_web_runner(&web_dir)?;

    let storage_state = web_sessions_dir()?.join(format!("{provider}.json"));
    let headful = if headful {
        true
    } else {
        if !json {
            println!("Login requires a visible browser. Launching headful session...");
        }
        true
    };

    let args = build_web_args("login", &provider, headful, browser, &storage_state, None);

    run_web_runner(&web_dir, &args)?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(WebLoginResult {
                provider,
                storage_state: storage_state.to_string_lossy().to_string(),
            }),
            error: None,
        });
    }

    println!("Logged in to {provider}.");
    Ok(())
}

async fn cmd_web_sync(
    db: &Database,
    config: &Config,
    config_path: &Path,
    provider: Option<&str>,
    headful: bool,
    browser: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut config = config.clone();
    let providers = normalize_provider_list(provider)?;

    let web_dir = web_runner_dir()?;
    ensure_web_runner(&web_dir)?;

    let mut results = Vec::new();

    let runtime = Runtime::parse(&config.js_runtime).ok_or_else(|| {
        anyhow::anyhow!("No JavaScript runtime found. Install bun, deno, or node.")
    })?;
    let runner = AdapterRunner::new(runtime, config.adapter_paths.clone());

    for provider in providers {
        let storage_state = web_sessions_dir()?.join(format!("{provider}.json"));
        if !storage_state.exists() {
            anyhow::bail!(
                "No login session found for {provider}. Run 'hstry web login {provider}'."
            );
        }

        let export_dir = web_exports_dir()?.join(&provider);
        let export_path = export_dir.join("conversations.json");

        let args = build_web_args(
            "sync",
            &provider,
            headful,
            browser,
            &storage_state,
            Some(&export_path),
        );
        run_web_runner(&web_dir, &args)?;

        let adapter = match provider.as_str() {
            "chatgpt" => "chatgpt",
            "claude" => "claude-web",
            "gemini" => "gemini",
            _ => "chatgpt",
        };

        let source_id = format!("web-{provider}");
        if !config.sources.iter().any(|s| s.id == source_id) {
            config.sources.push(hstry_core::config::SourceConfig {
                id: source_id.clone(),
                adapter: adapter.to_string(),
                path: export_path.to_string_lossy().to_string(),
                auto_sync: true,
            });
            config.save_to_path(config_path)?;
        }

        ensure_config_sources(db, &runner, &config).await?;
        let stats =
            sync_sources(db, &runner, &config, Some(source_id.clone()), None, !json).await?;

        let summary = SyncSummary {
            total_sources: stats.len(),
            total_conversations: stats.iter().map(|s| s.conversations).sum(),
            total_messages: stats.iter().map(|s| s.messages).sum(),
            sources: stats,
        };

        results.push(WebSyncResult {
            provider: provider.to_string(),
            export_path: export_path.to_string_lossy().to_string(),
            sources: summary,
        });
    }

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(results),
            error: None,
        });
    }

    for result in &results {
        println!(
            "Synced {provider} to {path}.",
            provider = result.provider,
            path = result.export_path
        );
    }

    Ok(())
}

fn cmd_web_status(json: bool) -> Result<()> {
    let providers = normalize_provider_list(None)?;
    let mut statuses = Vec::new();

    for provider in providers {
        let storage_state = web_sessions_dir()?.join(format!("{provider}.json"));
        let export_path = web_exports_dir()?
            .join(&provider)
            .join("conversations.json");
        let logged_in = storage_state.exists();
        let last_sync = if export_path.exists() {
            std::fs::metadata(&export_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|time| chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339())
        } else {
            None
        };

        statuses.push(WebStatusEntry {
            provider,
            logged_in,
            last_sync,
            export_path: export_path
                .exists()
                .then(|| export_path.to_string_lossy().to_string()),
        });
    }

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(statuses),
            error: None,
        });
    }

    for status in &statuses {
        let login_status = if status.logged_in {
            "logged in"
        } else {
            "not logged in"
        };
        println!("{provider}: {login_status}", provider = status.provider);
        if let Some(last_sync) = &status.last_sync {
            println!("  Last sync: {last_sync}");
        }
    }

    Ok(())
}

fn web_runner_dir() -> Result<PathBuf> {
    let config_dir = xdg_config_dir();
    Ok(config_dir.join("hstry").join("web"))
}

fn web_sessions_dir() -> Result<PathBuf> {
    Ok(xdg_data_dir().join("hstry").join("web-sessions"))
}

fn web_exports_dir() -> Result<PathBuf> {
    Ok(xdg_data_dir().join("hstry").join("web-exports"))
}

fn ensure_web_runner(web_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(web_dir)?;

    let version_path = web_dir.join(".hstry-web-version");
    let expected_version = env!("CARGO_PKG_VERSION");
    let current_version = std::fs::read_to_string(&version_path)
        .ok()
        .map(|value| value.trim().to_string());

    if current_version.as_deref() != Some(expected_version) {
        let node_modules = web_dir.join("node_modules");
        if node_modules.exists() {
            std::fs::remove_dir_all(node_modules)?;
        }
    }

    let script_path = web_dir.join("web-runner.ts");
    let package_path = web_dir.join("package.json");

    std::fs::write(script_path, include_str!("../assets/web-runner.ts"))?;
    std::fs::write(package_path, include_str!("../assets/web-package.json"))?;
    std::fs::write(version_path, expected_version)?;

    Ok(())
}

fn build_web_args(
    command: &str,
    provider: &str,
    headful: bool,
    browser: Option<&str>,
    storage_state: &Path,
    output: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "run".to_string(),
        "web-runner.ts".to_string(),
        command.to_string(),
        "--provider".to_string(),
        provider.to_string(),
        "--storage-state".to_string(),
        storage_state.to_string_lossy().to_string(),
    ];

    if headful {
        args.push("--headful".to_string());
    }

    if let Some(browser) = browser {
        args.push("--browser".to_string());
        args.push(browser.to_string());
    }

    if let Some(output) = output {
        args.push("--output".to_string());
        args.push(output.to_string_lossy().to_string());
    }

    args
}

fn run_web_runner(web_dir: &Path, args: &[String]) -> Result<()> {
    let bun_path = which::which("bun")
        .map_err(|_| anyhow::anyhow!("Bun is required to run web automation."))?;

    let output = ProcessCommand::new(bun_path)
        .args(args)
        .current_dir(web_dir)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Web runner failed: {stderr}");
    }

    Ok(())
}

fn normalize_provider(provider: &str) -> Result<String> {
    let provider = provider.to_lowercase();
    match provider.as_str() {
        "chatgpt" | "claude" | "gemini" => Ok(provider),
        _ => anyhow::bail!("Unsupported provider: {provider}"),
    }
}

fn normalize_provider_list(provider: Option<&str>) -> Result<Vec<String>> {
    if let Some(provider) = provider {
        return Ok(vec![normalize_provider(provider)?]);
    }

    Ok(vec![
        "chatgpt".to_string(),
        "claude".to_string(),
        "gemini".to_string(),
    ])
}

fn xdg_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    if cfg!(unix) {
        dirs::home_dir().map_or_else(|| PathBuf::from("."), |h| h.join(".config"))
    } else {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
    }
}

fn xdg_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    if cfg!(unix) {
        dirs::home_dir().map_or_else(|| PathBuf::from("."), |h| h.join(".local").join("share"))
    } else {
        dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."))
    }
}

async fn cmd_quickstart(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    config_path: &Path,
    json: bool,
) -> Result<()> {
    let mut config = config.clone();

    if adapter_manifest::validate_adapter_manifest(&config.adapter_paths).is_err() {
        ensure_adapter_updates(&mut config, config_path, json)?;
    }

    let hits = scan_hits(runner, &config).await?;
    if hits.is_empty() {
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(QuickstartSummary {
                    sources_added: Vec::new(),
                    sources_skipped: 0,
                    sync: SyncSummary {
                        sources: Vec::new(),
                        total_sources: 0,
                        total_conversations: 0,
                        total_messages: 0,
                    },
                }),
                error: None,
            });
        }
        println!("No sources detected.");
        return Ok(());
    }

    let mut sources_added = Vec::new();
    let mut sources_skipped = 0usize;

    // trx-gzfh: validate each hit before mutating config.toml so a bad
    // scan result doesn't poison the on-disk config file.
    let canonical_roots = resolve_canonical_roots(runner).await;

    for hit in &hits {
        if config
            .sources
            .iter()
            .any(|source| source.adapter == hit.adapter && source.path == hit.path)
        {
            sources_skipped += 1;
            continue;
        }

        if let Ok(Some(_)) = db.get_source_by_adapter_path(&hit.adapter, &hit.path).await {
            sources_skipped += 1;
            continue;
        }

        let source_id = generate_source_id(&config, &hit.adapter);

        // The source-registration chokepoint. Skip the hit (don't write
        // it to config.toml) if validation fails — scan is supposed to be
        // best-effort, not load-bearing.
        let existing_sources = db.list_sources().await?;
        if let Err(e) = hstry_core::source_registry::validate_new_source(
            &hit.adapter,
            &hit.path,
            source_id.clone(),
            serde_json::Value::Object(serde_json::Map::default()),
            &canonical_roots,
            &existing_sources,
            |p| p.is_dir(),
        ) {
            tracing::debug!(
                "quickstart skipped hit {adapter}:{path}: {e}",
                adapter = hit.adapter,
                path = hit.path
            );
            sources_skipped += 1;
            continue;
        }

        config.sources.push(hstry_core::config::SourceConfig {
            id: source_id.clone(),
            adapter: hit.adapter.clone(),
            path: hit.path.clone(),
            auto_sync: true,
        });

        sources_added.push(serde_json::json!({
            "id": source_id,
            "adapter": hit.adapter,
            "path": hit.path,
        }));
    }

    if !sources_added.is_empty() {
        config.save_to_path(config_path)?;
    }

    ensure_config_sources(db, runner, &config).await?;

    let stats = sync_sources(db, runner, &config, None, None, !json).await?;
    let sync_summary = SyncSummary {
        total_sources: stats.len(),
        total_conversations: stats.iter().map(|s| s.conversations).sum(),
        total_messages: stats.iter().map(|s| s.messages).sum(),
        sources: stats,
    };

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(QuickstartSummary {
                sources_added,
                sources_skipped,
                sync: sync_summary,
            }),
            error: None,
        });
    }

    println!(
        "Quickstart added {} sources (skipped {}).",
        sources_added.len(),
        sources_skipped
    );
    Ok(())
}

fn generate_source_id(config: &Config, adapter: &str) -> String {
    let uuid = uuid::Uuid::new_v4().to_string();
    let short = uuid.split('-').next().unwrap_or(uuid.as_str());
    let mut candidate = format!("{adapter}-{short}");

    let mut idx = 1u32;
    while config.sources.iter().any(|s| s.id == candidate) {
        candidate = format!("{adapter}-{short}-{idx}");
        idx += 1;
    }

    candidate
}

fn ensure_adapter_updates(config: &mut Config, config_path: &Path, json: bool) -> Result<()> {
    let expected_ref = format!("v{}", env!("CARGO_PKG_VERSION"));
    let mut repos_to_update: Vec<_> = config
        .adapter_repos
        .iter()
        .filter(|r| r.enabled)
        .cloned()
        .collect();

    if repos_to_update.is_empty() {
        anyhow::bail!("No enabled adapter repositories. Run 'hstry adapters repo add-git'.");
    }

    let mut config_changed = false;
    for repo in &mut repos_to_update {
        if let AdapterRepoSource::Git { url, git_ref, .. } = &mut repo.source
            && official_adapter_ref_needs_update(url, git_ref, &expected_ref)
        {
            *git_ref = expected_ref.clone();
            config_changed = true;
        }
    }

    if config_changed {
        for r in &mut config.adapter_repos {
            if let AdapterRepoSource::Git { url, git_ref, .. } = &mut r.source
                && official_adapter_ref_needs_update(url, git_ref, &expected_ref)
            {
                *git_ref = expected_ref.clone();
            }
        }
        config.save_to_path(config_path)?;
    }

    let adapter_root = adapter_root_dir(config)?;
    std::fs::create_dir_all(&adapter_root)?;

    let mut updated_repos = Vec::new();
    for repo in &repos_to_update {
        let repo_result = update_repo_adapters(repo, &adapter_root, None, false)?;
        updated_repos.push(repo_result);
    }

    adapter_manifest::validate_adapter_manifest(&config.adapter_paths)?;

    if !json {
        println!("Updated adapters in {}", adapter_root.display());
        for repo_result in &updated_repos {
            println!(
                "  {name}: {count} adapters",
                name = repo_result.name,
                count = repo_result.adapters.len()
            );
        }
    }

    Ok(())
}

fn cmd_adapter_repo(
    config: &mut Config,
    config_path: &Path,
    command: AdapterRepoCommand,
    json: bool,
) -> Result<()> {
    match command {
        AdapterRepoCommand::List => {
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(&config.adapter_repos),
                    error: None,
                });
            }
            if config.adapter_repos.is_empty() {
                println!("No adapter repositories configured.");
            } else {
                println!("Adapter repositories:");
                for repo in &config.adapter_repos {
                    let status = if repo.enabled { "enabled" } else { "disabled" };
                    let source_info = match &repo.source {
                        AdapterRepoSource::Git { url, git_ref, path } => {
                            format!("git {url} ({git_ref}) path={path}")
                        }
                        AdapterRepoSource::Archive { url, path } => {
                            format!("archive {url} path={path}")
                        }
                        AdapterRepoSource::Local { path } => format!("local {path}"),
                    };
                    println!("  {name} ({status}) - {source_info}", name = repo.name);
                }
            }
        }
        AdapterRepoCommand::AddGit {
            name,
            url,
            git_ref,
            path,
        } => {
            // Check if repo with this name already exists
            if config.adapter_repos.iter().any(|r| r.name == name) {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' already exists")),
                    });
                }
                anyhow::bail!("Repository '{name}' already exists");
            }

            let repo = AdapterRepo {
                name: name.clone(),
                source: AdapterRepoSource::Git { url, git_ref, path },
                enabled: true,
            };
            config.adapter_repos.push(repo.clone());
            config.save_to_path(config_path)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(repo),
                    error: None,
                });
            }
            println!("Added git repository: {name}");
        }
        AdapterRepoCommand::AddArchive { name, url, path } => {
            if config.adapter_repos.iter().any(|r| r.name == name) {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' already exists")),
                    });
                }
                anyhow::bail!("Repository '{name}' already exists");
            }

            let repo = AdapterRepo {
                name: name.clone(),
                source: AdapterRepoSource::Archive { url, path },
                enabled: true,
            };
            config.adapter_repos.push(repo.clone());
            config.save_to_path(config_path)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(repo),
                    error: None,
                });
            }
            println!("Added archive repository: {name}");
        }
        AdapterRepoCommand::AddLocal { name, path } => {
            if config.adapter_repos.iter().any(|r| r.name == name) {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' already exists")),
                    });
                }
                anyhow::bail!("Repository '{name}' already exists");
            }

            let repo = AdapterRepo {
                name: name.clone(),
                source: AdapterRepoSource::Local {
                    path: path.to_string_lossy().to_string(),
                },
                enabled: true,
            };
            config.adapter_repos.push(repo.clone());
            config.save_to_path(config_path)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(repo),
                    error: None,
                });
            }
            println!("Added local repository: {name}");
        }
        AdapterRepoCommand::Remove { name } => {
            let original_len = config.adapter_repos.len();
            config.adapter_repos.retain(|r| r.name != name);

            if config.adapter_repos.len() == original_len {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' not found")),
                    });
                }
                anyhow::bail!("Repository '{name}' not found");
            }

            config.save_to_path(config_path)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({ "removed": name })),
                    error: None,
                });
            }
            println!("Removed repository: {name}");
        }
        AdapterRepoCommand::Enable { name } => {
            let repo = config.adapter_repos.iter_mut().find(|r| r.name == name);
            if let Some(repo) = repo {
                repo.enabled = true;
                config.save_to_path(config_path)?;

                if json {
                    return emit_json(JsonResponse {
                        ok: true,
                        result: Some(serde_json::json!({ "name": name, "enabled": true })),
                        error: None,
                    });
                }
                println!("Enabled repository: {name}");
            } else {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' not found")),
                    });
                }
                anyhow::bail!("Repository '{name}' not found");
            }
        }
        AdapterRepoCommand::Disable { name } => {
            let repo = config.adapter_repos.iter_mut().find(|r| r.name == name);
            if let Some(repo) = repo {
                repo.enabled = false;
                config.save_to_path(config_path)?;

                if json {
                    return emit_json(JsonResponse {
                        ok: true,
                        result: Some(serde_json::json!({ "name": name, "enabled": false })),
                        error: None,
                    });
                }
                println!("Disabled repository: {name}");
            } else {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Repository '{name}' not found")),
                    });
                }
                anyhow::bail!("Repository '{name}' not found");
            }
        }
    }

    Ok(())
}

/// Resolve canonical roots for every available adapter by asking each adapter
/// for its `defaultPaths` and expanding `~`/env-vars. Used by the
/// source-registration chokepoint (trx-gzfh) to enforce the territory rule.
///
/// Adapters that fail to load or return errors are simply omitted — the
/// invariant degrades to "no allowed roots" for that adapter, which means
/// registration will refuse anything (fail safe).
async fn resolve_canonical_roots(
    runner: &AdapterRunner,
) -> hstry_core::source_registry::CanonicalRoots {
    let mut roots: hstry_core::source_registry::CanonicalRoots = HashMap::new();
    for adapter_name in runner.list_adapters() {
        let Some(adapter_path) = runner.find_adapter(&adapter_name) else {
            continue;
        };
        let Ok(info) = runner.get_info(&adapter_path).await else {
            continue;
        };
        let expanded: Vec<PathBuf> = info
            .default_paths
            .iter()
            .map(|p| {
                let path = hstry_core::Config::expand_path(p);
                PathBuf::from(path.to_string_lossy().trim_end_matches('/').to_string())
            })
            .collect();
        roots.insert(adapter_name, expanded);
    }
    roots
}

async fn scan_hits(runner: &AdapterRunner, config: &Config) -> Result<Vec<ScanHit>> {
    let mut hits = Vec::new();
    for adapter_name in runner.list_adapters() {
        if !config.adapter_enabled(&adapter_name) {
            continue;
        }
        if let Some(adapter_path) = runner.find_adapter(&adapter_name)
            && let Ok(info) = runner.get_info(&adapter_path).await
        {
            for default_path in &info.default_paths {
                let expanded = hstry_core::Config::expand_path(default_path);
                if expanded.exists()
                    && let Ok(Some(confidence)) = runner
                        .detect(&adapter_path, &expanded.to_string_lossy())
                        .await
                    && confidence > 0.5
                {
                    hits.push(ScanHit {
                        adapter: adapter_name.clone(),
                        display_name: info.display_name.clone(),
                        path: expanded.to_string_lossy().to_string(),
                        confidence,
                    });
                }
            }
        }
    }

    Ok(hits)
}

async fn cmd_scan(runner: &AdapterRunner, config: &Config, json: bool) -> Result<()> {
    if !json {
        println!("Scanning for chat history sources...\n");
    }

    let hits = scan_hits(runner, config).await?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(hits),
            error: None,
        });
    }

    for hit in hits {
        println!(
            "  {} {} (confidence: {:.0}%)",
            hit.display_name,
            hit.path,
            hit.confidence * 100.0
        );
    }

    Ok(())
}

fn upsert_adapter_config(config: &mut Config, name: &str, enabled: bool) {
    if let Some(entry) = config.adapters.iter_mut().find(|entry| entry.name == name) {
        entry.enabled = enabled;
    } else {
        config.adapters.push(hstry_core::config::AdapterConfig {
            name: name.to_string(),
            enabled,
        });
    }
}

fn read_input<T: DeserializeOwned>(input: Option<PathBuf>) -> Result<Option<T>> {
    let Some(path) = input else {
        return Ok(None);
    };
    let mut buf = String::new();
    if path.as_os_str() == "-" {
        std::io::stdin().read_to_string(&mut buf)?;
    } else {
        let mut file = std::fs::File::open(path)?;
        file.read_to_string(&mut buf)?;
    }
    let value = serde_json::from_str(&buf)?;
    Ok(Some(value))
}

fn emit_json<T: serde::Serialize>(value: T) -> Result<()> {
    let pretty = serde_json::to_string_pretty(&value)?;
    println!("{pretty}");
    Ok(())
}

/// Truncate a title for display, cleaning up whitespace and newlines.
fn truncate_title(title: &str, max_len: usize) -> String {
    // Replace newlines and collapse whitespace
    let cleaned: String = title
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    if collapsed.chars().count() <= max_len {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(max_len.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

fn display_title_for_list(title: Option<&str>, first_user: Option<&str>) -> String {
    let title = title.unwrap_or("");
    let first_user = first_user.unwrap_or("");

    if (title.is_empty() || is_system_context(title))
        && !first_user.trim().is_empty()
        && !is_continuation_fragment(Some(first_user))
    {
        return first_user.to_string();
    }

    if title.trim().is_empty() {
        "(untitled)".to_string()
    } else {
        title.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn default_log_filter_suppresses_sqlx_slow_query_warnings_without_verbose() {
        assert_eq!(
            default_log_filter(0),
            "warn,hstry_cli=info,hstry_core=info,sqlx=error"
        );
        assert_eq!(
            default_log_filter(1),
            "warn,hstry_cli=debug,hstry_core=debug,sqlx=warn"
        );
        assert_eq!(default_log_filter(2), "trace");
    }

    #[test]
    fn read_input_reads_json_file() {
        let mut file =
            tempfile::NamedTempFile::new().unwrap_or_else(|err| panic!("temp file: {err}"));
        writeln!(file, "{{\"id\":\"conv-1\"}}").unwrap_or_else(|err| panic!("write: {err}"));
        let value: Option<ShowInput> =
            read_input(Some(file.path().to_path_buf())).unwrap_or_else(|err| panic!("read: {err}"));
        let value = value.unwrap_or_else(|| panic!("missing parsed value"));
        assert_eq!(value.id, "conv-1");
    }

    #[test]
    fn is_system_context_detects_agents_md() {
        // Should detect AGENTS.md markers
        assert!(is_system_context(
            "# AGENTS.md\n\nGuidance for coding agents"
        ));
        assert!(is_system_context(
            "Some text\n<available_skills>\n</available_skills>"
        ));
        assert!(is_system_context(
            "# Agent Configuration\n\nSome instructions"
        ));
        assert!(is_system_context("AGENTS.md instructions for the agent"));

        // Should NOT detect normal content
        assert!(!is_system_context("Can you help me with this code?"));
        assert!(!is_system_context("The agent ran the command successfully"));
        assert!(!is_system_context("Check the AGENTS.md file")); // just filename mention

        // Compaction-continuation content stays searchable, so it is NOT
        // classified as system context (that path drives search filtering).
        assert!(!is_system_context(
            "The conversation history before this point was compacted into the following summary:"
        ));
    }

    #[test]
    fn continuation_fragments_are_detected_and_hidden_by_default() {
        assert!(is_continuation_fragment(Some(
            "The conversation history before this point was compacted into the following summary: ..."
        )));
        assert!(is_continuation_fragment(Some(
            "\n  The conversation history before this point was compacted"
        )));
        assert!(!is_continuation_fragment(Some("Central Server for ROMs")));
        assert!(!is_continuation_fragment(None));
    }

    #[test]
    fn embedded_web_runner_waits_for_an_authenticated_chatgpt_session() {
        let runner = include_str!("../assets/web-runner.ts");

        assert!(runner.contains("await waitForChatGPTAuthentication(page);"));
        assert!(runner.contains("Boolean(session?.user || session?.accessToken)"));
        assert!(
            !runner.contains(
                "if (provider === 'chatgpt') {\n    await page.waitForSelector('textarea'"
            )
        );
    }

    #[test]
    fn embedded_web_runner_sets_chatgpt_api_base_url() {
        let runner = include_str!("../assets/web-runner.ts");

        assert!(runner.contains("baseURL: providerUrls.chatgpt,"));
    }

    #[test]
    fn official_adapter_release_refs_advance_with_the_binary_version() {
        assert!(official_adapter_ref_needs_update(
            hstry_core::config::DEFAULT_ADAPTER_REPO,
            "v0.5.3",
            "v0.5.23"
        ));
        assert!(!official_adapter_ref_needs_update(
            hstry_core::config::DEFAULT_ADAPTER_REPO,
            "v0.5.23",
            "v0.5.23"
        ));
        assert!(!official_adapter_ref_needs_update(
            "https://example.com/custom-adapters",
            "v0.5.3",
            "v0.5.23"
        ));
    }

    #[test]
    fn bundled_adapter_manifest_matches_the_binary_protocol() {
        // hstry_version is stamped at install time, so the source manifest only pins the protocol.
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../adapters/.hstry-adapters.json"))
                .unwrap_or_else(|err| panic!("parse bundled adapter manifest: {err}"));

        assert_eq!(
            manifest,
            serde_json::json!({"protocol_version": adapter_manifest::ADAPTER_PROTOCOL_VERSION})
        );
    }

    #[test]
    fn parse_date_filter_accepts_relative_durations() {
        let now = chrono::Utc::now();
        let cases = [
            ("2", chrono::Duration::days(2)),
            ("1w", chrono::Duration::weeks(1)),
            ("2d", chrono::Duration::days(2)),
            ("3h", chrono::Duration::hours(3)),
            ("30m", chrono::Duration::minutes(30)),
            ("2mo", chrono::Duration::days(60)),
            ("1y", chrono::Duration::days(365)),
            ("1 week", chrono::Duration::weeks(1)),
            ("2 days", chrono::Duration::days(2)),
            ("3 hours ago", chrono::Duration::hours(3)),
        ];
        for (input, expected) in cases {
            let parsed =
                parse_date_filter(input).unwrap_or_else(|err| panic!("parse '{input}': {err}"));
            // Bare numbers snap to start-of-day, so allow a full day of slack.
            let delta = ((now - expected) - parsed).num_seconds().abs();
            assert!(
                delta <= 86_400,
                "input '{input}' parsed too far from expected (delta {delta}s)"
            );
        }
    }
}

async fn cmd_export(
    db: &Database,
    runner: &AdapterRunner,
    format: &str,
    conversations_arg: &str,
    source_filter: Option<String>,
    workspace_filter: Option<String>,
    role_filter: Vec<SearchRoleArg>,
    output: Option<PathBuf>,
    session_files: bool,
    pretty: bool,
    json_output: bool,
) -> Result<()> {
    use hstry_core::db::ListConversationsOptions;
    use std::fs;

    // Find the adapter for the target format
    // For universal formats (markdown, json), use any available adapter
    let adapter_path = if format == "markdown" || format == "json" {
        // Try to use the first available adapter that supports export
        let adapters = runner.list_adapters();
        adapters
            .into_iter()
            .find_map(|name| runner.find_adapter(&name))
            .ok_or_else(|| anyhow::anyhow!("No adapters available for export"))?
    } else {
        runner
            .find_adapter(format)
            .ok_or_else(|| anyhow::anyhow!("No adapter found for format '{format}'"))?
    };

    // Load conversations from database
    // Apply fuzzy matching for workspace filter (wrap with % for SQL LIKE)
    let workspace_filter = workspace_filter.map(|value| format!("%{value}%"));
    let conversations = if conversations_arg == "all" {
        db.list_conversations(ListConversationsOptions {
            source_id: source_filter.clone(),
            workspace: workspace_filter.clone(),
            after: None,
            before: None,
            limit: None,
        })
        .await?
    } else {
        let mut convs = Vec::new();
        for id in conversations_arg
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            convs.push(resolve_conversation_by_id(db, id).await?);
        }
        convs
    };

    if conversations.is_empty() {
        if json_output {
            return emit_json(JsonResponse::<()> {
                ok: true,
                result: None,
                error: Some("No conversations found".to_string()),
            });
        }
        println!("No conversations found");
        return Ok(());
    }

    // Convert to export format
    let mut export_convs = Vec::new();
    for conv in &conversations {
        let messages = db.get_messages(conv.id).await?;
        let parsed_messages: Vec<ParsedMessage> = messages
            .into_iter()
            .filter(|m| {
                // Filter by role if specified
                if role_filter.is_empty() {
                    return true;
                }
                role_filter.iter().any(|r| match r {
                    SearchRoleArg::User => m.role == MessageRole::User,
                    SearchRoleArg::Assistant => m.role == MessageRole::Assistant,
                    SearchRoleArg::System => m.role == MessageRole::System,
                    SearchRoleArg::Tool => m.role == MessageRole::Tool,
                })
            })
            .map(|m| ParsedMessage {
                role: m.role.to_string(),
                content: m.content,
                created_at: m.created_at.map(|dt| dt.timestamp_millis()),
                model: m.model,
                tokens: m.tokens,
                cost_usd: m.cost_usd,
                parts: Some(m.parts_json),
                tool_calls: None, // TODO: load from tool_calls table
                metadata: Some(m.metadata),
            })
            .collect();

        export_convs.push(ExportConversation {
            external_id: conv.external_id.clone(),
            readable_id: conv.readable_id.clone(),
            title: conv.title.clone(),
            created_at: conv.created_at.timestamp_millis(),
            updated_at: conv.updated_at.map(|dt| dt.timestamp_millis()),
            model: conv.model.clone(),
            provider: conv.provider.clone(),
            workspace: conv.workspace.clone(),
            tokens_in: conv.tokens_in,
            tokens_out: conv.tokens_out,
            cost_usd: conv.cost_usd,
            messages: parsed_messages,
            metadata: Some(conv.metadata.clone()),
            version: Some(u64::try_from(conv.version).unwrap_or(0)),
            message_count: Some(u32::try_from(conv.message_count).unwrap_or(0)),
        });
    }

    if !json_output && session_files && (format == "markdown" || format == "json") {
        let output_dir = output.unwrap_or_else(|| PathBuf::from("."));
        fs::create_dir_all(&output_dir)?;

        let mut written = 0usize;
        for (index, conv) in export_convs.iter().enumerate() {
            let single_result = runner
                .export(
                    &adapter_path,
                    vec![conv.clone()],
                    ExportOptions {
                        format: format.to_string(),
                        pretty: Some(pretty),
                        include_tools: Some(true),
                        include_attachments: Some(true),
                    },
                )
                .await?;

            if let Some(content) = &single_result.content {
                let filename = build_session_export_filename(conv, index, format);
                fs::write(output_dir.join(filename), content)?;
                written += 1;
                continue;
            }

            if let Some(files) = &single_result.files {
                for file in files {
                    let file_path = output_dir.join(&file.path);
                    if let Some(parent) = file_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&file_path, &file.content)?;
                    written += 1;
                }
            }
        }

        println!(
            "Exported {} conversations to {} files in {}",
            conversations.len(),
            written,
            output_dir.display()
        );
        return Ok(());
    }

    let opts = ExportOptions {
        format: format.to_string(),
        pretty: Some(pretty),
        include_tools: Some(true),
        include_attachments: Some(true),
    };

    let result = runner.export(&adapter_path, export_convs, opts).await?;

    if json_output {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(&result),
            error: None,
        });
    }

    // Handle output
    if let Some(content) = &result.content {
        if let Some(output_path) = output {
            fs::write(&output_path, content)?;
            println!(
                "Exported {} conversations to {}",
                conversations.len(),
                output_path.display()
            );
        } else {
            println!("{content}");
        }
    } else if let Some(files) = &result.files {
        let output_dir = output.unwrap_or_else(|| PathBuf::from("."));
        for file in files {
            let file_path = output_dir.join(&file.path);
            if let Some(parent) = file_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&file_path, &file.content)?;
        }
        println!(
            "Exported {} conversations to {} files in {}",
            conversations.len(),
            files.len(),
            output_dir.display()
        );
    }

    Ok(())
}

fn build_session_export_filename(conv: &ExportConversation, index: usize, format: &str) -> String {
    let ext = match format {
        "markdown" => "md",
        "json" => "json",
        _ => "txt",
    };

    let stem = conv
        .readable_id
        .as_deref()
        .or(conv.external_id.as_deref())
        .or(conv.title.as_deref())
        .map(sanitize_filename_segment)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("conversation-{:03}", index + 1));

    format!("{:03}_{stem}.{ext}", index + 1)
}

fn sanitize_filename_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_was_sep = false;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            last_was_sep = false;
        } else if !last_was_sep {
            out.push('-');
            last_was_sep = true;
        }
    }

    out.trim_matches('-').to_string()
}

/// Parse a natural-language or ISO date string into a `DateTime<Utc>`.
///
/// Supports:
/// - ISO dates: "2026-03-01", "2026-03-01T10:00:00Z"
/// - Relative: "today", "yesterday", "N days ago", "N weeks ago", "N months ago"
/// - Without "ago": "1 week", "2 days", "3 hours"
/// - Compact: "1w", "2d", "3h", "30m", "2mo", "1y"
/// - Bare number: "2" (interpreted as N days ago)
/// - Named: "last week", "last month"
fn unit_to_duration(n: i64, unit: &str) -> Option<chrono::Duration> {
    match unit.trim_end_matches('s') {
        "m" | "min" | "minute" => Some(chrono::Duration::minutes(n)),
        "h" | "hr" | "hour" => Some(chrono::Duration::hours(n)),
        "d" | "day" => Some(chrono::Duration::days(n)),
        "w" | "wk" | "week" => Some(chrono::Duration::weeks(n)),
        "mo" | "mon" | "month" => Some(chrono::Duration::days(n * 30)),
        "y" | "yr" | "year" => Some(chrono::Duration::days(n * 365)),
        _ => None,
    }
}

fn parse_date_filter(s: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let lower = s.trim().to_lowercase();

    // Handle relative dates that dateparser doesn't support
    let now = chrono::Utc::now();
    let start_of_day =
        |dt: chrono::DateTime<chrono::Utc>| -> Result<chrono::DateTime<chrono::Utc>> {
            dt.date_naive()
                .and_hms_opt(0, 0, 0)
                .map(|value| value.and_utc())
                .ok_or_else(|| anyhow::anyhow!("Could not compute start-of-day timestamp"))
        };

    if lower == "today" {
        return start_of_day(now);
    }
    if lower == "yesterday" {
        return start_of_day(now - chrono::Duration::days(1));
    }
    if lower == "last week" {
        return start_of_day(now - chrono::Duration::weeks(1));
    }
    if lower == "last month" {
        return start_of_day(now - chrono::Duration::days(30));
    }

    // "N days/weeks/months ago" or just "N days/weeks" (with or without "ago")
    let relative = lower.strip_suffix(" ago").unwrap_or(&lower);
    let parts: Vec<&str> = relative.split_whitespace().collect();
    if parts.len() == 2
        && let Ok(n) = parts[0].parse::<i64>()
        && let Some(d) = unit_to_duration(n, parts[1])
    {
        return Ok(now - d);
    }

    // Compact durations like "1w", "2d", "3h", "30m", "2mo", "1y"
    if let Some(idx) = lower.find(|c: char| c.is_alphabetic())
        && idx > 0
        && let Ok(n) = lower[..idx].parse::<i64>()
        && let Some(d) = unit_to_duration(n, &lower[idx..])
    {
        return Ok(now - d);
    }

    // Bare number → N days ago
    if let Ok(n) = lower.parse::<i64>() {
        return start_of_day(now - chrono::Duration::days(n));
    }

    // Fall back to dateparser for ISO dates and other formats
    dateparser::parse(s)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| anyhow::anyhow!("Could not parse date '{s}': {e}"))
}

/// Run interactive fzf picker to select a conversation
async fn run_fzf_picker(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    source_filter: Option<String>,
    workspace_filter: Option<String>,
    after: Option<chrono::DateTime<chrono::Utc>>,
    before: Option<chrono::DateTime<chrono::Utc>>,
    limit: i64,
    agent_override: Option<String>,
    dry_run: bool,
    allow_unverified: bool,
    json_output: bool,
) -> Result<()> {
    use hstry_core::db::ListConversationsOptions;
    use std::process::{Command, Stdio};

    // Fetch conversations with filters
    let workspace_filter_like = workspace_filter.as_ref().map(|v| format!("%{v}%"));
    let conversations = db
        .list_conversation_summaries(ListConversationsOptions {
            source_id: source_filter,
            workspace: workspace_filter_like,
            after,
            before,
            limit: Some(limit),
        })
        .await?;

    if conversations.is_empty() {
        anyhow::bail!("No conversations found. Try adjusting filters.");
    }

    // Build fzf input lines
    let mut lines: Vec<String> = Vec::new();
    let mut id_map: std::collections::HashMap<String, uuid::Uuid> =
        std::collections::HashMap::new();

    for cs in &conversations {
        let title = cs
            .conversation
            .title
            .as_deref()
            .or(cs.first_user_message.as_deref())
            .unwrap_or("(untitled)");
        let source = &cs.conversation.source_id;
        let date = cs.conversation.created_at.format("%Y-%m-%d %H:%M");
        let workspace = cs.conversation.workspace.as_deref().unwrap_or("");
        let ws_short = workspace
            .strip_prefix("/Users/")
            .and_then(|s| s.split_once('/').map(|(_, rest)| format!("~/{rest}")))
            .unwrap_or_else(|| workspace.to_string());
        let id_short = cs.conversation.id.to_string()[..8].to_string();

        // Format: "[source] date  workspace  title  (id)"
        let line = format!(
            "[{}] {}  {}  {}  ({})",
            source, date, ws_short, title, id_short
        );
        id_map.insert(line.clone(), cs.conversation.id);
        lines.push(line);
    }

    // Write to temp file for fzf
    let temp_dir = std::env::temp_dir();
    let temp_file = temp_dir.join(format!("hstry_picker_{}", std::process::id()));
    std::fs::write(&temp_file, lines.join("\n"))?;

    // Open temp file for stdin redirection
    let temp_file_handle = std::fs::File::open(&temp_file)?;

    // Build fzf command with preview - read from stdin
    let fzf_output = Command::new("fzf")
        .args([
            "--height=80%",
            "--reverse",
            "--inline-info",
            "--bind=ctrl-z:ignore",
            "--preview-window=down:60%",
            r#"--preview=echo {} | grep -oP '\([0-9a-f]{8}\)' | tr -d '()' | xargs -I {} hstry show {} 2>/dev/null | head -20"#,
            "--prompt=Resume conversation> ",
        ])
        .stdin(Stdio::from(temp_file_handle))
        .stdout(Stdio::piped())
        .output()?;

    // Clean up temp file
    let _ = std::fs::remove_file(&temp_file);

    if !fzf_output.status.success() {
        // User cancelled (ESC or ctrl-c)
        return Ok(());
    }

    // Parse selected line
    let selected = String::from_utf8_lossy(&fzf_output.stdout);
    let selected = selected.trim();

    if selected.is_empty() {
        return Ok(());
    }

    let selected_id = id_map
        .get(selected)
        .ok_or_else(|| anyhow::anyhow!("Could not find selected conversation"))?;

    // Dispatch through the same path as an explicitly supplied ID so picker
    // selection performs the conversion/direct resume and launches the agent.
    Box::pin(cmd_resume(
        db,
        runner,
        config,
        Some(selected_id.to_string()),
        None,
        agent_override,
        None,
        None,
        None,
        None,
        limit,
        dry_run,
        allow_unverified,
        false,
        false,
        json_output,
    ))
    .await
}

struct PickArgs {
    query: Option<String>,
    copy: bool,
    print: bool,
    id_only: bool,
    path: bool,
    open: Option<String>,
    export: Option<String>,
    no_pick: bool,
    source: Option<String>,
    workspace: Option<String>,
    after: Option<String>,
    before: Option<String>,
    limit: i64,
}

/// Resolve one session (interactively or by fuzzy query) and act on it.
async fn cmd_pick(
    db: &Database,
    runner: Option<&AdapterRunner>,
    config: &Config,
    args: PickArgs,
    json_output: bool,
) -> Result<()> {
    use hstry_core::db::ListConversationsOptions;

    let after = args.after.as_deref().map(parse_date_filter).transpose()?;
    let before = args.before.as_deref().map(parse_date_filter).transpose()?;
    let workspace_like = args.workspace.as_ref().map(|value| format!("%{value}%"));

    let summaries = db
        .list_conversation_summaries(ListConversationsOptions {
            source_id: args.source.clone(),
            workspace: workspace_like,
            after,
            before,
            limit: Some(args.limit),
        })
        .await?;

    if summaries.is_empty() {
        anyhow::bail!("No sessions found. Try adjusting --source/--workspace/--after/--before.");
    }

    let candidates: Vec<pick::Candidate> = summaries
        .iter()
        .map(|summary| {
            let conv = &summary.conversation;
            let title = conv
                .title
                .clone()
                .or_else(|| summary.first_user_message.clone())
                .unwrap_or_else(|| "(untitled)".to_string());
            let date = conv.created_at.format("%Y-%m-%d %H:%M").to_string();
            let workspace = conv.workspace.clone().unwrap_or_default();
            let id_short = conv.id.to_string()[..8].to_string();
            let label = format!(
                "[{}] {}  {}  {}  ({})",
                conv.source_id, date, workspace, title, id_short
            );
            let first = summary.first_user_message.clone().unwrap_or_default();
            pick::Candidate::new(
                conv.id,
                label,
                &[
                    title.as_str(),
                    workspace.as_str(),
                    conv.source_id.as_str(),
                    first.as_str(),
                    &conv.id.to_string(),
                ],
            )
        })
        .collect();

    let query = args.query.clone().unwrap_or_default();
    let selected = if !args.no_pick && pick::interactive_available() {
        match pick::pick_interactive(&candidates, &query)? {
            Some(id) => id,
            None => return Ok(()),
        }
    } else {
        let ranked = pick::rank(&candidates, &query);
        let index = ranked.first().copied().ok_or_else(|| {
            anyhow::anyhow!("No session matches '{query}'. Run without --no-pick for the picker.")
        })?;
        candidates[index].id
    };

    let summary = summaries
        .iter()
        .find(|summary| summary.conversation.id == selected)
        .ok_or_else(|| anyhow::anyhow!("Selected session is no longer in the candidate list"))?;
    let conv = &summary.conversation;

    // `--copy` is the default action; it exists so scripts can be explicit.
    let _ = args.copy;

    if args.id_only {
        if json_output {
            println!(
                "{}",
                serde_json::json!({"id": conv.id, "source": conv.source_id})
            );
        } else {
            println!("{}", conv.id);
        }
        return Ok(());
    }

    if args.path {
        let sources = db.list_sources().await?;
        let path = sources
            .iter()
            .find(|source| source.id == conv.source_id)
            .and_then(|source| source.path.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("No on-disk path recorded for source '{}'", conv.source_id)
            })?;
        if json_output {
            println!(
                "{}",
                serde_json::json!({"id": conv.id, "source": conv.source_id, "path": path})
            );
        } else {
            println!("{path}");
        }
        return Ok(());
    }

    if let Some(format) = args.export {
        let runner =
            runner.ok_or_else(|| anyhow::anyhow!("No JavaScript runtime found for export."))?;
        return cmd_export(
            db,
            runner,
            &format,
            &conv.id.to_string(),
            None,
            None,
            Vec::new(),
            None,
            false,
            false,
            json_output,
        )
        .await;
    }

    if let Some(agent) = args.open {
        let runner =
            runner.ok_or_else(|| anyhow::anyhow!("No JavaScript runtime found for open."))?;
        return cmd_resume(
            db,
            runner,
            config,
            Some(conv.id.to_string()),
            None,
            Some(agent),
            None,
            None,
            None,
            None,
            args.limit,
            false,
            false,
            false,
            false,
            json_output,
        )
        .await;
    }

    // Copy (default) or print the transcript.
    let messages = db.get_messages(conv.id).await?;
    let transcript = pick::format_transcript(
        conv.title
            .as_deref()
            .or(summary.first_user_message.as_deref()),
        conv.id,
        &conv.source_id,
        conv.workspace.as_deref(),
        conv.created_at,
        &messages,
    );

    if args.print {
        println!("{transcript}");
        return Ok(());
    }

    match pick::copy_to_clipboard(&transcript) {
        Ok(()) => {
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({"id": conv.id, "copied": true, "chars": transcript.chars().count()})
                );
            } else {
                eprintln!(
                    "Copied {} of '{}' to the clipboard.",
                    conv.id,
                    conv.title.as_deref().unwrap_or("(untitled)")
                );
            }
            Ok(())
        }
        Err(error) => {
            eprintln!("Clipboard unavailable ({error}); printing transcript instead.");
            println!("{transcript}");
            Ok(())
        }
    }
}

async fn cmd_resume(
    db: &Database,
    runner: &AdapterRunner,
    config: &Config,
    id: Option<String>,
    search_query: Option<String>,
    agent_override: Option<String>,
    source_filter: Option<String>,
    workspace_filter: Option<String>,
    after_str: Option<String>,
    before_str: Option<String>,
    limit: i64,
    dry_run: bool,
    allow_unverified: bool,
    pick: bool,
    decide: bool,
    json_output: bool,
) -> Result<()> {
    use hstry_core::db::ListConversationsOptions;

    // Machine-readable resume is a plan, never a false claim that a process launched.
    let dry_run = dry_run || json_output;
    let agent_name = agent_override
        .as_deref()
        .unwrap_or(&config.resume.default_agent);

    let agent_config = config
        .resume
        .agents
        .get(agent_name)
        .ok_or_else(|| {
            let available: Vec<_> = config.resume.agents.keys().collect();
            anyhow::anyhow!(
                "No resume configuration for agent '{agent_name}'. Available: {available:?}\n\
                 Add [resume.agents.{agent_name}] to your config.toml"
            )
        })?
        .clone();

    // Parse date filters
    let after = after_str.as_deref().map(parse_date_filter).transpose()?;
    let before = before_str.as_deref().map(parse_date_filter).transpose()?;

    // Interactive fzf picker mode
    if pick {
        return run_fzf_picker(
            db,
            runner,
            config,
            source_filter,
            workspace_filter,
            after,
            before,
            limit,
            agent_override,
            dry_run,
            allow_unverified,
            json_output,
        )
        .await;
    }

    // Step 1: Resolve the conversation
    let conversation = if let Some(ref id_str) = id {
        // Direct ID lookup
        resolve_conversation_by_id(db, id_str).await?
    } else if decide {
        let query = search_query.as_deref().unwrap_or_default().trim();
        if query.is_empty() {
            anyhow::bail!(
                "--decide needs a description: hstry resume --search \"the session where ...\" --decide"
            );
        }
        let recall = hstry_core::decision::SessionRecallOptions::from_config(&config.decision);
        let report = db
            .recall_sessions(
                query,
                hstry_core::db::SearchOptions {
                    source_id: source_filter.clone(),
                    workspace: workspace_filter.clone(),
                    after,
                    before,
                    ..Default::default()
                },
                &recall,
            )
            .await?;
        for warning in &report.warnings {
            eprintln!("warning: {warning}");
        }
        if report.sessions.is_empty() {
            anyhow::bail!(
                "No session matched '{query}'{}",
                report
                    .warnings
                    .first()
                    .map(|w| format!(" ({w})"))
                    .unwrap_or_default()
            );
        }
        if json_output || report.sessions.len() == 1 {
            if json_output {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "query": query,
                        "model": report.model,
                        "degraded": report.degraded,
                        "sessions": report.sessions,
                        "warnings": report.warnings,
                    })),
                    error: None,
                });
            }
            db.get_conversation(report.sessions[0].conversation_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Conversation not found in database"))?
        } else {
            eprintln!(
                "Found {} candidate sessions for '{query}':\n",
                report.sessions.len()
            );
            for (i, session) in report.sessions.iter().enumerate() {
                let probability = session
                    .decision
                    .as_ref()
                    .map_or("-".to_string(), |d| format!("{:.2}", d.match_probability));
                eprintln!(
                    "  {:>3}) p={probability} [{}] {}  {}",
                    i + 1,
                    session.harness,
                    session.title.as_deref().unwrap_or("(untitled)"),
                    session.workspace.as_deref().unwrap_or("")
                );
            }
            eprintln!();
            eprint!("Select (1-{}): ", report.sessions.len());
            std::io::stderr().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let choice: usize = input
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid selection"))?;
            if choice == 0 || choice > report.sessions.len() {
                anyhow::bail!("Selection out of range");
            }
            db.get_conversation(report.sessions[choice - 1].conversation_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Conversation not found in database"))?
        }
    } else if let Some(ref query) = search_query {
        // Search and pick
        let workspace_filter_like = workspace_filter.as_ref().map(|v| format!("%{v}%"));
        let conversations = db
            .list_conversation_summaries(ListConversationsOptions {
                source_id: source_filter.clone(),
                workspace: workspace_filter_like.clone(),
                after,
                before,
                limit: Some(limit),
            })
            .await?;

        // Filter by search query (fuzzy match on title + first message)
        let query_lower = query.to_lowercase();
        let mut matches: Vec<_> = conversations
            .into_iter()
            .filter(|cs| {
                let title_match = cs
                    .conversation
                    .title
                    .as_ref()
                    .is_some_and(|t| t.to_lowercase().contains(&query_lower));
                let msg_match = cs
                    .first_user_message
                    .as_ref()
                    .is_some_and(|m| m.to_lowercase().contains(&query_lower));
                let workspace_match = cs
                    .conversation
                    .workspace
                    .as_ref()
                    .is_some_and(|w| w.to_lowercase().contains(&query_lower));
                title_match || msg_match || workspace_match
            })
            .collect();

        if matches.is_empty() {
            let search_opts = hstry_core::db::SearchOptions {
                source_id: source_filter.clone(),
                workspace: workspace_filter.clone(),
                limit: Some(limit),
                ..Default::default()
            };
            let hits = db.search(query, search_opts).await?;
            if hits.is_empty() {
                anyhow::bail!("No conversations found matching '{query}'");
            }
            // Use the top hit's conversation
            let top_hit = &hits[0];
            db.get_conversation(top_hit.conversation_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Conversation not found in database"))?
        } else if matches.len() == 1 {
            matches.remove(0).conversation
        } else {
            // Multiple matches: show numbered list for user to pick
            if json_output {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(
                        &matches
                            .iter()
                            .enumerate()
                            .map(|(i, cs)| {
                                serde_json::json!({
                                    "index": i + 1,
                                    "id": cs.conversation.id,
                                    "title": cs.conversation.title,
                                    "source": cs.conversation.source_id,
                                    "workspace": cs.conversation.workspace,
                                    "created_at": cs.conversation.created_at,
                                    "messages": cs.message_count,
                                })
                            })
                            .collect::<Vec<_>>(),
                    ),
                    error: None,
                });
            }

            eprintln!(
                "Found {} conversations matching '{query}':\n",
                matches.len()
            );
            for (i, cs) in matches.iter().enumerate() {
                let title = cs
                    .conversation
                    .title
                    .as_deref()
                    .or(cs.first_user_message.as_deref())
                    .unwrap_or("(untitled)");
                let truncated = if title.len() > 80 {
                    format!("{}...", &title[..77])
                } else {
                    title.to_string()
                };
                let source = &cs.conversation.source_id;
                let date = cs.conversation.created_at.format("%Y-%m-%d %H:%M");
                let workspace = cs.conversation.workspace.as_deref().unwrap_or("");
                let ws_short = workspace
                    .strip_prefix("/Users/")
                    .and_then(|s| s.split_once('/').map(|(_, rest)| format!("~/{rest}")))
                    .unwrap_or_else(|| workspace.to_string());

                eprintln!("  {i:>3}) [{source}] {date}  {ws_short}", i = i + 1);
                eprintln!("       {truncated}");
            }
            eprintln!();

            // Read user selection
            eprint!("Select (1-{}): ", matches.len());
            std::io::stderr().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let choice: usize = input
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid selection"))?;
            if choice == 0 || choice > matches.len() {
                anyhow::bail!("Selection out of range");
            }
            matches.remove(choice - 1).conversation
        }
    } else {
        // No ID and no search: list recent and pick
        let workspace_filter_like = workspace_filter.as_ref().map(|v| format!("%{v}%"));
        let conversations = db
            .list_conversation_summaries(ListConversationsOptions {
                source_id: source_filter.clone(),
                workspace: workspace_filter_like,
                after,
                before,
                limit: Some(limit),
            })
            .await?;

        if conversations.is_empty() {
            anyhow::bail!("No conversations found. Try adjusting filters.");
        }

        if json_output {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(
                    &conversations
                        .iter()
                        .enumerate()
                        .map(|(i, cs)| {
                            serde_json::json!({
                                "index": i + 1,
                                "id": cs.conversation.id,
                                "title": cs.conversation.title,
                                "source": cs.conversation.source_id,
                                "workspace": cs.conversation.workspace,
                                "created_at": cs.conversation.created_at,
                                "messages": cs.message_count,
                            })
                        })
                        .collect::<Vec<_>>(),
                ),
                error: None,
            });
        }

        eprintln!("Recent conversations:\n");
        for (i, cs) in conversations.iter().enumerate() {
            let title = cs
                .conversation
                .title
                .as_deref()
                .or(cs.first_user_message.as_deref())
                .unwrap_or("(untitled)");
            let truncated = if title.len() > 80 {
                format!("{}...", &title[..77])
            } else {
                title.to_string()
            };
            let source = &cs.conversation.source_id;
            let date = cs.conversation.created_at.format("%Y-%m-%d %H:%M");
            let workspace = cs.conversation.workspace.as_deref().unwrap_or("");
            let ws_short = workspace
                .strip_prefix("/Users/")
                .and_then(|s| s.split_once('/').map(|(_, rest)| format!("~/{rest}")))
                .unwrap_or_else(|| workspace.to_string());

            eprintln!("  {i:>3}) [{source}] {date}  {ws_short}", i = i + 1);
            eprintln!("       {truncated}");
        }
        eprintln!();

        eprint!("Select (1-{}): ", conversations.len());
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let choice: usize = input
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid selection"))?;
        if choice == 0 || choice > conversations.len() {
            anyhow::bail!("Selection out of range");
        }
        conversations[choice - 1].conversation.clone()
    };

    // Step 2: Determine source adapter
    let source = db
        .get_source(&conversation.source_id)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("Source '{}' not found in database", conversation.source_id)
        })?;
    let source_adapter = &source.adapter;

    // Step 3: Check for same-agent fast path
    let original_file = conversation
        .metadata
        .get("file")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);

    let is_same_agent = source_adapter == &agent_config.format;
    let original_exists = original_file.as_ref().is_some_and(|p| p.is_file());

    if is_same_agent && original_exists {
        let Some(session_path) = original_file.as_ref() else {
            anyhow::bail!("Missing original session file metadata");
        };
        let workspace = conversation.workspace.as_deref().unwrap_or(".");

        if dry_run {
            if json_output {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(&serde_json::json!({
                        "action": "direct_resume",
                        "launched": false,
                        "native_verification": "not_checked",
                        "argv": build_resume_command(&agent_config, session_path, &conversation)?,
                        "agent": agent_name,
                        "session_path": session_path,
                        "workspace": workspace,
                        "conversation_id": conversation.id,
                        "title": conversation.title,
                    })),
                    error: None,
                });
            }
            println!("Would resume directly (same agent, original file exists):");
            println!("  Agent:    {agent_name}");
            println!("  Session:  {}", session_path.display());
            println!("  Workspace: {workspace}");
            let cmd = build_resume_command(&agent_config, session_path, &conversation)?;
            println!("  Arguments: {cmd:?}");
            return Ok(());
        }

        if !json_output {
            eprintln!("Resuming {} session directly in {workspace}", agent_name);
        }

        let cmd = build_resume_command(&agent_config, session_path, &conversation)?;
        launch_agent(&cmd, workspace, json_output)?;
        return Ok(());
    }

    // Step 4: Convert and place
    let adapter_path = runner.find_adapter(&agent_config.format).ok_or_else(|| {
        anyhow::anyhow!(
            "No adapter found for format '{}'. Is it installed and enabled?",
            agent_config.format
        )
    })?;

    // A cross-agent continuation is a new native session, with explicit provenance.
    let mut target_conversation = conversation.clone();
    target_conversation.external_id = Some(resume::fresh_session_id(&agent_config.format));
    target_conversation.metadata["hstry_origin"] = serde_json::json!({"conversation_id":conversation.id,"source":conversation.source_id,"external_id":conversation.external_id});

    // Load messages and build export conversation
    let messages = db.get_messages(conversation.id).await?;
    let parsed_messages: Vec<ParsedMessage> = messages
        .into_iter()
        .map(|m| ParsedMessage {
            role: m.role.to_string(),
            content: m.content,
            created_at: m.created_at.map(|dt| dt.timestamp_millis()),
            model: m.model,
            tokens: m.tokens,
            cost_usd: m.cost_usd,
            parts: Some(m.parts_json),
            tool_calls: None,
            metadata: Some(m.metadata),
        })
        .collect();

    let export_conv = ExportConversation {
        external_id: target_conversation.external_id.clone(),
        readable_id: conversation.readable_id.clone(),
        title: conversation.title.clone(),
        created_at: conversation.created_at.timestamp_millis(),
        updated_at: conversation.updated_at.map(|dt| dt.timestamp_millis()),
        model: conversation.model.clone(),
        provider: conversation.provider.clone(),
        workspace: conversation.workspace.clone(),
        tokens_in: conversation.tokens_in,
        tokens_out: conversation.tokens_out,
        cost_usd: conversation.cost_usd,
        messages: parsed_messages,
        metadata: Some(target_conversation.metadata.clone()),
        version: Some(u64::try_from(conversation.version).unwrap_or(0)),
        message_count: Some(u32::try_from(conversation.message_count).unwrap_or(0)),
    };

    let export_opts = ExportOptions {
        format: agent_config.format.clone(),
        pretty: Some(false),
        include_tools: Some(true),
        include_attachments: Some(true),
    };

    let result = runner
        .export(&adapter_path, vec![export_conv], export_opts)
        .await?;

    // Qualified detached Pi exports allocate their own native target identity.
    // The resume plan must describe the actual artifact, not an earlier guess.
    if let Some(target_id) = result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("fidelityReports"))
        .and_then(serde_json::Value::as_array)
        .and_then(|reports| reports.first())
        .and_then(|report| report.get("targetSessionId"))
        .and_then(serde_json::Value::as_str)
    {
        target_conversation.external_id = Some(target_id.to_owned());
    }

    // Step 5: Place the exported file(s) in the agent's native session directory
    let session_dir = Config::expand_path(&agent_config.session_dir);
    let placed_paths = place_exported_session(&result, &session_dir, &target_conversation, true)?;

    if placed_paths.is_empty() {
        anyhow::bail!("Export produced no files to place");
    }

    let primary_path = &placed_paths[0];
    let workspace = conversation.workspace.as_deref().unwrap_or(".");

    if dry_run {
        if json_output {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(&serde_json::json!({
                    "action": "convert_and_resume",
                    "launched": false,
                    "native_verification": "not_checked",
                    "fidelity": "adapter_projection_not_runtime_state",
                    "adapter_fidelity": result.metadata,
                    "warnings": ["Native load/continuation is not verified for this installed agent version; runtime state, permissions, reasoning signatures and attachment availability may not survive conversion"],
                    "target_session_id": target_conversation.external_id,
                    "origin": target_conversation.metadata["hstry_origin"],
                    "requires_allow_unverified": true,
                    "argv": build_resume_command(&agent_config, primary_path, &target_conversation)?,
                    "agent": agent_name,
                    "source_adapter": source_adapter,
                    "target_format": agent_config.format,
                    "placed_files": placed_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "workspace": workspace,
                    "conversation_id": conversation.id,
                    "title": conversation.title,
                })),
                error: None,
            });
        }
        println!("Would convert and resume:");
        println!("  Agent:    {agent_name}");
        println!("  Source:   {source_adapter}");
        println!("  Format:   {}", agent_config.format);
        for p in &placed_paths {
            println!("  Placed:   {}", p.display());
        }
        println!("  Workspace: {workspace}");
        let cmd = build_resume_command(&agent_config, primary_path, &target_conversation)?;
        println!("  Arguments: {cmd:?}");
        return Ok(());
    }

    if !allow_unverified {
        anyhow::bail!(
            "Converted transcripts have not been verified against this installed agent version. Inspect --dry-run --json; use --allow-unverified only to explicitly accept this risk. No session files were written."
        );
    }
    let command = build_resume_command(&agent_config, primary_path, &target_conversation)?;
    which::which(&command[0])
        .map_err(|_| anyhow::anyhow!("Target executable is not installed: {}", command[0]))?;
    if !Path::new(workspace).is_dir() {
        anyhow::bail!("Recorded workspace does not exist; no session files were written");
    }
    place_exported_session(&result, &session_dir, &target_conversation, false)?;
    eprintln!(
        "Warning: conversion is an adapter projection; native continuation is not verified for this installed agent version."
    );
    if !json_output {
        eprintln!(
            "Converted {source_adapter} -> {} ({} file(s))",
            agent_config.format,
            placed_paths.len()
        );
    }

    launch_agent(&command, workspace, json_output)?;
    Ok(())
}

/// Resolve a conversation by UUID, partial UUID, or external_id.
async fn resolve_conversation_by_id(db: &Database, id_str: &str) -> Result<Conversation> {
    // Try full UUID first
    if let Ok(uuid) = uuid::Uuid::parse_str(id_str)
        && let Some(conv) = db.get_conversation(uuid).await?
    {
        return Ok(conv);
    }

    // Try partial UUID match or external_id match
    let all = db
        .list_conversations(hstry_core::db::ListConversationsOptions {
            limit: None,
            ..Default::default()
        })
        .await?;

    let matches: Vec<_> = all
        .into_iter()
        .filter(|c| {
            let id_match = c.id.to_string().starts_with(id_str);
            let ext_match = c
                .external_id
                .as_ref()
                .is_some_and(|e| e.starts_with(id_str) || e == id_str);
            let readable_match = c
                .readable_id
                .as_deref()
                .is_some_and(|r| r == id_str || r.starts_with(&format!("{id_str}-")));
            id_match || ext_match || readable_match
        })
        .collect();

    match matches.len() {
        0 => anyhow::bail!("No conversation found matching '{id_str}'"),
        1 => matches
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No conversation found matching '{id_str}'")),
        n => anyhow::bail!(
            "Ambiguous ID '{id_str}': matched {n} conversations. Use a longer prefix."
        ),
    }
}

#[derive(Debug, Serialize)]
struct RemoveConversationResult {
    id: uuid::Uuid,
    source_id: String,
    external_id: Option<String>,
    title: Option<String>,
    messages: i64,
    removed: bool,
}

async fn cmd_remove(
    db: &Database,
    id: &str,
    yes: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<()> {
    let conversation = resolve_conversation_by_id(db, id).await?;
    let messages = db.count_messages_for_conversation(conversation.id).await?;
    let should_remove = yes && !dry_run;

    if should_remove {
        db.delete_conversations_batch(&[conversation.id]).await?;
    }

    let result = RemoveConversationResult {
        id: conversation.id,
        source_id: conversation.source_id,
        external_id: conversation.external_id,
        title: conversation.title,
        messages,
        removed: should_remove,
    };

    if json_output {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(result),
            error: None,
        });
    }

    let title = result.title.as_deref().unwrap_or("Untitled conversation");
    if should_remove {
        println!(
            "Removed '{title}' ({id}) and {messages} message(s)",
            id = result.id
        );
    } else {
        println!("Would remove:");
        println!("  Title:    {title}");
        println!("  ID:       {}", result.id);
        println!("  Source:   {}", result.source_id);
        println!("  Messages: {messages}");
        println!();
        println!("Run `hstry remove {} --yes` to confirm.", result.id);
    }

    Ok(())
}

/// Parse argument templates before substituting source data.
fn build_resume_command(
    agent_config: &hstry_core::config::AgentResumeConfig,
    session_path: &Path,
    conversation: &Conversation,
) -> Result<Vec<String>> {
    let id_string = conversation.id.to_string();
    let session_id = conversation.external_id.as_deref().unwrap_or(&id_string);
    resume::arguments(
        &agent_config.command,
        session_path,
        session_id,
        conversation.workspace.as_deref().unwrap_or("."),
    )
}

/// Place exported session files into the agent's native session directory.
///
/// Adapters may include a `root` prefix in their file paths (e.g., `sessions/...`).
/// Since `session_dir` already points to the target directory, we strip the root prefix.
fn place_exported_session(
    result: &hstry_runtime::ExportResult,
    session_dir: &Path,
    conversation: &Conversation,
    dry_run: bool,
) -> Result<Vec<PathBuf>> {
    let id = conversation
        .external_id
        .clone()
        .unwrap_or_else(|| conversation.id.to_string());
    let mut result = result.clone();
    if let Some(origin) = conversation.metadata.get("hstry_origin") {
        // Kept outside native message files, which may discard unknown metadata.
        result.files.get_or_insert_with(Vec::new).push(hstry_runtime::runner::ExportFile {
            path:format!(".hstry-origin/{id}.json"),
            content:serde_json::to_string(&serde_json::json!({"origin":origin,"target_session_id":id,"target_format":result.format}))?,
            encoding:None,
        });
    }
    resume::place(&result, session_dir, &id, dry_run)
}

/// Launch an agent process in the given workspace directory.
fn launch_agent(argv: &[String], workspace: &str, json_output: bool) -> Result<()> {
    if json_output {
        anyhow::bail!("JSON resume must return a plan without launching");
    }
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("Empty resume command"))?;
    eprintln!("Launching: {argv:?}");
    eprintln!("Workspace: {workspace}");

    let status = ProcessCommand::new(program)
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| anyhow::anyhow!("Failed to launch '{program}': {e}"))?;

    if !status.success() {
        anyhow::bail!("Agent exited with status: {status}");
    }

    Ok(())
}

async fn cmd_index(_config: &Config, db: &Database, rebuild: bool, json: bool) -> Result<()> {
    let total = if rebuild {
        db.rebuild_search_fts().await?
    } else {
        0
    };

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(serde_json::json!({
                "indexed": total,
                "rebuild": rebuild,
                "backend": "sqlite-fts5",
            })),
            error: None,
        });
    }

    if rebuild {
        println!("Rebuilt SQLite FTS search index ({total} messages).");
    } else {
        println!("Search uses SQLite FTS5 and stays up to date via triggers.");
    }

    Ok(())
}

async fn cmd_stats(db: &Database, json: bool) -> Result<()> {
    let sources = db.list_sources().await?;
    let conv_count = db.count_conversations().await?;
    let msg_count = db.count_messages().await?;
    let sources_count = i64::try_from(sources.len()).unwrap_or(i64::MAX);
    let per_source = db.get_source_stats().await?;
    let activity = db.get_activity_stats(30).await?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(StatsSummary {
                sources: sources_count,
                conversations: conv_count,
                messages: msg_count,
                per_source,
                activity,
            }),
            error: None,
        });
    }

    // Header
    println!("\x1b[1mDatabase Statistics\x1b[0m");
    println!();

    // Totals
    println!("\x1b[1;34mTotals\x1b[0m");
    println!("  Sources:       {sources_count}");
    println!("  Conversations: {conv_count}");
    println!("  Messages:      {msg_count}");
    println!();

    // Activity
    println!("\x1b[1;34mActivity\x1b[0m");
    println!("  Today:      {:>6} conversations", activity.today);
    println!("  This week:  {:>6} conversations", activity.week);
    println!("  This month: {:>6} conversations", activity.month);
    println!();

    // Per-source stats
    if !per_source.is_empty() {
        println!("\x1b[1;34mPer Source\x1b[0m");
        println!(
            "  {:<15} {:<12} {:>8} {:>10} {:>12}",
            "SOURCE", "ADAPTER", "CONVS", "MSGS", "LAST SYNC"
        );
        println!("  {}", "-".repeat(60));
        for stats in &per_source {
            let last_sync = stats
                .last_sync_at
                .map(pretty::relative_time_short)
                .unwrap_or_else(|| "never".to_string());
            println!(
                "  {:<15} {:<12} {:>8} {:>10} {:>12}",
                truncate_title(&stats.source_id, 15),
                truncate_title(&stats.adapter, 12),
                stats.conversations,
                stats.messages,
                last_sync
            );
        }
        println!();
    }

    // Date range
    let oldest = per_source.iter().filter_map(|s| s.oldest).min();
    let newest = per_source.iter().filter_map(|s| s.newest).max();
    if let (Some(oldest), Some(newest)) = (oldest, newest) {
        println!("\x1b[1;34mDate Range\x1b[0m");
        println!("  Oldest: {}", oldest.format("%Y-%m-%d"));
        println!("  Newest: {}", newest.format("%Y-%m-%d"));
    }

    Ok(())
}

#[derive(Debug, Serialize)]
struct DedupResult {
    duplicates_found: usize,
    conversations_removed: usize,
    messages_removed: usize,
    dry_run: bool,
}

async fn cmd_dedup(
    db: &Database,
    dry_run: bool,
    source_filter: Option<String>,
    json: bool,
) -> Result<()> {
    use std::collections::HashMap;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let opts = hstry_core::db::ListConversationsOptions {
        source_id: source_filter,
        workspace: None,
        after: None,
        before: None,
        limit: None,
    };

    let conversations = db.list_conversations(opts).await?;

    if !json {
        println!(
            "Scanning {} conversations for duplicates...",
            conversations.len()
        );
    }

    // Group conversations by a hash of their full content
    let mut groups: HashMap<u64, Vec<Conversation>> = HashMap::new();

    for conv in conversations {
        let messages = db.get_messages(conv.id).await?;

        // Hash all message content for accurate dedup
        let mut hasher = DefaultHasher::new();
        conv.source_id.hash(&mut hasher);
        for msg in &messages {
            msg.role.to_string().hash(&mut hasher);
            msg.content.hash(&mut hasher);
        }
        let hash = hasher.finish();

        groups.entry(hash).or_default().push(conv);
    }

    // Find groups with duplicates
    let mut duplicates_found = 0usize;
    let mut to_remove: Vec<uuid::Uuid> = Vec::new();

    for (_key, mut convs) in groups {
        if convs.len() > 1 {
            duplicates_found += convs.len() - 1;
            // Sort by updated_at descending, keep the most recent
            convs.sort_by(|a, b| {
                let a_time = a.updated_at.unwrap_or(a.created_at);
                let b_time = b.updated_at.unwrap_or(b.created_at);
                b_time.cmp(&a_time)
            });
            // Keep first (most recent), mark rest for removal
            for conv in convs.into_iter().skip(1) {
                to_remove.push(conv.id);
            }
        }
    }

    if !json && !to_remove.is_empty() {
        println!("Found {} duplicate conversations", duplicates_found);
    }

    // Count messages that will be removed (use lightweight count query)
    let mut messages_removed = 0usize;
    for conv_id in &to_remove {
        let count = db.count_messages_for_conversation(*conv_id).await?;
        let count = usize::try_from(count.max(0)).unwrap_or(usize::MAX);
        messages_removed = messages_removed.saturating_add(count);
    }

    if !dry_run && !to_remove.is_empty() {
        // Batch delete all duplicates in a single transaction
        db.delete_conversations_batch(&to_remove).await?;
    }

    let result = DedupResult {
        duplicates_found,
        conversations_removed: to_remove.len(),
        messages_removed,
        dry_run,
    };

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(result),
            error: None,
        });
    }

    if to_remove.is_empty() {
        println!("No duplicates found.");
    } else if dry_run {
        println!(
            "Would remove {} conversations ({} messages)",
            result.conversations_removed, result.messages_removed
        );
        println!("Run without --dry-run to actually remove them.");
    } else {
        println!(
            "Removed {} duplicate conversations ({} messages)",
            result.conversations_removed, result.messages_removed
        );
    }

    Ok(())
}

// =============================================================================
// Reseed / Verify (trx-hjjw)
// =============================================================================

#[derive(Debug, Serialize)]
struct ReseedResult {
    source: String,
    purged_conversations: i64,
    purged_messages: i64,
    imported_conversations: usize,
    imported_messages: usize,
    deduped_messages: i64,
    indexed_messages: usize,
    bulk_mode: bool,
    dry_run: bool,
}

async fn cmd_reseed(
    db: &Database,
    runner: &AdapterRunner,
    source_id: &str,
    do_dedup: bool,
    do_index: bool,
    bulk_mode: bool,
    dry_run: bool,
    drop_source: bool,
    json: bool,
) -> Result<()> {
    let Some(source) = db.get_source(source_id).await? else {
        if json {
            return emit_json(JsonResponse::<()> {
                ok: false,
                result: None,
                error: Some(format!("Source '{source_id}' not found")),
            });
        }
        anyhow::bail!("Source '{source_id}' not found");
    };

    if !json {
        println!(
            "Reseeding source '{source_id}' ({adapter})",
            adapter = source.adapter
        );
        if dry_run {
            println!("  (dry run — nothing will be modified)");
        }
    }

    if dry_run {
        let (convs, msgs) = db.count_source_data(source_id).await?;
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(ReseedResult {
                    source: source_id.to_string(),
                    purged_conversations: convs,
                    purged_messages: msgs,
                    imported_conversations: 0,
                    imported_messages: 0,
                    deduped_messages: 0,
                    indexed_messages: 0,
                    bulk_mode,
                    dry_run: true,
                }),
                error: None,
            });
        }
        println!("  Would purge {convs} conversations / {msgs} messages");
        println!("  Would re-import from {:?}", source.path);
        if do_dedup {
            println!("  Would run conversation-local dedup");
        }
        if do_index {
            println!("  Would rebuild search index for source");
        }
        return Ok(());
    }

    // Pre-purge counts inform the result.
    let (pre_convs, pre_msgs) = db.count_source_data(source_id).await?;

    // IMPORTANT: purge BEFORE begin_bulk_reseed(). begin_bulk_reseed drops
    // idx_messages_conv_idx to speed up inserts, but that also makes the
    // cascading DELETEs below table-scan. Deleting first keeps the index
    // online for the purge and only drops it for the re-import.
    let purge = db.purge_source(source_id, drop_source).await?;
    if !json {
        println!(
            "  Purged {} conversations / {} messages / {} events",
            purge.conversations, purge.messages, purge.message_events
        );
    }

    // Re-create the source if it was dropped. Otherwise, we still need a
    // fresh copy with last_sync_at=None and cursor cleared — leaving them set
    // makes the adapter filter on "only rows since last time" and skip every
    // session in the source, which is the exact bug we are trying to recover
    // from (trx-hjjw rationale).
    let mut reimport_source = source.clone();
    reimport_source.last_sync_at = None;
    if let serde_json::Value::Object(mut map) = reimport_source.config {
        map.remove("cursor");
        map.remove("file_fingerprint");
        map.remove("watermark_at_ms");
        reimport_source.config = serde_json::Value::Object(map);
    }
    db.upsert_source(&reimport_source).await?;

    if bulk_mode {
        db.begin_bulk_reseed().await?;
    }

    // Re-import via the standard sync path. We deliberately reuse sync_source
    // (rather than cmd_import) because it understands cursor / batched
    // streaming for the Pi adapter. A progress spinner shows running totals
    // so the operator has immediate feedback on a multi-minute reseed.
    use indicatif::{ProgressBar, ProgressStyle};
    let pb: Option<ProgressBar> = if json {
        None
    } else {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("  {spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar.set_message("Importing...");
        Some(bar)
    };

    let stats = if let Some(bar) = pb.as_ref() {
        let cb_box: Box<dyn Fn(usize, usize) + Send + Sync> =
            Box::new(move |convs: usize, msgs: usize| {
                bar.set_message(format!(
                    "Importing... {convs} conversations / {msgs} messages"
                ));
            });
        let cb_ref: sync::ProgressCallback<'_> = cb_box.as_ref();
        sync::sync_source_with_progress(db, runner, &reimport_source, Some(cb_ref)).await?
    } else {
        sync::sync_source_with_progress(db, runner, &reimport_source, None).await?
    };
    if let Some(bar) = pb {
        bar.finish_with_message(format!(
            "Imported {} conversations / {} messages",
            stats.conversations, stats.messages
        ));
    }

    let mut deduped = 0i64;
    if do_dedup {
        let pb = if json {
            None
        } else {
            let bar = indicatif::ProgressBar::new_spinner();
            bar.set_style(
                indicatif::ProgressStyle::with_template("  {spinner:.cyan} {msg}")
                    .unwrap_or_else(|_| indicatif::ProgressStyle::default_spinner()),
            );
            bar.enable_steady_tick(std::time::Duration::from_millis(120));
            bar.set_message("Deduplicating turns...");
            Some(bar)
        };
        deduped = db
            .dedup_messages_for_source(Some(source_id), 5, false)
            .await?;
        if let Some(bar) = pb {
            bar.finish_with_message(format!("Dedup removed {deduped} duplicate turns"));
        }
    }

    if bulk_mode {
        db.end_bulk_reseed().await?;
    }

    let mut indexed = 0usize;
    if do_index {
        let pb = if json {
            None
        } else {
            let bar = indicatif::ProgressBar::new_spinner();
            bar.set_style(
                indicatif::ProgressStyle::with_template("  {spinner:.cyan} {msg}")
                    .unwrap_or_else(|_| indicatif::ProgressStyle::default_spinner()),
            );
            bar.enable_steady_tick(std::time::Duration::from_millis(120));
            bar.set_message("Rebuilding SQLite FTS search index...");
            Some(bar)
        };
        indexed = db.rebuild_search_fts().await?;
        if let Some(bar) = pb {
            bar.finish_with_message(format!("Indexed {indexed} messages"));
        }
    }

    let _ = pre_convs;
    let _ = pre_msgs;
    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(ReseedResult {
                source: source_id.to_string(),
                purged_conversations: purge.conversations,
                purged_messages: purge.messages,
                imported_conversations: stats.conversations,
                imported_messages: stats.messages,
                deduped_messages: deduped,
                indexed_messages: indexed,
                bulk_mode,
                dry_run: false,
            }),
            error: None,
        });
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct VerifyDrift {
    source: String,
    db_conversations: i64,
    db_messages: i64,
    on_disk_conversations: usize,
    on_disk_messages: usize,
    drifted: bool,
    repaired: bool,
}

#[derive(Debug, Serialize)]
struct VerifyResult {
    sources: Vec<VerifyDrift>,
    total_drifted: usize,
    total_repaired: usize,
}

async fn cmd_verify(
    db: &Database,
    runner: &AdapterRunner,
    source_filter: Option<String>,
    repair: bool,
    json: bool,
) -> Result<()> {
    let mut targets: Vec<Source> = Vec::new();
    if let Some(id) = source_filter.clone() {
        if let Some(src) = db.get_source(&id).await? {
            targets.push(src);
        }
    } else {
        for src in db.list_sources().await? {
            targets.push(src);
        }
    }

    let mut report = VerifyResult {
        sources: Vec::new(),
        total_drifted: 0,
        total_repaired: 0,
    };

    for source in &targets {
        let Some(adapter_path) = runner.find_adapter(&source.adapter) else {
            continue;
        };
        let Some(path) = source.path.as_ref() else {
            continue;
        };

        let parsed = match runner
            .parse(
                &adapter_path,
                path,
                hstry_runtime::runner::ParseOptions {
                    since: None,
                    limit: None,
                    include_tools: true,
                    include_attachments: false,
                    cursor: None,
                    batch_size: None,
                },
            )
            .await
        {
            Ok(c) => c,
            Err(err) => {
                if !json {
                    eprintln!("  {} ({}): parse error: {err}", source.id, source.adapter);
                }
                continue;
            }
        };
        let on_disk_convs = parsed.len();
        let on_disk_msgs: usize = parsed.iter().map(|c| c.messages.len()).sum();

        let (db_convs, db_msgs) = db.count_source_data(&source.id).await?;
        let on_disk_convs_i64 = i64::try_from(on_disk_convs).unwrap_or(i64::MAX);
        let on_disk_msgs_i64 = i64::try_from(on_disk_msgs).unwrap_or(i64::MAX);
        let drifted = on_disk_convs_i64 != db_convs || on_disk_msgs_i64 != db_msgs;

        let mut repaired = false;
        if drifted && repair {
            // Reseed the drifted source. Use the same defaults as `cmd_reseed`.
            cmd_reseed(db, runner, &source.id, true, true, true, false, false, true)
                .await
                .ok();
            repaired = true;
            report.total_repaired += 1;
        }
        if drifted {
            report.total_drifted += 1;
        }

        if !json {
            let marker = if drifted { "DRIFT" } else { "OK" };
            println!(
                "  [{marker}] {id}: db={db_convs}c/{db_msgs}m disk={on_disk_convs}c/{on_disk_msgs}m{}",
                if repaired { " (repaired)" } else { "" },
                id = source.id
            );
        }

        report.sources.push(VerifyDrift {
            source: source.id.clone(),
            db_conversations: db_convs,
            db_messages: db_msgs,
            on_disk_conversations: on_disk_convs,
            on_disk_messages: on_disk_msgs,
            drifted,
            repaired,
        });
    }

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(report),
            error: None,
        });
    }
    Ok(())
}

// =============================================================================
// Config Commands
// =============================================================================

fn cmd_config(
    config: &Config,
    config_path: &Path,
    command: Option<ConfigCommand>,
    json: bool,
) -> Result<()> {
    match command.unwrap_or(ConfigCommand::Show) {
        ConfigCommand::Show => {
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(config),
                    error: None,
                });
            }

            // Pretty print the config as TOML
            let toml_str = toml::to_string_pretty(config)
                .map_err(|e| anyhow::anyhow!("Failed to serialize config: {e}"))?;
            println!("{toml_str}");
        }

        ConfigCommand::Path => {
            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "path": config_path,
                        "exists": config_path.exists(),
                    })),
                    error: None,
                });
            }

            let config_path_display = config_path.display();
            println!("{config_path_display}");
        }

        ConfigCommand::Edit => {
            // Ensure config file exists
            if !config_path.exists() {
                config.save_to_path(config_path)?;
            }

            // Get editor from EDITOR or VISUAL env var, fallback to common editors
            let editor = std::env::var("EDITOR")
                .or_else(|_| std::env::var("VISUAL"))
                .unwrap_or_else(|_| {
                    // Try common editors
                    for editor in &["nano", "vim", "vi", "notepad"] {
                        if which::which(editor).is_ok() {
                            return editor.to_string();
                        }
                    }
                    "nano".to_string()
                });

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "editor": editor,
                        "path": config_path,
                    })),
                    error: None,
                });
            }

            let status = std::process::Command::new(&editor)
                .arg(config_path)
                .status()?;

            if !status.success() {
                anyhow::bail!("Editor exited with non-zero status");
            }
        }
    }

    Ok(())
}

// =============================================================================
// Remote Commands
// =============================================================================

#[derive(Debug, serde::Serialize)]
struct RemoteStatus {
    name: String,
    host: String,
    enabled: bool,
    database_path: Option<String>,
    cached: bool,
    cache_path: Option<String>,
    cache_size_bytes: Option<u64>,
    cache_modified: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct RemoteFetchSummary {
    remotes: Vec<hstry_core::remote::FetchResult>,
    total_bytes: u64,
}

#[derive(Debug, serde::Serialize)]
struct RemoteSyncSummary {
    results: Vec<hstry_core::remote::SyncResult>,
    total_conversations_added: usize,
    total_conversations_updated: usize,
    total_messages_added: usize,
}

async fn cmd_remote(
    db: &Database,
    config: &Config,
    config_path: &Path,
    command: RemoteCommand,
    json: bool,
) -> Result<()> {
    use hstry_core::config::RemoteConfig;
    use hstry_core::remote;

    match command {
        RemoteCommand::List => {
            let remotes: Vec<RemoteStatus> = config
                .remotes
                .iter()
                .map(|r| {
                    let cache_path = remote::cached_db_path(&r.name);
                    let (cached, cache_size, cache_modified) = if cache_path.exists() {
                        let meta = std::fs::metadata(&cache_path).ok();
                        let size = meta.as_ref().map(std::fs::Metadata::len);
                        let modified = meta.and_then(|m| m.modified().ok()).map(|t| {
                            chrono::DateTime::<chrono::Utc>::from(t)
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string()
                        });
                        (true, size, modified)
                    } else {
                        (false, None, None)
                    };

                    RemoteStatus {
                        name: r.name.clone(),
                        host: r.host.clone(),
                        enabled: r.enabled,
                        database_path: r.database_path.clone(),
                        cached,
                        cache_path: if cached {
                            Some(cache_path.to_string_lossy().to_string())
                        } else {
                            None
                        },
                        cache_size_bytes: cache_size,
                        cache_modified,
                    }
                })
                .collect();

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(&remotes),
                    error: None,
                });
            }

            if remotes.is_empty() {
                println!("No remotes configured.");
                println!("Add one with: hstry remote add <name> <host>");
            } else {
                println!("Configured remotes:");
                for r in &remotes {
                    let status = if r.enabled { "enabled" } else { "disabled" };
                    let cache_info = if r.cached {
                        format!(
                            " (cached: {size})",
                            size = r.cache_size_bytes.map(format_bytes).unwrap_or_default()
                        )
                    } else {
                        " (not cached)".to_string()
                    };
                    println!(
                        "  {name} ({status}) - {host}{cache_info}",
                        name = r.name,
                        host = r.host
                    );
                }
            }
        }

        RemoteCommand::Add {
            name,
            host,
            database_path,
            port,
            identity_file,
        } => {
            // Check if remote with this name already exists
            if config.remotes.iter().any(|r| r.name == name) {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Remote '{name}' already exists")),
                    });
                }
                anyhow::bail!("Remote '{name}' already exists");
            }

            let remote = RemoteConfig {
                name: name.clone(),
                host: host.clone(),
                database_path,
                port,
                identity_file,
                enabled: true,
            };

            let mut config = config.clone();
            config.remotes.push(remote.clone());
            config.save_to_path(config_path)?;

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(remote),
                    error: None,
                });
            }
            println!("Added remote: {name} ({host})");
        }

        RemoteCommand::Remove { name } => {
            let mut config = config.clone();
            let original_len = config.remotes.len();
            config.remotes.retain(|r| r.name != name);

            if config.remotes.len() == original_len {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some(format!("Remote '{name}' not found")),
                    });
                }
                anyhow::bail!("Remote '{name}' not found");
            }

            config.save_to_path(config_path)?;

            // Also remove cached database
            let cache_path = remote::cached_db_path(&name);
            if cache_path.exists() {
                std::fs::remove_file(&cache_path)?;
            }

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({ "removed": name })),
                    error: None,
                });
            }
            println!("Removed remote: {name}");
        }

        RemoteCommand::Test { name } => {
            let remote_config = config
                .remotes
                .iter()
                .find(|r| r.name == name)
                .ok_or_else(|| anyhow::anyhow!("Remote '{name}' not found"))?;

            let transport = remote::SshTransport::from_config(remote_config);

            match transport.test_connection() {
                Ok(()) => {
                    if json {
                        return emit_json(JsonResponse {
                            ok: true,
                            result: Some(serde_json::json!({
                                "name": name,
                                "status": "connected"
                            })),
                            error: None,
                        });
                    }
                    println!("✓ Connection to '{name}' successful");
                }
                Err(e) => {
                    if json {
                        return emit_json(JsonResponse::<()> {
                            ok: false,
                            result: None,
                            error: Some(e.to_string()),
                        });
                    }
                    anyhow::bail!("Connection failed: {e}");
                }
            }
        }

        RemoteCommand::Fetch {
            remote: remote_name,
        } => {
            let remotes_to_fetch: Vec<_> = if let Some(ref name) = remote_name {
                config.remotes.iter().filter(|r| &r.name == name).collect()
            } else {
                config.remotes.iter().filter(|r| r.enabled).collect()
            };

            if remotes_to_fetch.is_empty() {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some("No matching remotes found".to_string()),
                    });
                }
                println!("No matching remotes found.");
                return Ok(());
            }

            let mut results = Vec::new();
            let mut total_bytes = 0u64;

            for remote_config in remotes_to_fetch {
                if !json {
                    let name = &remote_config.name;
                    println!("Fetching from {name}...");
                }

                match remote::fetch_remote(remote_config) {
                    Ok(result) => {
                        if !json {
                            let size = format_bytes(result.bytes_transferred);
                            let path = result.local_cache_path.display();
                            println!("  Fetched {size} to {path}");
                        }
                        total_bytes += result.bytes_transferred;
                        results.push(result);
                    }
                    Err(e) => {
                        if !json {
                            eprintln!("  Error: {e}");
                        }
                    }
                }
            }

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(RemoteFetchSummary {
                        remotes: results,
                        total_bytes,
                    }),
                    error: None,
                });
            }
        }

        RemoteCommand::Sync {
            remote: remote_name,
            direction,
        } => {
            let remotes_to_sync: Vec<_> = if let Some(ref name) = remote_name {
                config.remotes.iter().filter(|r| &r.name == name).collect()
            } else {
                config.remotes.iter().filter(|r| r.enabled).collect()
            };

            if remotes_to_sync.is_empty() {
                if json {
                    return emit_json(JsonResponse::<()> {
                        ok: false,
                        result: None,
                        error: Some("No matching remotes found".to_string()),
                    });
                }
                println!("No matching remotes found.");
                return Ok(());
            }

            let direction: hstry_core::remote::SyncDirection = direction.into();
            let device_namespace = (direction != hstry_core::remote::SyncDirection::Pull)
                .then(|| config.sync.device_namespace())
                .transpose()?;
            let mut results = Vec::new();
            let mut total_convs_added = 0usize;
            let mut total_convs_updated = 0usize;
            let mut total_msgs_added = 0usize;

            for remote_config in remotes_to_sync {
                if !json {
                    let name = &remote_config.name;
                    println!("Syncing with {name} ({direction})...");
                }

                let result = match direction {
                    hstry_core::remote::SyncDirection::Pull => {
                        remote::sync_from_remote(db, remote_config)
                            .await
                            .map(|(_, sync)| sync)
                    }
                    hstry_core::remote::SyncDirection::Push => {
                        remote::sync_to_remote(
                            &config.database,
                            remote_config,
                            device_namespace.as_deref().unwrap_or("device"),
                        )
                        .await
                    }
                    hstry_core::remote::SyncDirection::Bidirectional => {
                        // Pull first, then push
                        let pull_result = remote::sync_from_remote(db, remote_config).await;
                        match pull_result {
                            Ok((_, mut sync)) => {
                                if let Ok(push_sync) = remote::sync_to_remote(
                                    &config.database,
                                    remote_config,
                                    device_namespace.as_deref().unwrap_or("device"),
                                )
                                .await
                                {
                                    sync.conversations_added += push_sync.conversations_added;
                                    sync.conversations_updated += push_sync.conversations_updated;
                                    sync.messages_added += push_sync.messages_added;
                                    sync.direction =
                                        hstry_core::remote::SyncDirection::Bidirectional;
                                }
                                Ok(sync)
                            }
                            Err(e) => Err(e),
                        }
                    }
                };

                match result {
                    Ok(sync_result) => {
                        if !json {
                            let added = sync_result.conversations_added;
                            let updated = sync_result.conversations_updated;
                            let messages = sync_result.messages_added;
                            println!(
                                "  Added {added} conversations, updated {updated}, {messages} messages"
                            );
                        }
                        total_convs_added += sync_result.conversations_added;
                        total_convs_updated += sync_result.conversations_updated;
                        total_msgs_added += sync_result.messages_added;
                        results.push(sync_result);
                    }
                    Err(e) => {
                        if !json {
                            eprintln!("  Error: {e}");
                        }
                    }
                }
            }

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(RemoteSyncSummary {
                        results,
                        total_conversations_added: total_convs_added,
                        total_conversations_updated: total_convs_updated,
                        total_messages_added: total_msgs_added,
                    }),
                    error: None,
                });
            }
        }

        RemoteCommand::Status => {
            let cache_dir = remote::remote_cache_dir();
            let mut statuses: Vec<RemoteStatus> = Vec::new();

            for remote in &config.remotes {
                let cache_path = remote::cached_db_path(&remote.name);
                let (cached, cache_size, cache_modified) = if cache_path.exists() {
                    let meta = std::fs::metadata(&cache_path).ok();
                    let size = meta.as_ref().map(std::fs::Metadata::len);
                    let modified = meta.and_then(|m| m.modified().ok()).map(|t| {
                        chrono::DateTime::<chrono::Utc>::from(t)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    });
                    (true, size, modified)
                } else {
                    (false, None, None)
                };

                statuses.push(RemoteStatus {
                    name: remote.name.clone(),
                    host: remote.host.clone(),
                    enabled: remote.enabled,
                    database_path: remote.database_path.clone(),
                    cached,
                    cache_path: if cached {
                        Some(cache_path.to_string_lossy().to_string())
                    } else {
                        None
                    },
                    cache_size_bytes: cache_size,
                    cache_modified,
                });
            }

            if json {
                return emit_json(JsonResponse {
                    ok: true,
                    result: Some(serde_json::json!({
                        "cache_directory": cache_dir,
                        "remotes": statuses,
                    })),
                    error: None,
                });
            }

            let cache_dir_display = cache_dir.display();
            println!("Remote cache directory: {cache_dir_display}");
            if statuses.is_empty() {
                println!("No remotes configured.");
            } else {
                println!();
                for s in &statuses {
                    let status = if s.enabled { "enabled" } else { "disabled" };
                    let name = &s.name;
                    let host = &s.host;
                    println!("{name} ({status}):");
                    println!("  Host: {host}");
                    if let Some(ref path) = s.database_path {
                        println!("  Remote DB: {path}");
                    }
                    if s.cached {
                        let cache_path = s.cache_path.as_deref().unwrap_or("-");
                        let cache_size = s.cache_size_bytes.map(format_bytes).unwrap_or_default();
                        println!("  Cached: {cache_path} ({cache_size})");
                        if let Some(ref modified) = s.cache_modified {
                            println!("  Last fetched: {modified}");
                        }
                    } else {
                        println!("  Cached: no");
                    }
                    println!();
                }
            }
        }
    }

    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    let bytes_f = bytes as f64;
    let kb_f = KB as f64;
    let mb_f = MB as f64;
    let gb_f = GB as f64;

    if bytes >= GB {
        format!("{:.2} GB", bytes_f / gb_f)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes_f / mb_f)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes_f / kb_f)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Debug, serde::Serialize)]
struct MmryMemory {
    content: String,
    #[serde(rename = "memory_type")]
    memory_type: String,
    category: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    importance: Option<i32>,
    metadata: serde_json::Value,
}

#[derive(Debug, serde::Serialize)]
struct MmryExtractSummary {
    conversations: usize,
    messages: usize,
    memories: usize,
    store: String,
    mmry_bin: String,
}

#[derive(Debug, serde::Serialize)]
struct MmryExtractResult {
    summary: MmryExtractSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<Vec<MmryMemory>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mmry_stdout: Option<String>,
}

async fn cmd_mmry(db: &Database, command: MmryCommand, json: bool) -> Result<()> {
    match command {
        MmryCommand::Extract {
            store,
            mmry_bin,
            mmry_config,
            source,
            workspace,
            after,
            limit,
            role,
            memory_type,
            dry_run,
        } => {
            cmd_mmry_extract(
                db,
                &store,
                &mmry_bin,
                mmry_config.as_deref(),
                source,
                workspace,
                after.as_deref(),
                limit,
                role,
                memory_type,
                dry_run,
                json,
            )
            .await
        }
    }
}

async fn cmd_mmry_extract(
    db: &Database,
    store: &str,
    mmry_bin: &str,
    mmry_config: Option<&Path>,
    source: Option<String>,
    workspace: Option<String>,
    after: Option<&str>,
    limit: Option<i64>,
    roles: Vec<MmryRoleArg>,
    memory_type: Option<MmryMemoryTypeArg>,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let sources = db.list_sources().await?;
    let source_map: HashMap<String, Source> =
        sources.into_iter().map(|s| (s.id.clone(), s)).collect();

    let after = match after {
        Some(raw) => Some(
            chrono::DateTime::parse_from_rfc3339(raw)
                .map_err(|err| anyhow::anyhow!("Invalid --after timestamp: {err}"))?
                .with_timezone(&chrono::Utc),
        ),
        None => None,
    };

    let convs = db
        .list_conversations(hstry_core::db::ListConversationsOptions {
            source_id: source.clone(),
            workspace: workspace.clone(),
            after,
            before: None,
            limit,
        })
        .await?;

    let active_roles = if roles.is_empty() {
        vec![MmryRoleArg::User, MmryRoleArg::Assistant]
    } else {
        roles
    };

    let memory_type = memory_type.unwrap_or(MmryMemoryTypeArg::Episodic);
    let memory_type_str = match memory_type {
        MmryMemoryTypeArg::Episodic => "episodic",
        MmryMemoryTypeArg::Semantic => "semantic",
        MmryMemoryTypeArg::Procedural => "procedural",
    };

    let mut memories = Vec::new();
    let mut message_count = 0usize;

    for conv in &convs {
        let messages = db.get_messages(conv.id).await?;
        for msg in messages {
            if !role_allowed(&active_roles, &msg.role) {
                continue;
            }
            // Skip system context (AGENTS.md, etc.) - not useful as memories
            if is_system_context(&msg.content) {
                continue;
            }
            message_count += 1;
            let source = source_map.get(&conv.source_id);
            let category = conv
                .workspace
                .clone()
                .unwrap_or_else(|| "hstry".to_string());
            let mut tags = vec![
                "hstry".to_string(),
                format!("role:{role}", role = msg.role),
                format!("source:{source}", source = conv.source_id),
            ];
            if let Some(adapter) = source.map(|s| s.adapter.as_str()) {
                tags.push(format!("adapter:{adapter}"));
            }
            if let Some(workspace) = conv.workspace.as_deref() {
                tags.push(format!("workspace:{workspace}"));
            }

            let metadata = build_mmry_metadata(conv, &msg, source);

            memories.push(MmryMemory {
                content: msg.content,
                memory_type: memory_type_str.to_string(),
                category,
                tags,
                importance: None,
                metadata,
            });
        }
    }

    let summary = MmryExtractSummary {
        conversations: convs.len(),
        messages: message_count,
        memories: memories.len(),
        store: store.to_string(),
        mmry_bin: mmry_bin.to_string(),
    };

    if memories.is_empty() {
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(MmryExtractResult {
                    summary,
                    payload: if dry_run { Some(memories) } else { None },
                    mmry_stdout: None,
                }),
                error: None,
            });
        }
        println!("No messages matched the filters.");
        return Ok(());
    }

    if dry_run {
        if json {
            return emit_json(JsonResponse {
                ok: true,
                result: Some(MmryExtractResult {
                    summary,
                    payload: Some(memories),
                    mmry_stdout: None,
                }),
                error: None,
            });
        }
        let pretty = serde_json::to_string_pretty(&memories)?;
        println!("{pretty}");
        return Ok(());
    }

    let mmry_output = run_mmry_add(mmry_bin, mmry_config, store, &memories)?;

    if json {
        return emit_json(JsonResponse {
            ok: true,
            result: Some(MmryExtractResult {
                summary,
                payload: None,
                mmry_stdout: mmry_output,
            }),
            error: None,
        });
    }

    println!(
        "Sent {} memories from {} conversations to mmry store '{}'.",
        summary.memories, summary.conversations, store
    );

    Ok(())
}

fn role_allowed(roles: &[MmryRoleArg], role: &MessageRole) -> bool {
    roles.iter().any(|candidate| {
        matches!(
            (candidate, role),
            (MmryRoleArg::User, MessageRole::User)
                | (MmryRoleArg::Assistant, MessageRole::Assistant)
                | (MmryRoleArg::System, MessageRole::System)
                | (MmryRoleArg::Tool, MessageRole::Tool)
                | (MmryRoleArg::Other, MessageRole::Other)
        )
    })
}

fn build_mmry_metadata(
    conv: &Conversation,
    msg: &Message,
    source: Option<&Source>,
) -> serde_json::Value {
    let mut inner = serde_json::Map::new();
    inner.insert(
        "conversation_id".to_string(),
        serde_json::Value::String(conv.id.to_string()),
    );
    inner.insert(
        "message_id".to_string(),
        serde_json::Value::String(msg.id.to_string()),
    );
    inner.insert(
        "message_index".to_string(),
        serde_json::Value::Number(serde_json::Number::from(i64::from(msg.idx))),
    );
    inner.insert(
        "role".to_string(),
        serde_json::Value::String(msg.role.to_string()),
    );
    inner.insert(
        "source_id".to_string(),
        serde_json::Value::String(conv.source_id.clone()),
    );
    if let Some(source) = source {
        inner.insert(
            "adapter".to_string(),
            serde_json::Value::String(source.adapter.clone()),
        );
        if let Some(path) = source.path.as_ref() {
            inner.insert(
                "source_path".to_string(),
                serde_json::Value::String(path.clone()),
            );
        }
    }
    if let Some(external_id) = conv.external_id.as_ref() {
        inner.insert(
            "external_id".to_string(),
            serde_json::Value::String(external_id.clone()),
        );
    }
    if let Some(title) = conv.title.as_ref() {
        inner.insert(
            "title".to_string(),
            serde_json::Value::String(title.clone()),
        );
    }
    if let Some(workspace) = conv.workspace.as_ref() {
        inner.insert(
            "workspace".to_string(),
            serde_json::Value::String(workspace.clone()),
        );
    }
    inner.insert(
        "conversation_created_at".to_string(),
        serde_json::Value::String(conv.created_at.to_rfc3339()),
    );
    if let Some(updated) = conv.updated_at.as_ref() {
        inner.insert(
            "conversation_updated_at".to_string(),
            serde_json::Value::String(updated.to_rfc3339()),
        );
    }
    if let Some(created) = msg.created_at.as_ref() {
        inner.insert(
            "message_created_at".to_string(),
            serde_json::Value::String(created.to_rfc3339()),
        );
    }
    if let Some(model) = msg.model.as_ref() {
        inner.insert(
            "message_model".to_string(),
            serde_json::Value::String(model.clone()),
        );
    }
    if let Some(tokens) = msg.tokens {
        inner.insert(
            "message_tokens".to_string(),
            serde_json::Value::Number(serde_json::Number::from(tokens)),
        );
    }
    if let Some(cost) = msg.cost_usd
        && let Some(value) = serde_json::Number::from_f64(cost)
    {
        inner.insert(
            "message_cost_usd".to_string(),
            serde_json::Value::Number(value),
        );
    }

    let mut metadata = serde_json::Map::new();
    metadata.insert("hstry".to_string(), serde_json::Value::Object(inner));
    serde_json::Value::Object(metadata)
}

fn run_mmry_add(
    mmry_bin: &str,
    mmry_config: Option<&Path>,
    store: &str,
    memories: &[MmryMemory],
) -> Result<Option<String>> {
    let mut command = ProcessCommand::new(mmry_bin);
    command.arg("add").arg("-").arg("--store").arg(store);
    if let Some(config_path) = mmry_config {
        command.arg("--config").arg(config_path);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("mmry stdin missing"))?;
        let payload = serde_json::to_vec(memories)?;
        stdin.write_all(&payload)?;
    }
    let output = child.wait_with_output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!("mmry add failed: {stderr}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        Ok(None)
    } else {
        Ok(Some(stdout))
    }
}
