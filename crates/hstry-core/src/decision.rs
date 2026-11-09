//! Decision-model session recall.
//!
//! Lexical retrieval answers "which messages contain these words". A memory
//! query ("the session where I worked out why X happens") needs a judgement
//! about a whole session, not a keyword match. This module turns the existing
//! lexical candidates into session cards and asks a decision model one typed
//! question set per card over the TypeSafe System One wire
//! (`POST /v1/systemone`), which hosted Jev and local dcsnmkr engines
//! (`vllm-sr/d3-lite`, EG2) all speak.
//!
//! Decisions rank evidence for a human or agent to look at. They never
//! authorize an action, and a missing or failing model degrades to lexical
//! ranking with a warning rather than failing closed.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

use crate::config::DecisionConfig;
use crate::db::{Database, SearchMode, SearchOptions};
use crate::error::{Error, Result};

/// Fixed question instructions. Changing these changes calibration, so they are
/// constants shared with pi-history-search rather than per-call text.
const MATCH_INSTRUCTIONS: &str =
    "This conversation is the one where the user did what the query describes.";
const STRENGTH_INSTRUCTIONS: &str =
    "How much of the query does this conversation actually evidence?";
const EVIDENCE_INSTRUCTIONS: &str = "Which snippet is the strongest evidence for the match?";
const STRENGTH_LEVELS: [&str; 5] = [
    "nothing in it matches the query",
    "only a shared keyword or name",
    "a related topic, but a different task",
    "mostly the same task, some details differ",
    "exactly the described work",
];

/// One decision per candidate session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionVerdict {
    /// Calibrated probability that this is the session the query describes.
    pub match_probability: f32,
    /// Expected rubric level (0..=4) for how much of the query is evidenced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<f32>,
    /// Index into the card's snippet list, when the model picked one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_index: Option<usize>,
    /// Probability the model assigned to the chosen snippet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_probability: Option<f32>,
}

/// Evidence gathered for one candidate session before it is judged.
#[derive(Debug, Clone)]
pub struct SessionCard {
    pub conversation_id: Uuid,
    pub title: String,
    pub harness: String,
    pub workspace: String,
    pub updated: String,
    pub snippets: Vec<String>,
}

/// A scored session, as reported to callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMatch {
    pub conversation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readable_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub source_id: String,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    /// Message index of the strongest lexical evidence in the session.
    pub message_idx: i32,
    /// Best single snippet (the decision's evidence when it picked one).
    pub snippet: String,
    /// Up to `snippets` evidence snippets the model was shown, for drill-down.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snippets: Vec<String>,
    /// 1-based position in the lexical candidate order.
    pub lexical_rank: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<DecisionVerdict>,
}

impl SessionMatch {
    /// Probability used for ordering and thresholds; lexical-only rows score 0.
    pub fn probability(&self) -> f32 {
        self.decision.as_ref().map_or(0.0, |d| d.match_probability)
    }

    fn strength(&self) -> f32 {
        self.decision
            .as_ref()
            .and_then(|d| d.strength)
            .unwrap_or(0.0)
    }
}

/// Result of one decision-ranked session recall.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionRecallReport {
    pub sessions: Vec<SessionMatch>,
    /// Sessions that were judged but fell below `min_probability`.
    #[serde(default)]
    pub below_threshold: Vec<SessionMatch>,
    /// Number of sessions that entered the decision stage.
    pub candidates_considered: usize,
    /// Model id the verdicts came from, when the decision stage ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// True when verdicts could not be obtained and lexical order was kept.
    pub degraded: bool,
    pub attempts: Vec<String>,
    pub warnings: Vec<String>,
}

impl SessionRecallReport {
    /// True when no reported or below-threshold session carries a verdict.
    pub fn decisions_empty(&self) -> bool {
        self.sessions
            .iter()
            .chain(self.below_threshold.iter())
            .all(|s| s.decision.is_none())
    }
}

/// Knobs for one recall, independent of the endpoint configuration.
#[derive(Debug, Clone)]
pub struct SessionRecallOptions {
    /// Run the decision stage. When false the report is lexical only.
    pub decide: bool,
    pub candidates: usize,
    pub snippets: usize,
    pub snippet_chars: usize,
    pub min_probability: f32,
    /// Endpoint, model, token and timeout for the decision stage.
    pub decision: DecisionConfig,
}

