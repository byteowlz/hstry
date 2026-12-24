# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- chatgpt-web keeps exported image asset pointers and uploaded-file IDs as canonical
  `file_ref` parts, deduplicating repeated references while leaving message text unchanged.
  The export may contain references without the original media bytes; hstry does not fetch
  or embed those bytes.
- The adapter conformance runner resolves its own directory with `fileURLToPath`, so its fixture discovery works with Windows file URLs.
- Restore workspace compilation after search visibility was introduced: HTTP and MCP searches explicitly retain anonymous scope. Regression tests ensure workspace/source filters and raw output cannot expose marked repositories. Session picking propagates an invalid selection as an error instead of panicking.
- Verbatim message fidelity: a `source_content` column preserves the adapter-parsed text while `content` remains the search projection; export, evidence reads and raw output return the verbatim text, and thinking-only messages round-trip with their parts (trx-163y).
- Epoch-millisecond timestamps in SQLite with a one-time transactional conversion of existing second-based values (trx-a6e0). The first CLI run after this upgrade migrates large databases for minutes; aborting is safe and resumes.
- Real-CLI import of content-detected files (chat exports, harness databases) uses content-import registration semantics; Cursor, Devin and MastraCode advertise their owning directories per platform, and Cursor snapshots normalize the User directory across platforms (trx-p0n1).

### Cooperative search privacy (0.6.0)

- Honor `.pi-private` repo markers and individual Pi session-visibility state at read/query time, including previously indexed/cached history. Scope follows actual CLI cwd/native session context, independently of workspace filters; anonymous readers hide protected data. This is a local opt-out, not shell isolation or encryption.
- Filter FTS/exact/regex/recent search and session lists before limits; refuse direct, cached and anchored evidence reads of hidden conversations. Propagate scope over search RPC and require a visibility-version acknowledgement rather than accepting old unfiltered service responses.
- See `docs/search-privacy.md` for the shared file format, deployment requirements and limits. No binaries or services are installed/restarted automatically.

### Added

- `just qualify-adapters REPORT` and strict `just qualify REPORT`: real CLI qualification of every adapter fixture, immutable versioned JSON receipts, exact fidelity/anchor/idempotence/retention checks, and separately executed pinned native SDK evidence. Missing native proof fails the strict gate. Includes false-green regression tests and a manual Linux/macOS/Windows qualification workflow; see `docs/qualification.md`.
- Pi SDK continuation tests now persist the converted session to disk and reopen that exact file after a new offline turn, verifying identity, historical entries and absence of tool replay. The Pi Durable SQLite proof also reopens the full golden branch/compaction/media corpus, not just a minimal store.
- `hstry find "<description>"`: decision-model session recall. Lexical candidates are reduced to session cards (title, harness, workspace, date, opener and term-dense snippets) and scored by a decision model over the TypeSafe System One wire (`POST /v1/systemone`), which hosted Jev and local dcsnmkr engines (`vllm-sr/d3-lite`, EG2) both speak. Results carry calibrated match probability, rubric strength and the chosen evidence snippet; the model id is discovered from `GET /v1/models` unless configured. Documented in `docs/decision-recall.md`.
- `[decision]` config block (enabled, endpoint, model, token as literal/`env:`/`file:`, timeout, candidates, snippets, min probability, concurrency) with `HSTRY_DECISION_ENDPOINT` / `HSTRY_DECISION_TOKEN` overrides.
- `hstry resume --search <description> --decide` ranks resume candidates with the same pipeline instead of a substring filter over titles and first messages.
- MCP `find` tool exposing the same recall.

### Changed

- Long natural-language recall reduces the FTS query to the five rarest indexed query terms (document frequency from the FTS index, rarest first) and widens to an OR of those terms before paying for the full-phrase discovery scan, which used to take seconds on multi-megabyte tool output.

## [0.5.28] - 2026-10-20

### Added

- Web UI: find a session as you type (title, repo, agent, first prompt), search inside every message with hits grouped per session, read the transcript with thinking, tool calls and tool output shown as such, and act on it: copy the command to continue it in an agent, copy the transcript, id or path, export Markdown or JSON. `hstry ui` opens it (reusing a running API or serving it until Ctrl-C); `hstry-api` serves it at `/ui` with a strict CSP. Styled only through the byteowlz/Oqto design tokens, light and dark, with a phone layout.
- Oqto App (`oqto/hstry.oqtoapp`): the same UI inside Oqto, read-only, fed by pinned operations that call the hstry CLI and stay within Oqto's operation output limits. Install with `just oqto-app-install <workdir>`.
- `hstry-api` read endpoints `GET /sessions`, `/sessions/{id}`, `/sources`, `/agents`, returning the same JSON as `hstry list`, `show --full` and `source list`.
- `hstry pick`: fuzzy session finder with copy (default), `--print`, `--id-only`, `--path`, `--open <agent>`, `--export <format>` and `--no-pick` for scripts.
- Pi Durable adapter and qualified Pi <-> Pi Durable conversion with explicit fidelity reports.
- Adapter conformance suite: every adapter ships sample sessions and a reviewed snapshot; CI gates all of them. A weekly CI job checks the adapters against current public Hugging Face agent traces.

