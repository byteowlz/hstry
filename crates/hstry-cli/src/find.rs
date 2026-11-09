//! `hstry find` - decision-ranked session recall.
//!
//! Lexical search answers "where do these words appear". A memory phrase
//! ("the session where I worked out why X happens") needs a judgement about a
//! whole session, so the lexical candidates become session cards and a decision
//! model scores each one. See `hstry_core::decision`.

use anyhow::Result;

use hstry_core::db::{Database, SearchMode, SearchOptions};
use hstry_core::decision::{SessionRecallOptions, SessionRecallReport};

use crate::{apply_storage_config, emit_json, parse_date_filter};

/// Everything the `find` verb accepts that is not global CLI state.
#[derive(Debug, Default)]
pub struct FindOptions {
    pub query: String,
    pub candidates: Option<usize>,
    pub min_probability: Option<f32>,
    pub decide: bool,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
    pub workspace: Option<String>,
    pub harness: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
}

/// Run decision-ranked session recall and print it.
pub async fn run(
    db: &Database,
    config: &hstry_core::Config,
    options: FindOptions,
    json_output: bool,
) -> Result<()> {
    apply_storage_config(db, config);
    let mut recall = SessionRecallOptions::from_config(&config.decision);
    recall.decide = options.decide && config.decision.enabled;
    if let Some(candidates) = options.candidates {
        recall.candidates = candidates.clamp(1, 64);
    }
    if let Some(min_probability) = options.min_probability {
        recall.min_probability = min_probability.clamp(0.0, 1.0);
    }
    if let Some(endpoint) = options.endpoint.clone() {
        recall.decision.endpoint = endpoint;
        recall.decision.enabled = true;
        recall.decide = options.decide;
    }
    if let Some(model) = options.model.clone() {
        recall.decision.model = model;
    }

    let after = options
        .after
        .as_deref()
        .map(parse_date_filter)
        .transpose()?;
    let before = options
        .before
        .as_deref()
        .map(parse_date_filter)
        .transpose()?;
    let search = SearchOptions {
        source_id: options.source.clone(),
        workspace: options.workspace.clone(),
        harness: options.harness.clone(),
        after,
        before,
        mode: SearchMode::Auto,
        ..Default::default()
    };

    let report = db.recall_sessions(&options.query, search, &recall).await?;

    if json_output {
        let result = serde_json::json!({
            "query": options.query,
            "endpoint": recall.decision.endpoint,
            "model": report.model,
            "degraded": report.degraded,
            "candidates_considered": report.candidates_considered,
            "attempts": report.attempts,
            "warnings": report.warnings,
            "sessions": report.sessions,
            "below_threshold": report.below_threshold,
            "filters": {
                "source": options.source,
                "workspace": options.workspace,
                "harness": options.harness,
                "after": options.after,
                "before": options.before,
            },
        });
        return emit_json(crate::JsonResponse {
            ok: true,
            result: Some(result),
            error: None,
        });
    }

    print_human(&options, &recall, &report);
    Ok(())
}

fn print_human(options: &FindOptions, recall: &SessionRecallOptions, report: &SessionRecallReport) {
    println!("find: {}", options.query);
    match &report.model {
        Some(model) => println!(
            "model: {model}  endpoint: {}  candidates: {}",
            recall.decision.endpoint, report.candidates_considered
        ),
        None => println!(
            "model: none (lexical ranking)  candidates: {}",
            report.candidates_considered
        ),
    }
    if report.degraded {
        println!("status: degraded (decision model unavailable)");
    }
    if !report.attempts.is_empty() {
        println!("attempts: {}", report.attempts.join(" -> "));
    }
    println!();

    if report.sessions.is_empty() {
        println!("no candidate sessions");
    }
    for (index, session) in report.sessions.iter().enumerate() {
        let probability = session
            .decision
            .as_ref()
            .map_or("-".to_string(), |d| format!("{:.2}", d.match_probability));
        let strength = session
            .decision
            .as_ref()
            .and_then(|d| d.strength)
            .map_or(String::new(), |s| format!("  strength {s:.2}"));
        let harness = &session.harness;
        let workspace = shorten_home(session.workspace.as_deref().unwrap_or(""));
        let date = session
            .updated_at
            .map(|t| t.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        println!(
            "{:>2}. [{}] p={probability}{strength}  {workspace}  {date}",
            index + 1,
            harness
        );
        println!("    {}", session.title.as_deref().unwrap_or("(untitled)"));
        let evidence = session
            .decision
            .as_ref()
            .and_then(|d| d.evidence_probability)
            .map_or(String::new(), |p| format!(" ({p:.2})"));
        println!(
            "    evidence{evidence}: {}",
            one_line(&session.snippet, 200)
        );
        let id = session
            .readable_id
            .as_deref()
            .map_or_else(|| session.conversation_id.to_string(), str::to_string);
        println!(
            "    show: hstry show {id} --message-idx {}   resume: hstry resume {id}",
            session.message_idx
        );
    }

    if !report.below_threshold.is_empty() {
        println!(
            "\n{} candidate(s) below the match threshold (use --min-probability to include them)",
            report.below_threshold.len()
        );
    }
    if !report.warnings.is_empty() {
        println!();
        for warning in &report.warnings {
            println!("warning: {warning}");
        }
    }
}

fn shorten_home(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => path.replacen(&home, "~", 1),
        _ => path.to_string(),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let collapsed: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let clipped: String = trimmed.chars().take(max.saturating_sub(3)).collect();
    format!("{clipped}...")
}