impl Default for SessionRecallOptions {
    fn default() -> Self {
        Self::from_config(&DecisionConfig::default())
    }
}

impl SessionRecallOptions {
    /// Build options from configuration, clamped to safe bounds.
    pub fn from_config(config: &DecisionConfig) -> Self {
        Self {
            decide: config.enabled,
            candidates: config.candidates.clamp(1, 64),
            snippets: config.snippets.clamp(1, 8),
            snippet_chars: config.snippet_chars.clamp(80, 2_000),
            min_probability: config.min_probability.clamp(0.0, 1.0),
            decision: config.clone(),
        }
    }
}

/// Client for a System One compatible decision service.
#[derive(Debug, Clone)]
pub struct DecisionClient {
    endpoint: String,
    configured_model: String,
    token: Option<String>,
    timeout: Duration,
    concurrency: usize,
    http: reqwest::Client,
}

impl DecisionClient {
    /// Build a client from configuration. Returns `None` when decision recall is
    /// disabled.
    pub fn from_config(config: &DecisionConfig) -> Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        let endpoint = std::env::var("HSTRY_DECISION_ENDPOINT")
            .unwrap_or_else(|_| config.endpoint.clone())
            .trim_end_matches('/')
            .to_string();
        if endpoint.is_empty() {
            return Err(Error::Config(
                "decision.endpoint is empty; set it in config.toml or HSTRY_DECISION_ENDPOINT"
                    .into(),
            ));
        }
        let token = std::env::var("HSTRY_DECISION_TOKEN")
            .ok()
            .or_else(|| config.token.clone())
            .map(|raw| resolve_token(&raw))
            .transpose()?
            .filter(|t| !t.is_empty());
        let timeout = Duration::from_millis(config.timeout_ms.clamp(500, 120_000));
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| Error::Other(format!("decision client build failed: {e}")))?;
        Ok(Some(Self {
            endpoint,
            configured_model: config.model.trim().to_string(),
            token,
            timeout,
            concurrency: config.concurrency.clamp(1, 16),
            http,
        }))
    }

    /// Endpoint as configured, for reporting.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Model id to send. Discovered from `GET /v1/models` when unconfigured.
    pub async fn model(&self) -> Result<String> {
        if !self.configured_model.is_empty() {
            return Ok(self.configured_model.clone());
        }
        let url = format!("{}/v1/models", self.endpoint);
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| Error::Other(format!("decision service unreachable at {url}: {e}")))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| Error::Other(format!("decision service model listing unreadable: {e}")))?;
        if !status.is_success() {
            return Err(Error::Other(format!(
                "decision service model listing failed ({status}): {}",
                clip(&body, 200)
            )));
        }
        let listing: ModelListing = serde_json::from_str(&body)
            .map_err(|e| Error::Other(format!("decision service model listing invalid: {e}")))?;
        listing
            .data
            .into_iter()
            .next()
            .map(|m| m.id)
            .ok_or_else(|| Error::Other("decision service lists no models".into()))
    }

    /// Score one session card against the query.
    pub async fn judge(&self, query: &str, card: &SessionCard) -> Result<DecisionVerdict> {
        let model = self.model().await?;
        let body = request_body(query, card, &model)?;
        let url = format!("{}/v1/systemone", self.endpoint);
        let mut http = self.http.post(&url).body(body);
        if let Some(token) = &self.token {
            http = http.bearer_auth(token);
        }
        let response = http
            .header("content-type", "application/json")
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    Error::Other(format!(
                        "decision request timed out after {}ms",
                        self.timeout.as_millis()
                    ))
                } else {
                    Error::Other(format!("decision request failed: {e}"))
                }
            })?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::Other(format!("decision response unreadable: {e}")))?;
        if !status.is_success() {
            return Err(Error::Other(format!(
                "decision request rejected ({status}): {}",
                clip(&text, 200)
            )));
        }
        parse_verdict(&text)
    }

    /// Maximum in-flight decision requests.
    pub fn concurrency(&self) -> usize {
        self.concurrency
    }
}