### Changed

- TUI rework around finding and acting: one live query bar (Tab switches to full-text search), two-line rows that keep titles readable at 80 columns, a transcript built from message parts, a visible action bar (open in agent, copy transcript/id/path, export, delete), light-terminal detection, and a single-pane layout below 100 columns. Search hits are grouped per session instead of one row per hit.
- Release archives now include `hstry-api`, so `hstry ui` and `hstry api` work from an installed release. Oqto deployments that manage hstry must list `hstry-api` in `[binary_owners]`.
- Codex sessions without a thread title are titled by their first prompt instead of "repo - date - prompt".

### Fixed

Adapters, many of which silently imported nothing or the wrong content for current tool versions (reimport refreshes affected sessions in place):

- claude-code: `/rename` titles, redacted thinking, model fallback and attachment records; honors `CLAUDE_CONFIG_DIR`.
- codex: reasoning summaries and agent messages indexed; `.jsonl.zst` rollouts, `CODEX_HOME` and the newest `state_N.sqlite` supported.
- opencode 2.x (`session_v2`) and Qwen Code (`~/.qwen/projects/*.jsonl`) sessions are read; Hermes reads its canonical `state.db` and `hermes sessions export` files; Gemini reads AI Studio prompt files and Takeout `MyActivity.json`.
- chatgpt, chatgpt-web and openwebui keep only the visible branch instead of merging regenerated answers.
- aider, amp, antigravity, fx, github-copilot, omp and openwebui parsed nothing from real files; cline, cursor, droid, gemini-cli, goose, kiro, mastracode, claude-web and others lost tool calls, results, reasoning or timestamps.
- pi: one malformed session no longer aborts the whole import; system prompt sections, extension messages and usage entries are kept.
- Windows: the CLI no longer overflows the main-thread stack.

## [0.5.27] - 2026-10-06

### Changed

- Search falls back to the local database snapshot when the background service is unavailable.
- Installed adapters are stamped with the hstry version at install time.

## [0.5.26] - 2026-09-29

### Added

- `hstry api enable|disable|start|stop|restart|status|run` to manage the hstry-api HTTP ingest server, mirroring `hstry service`. `start` runs hstry-api as a detached background process (pid file + log under XDG state); no launchd/plist involved.
- `[api]` config section (`enabled`/`port`/`token`). The ingest token may be a literal, an `env:VAR` reference, or a `kyz:<secret>` secrets-store reference via `hstry_core::config::resolve_secret`, so it never needs to live as plaintext in config or the process args.

## [0.5.25] - 2026-09-06

### Added

- Exact/needle/regex recall with bounded evidence, stable anchors, and explicit scope/completeness reporting.
- Shared bounded reads across CLI, HTTP, MCP, and SSH, including field continuations and linked tool interactions.
- Installable retrieval skill and opt-in content-free search diagnostics.

### Changed

- Search JSON now returns a report object; upgrade service/API/remote binaries together. `show` is bounded by default; use `--full` for legacy output.
- Resume uses structured arguments, fresh conversion identities, origin sidecars, and no-overwrite placement. JSON returns a non-executing plan; converted launches require `--allow-unverified`.

### Fixed

- TUI compilation with remote search reports and OpenCode conversion layout/session IDs.

## [0.5.16] - 2026-04-26

### Changed

- **TUI left pane**: Group source entries by adapter instead of individual source ID. One entry per adapter (e.g., one `pi`, one `claude-code`) even when multiple source IDs exist for the same adapter.
- **`hstry list`**: Automatically deduplicate conversations across sources by `external_id`/`readable_id`/`platform_id`. Canonical source IDs (e.g. `pi`) take precedence over `import-pi` style IDs.
- **`hstry import`**: Reuse existing source when importing to a path that already has one, or default to canonical adapter ID instead of `import-<adapter>`. Prevents duplicate source creation.
- **Startup performance**: Replace `COUNT(*)` scans on FTS5 tables with `SELECT 1 LIMIT 1` probes during DB init. Eliminates multi-second startup latency on large databases.

## [0.5.15] - 2026-01-28

### Added

- (previous releases)