/// Parse a System One response into a verdict. A response without the required
/// `matches` answer is an error rather than an implicit zero.
pub fn parse_verdict(body: &str) -> Result<DecisionVerdict> {
    let response: SystemOneResponse = serde_json::from_str(body)
        .map_err(|e| Error::Other(format!("decision response invalid: {e}")))?;
    let matches = response
        .answers
        .matches
        .ok_or_else(|| Error::Other("decision response missing the matches answer".into()))?;
    let evidence_index = response
        .answers
        .evidence
        .as_ref()
        .and_then(|e| e.choice.strip_prefix('s'))
        .and_then(|digits| digits.parse::<usize>().ok());
    Ok(DecisionVerdict {
        match_probability: matches.noul.clamp(0.0, 1.0),
        strength: response.answers.strength.as_ref().map(|s| s.score),
        evidence_index,
        evidence_probability: response
            .answers
            .evidence
            .as_ref()
            .and_then(|e| e.confidence)
            .map(|c| c.clamp(0.0, 1.0)),
    })
}

/// Order decisions: highest match probability first, then rubric strength, then
/// lexical order. Rows without a verdict keep lexical order and sink below
/// judged rows so a partial failure cannot promote an unjudged session.
pub fn rank(sessions: &mut [SessionMatch]) {
    sessions.sort_by(|a, b| {
        b.probability()
            .total_cmp(&a.probability())
            .then_with(|| b.strength().total_cmp(&a.strength()))
            .then_with(|| a.lexical_rank.cmp(&b.lexical_rank))
    });
}

/// Split ranked matches into reported matches and below-threshold candidates.
/// When every judged row is below the threshold the best row is still reported:
/// a decision model must never manufacture a false "no such session".
pub fn split_threshold(
    ranked: Vec<SessionMatch>,
    min_probability: f32,
) -> (Vec<SessionMatch>, Vec<SessionMatch>, bool) {
    let judged = ranked.iter().any(|s| s.decision.is_some());
    let mut kept = Vec::new();
    let mut below = Vec::new();
    for row in ranked {
        if row.probability() >= min_probability || row.decision.is_none() {
            kept.push(row);
        } else {
            below.push(row);
        }
    }
    let mut rescued = false;
    if judged && kept.iter().all(|s| s.decision.is_none()) && !below.is_empty() {
        // The best candidate leads: it is the closest thing to an answer, and a
        // report with none would read as "this session does not exist".
        kept.insert(0, below.remove(0));
        rescued = true;
    }
    (kept, below, rescued)
}

fn resolve_token(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if let Some(name) = raw.strip_prefix("env:") {
        return std::env::var(name.trim()).map_err(|_| {
            Error::Config(format!(
                "decision token environment variable {name} is not set"
            ))
        });
    }
    if let Some(path) = raw.strip_prefix("file:") {
        let path = crate::Config::expand_path(path.trim());
        return std::fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .map_err(|e| {
                Error::Config(format!(
                    "decision token file {} unreadable: {e}",
                    path.display()
                ))
            });
    }
    Ok(raw.to_string())
}

/// Serialize one System One request. Typed serialization keeps field and option
/// order as declared; a `serde_json::Value` round-trip would sort them and the
/// server renders model input in that order.
pub(crate) fn request_body(query: &str, card: &SessionCard, model: &str) -> Result<Vec<u8>> {
    let request = SystemOneRequest {
        model,
        state: SessionState {
            query,
            session: SessionMeta {
                title: &card.title,
                harness: &card.harness,
                workspace: &card.workspace,
                updated: &card.updated,
            },
            snippets: &card.snippets,
        },
        questions: Questions {
            matches: NoulQuestion {
                r#type: "noul",
                instructions: MATCH_INSTRUCTIONS,
            },
            strength: ScoreQuestion {
                r#type: "score",
                instructions: STRENGTH_INSTRUCTIONS,
                criteria: STRENGTH_LEVELS.to_vec(),
            },
            evidence: ChoiceQuestion {
                r#type: "choice",
                instructions: EVIDENCE_INSTRUCTIONS,
                criteria: evidence_options(card.snippets.len()),
            },
        },
    };
    Ok(serde_json::to_vec(&request)?)
}

fn evidence_options(snippets: usize) -> OrderedCriteria {
    let mut entries: Vec<(String, String)> = (0..snippets)
        .map(|i| (format!("s{i}"), format!("snippet {i}")))
        .collect();
    entries.push(("none".to_string(), "no snippet is evidence".to_string()));
    OrderedCriteria(entries)
}

fn clip(text: &str, max: usize) -> String {
    crate::recall::clip(text, max)
}

/// Criteria in declaration order: System One renders options in the order they
/// appear, so `s0, s1, …, none` must not be reordered by a sorted map.
struct OrderedCriteria(Vec<(String, String)>);

impl Serialize for OrderedCriteria {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct SystemOneRequest<'a> {
    model: &'a str,
    state: SessionState<'a>,
    questions: Questions,
}

#[derive(Serialize)]
struct SessionState<'a> {
    query: &'a str,
    session: SessionMeta<'a>,
    snippets: &'a [String],
}

#[derive(Serialize)]
struct SessionMeta<'a> {
    title: &'a str,
    harness: &'a str,
    workspace: &'a str,
    updated: &'a str,
}

#[derive(Serialize)]
struct Questions {
    matches: NoulQuestion,
    strength: ScoreQuestion,
    evidence: ChoiceQuestion,
}

#[derive(Serialize)]
struct NoulQuestion {
    r#type: &'static str,
    instructions: &'static str,
}

#[derive(Serialize)]
struct ScoreQuestion {
    r#type: &'static str,
    instructions: &'static str,
    criteria: Vec<&'static str>,
}

#[derive(Serialize)]
struct ChoiceQuestion {
    r#type: &'static str,
    instructions: &'static str,
    criteria: OrderedCriteria,
}

#[derive(Deserialize)]
struct ModelListing {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Deserialize)]
struct SystemOneResponse {
    answers: Answers,
}

#[derive(Deserialize)]
struct Answers {
    #[serde(default)]
    matches: Option<NoulAnswer>,
    #[serde(default)]
    strength: Option<ScoreAnswer>,
    #[serde(default)]
    evidence: Option<ChoiceAnswer>,
}

#[derive(Deserialize)]
struct NoulAnswer {
    noul: f32,
}

#[derive(Deserialize)]
struct ScoreAnswer {
    score: f32,
}

#[derive(Deserialize)]
struct ChoiceAnswer {
    choice: String,
    #[serde(default)]
    confidence: Option<f32>,
}

impl Database {
    /// First user message of each session, the cheapest statement of what a
    /// session was about. Missing for sessions that start with a tool call.
    async fn session_openers(
        &self,
        conversations: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>> {
        let mut openers = std::collections::HashMap::new();
        if conversations.is_empty() {
            return Ok(openers);
        }
        let ids: Vec<String> = conversations.iter().map(ToString::to_string).collect();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT m.conversation_id, m.content FROM messages m \
             WHERE m.role = 'user' AND m.idx = (SELECT min(idx) FROM messages \
             WHERE conversation_id = m.conversation_id AND role = 'user') \
             AND m.conversation_id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&ids)?)
        .fetch_all(&self.pool)
        .await?;
        for (id, content) in rows {
            if let Ok(id) = id.parse::<Uuid>() {
                openers.insert(id, content);
            }
        }
        Ok(openers)
    }

    /// Query terms ordered by how rare they are in the index, dropping terms the
    /// index does not contain. Returns the selected terms and how many query
    /// terms existed in total (selected or not).
    async fn distinctive_terms(&self, query: &str) -> Result<(Vec<String>, usize)> {
        let mut seen = std::collections::HashSet::new();
        let terms: Vec<String> = crate::recall::terms(query)
            .into_iter()
            .filter(|term| seen.insert(term.clone()))
            .take(12)
            .collect();
        let total = terms.len();
        if total == 0 {
            return Ok((Vec::new(), 0));
        }
        let mut scored: Vec<(i64, usize, String)> = Vec::new();
        for (index, term) in terms.into_iter().enumerate() {
            let frequency = self
                .fts_document_frequency(SearchMode::NaturalLanguage, &term)
                .await?;
            if frequency > 0 {
                scored.push((frequency, index, term));
            }
        }
        // Rarest first: a term that appears in a few hundred messages is what
        // separates one session from the corpus.
        scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok((
            scored
                .into_iter()
                .take(5)
                .map(|(_, _, term)| term)
                .collect(),
            total,
        ))
    }

    /// Lexical candidate retrieval followed by an optional decision-model
    /// judgement of each candidate session.
    ///
    /// Lexical recall bounds what the decision stage can see: a session with no
    /// lexical overlap with the query never becomes a candidate. Warnings say so
    /// rather than implying a global absence.
    pub async fn recall_sessions(
        &self,
        query: &str,
        search: SearchOptions,
        options: &SessionRecallOptions,
    ) -> Result<SessionRecallReport> {
        let mut report = SessionRecallReport::default();
        let query = query.trim();
        if query.is_empty() {
            report
                .warnings
                .push("empty query; decision recall needs a description of the session".into());
            return Ok(report);
        }
        let mut search = search;
        // The recall pass wants breadth: distinct candidate sessions, not a page
        // of message hits. 128 is also the core ranking window.
        search.limit = Some(128);
        search.offset = None;
        // FTS AND needs every term inside one message, so a long memory phrase
        // almost never matches strictly and falls into the slow OR discovery
        // scan. Pick the rarest terms that exist at all and keep the phrase for
        // the decision model, which is where the semantics belong.
        let (distinctive, total_terms) = self.distinctive_terms(query).await?;
        let mut lexical = if distinctive.is_empty() {
            self.search_report(query, search.clone()).await?
        } else {
            let mut strict = search.clone();
            strict.mode = SearchMode::NaturalLanguage;
            let report = self.search_report(&distinctive.join(" "), strict).await?;
            if report.hits.is_empty() {
                // A different message than the query assumed. OR the same rare
                // terms at a bounded width before paying for the full-phrase
                // discovery scan, whose evidence selection is the expensive
                // path on multi-megabyte tool output.
                let mut broad = search.clone();
                broad.mode = SearchMode::Broad;
                broad.limit = Some(64);
                let mut report = self.search_report(&distinctive.join(" "), broad).await?;
                report.warnings.insert(
                    0,
                    "strict term match failed; wide OR on the distinctive terms".into(),
                );
                report
            } else {
                report
            }
        };
        if !distinctive.is_empty() && lexical.hits.is_empty() {
            report.warnings.push(
                "distinctive-term passes found nothing; retrying full-phrase discovery".into(),
            );
            lexical = self.search_report(query, search).await?;
        }
        if total_terms > distinctive.len() {
            report.warnings.push(format!(
                "lexical recall used {}/{total_terms} query terms (rarest first); a paraphrase with no shared term is invisible to it",
                distinctive.len()
            ));
        }
        report.attempts = lexical.attempts.clone();
        report.warnings.extend(lexical.warnings.clone());

        let mut cards: Vec<SessionCard> = Vec::new();
        let mut matches: Vec<SessionMatch> = Vec::new();
        // Resumed copies of one conversation share content but not identity, and
        // an identical card cannot produce a different verdict. The best-ranked
        // copy represents them and the rest keep their places free for sessions
        // that actually differ.
        let mut signatures: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut duplicates = 0usize;
        for hit in &lexical.hits {
            if let Some(index) = matches
                .iter()
                .position(|m| m.conversation_id == hit.conversation_id)
            {
                let card = &mut cards[index];
                if card.snippets.len() < options.snippets {
                    let text = evidence_text(hit, options.snippet_chars);
                    if !text.is_empty() && !card.snippets.contains(&text) {
                        card.snippets.push(text);
                    }
                }
                continue;
            }
            if matches.len() >= options.candidates {
                continue;
            }
            let text = evidence_text(hit, options.snippet_chars);
            let signature = format!(
                "{}|{}",
                hit.title.as_deref().unwrap_or_default().to_lowercase(),
                text.to_lowercase()
            );
            if !signatures.insert(signature) {
                duplicates += 1;
                continue;
            }
            let session = SessionMatch {
                conversation_id: hit.conversation_id,
                readable_id: hit.readable_id.clone(),
                title: hit.title.clone(),
                workspace: hit.workspace.clone(),
                source_id: hit.source_id.clone(),
                harness: hit.source_adapter.clone(),
                updated_at: hit.conv_updated_at.or(Some(hit.conv_created_at)),
                message_idx: hit.message_idx,
                snippet: text.clone(),
                snippets: vec![text.clone()],
                lexical_rank: matches.len() + 1,
                decision: None,
            };
            cards.push(SessionCard {
                conversation_id: hit.conversation_id,
                title: session.title.clone().unwrap_or_default(),
                harness: session.harness.clone(),
                workspace: session.workspace.clone().unwrap_or_default(),
                updated: session
                    .updated_at
                    .map(|t| t.format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
                snippets: vec![text],
            });
            matches.push(session);
        }
        report.candidates_considered = matches.len();
        if duplicates > 0 {
            report.warnings.push(format!(
                "{duplicates} duplicate candidate session(s) skipped (same title and evidence)"
            ));
        }
        if matches.is_empty() {
            report.warnings.push(
                "no lexical candidates; decision scoring never ran (widen filters or add a distinctive term)"
                    .into(),
            );
            return Ok(report);
        }

        // An opener states the task in the user's own words; term-dense tool
        // output often states it badly. It leads each card when snippets allow.
        if options.snippets >= 2 {
            let ids: Vec<Uuid> = matches.iter().map(|m| m.conversation_id).collect();
            let openers = self.session_openers(&ids).await?;
            for (session, card) in matches.iter_mut().zip(cards.iter_mut()) {
                let Some(opener) = openers.get(&session.conversation_id) else {
                    continue;
                };
                let opener = crate::recall::clip(opener, options.snippet_chars);
                if opener.is_empty() || card.snippets.first() == Some(&opener) {
                    continue;
                }
                card.snippets.insert(0, opener.clone());
                session.snippets.insert(0, opener);
                card.snippets.truncate(options.snippets);
                session.snippets.truncate(options.snippets);
            }
        }

        let client = if options.decide {
            DecisionClient::from_config(&DecisionConfig {
                enabled: true,
                candidates: options.candidates,
                snippets: options.snippets,
                snippet_chars: options.snippet_chars,
                min_probability: options.min_probability,
                ..options.decision.clone()
            })?
        } else {
            None
        };
        let Some(client) = client else {
            report
                .warnings
                .push("decision recall disabled; lexical ranking only".into());
            report.sessions = matches;
            return Ok(report);
        };

        let model = match client.model().await {
            Ok(model) => model,
            Err(err) => {
                report.degraded = true;
                report.warnings.push(format!(
                    "decision model unavailable ({err}); lexical ranking only"
                ));
                report.sessions = matches;
                return Ok(report);
            }
        };
        report.model = Some(model.clone());
        report.attempts.push(format!("decision:{model}"));

        // Probe the first card alone: a connection, auth or contract failure
        // fails every card, so spend one timeout rather than `candidates` of them.
        let mut verdicts: Vec<Option<DecisionVerdict>> = vec![None; cards.len()];
        match client.judge(query, &cards[0]).await {
            Ok(verdict) => verdicts[0] = Some(verdict),
            Err(err) => {
                report.degraded = true;
                report.warnings.push(format!(
                    "decision model unavailable ({err}); lexical ranking only"
                ));
                report.sessions = matches;
                return Ok(report);
            }
        }
        if cards.len() > 1 {
            use futures::StreamExt;
            let rest: Vec<(usize, SessionCard)> = cards
                .iter()
                .enumerate()
                .skip(1)
                .map(|(i, c)| (i, c.clone()))
                .collect();
            let mut stream = futures::stream::iter(rest.into_iter().map(|(index, card)| {
                let client = client.clone();
                async move { (index, client.judge(query, &card).await) }
            }))
            .buffer_unordered(client.concurrency());
            while let Some((index, outcome)) = stream.next().await {
                match outcome {
                    Ok(verdict) => verdicts[index] = Some(verdict),
                    Err(err) => report.warnings.push(format!(
                        "decision failed for {}: {err}",
                        cards[index].conversation_id
                    )),
                }
            }
        }

        for (session, verdict) in matches.iter_mut().zip(verdicts) {
            if let Some(verdict) = &verdict
                && let Some(index) = verdict.evidence_index
                && let Some(text) = session.snippets.get(index)
            {
                session.snippet = text.clone();
            }
            session.decision = verdict;
        }

        rank(&mut matches);
        let (kept, below, rescued) = split_threshold(matches, options.min_probability);
        if rescued {
            report.warnings.push(format!(
                "no session reached the match threshold ({:.2}); the best candidate is shown below it",
                options.min_probability
            ));
        }
        report.sessions = kept;
        report.below_threshold = below;
        Ok(report)
    }
}

/// The evidence a session card shows for one message: the lexical snippet when
/// the search produced one, otherwise a window around the match position.
fn evidence_text(hit: &crate::models::SearchHit, snippet_chars: usize) -> String {
    let raw = if !hit.snippet.trim().is_empty() {
        hit.snippet.clone()
    } else {
        crate::recall::window(&hit.content, hit.match_position.unwrap_or(0), snippet_chars)
    };
    crate::recall::clip(raw.trim(), snippet_chars)
}

#[cfg(test)]
#[path = "decision_tests.rs"]
mod tests;
